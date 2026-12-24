/* The fake obs.dll of tests/obs-harness, which also keeps the audio it gets. */
#define obs_source_output_audio fake_output_audio
#include "../../../tests/obs-harness/fakeobs.c"
#undef obs_source_output_audio
#include "live.h"

static struct live_audio live;
__declspec(dllexport) struct live_audio *live_audio(void) { return &live; }

__declspec(dllexport) void obs_source_output_audio(obs_source_t *source, const struct obs_source_audio *audio)
{
	fake_output_audio(source, audio);
	const long n = live.blocks;
	if (n >= LIVE_BLOCKS || live.frames + audio->frames > LIVE_FRAMES)
		return;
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
}
