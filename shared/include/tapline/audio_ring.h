/*
 * Tapline audio ring: shared memory between TaplineService (writer) and the
 * Tapline AirPlay OBS source (readers). Plain C, no dependencies, so the OBS
 * plugin can include it as it is.
 *
 * The writer fills blocks in order. A block is valid when its seq field equals
 * the sequence number the reader expects; the writer sets seq last (after a
 * release barrier) and sets it to TAPLINE_SEQ_WRITING before it starts
 * overwriting a block, so a reader that copied a block checks seq again
 * afterwards and drops the copy if it changed (seqlock).
 *
 * Several readers (OBS sources, scenes, OBS instances) read independently.
 *
 * Licence: GPL-2.0-or-later (compatible with OBS and with Tapline's GPL-3.0).
 */
#ifndef TAPLINE_AUDIO_RING_H
#define TAPLINE_AUDIO_RING_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define TAPLINE_RING_NAME_GLOBAL L"Global\\TaplineAudio"
#define TAPLINE_RING_NAME_LOCAL L"Local\\TaplineAudio" /* service run in a console for development */
#define TAPLINE_RING_MAGIC 0x314C5054u                /* 'TPL1' */
#define TAPLINE_RING_VERSION 1u
#define TAPLINE_RING_BLOCKS 512u
#define TAPLINE_BLOCK_FRAMES 480u /* 10 ms at 48 kHz, ~10.9 ms at 44.1 kHz */
#define TAPLINE_MAX_CHANNELS 2u
#define TAPLINE_SEQ_WRITING ((int64_t)-1)

/* header flags */
#define TAPLINE_FLAG_FEED_ENABLED 0x1u /* "Send audio to OBS" is on */
#define TAPLINE_FLAG_SESSION 0x2u      /* a sender is connected */
#define TAPLINE_FLAG_LOW_LATENCY 0x4u  /* blocks are due as soon as they are written */
#define TAPLINE_FLAG_SENDER_GAIN 0x8u  /* sender_gain is set (services before 0.1.6 leave it 0) */

/* block flags */
#define TAPLINE_BLOCK_SILENT 0x1u

#pragma pack(push, 8)
typedef struct tapline_block {
	volatile int64_t seq;  /* sequence number of the block, TAPLINE_SEQ_WRITING while it is written */
	int64_t due_ns;        /* when the first frame is heard at the PC's speakers (QPC clock, ns) */
	uint32_t sample_rate;  /* 44100 or 48000 */
	uint16_t channels;     /* 1 or 2 */
	uint16_t flags;        /* TAPLINE_BLOCK_* */
	uint32_t frames;       /* valid frames in data, <= TAPLINE_BLOCK_FRAMES */
	uint32_t flush_epoch;  /* the header's flush_epoch when the block was written */
	float data[TAPLINE_BLOCK_FRAMES * TAPLINE_MAX_CHANNELS]; /* interleaved, -1..1, the OBS feed's gain applied */
} tapline_block;

typedef struct tapline_ring_header {
	uint32_t magic;            /* TAPLINE_RING_MAGIC */
	uint32_t version;          /* TAPLINE_RING_VERSION */
	uint32_t block_count;      /* TAPLINE_RING_BLOCKS */
	uint32_t block_frames;     /* TAPLINE_BLOCK_FRAMES */
	volatile int64_t write_seq; /* the next block's seq: blocks [write_seq - block_count, write_seq) are readable */
	volatile int64_t heartbeat_ns; /* updated by the service at least every 500 ms (QPC clock, ns) */
	volatile uint32_t flags;   /* TAPLINE_FLAG_* */
	volatile uint32_t flush_epoch; /* incremented when written audio must not be played anymore */
	volatile int64_t flush_seq; /* blocks before this seq belong to an older epoch */
	volatile uint32_t service_pid;
	volatile int32_t readers;  /* OBS sources reading (each increments on open, decrements on close) */
	char sender[64];           /* UTF-8, the sender's name, may be empty */
	volatile float sender_gain; /* the sender's volume as a linear gain, 0 when muted (TAPLINE_FLAG_SENDER_GAIN);
	                               the blocks never have it applied: a source may follow it with its fader */
	uint32_t reserved0;
	char reserved[176];
} tapline_ring_header;
#pragma pack(pop)

#define TAPLINE_RING_SIZE (sizeof(tapline_ring_header) + (uint64_t)TAPLINE_RING_BLOCKS * sizeof(tapline_block))

static inline tapline_block *tapline_ring_block(tapline_ring_header *header, int64_t seq)
{
	tapline_block *blocks = (tapline_block *)(header + 1);
	return &blocks[(uint64_t)seq % header->block_count];
}

#ifdef __cplusplus
}
#endif

#endif /* TAPLINE_AUDIO_RING_H */
