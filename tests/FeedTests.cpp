#include "ObsFeed.h"

#include <gtest/gtest.h>
#include <windows.h>

using namespace tapline;

namespace
{
    struct RingView
    {
        HANDLE mapping = nullptr;
        tapline_ring_header* header = nullptr;

        RingView()
        {
            mapping = ::OpenFileMappingW(FILE_MAP_READ, FALSE, TAPLINE_RING_NAME_LOCAL L".feedtest");
            header = static_cast<tapline_ring_header*>(::MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, TAPLINE_RING_SIZE));
        }
        ~RingView()
        {
            ::UnmapViewOfFile(header);
            ::CloseHandle(mapping);
        }
        const tapline_block* Last() const { return tapline_ring_block(header, header->write_seq - 1); }
    };
}

TEST(ObsFeed, IgnoresSenderVolumeByDefault)
{
    auto ring = std::make_shared<core::AudioRingWriter>(false, "feedtest");
    airplay::ObsFeed feed(ring);
    airplay::ObsFeed::Options options;
    options.gainDb = 0.f;
    options.limiter = false;
    feed.SetOptions(options);
    RingView view;

    std::vector<float> pcm(100 * 2, 0.5f);
    feed.SetSenderVolume(-20000);   // -20 dB on the iPhone
    feed.Process(pcm.data(), 100, 44100, 2, 0);
    EXPECT_FLOAT_EQ(view.Last()->data[0], 0.5f);

    options.followVolume = true;
    feed.SetOptions(options);
    feed.Process(pcm.data(), 100, 44100, 2, 0);
    EXPECT_NEAR(view.Last()->data[0], 0.05f, 1e-4);   // -20 dB applied
}

TEST(ObsFeed, MuteGainAndLimiter)
{
    auto ring = std::make_shared<core::AudioRingWriter>(false, "feedtest");
    airplay::ObsFeed feed(ring);
    RingView view;
    std::vector<float> pcm(4800 * 2, 0.9f);

    airplay::ObsFeed::Options options;   // -6 dB, limiter on, follow mute on
    feed.SetOptions(options);
    feed.SetSenderVolume(-144000);
    feed.Process(pcm.data(), 100, 48000, 2, 0);
    EXPECT_EQ(view.Last()->data[0], 0.f);
    EXPECT_TRUE(view.Last()->flags & TAPLINE_BLOCK_SILENT);

    feed.SetSenderVolume(0);
    feed.Process(pcm.data(), 100, 48000, 2, 0);
    EXPECT_NEAR(view.Last()->data[0], 0.9f * 0.501187f, 1e-4);

    options.gainDb = 6.f;   // 0.9 * 2 = 1.8: the limiter holds it at -1 dBFS
    feed.SetOptions(options);
    feed.Process(pcm.data(), 4800, 48000, 2, 0);
    for (size_t i = 0; i < 40 * 2; ++i)
    {
        EXPECT_LE(std::fabs(view.Last()->data[i]), 0.8913f);
    }
    EXPECT_GT(feed.TakePeak(), 0.85f);
    EXPECT_EQ(feed.TakePeak(), 0.f);

    options.enabled = false;
    feed.SetOptions(options);
    const auto seq = view.header->write_seq;
    feed.Process(pcm.data(), 100, 48000, 2, 0);
    EXPECT_EQ(view.header->write_seq, seq);   // nothing written
    EXPECT_FALSE(view.header->flags & TAPLINE_FLAG_FEED_ENABLED);
}
