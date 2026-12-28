// A stand-in for obs.dll, so the Tapline sources can be tested without OBS (harness.cpp, and rust/tools/obs-live).
#pragma once
#include <stdbool.h>
#include <stdint.h>

#define FAKE_DATA_MAX 48

struct fake_value {
	char name[32];
	char str[128];
	long long num;
	struct obs_data *obj;
	bool set;
	bool is_default;
};

struct obs_data {
	struct fake_value values[FAKE_DATA_MAX];
	long refs;
};

struct fake_state {
	const void *info[4];      /* the registered struct obs_source_info, in order */
	int sources;
	volatile int64_t frames;  /* audio frames handed to OBS */
	volatile int64_t blocks;
	volatile float volume;    /* the last obs_source_set_volume, -1: none */
	volatile long property_refreshes;
	long textures_created;
	long texture_uploads;
	long sprites_drawn;
	float last_opacity;
	volatile long hidden;     /* the sources are in no scene that is seen */
	char texts[8192];         /* property descriptions and list items of the last get_properties */
};

#ifdef __cplusplus
extern "C" {
#endif
__declspec(dllexport) struct fake_state *fake_obs_state(void);
__declspec(dllexport) struct obs_data *fake_data_create(void);
__declspec(dllexport) void fake_data_set_string(struct obs_data *d, const char *name, const char *v);
__declspec(dllexport) void fake_data_set_int(struct obs_data *d, const char *name, long long v);
#ifdef __cplusplus
}
#endif
