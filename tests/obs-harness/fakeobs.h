// A stand-in for obs.dll, so the Tapline AirPlay source can be tested without OBS (tests/obs-harness).
#pragma once
#include <stdbool.h>
#include <stdint.h>

struct obs_data {
	char receiver[32];
	bool follow_volume;
};

struct fake_state {
	const void *info;       /* the registered struct obs_source_info */
	volatile int64_t frames; /* audio frames handed to OBS */
	volatile int64_t blocks;
	volatile float volume;   /* the last obs_source_set_volume, -1: none */
	volatile long property_refreshes;
	char texts[4096];        /* property descriptions and list items of the last get_properties */
};

#ifdef __cplusplus
extern "C" {
#endif
__declspec(dllexport) struct fake_state *fake_obs_state(void);
#ifdef __cplusplus
}
#endif
