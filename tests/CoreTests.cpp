#include "tapline/core/AudioRing.h"
#include "tapline/core/Rpc.h"
#include "tapline/core/Settings.h"

#include <gtest/gtest.h>
#include <windows.h>

#include <filesystem>
#include <fstream>

using namespace tapline::core;

namespace
{
    std::filesystem::path TempFile(const char* name)
    {
        return std::filesystem::temp_directory_path() / name;
    }
}

TEST(Settings, DefaultsFillMissingAndWrongTypes)
{
    const auto path = TempFile("tapline-settings-test.json");
    {
        std::ofstream out(path);
        out << R"({ "obs": { "gainDb": "loud", "limiter": false, "extra": 1 }, "other": [1,2] })";
    }
    Settings settings(path);
    settings.RegisterDefaults("obs", { { "gainDb", -6.0 }, { "limiter", true }, { "enabled", true } });
    ASSERT_TRUE(settings.Load());

    const auto obs = settings.Get("obs");
    EXPECT_EQ(obs["gainDb"], -6.0);       // wrong type: default
    EXPECT_EQ(obs["limiter"], false);     // kept
    EXPECT_EQ(obs["enabled"], true);      // missing: default
    EXPECT_FALSE(obs.contains("extra"));  // unknown: dropped
    EXPECT_EQ(settings.Get("other"), json({ 1, 2 }));   // section without defaults: kept

    int notified = 0;
    settings.Subscribe([&](const std::string& section, const json&) { notified += section == "obs"; });
    const auto patched = settings.Patch("obs", { { "gainDb", 3 }, { "bogus", true } });
    EXPECT_EQ(patched["gainDb"], 3);
    EXPECT_FALSE(patched.contains("bogus"));
    EXPECT_EQ(notified, 1);
    settings.Patch("obs", { { "gainDb", 3 } });
    EXPECT_EQ(notified, 1);   // unchanged: no notification

    Settings reread(path);
    reread.RegisterDefaults("obs", { { "gainDb", -6.0 }, { "limiter", true }, { "enabled", true } });
    reread.Load();
    EXPECT_EQ(reread.Get("obs")["gainDb"], 3);
    std::filesystem::remove(path);
}

TEST(Rpc, CallsAndErrors)
{
    RpcServer server(L"TaplineTest-" + std::to_wstring(::GetCurrentProcessId()));
    server.Register("math.add", [](const json& p) { return json(p.value("a", 0) + p.value("b", 0)); });
    server.Register("fail", [](const json&) -> json { throw RpcError(-5, "nope"); });
    server.Start();

    RpcClient client(L"TaplineTest-" + std::to_wstring(::GetCurrentProcessId()));
    EXPECT_EQ(client.Call("math.add", { { "a", 2 }, { "b", 3 } }), 5);
    EXPECT_EQ(client.Call("rpc.ping")["pong"], true);

    try
    {
        client.Call("fail");
        FAIL();
    }
    catch (const RpcError& e)
    {
        EXPECT_EQ(e.code, -5);
    }
    EXPECT_THROW(client.Call("missing"), RpcError);
    server.Stop();
}

TEST(AudioRing, BlocksAndFlush)
{
    AudioRingWriter writer(false, "test1");
    ASSERT_TRUE(writer.IsOpen());

    HANDLE mapping = ::OpenFileMappingW(FILE_MAP_READ, FALSE, TAPLINE_RING_NAME_LOCAL L".test1");
    ASSERT_NE(mapping, nullptr);
    auto* header = static_cast<tapline_ring_header*>(::MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, TAPLINE_RING_SIZE));
    ASSERT_NE(header, nullptr);
    EXPECT_EQ(header->magic, TAPLINE_RING_MAGIC);

    std::vector<float> pcm(1000 * 2, 0.5f);
    writer.Write(pcm.data(), 1000, 48000, 2, 1'000'000'000LL);
    EXPECT_EQ(header->write_seq, 3);   // 480 + 480 + 40 frames

    const tapline_block* b0 = tapline_ring_block(header, 0);
    const tapline_block* b2 = tapline_ring_block(header, 2);
    EXPECT_EQ(b0->seq, 0);
    EXPECT_EQ(b0->frames, 480u);
    EXPECT_EQ(b2->frames, 40u);
    EXPECT_EQ(b2->due_ns, 1'000'000'000LL + 960LL * 1'000'000'000LL / 48000);
    EXPECT_FLOAT_EQ(b2->data[0], 0.5f);
    EXPECT_EQ(b0->flush_epoch, 0u);

    writer.Flush();
    EXPECT_EQ(header->flush_epoch, 1u);
    EXPECT_EQ(header->flush_seq, 3);
    writer.Write(pcm.data(), 10, 44100, 2, 0);
    EXPECT_EQ(tapline_ring_block(header, 3)->flush_epoch, 1u);

    // the sender's volume for sources whose fader follows it
    EXPECT_EQ(header->flags & TAPLINE_FLAG_SENDER_GAIN, 0u);
    writer.SetSenderGain(0.25f);
    EXPECT_NE(header->flags & TAPLINE_FLAG_SENDER_GAIN, 0u);
    EXPECT_FLOAT_EQ(header->sender_gain, 0.25f);
    EXPECT_EQ(sizeof(tapline_ring_header), 304u);   // layout unchanged for 0.1.x plugins

    ::UnmapViewOfFile(header);
    ::CloseHandle(mapping);
}

TEST(AudioRing, Directory)
{
    FeedDirectoryWriter dir(false);
    ASSERT_TRUE(dir.IsOpen());
    dir.Set({ { "abc123", "Living room" }, { "def456", std::string(100, 'x') } });

    HANDLE mapping = ::OpenFileMappingW(FILE_MAP_READ, FALSE, TAPLINE_DIR_NAME_LOCAL);
    ASSERT_NE(mapping, nullptr);
    auto* d = static_cast<tapline_directory*>(::MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, sizeof(tapline_directory)));
    ASSERT_NE(d, nullptr);
    EXPECT_EQ(d->magic, TAPLINE_DIR_MAGIC);
    EXPECT_EQ(d->count, 2u);
    EXPECT_EQ(d->change % 2, 0u);
    EXPECT_STREQ(d->entries[0].id, "abc123");
    EXPECT_STREQ(d->entries[0].name, "Living room");
    EXPECT_EQ(std::strlen(d->entries[1].name), TAPLINE_NAME_CHARS - 1);   // cut, NUL-terminated
    ::UnmapViewOfFile(d);
    ::CloseHandle(mapping);
}
