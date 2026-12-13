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

#ifdef __cplusplus
}
#endif
