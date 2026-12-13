/*
 * The Tapline AirPlay source: reads the service's shared-memory ring and hands the audio to OBS with the
 * timestamps the service gave it, so it lines up with the PC's speakers and with the rest of the scene.
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#include <obs-module.h>
#include <util/platform.h>

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <string.h>
#include <math.h>

#include "tapline/audio_ring.h"

#define LOG_PREFIX "[tapline-airplay] "
#define HEARTBEAT_TIMEOUT_NS 3000000000LL
#define EARLY_NS 5000000LL       /* hand a block to OBS up to 5 ms before it is due */
#define LATE_LIMIT_NS 500000000LL /* blocks more than 0.5 s late are skipped */

enum tapline_state { STATE_CONNECTING, STATE_NO_SERVICE, STATE_IDLE, STATE_PLAYING, STATE_FEED_OFF };

struct tapline_source {
	obs_source_t *source;
	HANDLE thread;
	volatile LONG stop;

	HANDLE mapping;
	tapline_ring_header *header;
	bool writable;
	bool counted;
	uint32_t service_pid;
	int64_t read_seq;
	int64_t last_audio_ns;

	volatile LONG state;
	volatile LONG follow_volume; /* the source's fader follows the sender's volume */
	float applied_gain;          /* the fader value last set by following, -1: none yet */
	float buffer[TAPLINE_BLOCK_FRAMES * TAPLINE_MAX_CHANNELS];
};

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
}

static bool open_ring(struct tapline_source *ctx)
{
	const wchar_t *names[] = {TAPLINE_RING_NAME_GLOBAL, TAPLINE_RING_NAME_LOCAL};

	for (int i = 0; i < 2; i++) {
		bool writable = true;
		HANDLE mapping = OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, FALSE, names[i]);

		if (!mapping) {
			writable = false;
			mapping = OpenFileMappingW(FILE_MAP_READ, FALSE, names[i]);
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
		ctx->read_seq = header->write_seq;
		if (writable) {
			InterlockedIncrement((volatile LONG *)&header->readers);
			ctx->counted = true;
		}
		blog(LOG_INFO, LOG_PREFIX "connected to the Tapline service (%s)", i == 0 ? "global" : "console");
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

	LONG shown_state = STATE_CONNECTING;

	while (!ctx->stop) {
		/* the properties window shows the state as text: refresh it when the state changes */
		const LONG state_now = ctx->state;
		if (state_now != shown_state) {
			shown_state = state_now;
			obs_source_update_properties(ctx->source);
		}
		const int64_t now = (int64_t)os_gettime_ns();

		if (!ctx->header) {
			if (now >= next_open_try) {
				if (!open_ring(ctx))
					InterlockedExchange(&ctx->state, STATE_NO_SERVICE);
				next_open_try = now + 1000000000LL;
			}
			if (!ctx->header) {
				Sleep(50);
				continue;
			}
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
		/* "Follow AirPlay volume": move this source's fader with the sender's volume while a sender is connected */
		if (ctx->follow_volume && (h->flags & TAPLINE_FLAG_SENDER_GAIN) && (h->flags & TAPLINE_FLAG_SESSION)) {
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
	const LONG follow = obs_data_get_bool(settings, "follow_volume") ? 1 : 0;
	if (follow && !ctx->follow_volume)
		ctx->applied_gain = -1.f; /* set the fader at once */
	InterlockedExchange(&ctx->follow_volume, follow);
}

static void tapline_defaults(obs_data_t *settings)
{
	obs_data_set_default_bool(settings, "follow_volume", false);
}

static void *tapline_create(obs_data_t *settings, obs_source_t *source)
{
	struct tapline_source *ctx = bzalloc(sizeof(struct tapline_source));
	ctx->source = source;
	ctx->state = STATE_CONNECTING;
	ctx->applied_gain = -1.f;
	tapline_update(ctx, settings);
	ctx->thread = CreateThread(NULL, 0, reader_thread, ctx, 0, NULL);
	if (ctx->thread)
		SetThreadPriority(ctx->thread, THREAD_PRIORITY_TIME_CRITICAL);
	return ctx;
}

static void tapline_destroy(void *data)
{
	struct tapline_source *ctx = data;
	InterlockedExchange(&ctx->stop, 1);
	if (ctx->thread) {
		WaitForSingleObject(ctx->thread, 5000);
		CloseHandle(ctx->thread);
	}
	bfree(ctx);
}

static const char *state_text(LONG state)
{
	switch (state) {
	case STATE_PLAYING:
		return "Receiving AirPlay audio.";
	case STATE_IDLE:
		return "Ready. Pick this PC in the AirPlay list on an iPhone, iPad or Mac.";
	case STATE_FEED_OFF:
		return "\"Send audio to OBS\" is off in the Tapline app.";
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
	obs_properties_add_text(props, "status", state_text(state), OBS_TEXT_INFO);
	obs_property_t *p = obs_properties_add_bool(props, "follow_volume", "Follow AirPlay volume");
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
	.icon_type = OBS_ICON_TYPE_AUDIO_INPUT,
};
