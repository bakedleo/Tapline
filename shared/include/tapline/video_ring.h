/*
 * Tapline video ring: how the video program of Tapline (Tapline.exe --video, with the rights of the user) gives
 * its pictures to the OBS source "Tapline Video". Plain C, no dependencies.
 *
 * One small shared memory (Local\TaplineVideo) for the whole session says what there is: one picture is
 * shown at a time, whichever receiver it belongs to. The pictures themselves are
 *  - textures on the graphics card, one per slot (shared NT handles with a keyed mutex, key 0), or
 *  - pixels in a second shared memory, slot after slot, for an OBS on another graphics card.
 * The program makes only what a source asks for by writing the time to "looks".
 *
 * A slot is valid when its seq is the number the reader expects: TAPLINE_VIDEO_WRITING while it's written.
 * The reader checks it again after it has copied the picture. "ring" grows with every new size;
 * width, height, slots and ring are read under "change" (a seqlock, odd while they are written).
 *
 * All of it can be opened by the programs of the same logon only, and not by those with a low integrity level.
 *
 * Licence: GPL-2.0-or-later (compatible with OBS and with Tapline's GPL-3.0).
 */
#ifndef TAPLINE_VIDEO_RING_H
#define TAPLINE_VIDEO_RING_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define TAPLINE_VIDEO_NAME L"Local\\TaplineVideo"
/* + L".%u.%u.%u": the program's process id, the ring, the slot */
#define TAPLINE_VIDEO_TEXTURE_NAME L"Local\\TaplineVideoTexture"
/* + L".%u.%u": the program's process id, the ring. Slot after slot, 4 * width bytes per row, BGRA */
#define TAPLINE_VIDEO_PIXELS_NAME L"Local\\TaplineVideoPixels"
#define TAPLINE_VIDEO_MAGIC 0x31565054u /* 'TPV1' */
#define TAPLINE_VIDEO_VERSION 1u
#define TAPLINE_VIDEO_SLOTS 8u
#define TAPLINE_VIDEO_MAX_SIDE 8192u
#define TAPLINE_VIDEO_WRITING ((int64_t)-1)

#define TAPLINE_VIDEO_SHOWN 0x1u /* there is a picture; without it: nothing plays */

/* the ways a picture can go */
#define TAPLINE_VIDEO_TEXTURES 0
#define TAPLINE_VIDEO_PIXELS 1

#pragma pack(push, 8)
typedef struct tapline_video_slot {
	volatile int64_t seq;
	volatile int64_t due_ns; /* when it is to be seen, together with the sound of that time (QPC clock, ns) */
} tapline_video_slot;

typedef struct tapline_video_way {
	volatile int64_t looks;     /* written by the sources: when one last wanted pictures this way (QPC clock, ns) */
	volatile int64_t write_seq; /* the next picture's seq; it goes to the slot seq % slots */
	tapline_video_slot slot[TAPLINE_VIDEO_SLOTS];
} tapline_video_way;

typedef struct tapline_video_header {
	volatile uint32_t magic;   /* TAPLINE_VIDEO_MAGIC, written last */
	uint32_t version;          /* TAPLINE_VIDEO_VERSION */
	volatile uint32_t process; /* the id of the program */
	volatile uint32_t flags;   /* TAPLINE_VIDEO_SHOWN */
	volatile int64_t heartbeat_ns; /* while something is shown, at least every 500 ms (QPC clock, ns) */
	volatile int64_t adapter;  /* the LUID of the graphics card: HighPart << 32 | LowPart */
	volatile uint32_t change;
	uint32_t ring;
	uint32_t width;
	uint32_t height;
	uint32_t slots;            /* those in use */
	char receiver[16];         /* the id of the receiver, as in the directory of audio_ring.h */
	uint32_t reserved0;
	tapline_video_way way[2];
	char reserved[128];
} tapline_video_header;
#pragma pack(pop)

#ifdef __cplusplus
}
#endif

#endif /* TAPLINE_VIDEO_RING_H */
