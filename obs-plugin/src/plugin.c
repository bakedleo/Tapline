/*
 * Tapline AirPlay: an OBS Studio audio source fed by the Tapline service.
 * Copyright (C) 2026 Tapline contributors. GPL-2.0-or-later.
 */
#include <obs-module.h>

OBS_DECLARE_MODULE()

extern struct obs_source_info tapline_source_info;
void tapline_overlay_load(void);
void tapline_overlay_unload(void);
void tapline_video_load(void);

MODULE_EXPORT const char *obs_module_name(void)
{
	return "Tapline AirPlay";
}

MODULE_EXPORT const char *obs_module_description(void)
{
	return "Sound and pictures from iPhones, iPads and Macs, received by the Tapline AirPlay service.";
}

bool obs_module_load(void)
{
	obs_register_source(&tapline_source_info);
	tapline_overlay_load();
	tapline_video_load();
	blog(LOG_INFO, "[tapline-airplay] loaded, version %s (OBS %s)", TAPLINE_PLUGIN_VERSION, obs_get_version_string());
	return true;
}

void obs_module_unload(void)
{
	tapline_overlay_unload();
}
