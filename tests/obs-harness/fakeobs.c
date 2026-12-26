// See fakeobs.h. Implements the libobs functions listed in obs-plugin/obs.def.
#include <obs-module.h>
#include <graphics/graphics.h>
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
struct gs_texture { int w, h; };
struct gs_effect { int loops; };
struct gs_effect_param { int unused; };

static struct fake_state state = { .volume = -1.f };
static struct obs_source_info info_copy[4];
static struct obs_properties props_instance;
static struct obs_property prop_instance;
static struct gs_effect base_effect;
static struct gs_effect_param param_instance;

struct fake_state *fake_obs_state(void) { return &state; }

static void add_text(const char *a, const char *b)
{
	strncat(state.texts, a ? a : "", sizeof(state.texts) - strlen(state.texts) - 1);
	strncat(state.texts, b ? b : "", sizeof(state.texts) - strlen(state.texts) - 1);
	strncat(state.texts, "\n", sizeof(state.texts) - strlen(state.texts) - 1);
}

/* ---- obs_data: a small name -> value store; defaults count until a value is set */
static struct fake_value *find(obs_data_t *d, const char *name, bool create)
{
	if (!d)
		return NULL;
	for (int i = 0; i < FAKE_DATA_MAX; i++)
		if (d->values[i].name[0] && strcmp(d->values[i].name, name) == 0)
			return &d->values[i];
	if (!create)
		return NULL;
	for (int i = 0; i < FAKE_DATA_MAX; i++)
		if (!d->values[i].name[0]) {
			snprintf(d->values[i].name, sizeof(d->values[i].name), "%s", name);
			return &d->values[i];
		}
	return NULL;
}
obs_data_t *fake_data_create(void) { obs_data_t *d = calloc(1, sizeof(obs_data_t)); d->refs = 1; return d; }
obs_data_t *obs_data_create(void) { return fake_data_create(); }
void obs_data_release(obs_data_t *d) { if (d && --d->refs == 0) free(d); }
void fake_data_set_string(obs_data_t *d, const char *name, const char *v) { struct fake_value *x = find(d, name, true); snprintf(x->str, sizeof(x->str), "%s", v); x->set = true; }
void fake_data_set_int(obs_data_t *d, const char *name, long long v) { struct fake_value *x = find(d, name, true); x->num = v; x->set = true; }
void obs_data_set_string(obs_data_t *d, const char *name, const char *v) { fake_data_set_string(d, name, v); }
void obs_data_set_int(obs_data_t *d, const char *name, long long v) { fake_data_set_int(d, name, v); }
static struct fake_value *def(obs_data_t *d, const char *name) { struct fake_value *x = find(d, name, true); if (x->set) return NULL; x->is_default = true; return x; }
void obs_data_set_default_bool(obs_data_t *d, const char *name, bool v) { struct fake_value *x = def(d, name); if (x) x->num = v; }
void obs_data_set_default_int(obs_data_t *d, const char *name, long long v) { struct fake_value *x = def(d, name); if (x) x->num = v; }
void obs_data_set_default_string(obs_data_t *d, const char *name, const char *v) { struct fake_value *x = def(d, name); if (x) snprintf(x->str, sizeof(x->str), "%s", v); }
void obs_data_set_default_obj(obs_data_t *d, const char *name, obs_data_t *obj)
{
	struct fake_value *x = def(d, name);
	if (x && !x->obj) {
		x->obj = fake_data_create();
		memcpy(x->obj->values, obj->values, sizeof(obj->values));
	}
}
bool obs_data_get_bool(obs_data_t *d, const char *name) { struct fake_value *x = find(d, name, false); return x && x->num; }
long long obs_data_get_int(obs_data_t *d, const char *name) { struct fake_value *x = find(d, name, false); return x ? x->num : 0; }
const char *obs_data_get_string(obs_data_t *d, const char *name) { struct fake_value *x = find(d, name, false); return x ? x->str : ""; }
obs_data_t *obs_data_get_obj(obs_data_t *d, const char *name)
{
	struct fake_value *x = find(d, name, false);
	if (!x || !x->obj)
		return NULL;
	x->obj->refs++;
	return x->obj;
}

/* ---- logging, time, registration, audio */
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
	if (state.sources >= 4)
		return;
	memcpy(&info_copy[state.sources], info, size < sizeof(info_copy[0]) ? size : sizeof(info_copy[0]));
	state.info[state.sources] = &info_copy[state.sources];
	state.sources++;
}

void obs_source_output_audio(obs_source_t *source, const struct obs_source_audio *audio)
{
	(void)source;
	InterlockedExchangeAdd64(&state.frames, audio->frames);
	InterlockedIncrement64(&state.blocks);
}
const char *obs_get_version_string(void) { return "33.0.3-fake"; }
void obs_source_update_properties(obs_source_t *source) { (void)source; InterlockedIncrement(&state.property_refreshes); }
void obs_source_set_volume(obs_source_t *source, float volume) { (void)source; state.volume = volume; }
float obs_source_get_volume(const obs_source_t *source) { (void)source; return state.volume < 0.f ? 1.f : state.volume; }
char *obs_find_module_file(obs_module_t *module, const char *file) { (void)module; (void)file; return NULL; }
void *bmalloc(size_t size) { return malloc(size ? size : 1); }
void bfree(void *ptr) { free(ptr); }

/* ---- properties */
obs_properties_t *obs_properties_create(void) { state.texts[0] = 0; return &props_instance; }
obs_property_t *obs_properties_get(obs_properties_t *props, const char *name) { (void)props; (void)name; return &prop_instance; }
static obs_property_t *prop(const char *name, const char *description) { add_text(name, description); return &prop_instance; }
obs_property_t *obs_properties_add_text(obs_properties_t *props, const char *name, const char *description, enum obs_text_type type) { (void)props; (void)type; return prop(name, description); }
obs_property_t *obs_properties_add_bool(obs_properties_t *props, const char *name, const char *description) { (void)props; return prop(name, description); }
obs_property_t *obs_properties_add_list(obs_properties_t *props, const char *name, const char *description, enum obs_combo_type type, enum obs_combo_format format) { (void)props; (void)type; (void)format; return prop(name, description); }
obs_property_t *obs_properties_add_int(obs_properties_t *props, const char *name, const char *description, int min, int max, int step) { (void)props; (void)min; (void)max; (void)step; return prop(name, description); }
obs_property_t *obs_properties_add_int_slider(obs_properties_t *props, const char *name, const char *description, int min, int max, int step) { (void)props; (void)min; (void)max; (void)step; return prop(name, description); }
obs_property_t *obs_properties_add_color(obs_properties_t *props, const char *name, const char *description) { (void)props; return prop(name, description); }
obs_property_t *obs_properties_add_color_alpha(obs_properties_t *props, const char *name, const char *description) { (void)props; return prop(name, description); }
obs_property_t *obs_properties_add_font(obs_properties_t *props, const char *name, const char *description) { (void)props; return prop(name, description); }
size_t obs_property_list_add_string(obs_property_t *p, const char *name, const char *val) { (void)p; add_text("item:", name); add_text("value:", val); return 0; }
void obs_property_set_long_description(obs_property_t *p, const char *d) { (void)p; (void)d; }
void obs_property_int_set_suffix(obs_property_t *p, const char *suffix) { (void)p; (void)suffix; }
void obs_property_set_modified_callback(obs_property_t *p, obs_property_modified_t modified) { (void)p; (void)modified; }
void obs_property_set_visible(obs_property_t *p, bool visible) { (void)p; (void)visible; }

bool obs_source_showing(const obs_source_t *source) { (void)source; return !state.hidden; }
uint64_t obs_get_video_frame_time(void) { return os_gettime_ns(); }

/* ---- graphics: counts what a source draws. There is no Direct3D behind it */
int gs_get_device_type(void) { return GS_DEVICE_OPENGL; }
void *gs_get_device_obj(void) { return NULL; }
void *gs_texture_get_obj(gs_texture_t *tex) { (void)tex; return NULL; }
void obs_enter_graphics(void) {}
void obs_leave_graphics(void) {}
gs_effect_t *obs_get_base_effect(enum obs_base_effect effect) { (void)effect; return &base_effect; }
gs_effect_t *gs_effect_create_from_file(const char *file, char **error_string) { (void)file; (void)error_string; return NULL; }
void gs_effect_destroy(gs_effect_t *effect) { (void)effect; }
gs_eparam_t *gs_effect_get_param_by_name(const gs_effect_t *effect, const char *name) { (void)effect; (void)name; return &param_instance; }
void gs_effect_set_texture(gs_eparam_t *param, gs_texture_t *val) { (void)param; (void)val; }
void gs_effect_set_float(gs_eparam_t *param, float val) { (void)param; state.last_opacity = val; }
bool gs_effect_loop(gs_effect_t *effect, const char *name) { (void)name; return effect->loops++ % 2 == 0; }
gs_texture_t *gs_texture_create(uint32_t width, uint32_t height, enum gs_color_format color_format, uint32_t levels, const uint8_t **data, uint32_t flags)
{
	(void)color_format; (void)levels; (void)data; (void)flags;
	struct gs_texture *t = malloc(sizeof(*t));
	t->w = (int)width;
	t->h = (int)height;
	state.textures_created++;
	return t;
}
void gs_texture_destroy(gs_texture_t *tex) { free(tex); }
void gs_texture_set_image(gs_texture_t *tex, const uint8_t *data, uint32_t linesize, bool invert) { (void)tex; (void)data; (void)linesize; (void)invert; state.texture_uploads++; }
void gs_draw_sprite_subregion(gs_texture_t *tex, uint32_t flip, uint32_t x, uint32_t y, uint32_t cx, uint32_t cy) { (void)tex; (void)flip; (void)x; (void)y; (void)cx; (void)cy; state.sprites_drawn++; }
void gs_draw_sprite(gs_texture_t *tex, uint32_t flip, uint32_t width, uint32_t height) { (void)tex; (void)flip; (void)width; (void)height; state.sprites_drawn++; }
void gs_blend_state_push(void) {}
void gs_blend_state_pop(void) {}
void gs_blend_function(enum gs_blend_type src, enum gs_blend_type dest) { (void)src; (void)dest; }
void gs_matrix_push(void) {}
void gs_matrix_pop(void) {}
void gs_matrix_translate3f(float x, float y, float z) { (void)x; (void)y; (void)z; }
void gs_matrix_scale3f(float x, float y, float z) { (void)x; (void)y; (void)z; }
