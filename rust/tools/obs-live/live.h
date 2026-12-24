#pragma once
#include <stdint.h>
#define LIVE_BLOCKS 20000
#define LIVE_FRAMES (192000 * 30)
struct live_audio {
	volatile long blocks;
	int64_t frames;
	struct { int64_t at; uint32_t frames, rate; uint64_t timestamp; } block[LIVE_BLOCKS];
	float left[LIVE_FRAMES];
};
