/* What the fake OBS shows: see gfx.cpp. */
#pragma once
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
/* on_card: with Direct3D, else as an OBS on another graphics card. False: there is no Direct3D */
__declspec(dllexport) int gfx_start(int on_card);
/* the time of the picture of OBS that is made now */
__declspec(dllexport) void gfx_frame(uint64_t time);
/* the picture of the last gs_draw_sprite; 0: there was none. The place where it is in the source */
__declspec(dllexport) int gfx_take(const uint32_t **dots, uint32_t *width, uint32_t *height, float *x, float *y, float *scale);
#ifdef __cplusplus
}
#endif
