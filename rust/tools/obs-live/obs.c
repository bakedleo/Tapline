/* The fake obs.dll of tests/obs-harness, which also keeps the audio it gets, with the graphics of gfx.cpp. */
#define obs_source_output_audio fake_output_audio
#define obs_get_video_frame_time fake_obs_get_video_frame_time
#define gs_get_device_type fake_gs_get_device_type
#define gs_get_device_obj fake_gs_get_device_obj
#define gs_texture_get_obj fake_gs_texture_get_obj
#define gs_texture_create fake_gs_texture_create
#define gs_texture_destroy fake_gs_texture_destroy
#define gs_texture_set_image fake_gs_texture_set_image
#define gs_matrix_push fake_gs_matrix_push
#define gs_matrix_pop fake_gs_matrix_pop
#define gs_matrix_translate3f fake_gs_matrix_translate3f
#define gs_matrix_scale3f fake_gs_matrix_scale3f
#define gs_draw_sprite fake_gs_draw_sprite
#include "../../../tests/obs-harness/fakeobs.c"
#undef obs_source_output_audio
#undef obs_get_video_frame_time
#undef gs_get_device_type
#undef gs_get_device_obj
#undef gs_texture_get_obj
#undef gs_texture_create
#undef gs_texture_destroy
#undef gs_texture_set_image
#undef gs_matrix_push
#undef gs_matrix_pop
#undef gs_matrix_translate3f
#undef gs_matrix_scale3f
#undef gs_draw_sprite
#include "live.h"

static struct live_audio live;
__declspec(dllexport) struct live_audio *live_audio(void) { return &live; }

__declspec(dllexport) void obs_source_output_audio(obs_source_t *source, const struct obs_source_audio *audio)
{
	fake_output_audio(source, audio);
	static SRWLOCK lock = SRWLOCK_INIT; /* (each source has its own thread) */
	AcquireSRWLockExclusive(&lock);
	const long n = live.blocks;
	if (n >= LIVE_BLOCKS || live.frames + audio->frames > LIVE_FRAMES) {
		ReleaseSRWLockExclusive(&lock);
		return;
	}
	live.block[n].source = (int)(intptr_t)source;
	live.block[n].at = live.frames;
	live.block[n].frames = audio->frames;
	live.block[n].rate = audio->samples_per_sec;
	live.block[n].timestamp = audio->timestamp;
	const float *samples = (const float *)audio->data[0];
	const int step = audio->format == AUDIO_FORMAT_FLOAT ? 2 : 1;
	for (uint32_t i = 0; i < audio->frames; ++i)
		live.left[live.frames + i] = samples[i * step];
	live.frames += audio->frames;
	InterlockedIncrement(&live.blocks);
	ReleaseSRWLockExclusive(&lock);
}
