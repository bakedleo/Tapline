/*
 * The Tapline AirPlay source: reads the service's shared-memory ring and hands the audio to OBS with the
 * timestamps the service gave it, so it lines up with the PC's speakers and with the rest of the scene.
 * The same reader gives "Tapline Video" its sound, if no active source of this kind has it already.
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#include <obs-module.h>
#include <util/platform.h>

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <string.h>
#include <math.h>
#include <stdio.h>
#include <wchar.h>

#include "tapline/audio_ring.h"
#include "tapline-common.h"

#define LOG_PREFIX "[tapline-airplay] "
#define HEARTBEAT_TIMEOUT_NS 3000000000LL
#define EARLY_NS 5000000LL       /* hand a block to OBS up to 5 ms before it is due */
#define LATE_LIMIT_NS 500000000LL /* blocks more than 0.5 s late are skipped */
#define AHEAD_LIMIT_NS 2000000000LL /* so are those further ahead than this: the time is wrong, and the rest would wait */

enum tapline_state { STATE_CONNECTING, STATE_NO_SERVICE, STATE_IDLE, STATE_PLAYING, STATE_FEED_OFF, STATE_NO_RECEIVER };

struct tapline_source {
	obs_source_t *source;
	bool is_video;               /* it belongs to a "Tapline Video" source */
	volatile LONG mode;          /* of a video: enum tapline_sound_mode */
	volatile LONG has_picture;   /* of a video */
	volatile LONG from;          /* of a video: enum tapline_sound_from */
	volatile LONG active;        /* in a scene that is on air: OBS mixes it */
	struct tapline_source *next; /* the list below */
	char heard_id[TAPLINE_ID_CHARS]; /* with its lock: the receiver it reads */
	HANDLE thread;
	volatile LONG stop;

	HANDLE mapping;
	tapline_ring_header *header;
	bool writable;
	bool counted;
	uint32_t service_pid;
	int64_t read_seq;
	int64_t last_audio_ns;

	/* which receiver: "receiver" in the settings (an id; empty: the first one) */
	CRITICAL_SECTION lock;          /* wanted_id, ring_name */
	char wanted_id[TAPLINE_ID_CHARS];
	char ring_id[TAPLINE_ID_CHARS];  /* the receiver whose ring is open */
	char ring_name[TAPLINE_NAME_CHARS];
	volatile LONG reselect;          /* the setting changed: look again */
	HANDLE dir_mapping;
	const tapline_directory *dir;
	uint32_t dir_change;

	volatile LONG state;
	volatile LONG follow_volume; /* the source's fader follows the sender's volume */
	float applied_gain;          /* the fader value last set by following, -1: none yet */
	int64_t live_check_ns;       /* when OBS was last asked whether it streams or records */
	int64_t user_move_ns;        /* when the user last moved the fader: following waits a moment after it */
	float seen_fader;            /* the fader as last seen, -1: not yet (user moves go to the service: fader_seq) */
	float buffer[TAPLINE_BLOCK_FRAMES * TAPLINE_MAX_CHANNELS];
};

/* the sources there are, those of "Tapline Video", too; the newest first */
static SRWLOCK sources_lock = SRWLOCK_INIT;
static struct tapline_source *sources;

static void add_source(struct tapline_source *ctx)
{
	AcquireSRWLockExclusive(&sources_lock);
	ctx->next = sources;
	sources = ctx;
	ReleaseSRWLockExclusive(&sources_lock);
}

static void remove_source(struct tapline_source *ctx)
{
	AcquireSRWLockExclusive(&sources_lock);
	for (struct tapline_source **at = &sources; *at; at = &(*at)->next) {
		if (*at == ctx) {
			*at = ctx->next;
			break;
		}
	}
	ReleaseSRWLockExclusive(&sources_lock);
}

static void set_heard(struct tapline_source *ctx, const char *id)
{
	if (strcmp(ctx->heard_id, id) == 0)
		return; /* (only its own thread writes it) */
	AcquireSRWLockExclusive(&sources_lock);
	snprintf(ctx->heard_id, sizeof(ctx->heard_id), "%s", id);
	ReleaseSRWLockExclusive(&sources_lock);
}

/* of a video whose sound is "Automatic": who else gives the sound, or nobody: "here" */
static enum tapline_sound_from heard_elsewhere(const struct tapline_source *ctx)
{
	enum tapline_sound_from from = TAPLINE_SOUND_HERE;
	bool is_older = false;
	AcquireSRWLockShared(&sources_lock);
	for (const struct tapline_source *s = sources; s && from != TAPLINE_SOUND_THERE; s = s->next) {
		if (s == ctx) {
			is_older = true; /* those that follow */
			continue;
		}
		if (!s->active || strcmp(s->heard_id, ctx->ring_id) != 0)
			continue;
		/* (of two videos the older one has it) */
		if (!s->is_video)
			from = TAPLINE_SOUND_THERE;
		else if (s->mode == TAPLINE_SOUND_ALWAYS ||
			 (is_older && s->mode == TAPLINE_SOUND_AUTOMATIC && s->has_picture))
			from = TAPLINE_SOUND_TWIN;
	}
	ReleaseSRWLockShared(&sources_lock);
	return from;
}

/* of a video: whether the sound is its own now. Asked for each block, so that a change is never heard twice
   and leaves no gap. */
static bool gives_sound(struct tapline_source *ctx)
{
	if (!ctx->is_video)
		return true;
	enum tapline_sound_from from = TAPLINE_SOUND_HERE;
	if (ctx->mode == TAPLINE_SOUND_NEVER || !ctx->header)
		from = TAPLINE_SOUND_NOBODY;
	else if (!(ctx->header->flags & TAPLINE_FLAG_FEED_ENABLED))
		from = TAPLINE_SOUND_FEED_OFF;
	else if (ctx->mode == TAPLINE_SOUND_AUTOMATIC) {
		from = heard_elsewhere(ctx);
		if (from != TAPLINE_SOUND_THERE && !ctx->has_picture)
			from = TAPLINE_SOUND_NO_PICTURE;
	}
	InterlockedExchange(&ctx->from, from);
	return from == TAPLINE_SOUND_HERE;
}

static void close_ring(struct tapline_source *ctx)
{
	if (ctx->header) {
		if (ctx->counted && ctx->writable)
			InterlockedDecrement((volatile LONG *)&ctx->header->readers);
		UnmapViewOfFile(ctx->header);
	}
	if (ctx->mapping)
		CloseHandle(ctx->mapping);
	ctx->header = NULL;
	ctx->mapping = NULL;
	ctx->counted = false;
	set_heard(ctx, "");
}

/* the first block which is still to be heard: it was written ahead of its time */
static int64_t first_due(tapline_ring_header *h)
{
	const int64_t end = h->write_seq, now = (int64_t)os_gettime_ns();
	int64_t from = end;

	while (from > 0 && end - from < (int64_t)h->block_count - 8) {
		const tapline_block *block = tapline_ring_block(h, from - 1);
		if (block->seq != from - 1 || block->flush_epoch != h->flush_epoch || block->due_ns < now ||
		    block->due_ns - now > AHEAD_LIMIT_NS)
			break;
		from--;
	}
	return from;
}

static bool open_ring(struct tapline_source *ctx, const char *id)
{
	const wchar_t *prefixes[] = {TAPLINE_RING_NAME_GLOBAL, TAPLINE_RING_NAME_LOCAL};

	for (int i = 0; i < 2; i++) {
		wchar_t name[96];
		swprintf(name, 96, L"%ls.%hs", prefixes[i], id);
		bool writable = true;
		HANDLE mapping = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, name);

		if (!mapping) {
			writable = false;
			mapping = OpenFileMappingW(FILE_MAP_READ, FALSE, name);
		}
		if (!mapping)
			continue;

		void *view = MapViewOfFile(mapping, writable ? FILE_MAP_READ | FILE_MAP_WRITE : FILE_MAP_READ, 0, 0,
					   (SIZE_T)TAPLINE_RING_SIZE);
		if (!view) {
			CloseHandle(mapping);
			continue;
		}
		tapline_ring_header *header = view;

		if (header->magic != TAPLINE_RING_MAGIC || header->version != TAPLINE_RING_VERSION ||
		    header->block_count != TAPLINE_RING_BLOCKS || header->block_frames != TAPLINE_BLOCK_FRAMES) {
			UnmapViewOfFile(view);
			CloseHandle(mapping);
			continue;
		}
		ctx->mapping = mapping;
		ctx->header = header;
		ctx->writable = writable;
		ctx->service_pid = header->service_pid;
		ctx->read_seq = first_due(header);
		if (writable) {
			InterlockedIncrement((volatile LONG *)&header->readers);
			ctx->counted = true;
		}
		set_heard(ctx, id);
		blog(LOG_INFO, LOG_PREFIX "connected to receiver %s (%s)", id, i == 0 ? "global" : "console");
		return true;
	}
	return false;
}

static void output_block(struct tapline_source *ctx, const tapline_block *block, uint64_t timestamp)
{
	struct obs_source_audio audio = {0};
	audio.data[0] = (const uint8_t *)ctx->buffer;
	audio.frames = block->frames;
	audio.speakers = block->channels == 1 ? SPEAKERS_MONO : SPEAKERS_STEREO;
	audio.format = AUDIO_FORMAT_FLOAT;
	audio.samples_per_sec = block->sample_rate;
	audio.timestamp = timestamp;
	obs_source_output_audio(ctx->source, &audio);
}

/* returns false when it waits for the next block to be due */
static bool read_one(struct tapline_source *ctx, int64_t now)
{
	tapline_ring_header *h = ctx->header;
	const int64_t write_seq = h->write_seq;

	if (ctx->read_seq >= write_seq)
		return false;

	if (write_seq - ctx->read_seq > (int64_t)h->block_count - 8) {
		/* fell behind (OBS stalled): start again close to the newest audio */
		ctx->read_seq = write_seq - 8;
	}
	tapline_block *block = tapline_ring_block(h, ctx->read_seq);
	const int64_t seq = block->seq;
	MemoryBarrier();

	if (seq != ctx->read_seq) {
		/* being written, or overwritten already */
		if (seq == TAPLINE_SEQ_WRITING)
			return false;
		ctx->read_seq++;
		return true;
	}
	const int64_t due = block->due_ns;

	if (block->flush_epoch != h->flush_epoch || due - now > AHEAD_LIMIT_NS) {
		/* not to be heard any more, or never: what comes after it must not wait for its time */
		ctx->read_seq++;
		return true;
	}
	if (due - now > EARLY_NS && !(h->flags & TAPLINE_FLAG_LOW_LATENCY))
		return false; /* not due yet: the speakers play it later */

	tapline_block copy;
	copy.due_ns = due;
	copy.sample_rate = block->sample_rate;
	copy.channels = block->channels;
	copy.flags = block->flags;
	copy.frames = block->frames;
	copy.flush_epoch = block->flush_epoch;

	if (copy.frames > TAPLINE_BLOCK_FRAMES || copy.channels == 0 || copy.channels > TAPLINE_MAX_CHANNELS) {
		ctx->read_seq++;
		return true;
	}
	memcpy(ctx->buffer, block->data, sizeof(float) * copy.frames * copy.channels);
	MemoryBarrier();

	if (block->seq != seq) {
		ctx->read_seq++;
		return true;
	}
	ctx->read_seq++;

	if (copy.flush_epoch != h->flush_epoch)
		return true; /* flushed: paused, skipped or seeked before it was due */

	if (now - due > LATE_LIMIT_NS)
		return true; /* too late to be useful */

	if (!gives_sound(ctx))
		return true;

	const uint64_t timestamp = (h->flags & TAPLINE_FLAG_LOW_LATENCY) ? (uint64_t)now : (uint64_t)due;
	output_block(ctx, &copy, timestamp);

	if (!(copy.flags & TAPLINE_BLOCK_SILENT))
		ctx->last_audio_ns = now;
	return true;
}

static DWORD WINAPI reader_thread(LPVOID param)
{
	struct tapline_source *ctx = param;
	int64_t next_open_try = 0;

	LONG shown_state = STATE_CONNECTING, shown_from = -1;

	while (!ctx->stop) {
		/* the properties window shows the state as text: refresh it when the state changes */
		const LONG state_now = ctx->state;
		if (state_now != shown_state) {
			shown_state = state_now;
			obs_source_update_properties(ctx->source);
		} else if (ctx->is_video) {
			if (!ctx->header)
				InterlockedExchange(&ctx->from, TAPLINE_SOUND_NOBODY);
			else
				gives_sound(ctx);
			if (ctx->from != shown_from) {
				shown_from = ctx->from;
				obs_source_update_properties(ctx->source);
			}
		}
		const int64_t now = (int64_t)os_gettime_ns();

		/* the directory: is the service there, which receiver is wanted, is it still there */
		if (!ctx->dir) {
			if (now < next_open_try) {
				Sleep(50);
				continue;
			}
			next_open_try = now + 1000000000LL;
			ctx->dir = open_directory(&ctx->dir_mapping);
			if (!ctx->dir) {
				close_ring(ctx);
				InterlockedExchange(&ctx->state, STATE_NO_SERVICE);
				continue;
			}
			ctx->dir_change = 0xFFFFFFFFu;
		}
		if (ctx->dir->magic != TAPLINE_DIR_MAGIC || now - ctx->dir->heartbeat_ns > HEARTBEAT_TIMEOUT_NS) {
			/* the service stopped (or restarted with a new directory) */
			close_ring(ctx);
			close_directory(ctx->dir_mapping, ctx->dir);
			ctx->dir = NULL;
			ctx->dir_mapping = NULL;
			InterlockedExchange(&ctx->state, STATE_NO_SERVICE);
			next_open_try = now + 1000000000LL;
			continue;
		}
		if (ctx->dir->change != ctx->dir_change || InterlockedExchange(&ctx->reselect, 0)) {
			tapline_dir_entry entries[TAPLINE_MAX_RECEIVERS];
			const uint32_t count = read_directory(ctx->dir, entries, &ctx->dir_change);
			char wanted[TAPLINE_ID_CHARS];
			EnterCriticalSection(&ctx->lock);
			memcpy(wanted, ctx->wanted_id, sizeof(wanted));
			LeaveCriticalSection(&ctx->lock);

			int found = -1;
			for (uint32_t i = 0; i < count; i++) {
				if (wanted[0] ? strcmp(entries[i].id, wanted) == 0 : i == 0) {
					found = (int)i;
					break;
				}
			}
			if (found < 0) {
				close_ring(ctx);
				ctx->ring_id[0] = 0;
				InterlockedExchange(&ctx->state, STATE_NO_RECEIVER);
			} else {
				if (strcmp(entries[found].id, ctx->ring_id) != 0)
					close_ring(ctx);
				memcpy(ctx->ring_id, entries[found].id, sizeof(ctx->ring_id));
				EnterCriticalSection(&ctx->lock);
				memcpy(ctx->ring_name, entries[found].name, sizeof(ctx->ring_name));
				LeaveCriticalSection(&ctx->lock);
				shown_state = -1; /* the name may have changed: refresh the properties */
			}
		}
		if (!ctx->ring_id[0]) {
			Sleep(50);
			continue;
		}
		if (!ctx->header && !open_ring(ctx, ctx->ring_id)) {
			InterlockedExchange(&ctx->state, STATE_NO_SERVICE);
			Sleep(100);
			continue;
		}
		tapline_ring_header *h = ctx->header;

		if (h->magic != TAPLINE_RING_MAGIC || h->service_pid != ctx->service_pid) {
			/* the service restarted: open its new ring */
			close_ring(ctx);
			continue;
		}
		if (now - h->heartbeat_ns > HEARTBEAT_TIMEOUT_NS) {
			InterlockedExchange(&ctx->state, STATE_NO_SERVICE);
			ctx->read_seq = h->write_seq;
			Sleep(100);
			continue;
		}
		/* "Follow AirPlay Volume": move this source's fader with the sender's volume while a sender is connected */
		if (ctx->follow_volume && (h->flags & TAPLINE_FLAG_SENDER_GAIN) && (h->flags & TAPLINE_FLAG_SESSION) &&
		    now - ctx->user_move_ns > 1500000000LL) { /* not while the user drags the fader (late echoes) */
			float gain = h->sender_gain;
			if (gain < 0.f)
				gain = 0.f;
			if (gain > 1.f)
				gain = 1.f;
			if (ctx->applied_gain < 0.f || fabsf(gain - ctx->applied_gain) > 0.0005f) {
				ctx->applied_gain = gain;
				obs_source_set_volume(ctx->source, gain);
			}
		}
		/* streaming or recording: the service holds back updates (obs-frontend-api is looked up, not linked:
		   it is missing in the test harness) */
		if (ctx->writable && now - ctx->live_check_ns > 1000000000LL) {
			ctx->live_check_ns = now;
			typedef bool (*active_fn)(void);
			HMODULE fe = GetModuleHandleW(L"obs-frontend-api.dll");
			active_fn streaming = fe ? (active_fn)GetProcAddress(fe, "obs_frontend_streaming_active") : NULL;
			active_fn recording = fe ? (active_fn)GetProcAddress(fe, "obs_frontend_recording_active") : NULL;
			if ((streaming && streaming()) || (recording && recording()))
				h->obs_live_s = (uint32_t)(GetTickCount64() / 1000);
		}
		/* the user moved the fader (not this source following the sender): tell the service, which can pass it
		   on to the sender ("OBS fader sets the AirPlay volume" in the app) */
		if (!ctx->is_video) {
			const float fader = obs_source_get_volume(ctx->source);
			if (ctx->seen_fader < 0.f) {
				ctx->seen_fader = fader;
			} else if (fabsf(fader - ctx->seen_fader) > 0.0005f) {
				ctx->seen_fader = fader;
				const bool following = ctx->applied_gain >= 0.f && fabsf(fader - ctx->applied_gain) <= 0.0005f;
				if (!following)
					ctx->user_move_ns = now;
				if (!following && ctx->writable) {
					h->fader_gain = fader;
					MemoryBarrier();
					InterlockedIncrement((volatile LONG *)&h->fader_seq);
				}
			}
		}
		int guard = 0;
		while (!ctx->stop && guard++ < 64 && read_one(ctx, (int64_t)os_gettime_ns()))
			;

		LONG state = !(h->flags & TAPLINE_FLAG_FEED_ENABLED)               ? STATE_FEED_OFF
			     : (int64_t)os_gettime_ns() - ctx->last_audio_ns < 1500000000LL ? STATE_PLAYING
											: STATE_IDLE;
		InterlockedExchange(&ctx->state, state);
		Sleep(2);
	}
	close_ring(ctx);
	close_directory(ctx->dir_mapping, ctx->dir);
	ctx->dir = NULL;
	ctx->dir_mapping = NULL;
	return 0;
}

static const char *tapline_get_name(void *unused)
{
	UNUSED_PARAMETER(unused);
	return "Tapline AirPlay";
}

static void tapline_update(void *data, obs_data_t *settings)
{
	struct tapline_source *ctx = data;
	const char *id = obs_data_get_string(settings, "receiver");
	EnterCriticalSection(&ctx->lock);
	if (strcmp(ctx->wanted_id, id ? id : "") != 0) {
		snprintf(ctx->wanted_id, sizeof(ctx->wanted_id), "%s", id ? id : "");
		InterlockedExchange(&ctx->reselect, 1);
	}
	LeaveCriticalSection(&ctx->lock);
	const LONG follow = obs_data_get_bool(settings, "follow_volume") ? 1 : 0;
	if (follow && !ctx->follow_volume)
		ctx->applied_gain = -1.f; /* set the fader at once */
	InterlockedExchange(&ctx->follow_volume, follow);
}

static void tapline_defaults(obs_data_t *settings)
{
	obs_data_set_default_bool(settings, "follow_volume", false);
	obs_data_set_default_string(settings, "receiver", "");
}

static void tapline_activate(void *data)
{
	InterlockedExchange(&((struct tapline_source *)data)->active, 1);
}

static void tapline_deactivate(void *data)
{
	InterlockedExchange(&((struct tapline_source *)data)->active, 0);
}

static struct tapline_source *new_source(obs_source_t *source)
{
	struct tapline_source *ctx = bzalloc(sizeof(struct tapline_source));
	ctx->source = source;
	ctx->state = STATE_CONNECTING;
	ctx->applied_gain = -1.f;
	ctx->seen_fader = -1.f;
	InitializeCriticalSection(&ctx->lock);
	return ctx;
}

static void start(struct tapline_source *ctx)
{
	ctx->thread = CreateThread(NULL, 0, reader_thread, ctx, 0, NULL);
	if (ctx->thread)
		SetThreadPriority(ctx->thread, THREAD_PRIORITY_TIME_CRITICAL);
}

static void *tapline_create(obs_data_t *settings, obs_source_t *source)
{
	struct tapline_source *ctx = new_source(source);
	tapline_update(ctx, settings);
	add_source(ctx);
	start(ctx);
	return ctx;
}

struct tapline_source *tapline_sound_create(obs_source_t *source)
{
	struct tapline_source *ctx = new_source(source);
	ctx->is_video = true;
	ctx->from = TAPLINE_SOUND_NOBODY;
	add_source(ctx);
	start(ctx);
	return ctx;
}

void tapline_sound_set(struct tapline_source *ctx, const char *id, bool has_picture)
{
	EnterCriticalSection(&ctx->lock);
	if (strcmp(ctx->wanted_id, id) != 0) {
		snprintf(ctx->wanted_id, sizeof(ctx->wanted_id), "%s", id);
		InterlockedExchange(&ctx->reselect, 1);
	}
	LeaveCriticalSection(&ctx->lock);
	InterlockedExchange(&ctx->has_picture, has_picture);
}

void tapline_sound_set_active(struct tapline_source *ctx, bool active)
{
	InterlockedExchange(&ctx->active, active);
}

void tapline_sound_set_mode(struct tapline_source *ctx, enum tapline_sound_mode mode)
{
	InterlockedExchange(&ctx->mode, mode);
}

enum tapline_sound_from tapline_sound_from(const struct tapline_source *ctx)
{
	return (enum tapline_sound_from)ctx->from;
}

void tapline_sound_destroy(struct tapline_source *ctx)
{
	remove_source(ctx); /* (another one goes on with the sound from here) */
	InterlockedExchange(&ctx->stop, 1);
	if (ctx->thread) {
		WaitForSingleObject(ctx->thread, 5000);
		CloseHandle(ctx->thread);
	}
	DeleteCriticalSection(&ctx->lock);
	bfree(ctx);
}

static void tapline_destroy(void *data)
{
	tapline_sound_destroy(data);
}

static const char *state_text(LONG state)
{
	switch (state) {
	case STATE_PLAYING:
		return "Receiving AirPlay audio from \"%s\".";
	case STATE_IDLE:
		return "Ready. Pick \"%s\" in the AirPlay list on an iPhone, iPad or Mac.";
	case STATE_NO_RECEIVER:
		return "This receiver was removed in the Tapline app. Pick another one.";
	case STATE_FEED_OFF:
		return "\"Send Audio to OBS\" is off in the Tapline app.";
	case STATE_CONNECTING:
		return "Connecting to the Tapline service...";
	default:
		return "Tapline service not running. Start it from the Tapline app, or reinstall Tapline.";
	}
}

static obs_properties_t *tapline_properties(void *data)
{
	struct tapline_source *ctx = data;
	obs_properties_t *props = obs_properties_create();
	const LONG state = ctx ? ctx->state : STATE_CONNECTING;

	/* the receivers, by name */
	obs_property_t *list = obs_properties_add_list(props, "receiver", "AirPlay Receiver", OBS_COMBO_TYPE_LIST,
						       OBS_COMBO_FORMAT_STRING);
	HANDLE mapping = NULL;
	const tapline_directory *dir = open_directory(&mapping);
	tapline_dir_entry entries[TAPLINE_MAX_RECEIVERS];
	const uint32_t count = dir ? read_directory(dir, entries, NULL) : 0;
	close_directory(mapping, dir);

	char first[TAPLINE_NAME_CHARS + 32];
	snprintf(first, sizeof(first), count ? "First Receiver (%s)" : "First Receiver", count ? entries[0].name : "");
	obs_property_list_add_string(list, first, "");
	bool wanted_listed = false;
	char wanted[TAPLINE_ID_CHARS] = "";
	char name[TAPLINE_NAME_CHARS] = "";
	if (ctx) {
		EnterCriticalSection(&ctx->lock);
		memcpy(wanted, ctx->wanted_id, sizeof(wanted));
		memcpy(name, ctx->ring_name, sizeof(name));
		LeaveCriticalSection(&ctx->lock);
	}
	for (uint32_t i = 0; i < count; i++) {
		obs_property_list_add_string(list, entries[i].name, entries[i].id);
		wanted_listed |= strcmp(entries[i].id, wanted) == 0;
	}
	if (wanted[0] && !wanted_listed)
		obs_property_list_add_string(list, "(removed receiver)", wanted);
	obs_property_set_long_description(list, "Add, rename and remove receivers in the Tapline app.");

	char text[256];
	snprintf(text, sizeof(text), state_text(state), name);
	obs_properties_add_text(props, "status", text, OBS_TEXT_INFO);
	obs_property_t *p = obs_properties_add_bool(props, "follow_volume", "Follow AirPlay Volume");
	obs_property_set_long_description(p, "Moves this source's volume fader with the volume set on the iPhone, iPad or "
					     "Mac. Off: the sender's volume doesn't change what OBS gets.");
	return props;
}

struct obs_source_info tapline_source_info = {
	.id = "tapline_airplay_source",
	.type = OBS_SOURCE_TYPE_INPUT,
	.output_flags = OBS_SOURCE_AUDIO | OBS_SOURCE_DO_NOT_DUPLICATE,
	.get_name = tapline_get_name,
	.create = tapline_create,
	.destroy = tapline_destroy,
	.get_properties = tapline_properties,
	.get_defaults = tapline_defaults,
	.update = tapline_update,
	.activate = tapline_activate,
	.deactivate = tapline_deactivate,
	.icon_type = OBS_ICON_TYPE_AUDIO_INPUT,
};
