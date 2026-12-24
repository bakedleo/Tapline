#include "airplay2/Ap2AudioSession.h"
#include "airplay2/Ap2Playback.h"

#include <gtest/gtest.h>

using namespace AirPlay2;

// a song (or radio) that plays for days with one anchor: every frame stays due at its own time
TEST(AirPlay2, AnchorFollowsALongPlayback)
{
    for (const int rate : { 44100, 48000 })
    {
        Anchor anchor;
        anchor.rtp = 0xFFFF0000u;   // the timestamps wrap around on the way, too
        anchor.networkNs = 5'000'000'000LL;
        anchor.localNs = 7'000'000'000LL;
        const uint32_t start = anchor.rtp;
        int moves = 0;

        for (int64_t minute = 0; minute <= 3 * 24 * 60; ++minute)
        {
            const int64_t frames = minute * 60 * rate + 123;
            const uint32_t rtp = start + static_cast<uint32_t>(frames);

            while (anchor.Follow(rtp, rate))
            {
                ++moves;
            }
            ASSERT_EQ(RtpToLocalNs(anchor.networkNs.value(), anchor.rtp, rtp, rate), 5'000'000'000LL + FramesToNs(frames, rate));
            ASSERT_EQ(RtpToLocalNs(anchor.localNs.value(), anchor.rtp, rtp, rate), 7'000'000'000LL + FramesToNs(frames, rate));
            // never close to the position: frames before the anchor are not played
            ASSERT_TRUE(moves == 0 || RtpDiff(rtp, anchor.rtp) > 3600 * rate);
        }
        EXPECT_GT(moves, 10);
    }
}

TEST(AirPlay2, AnchorStaysForAnEarlierPosition)
{
    Anchor anchor;
    anchor.rtp = 1000;
    EXPECT_FALSE(anchor.Follow(0, 44100));
    EXPECT_FALSE(anchor.Follow(1000 + 44100 * 3600, 44100));
    EXPECT_EQ(anchor.rtp, 1000u);
}
