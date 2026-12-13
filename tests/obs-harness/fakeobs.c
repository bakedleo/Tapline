// See fakeobs.h. Implements the libobs functions listed in obs-plugin/obs.def.
#include <obs-module.h>
#include <util/platform.h>
#include <util/bmem.h>
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "fakeobs.h"

struct obs_properties { int unused; };
struct obs_property { int unused; };

static struct fake_state state = { .volume = -1.f };
static struct obs_source_info info_copy;
static struct obs_properties props_instance;
static struct obs_property prop_instance;

struct fake_state *fake_obs_state(void) { return &state; }

static void add_text(const char *a, const char *b)
{
	strncat(state.texts, a ? a : "", sizeof(state.texts) - strlen(state.texts) - 1);
	strncat(state.texts, b ? b : "", sizeof(state.texts) - strlen(state.texts) - 1);
	strncat(state.texts, "\n", sizeof(state.texts) - strlen(state.texts) - 1);
}

void blog(int log_level, const char *format, ...)
{
	va_list args;
	va_start(args, format);
	printf("[obs %d] ", log_level);
	vprintf(format, args);
	printf("\n");
	va_end(args);
}

uint64_t os_gettime_ns(void)
{
	LARGE_INTEGER freq, count;
	QueryPerformanceFrequency(&freq);
	QueryPerformanceCounter(&count);
	/* as std::chrono::steady_clock on MSVC */
	const int64_t whole = (count.QuadPart / freq.QuadPart) * 1000000000LL;
	const int64_t part = (count.QuadPart % freq.QuadPart) * 1000000000LL / freq.QuadPart;
	return (uint64_t)(whole + part);
}

void obs_register_source_s(const struct obs_source_info *info, size_t size)
{
	memcpy(&info_copy, info, size < sizeof(info_copy) ? size : sizeof(info_copy));
	state.info = &info_copy;
}

void obs_source_output_audio(obs_source_t *source, const struct obs_source_audio *audio)
{
	(void)source;
	InterlockedExchangeAdd64(&state.frames, audio->frames);
	InterlockedIncrement64(&state.blocks);
}

obs_properties_t *obs_properties_create(void) { state.texts[0] = 0; return &props_instance; }
obs_property_t *obs_properties_add_text(obs_properties_t *props, const char *name, const char *description, enum obs_text_type type)
{
	(void)props; (void)type;
	add_text(name, description ? description - 0 : "");
	return &prop_instance;
}
obs_property_t *obs_properties_add_button2(obs_properties_t *props, const char *name, const char *text, obs_property_clicked_t callback, void *priv)
{
	(void)props; (void)callback; (void)priv;
	add_text(name, text);
	return &prop_instance;
}
obs_property_t *obs_properties_add_bool(obs_properties_t *props, const char *name, const char *description)
{
	(void)props;
	add_text(name, description);
	return &prop_instance;
}
obs_property_t *obs_properties_add_list(obs_properties_t *props, const char *name, const char *description, enum obs_combo_type type, enum obs_combo_format format)
{
	(void)props; (void)type; (void)format;
	add_text(name, description);
	return &prop_instance;
}
size_t obs_property_list_add_string(obs_property_t *p, const char *name, const char *val)
{
	(void)p;
	add_text("item:", name);
	add_text("value:", val);
	return 0;
}
void obs_property_set_long_description(obs_property_t *p, const char *long_description) { (void)p; (void)long_description; }
const char *obs_get_version_string(void) { return "33.0.3-fake"; }
void obs_source_update_properties(obs_source_t *source) { (void)source; InterlockedIncrement(&state.property_refreshes); }
void obs_source_set_volume(obs_source_t *source, float volume) { (void)source; state.volume = volume; }
bool obs_data_get_bool(obs_data_t *data, const char *name) { return strcmp(name, "follow_volume") == 0 && data->follow_volume; }
void obs_data_set_default_bool(obs_data_t *data, const char *name, bool val) { (void)data; (void)name; (void)val; }
const char *obs_data_get_string(obs_data_t *data, const char *name) { return strcmp(name, "receiver") == 0 ? data->receiver : ""; }
void obs_data_set_default_string(obs_data_t *data, const char *name, const char *val) { (void)data; (void)name; (void)val; }
void *bmalloc(size_t size) { return malloc(size ? size : 1); }
void bfree(void *ptr) { free(ptr); }
