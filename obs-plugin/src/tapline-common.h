/*
 * Shared by the Tapline sources: the directory of receivers (see audio_ring.h).
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#pragma once
#define WIN32_LEAN_AND_MEAN
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <stdbool.h>
#include <stdint.h>
#include "tapline/audio_ring.h"

#ifdef __cplusplus
extern "C" {
#endif

/* the directory of receivers (read-only); NULL when the service doesn't run */
const tapline_directory *open_directory(HANDLE *mapping_out);
void close_directory(HANDLE mapping, const tapline_directory *dir);
/* a consistent copy of the list (seqlock); returns the count */
uint32_t read_directory(const tapline_directory *dir, tapline_dir_entry *entries, uint32_t *change);

/* the sound of a receiver for another source than "Tapline AirPlay" (tapline-source.c) */
enum tapline_sound_mode { TAPLINE_SOUND_AUTOMATIC, TAPLINE_SOUND_ALWAYS, TAPLINE_SOUND_NEVER };
enum tapline_sound_from {
	TAPLINE_SOUND_HERE,      /* it gives the sound, or would if there were any */
	TAPLINE_SOUND_THERE,     /* a "Tapline AirPlay" source which is active does */
	TAPLINE_SOUND_TWIN,      /* another "Tapline Video" source which shows the same does */
	TAPLINE_SOUND_NO_PICTURE,
	TAPLINE_SOUND_FEED_OFF,  /* "Send audio to OBS" is off */
	TAPLINE_SOUND_NOBODY,    /* "Never", or no service */
};
struct obs_source;
struct tapline_source;
struct tapline_source *tapline_sound_create(struct obs_source *source);
void tapline_sound_destroy(struct tapline_source *ctx);
/* id: the receiver, empty: the first one; has_picture: one of this receiver is shown */
void tapline_sound_set(struct tapline_source *ctx, const char *id, bool has_picture);
void tapline_sound_set_active(struct tapline_source *ctx, bool active);
void tapline_sound_set_mode(struct tapline_source *ctx, enum tapline_sound_mode mode);
enum tapline_sound_from tapline_sound_from(const struct tapline_source *ctx);

#ifdef __cplusplus
}
#endif
