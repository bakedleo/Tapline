/*
 * Shared by the Tapline sources: the directory of receivers.
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <string.h>

#include "tapline-common.h"

/* the directory of receivers (read-only); NULL when the service doesn't run */
const tapline_directory *open_directory(HANDLE *mapping_out)
{
	const wchar_t *names[] = {TAPLINE_DIR_NAME_GLOBAL, TAPLINE_DIR_NAME_LOCAL};

	for (int i = 0; i < 2; i++) {
		HANDLE mapping = OpenFileMappingW(FILE_MAP_READ, FALSE, names[i]);
		if (!mapping)
			continue;
		const tapline_directory *dir = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, sizeof(tapline_directory));
		if (!dir || dir->magic != TAPLINE_DIR_MAGIC || dir->version != TAPLINE_DIR_VERSION) {
			if (dir)
				UnmapViewOfFile(dir);
			CloseHandle(mapping);
			continue;
		}
		*mapping_out = mapping;
		return dir;
	}
	return NULL;
}

void close_directory(HANDLE mapping, const tapline_directory *dir)
{
	if (dir)
		UnmapViewOfFile(dir);
	if (mapping)
		CloseHandle(mapping);
}

/* a consistent copy of the list (seqlock); returns the count */
uint32_t read_directory(const tapline_directory *dir, tapline_dir_entry *entries, uint32_t *change)
{
	for (int attempt = 0; attempt < 100; attempt++) {
		const uint32_t before = dir->change;
		MemoryBarrier();
		if (before & 1) {
			Sleep(1);
			continue;
		}
		uint32_t count = dir->count;
		if (count > TAPLINE_MAX_RECEIVERS)
			count = TAPLINE_MAX_RECEIVERS;
		memcpy(entries, (const void *)dir->entries, sizeof(tapline_dir_entry) * TAPLINE_MAX_RECEIVERS);
		MemoryBarrier();
		if (dir->change == before) {
			for (uint32_t i = 0; i < TAPLINE_MAX_RECEIVERS; i++) {
				entries[i].id[TAPLINE_ID_CHARS - 1] = 0;
				entries[i].name[TAPLINE_NAME_CHARS - 1] = 0;
			}
			if (change)
				*change = before;
			return count;
		}
	}
	return 0;
}

