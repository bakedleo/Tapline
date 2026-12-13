// Runs the Tapline AirPlay source (tapline-airplay.dll) against a fake obs.dll and the service's real
// shared-memory writers: picking a receiver, playing its audio, following the sender's volume, switching.
#include "tapline/core/AudioRing.h"

extern "C" {
#include <obs-module.h>
}
#include "fakeobs.h"

#include <windows.h>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <string>
#include <thread>
#include <vector>

using namespace tapline::core;
using namespace std::chrono_literals;

static int failures = 0;
#define CHECK(cond, what) do { if (!(cond)) { std::printf("FAIL: %s\n", what); ++failures; } else { std::printf("ok: %s\n", what); } } while (0)

int main()
{
    FeedDirectoryWriter dir(false);
    auto one = std::make_shared<AudioRingWriter>(false, "aaa");
    auto two = std::make_shared<AudioRingWriter>(false, "bbb");
    dir.Set({ { "aaa", "One" }, { "bbb", "Two" } });
    one->SetFlags(TAPLINE_FLAG_FEED_ENABLED, 0);
    two->SetFlags(TAPLINE_FLAG_FEED_ENABLED | TAPLINE_FLAG_SESSION, 0);
    two->SetSenderGain(0.25f);

    // the service side: heartbeats, and 48 kHz audio on "Two" only (due 50 ms ahead)
    std::atomic_bool stop{ false };
    std::atomic<AudioRingWriter*> playing{ two.get() };
    std::thread service([&] {
        std::vector<float> pcm(480 * 2, 0.1f);
        while (!stop) {
            dir.Heartbeat();
            one->Heartbeat();
            two->Heartbeat();
            playing.load()->Write(pcm.data(), 480, 48000, 2, SteadyNowNs() + 50'000'000);
            std::this_thread::sleep_for(10ms);
        }
    });

    HMODULE plugin = ::LoadLibraryW(L"tapline-airplay.dll");
    CHECK(plugin != nullptr, "plugin loads");
    if (!plugin) { stop = true; service.join(); return 1; }
    auto load = reinterpret_cast<bool (*)()>(::GetProcAddress(plugin, "obs_module_load"));
    CHECK(load && load(), "obs_module_load");
    fake_state* fake = fake_obs_state();
    auto* info = static_cast<const obs_source_info*>(fake->info);
    CHECK(info && info->create && info->get_properties && info->update, "source registered");

    obs_data settings{};
    std::snprintf(settings.receiver, sizeof(settings.receiver), "bbb");
    settings.follow_volume = true;
    void* source = info->create(&settings, reinterpret_cast<obs_source_t*>(1));

    std::this_thread::sleep_for(1500ms);
    const int64_t framesTwo = fake->frames;
    CHECK(framesTwo > 48000 / 2, "audio of the picked receiver reaches OBS");
    CHECK(std::fabs(fake->volume - 0.25f) < 0.001f, "the fader follows the sender's volume");
    two->SetSenderGain(0.5f);
    std::this_thread::sleep_for(200ms);
    CHECK(std::fabs(fake->volume - 0.5f) < 0.001f, "the fader follows a volume change");

    info->get_properties(source);
    std::string texts = fake->texts;
    std::printf("--- properties\n%s---\n", texts.c_str());
    CHECK(texts.find("item:One") != std::string::npos && texts.find("item:Two") != std::string::npos, "the list has both receivers");
    CHECK(texts.find("Receiving AirPlay audio from \"Two\"") != std::string::npos, "the status names the receiver");
    CHECK(fake->property_refreshes > 0, "the properties refresh when the state changes");

    // switch to "One", which gets no audio: nothing more arrives
    std::snprintf(settings.receiver, sizeof(settings.receiver), "aaa");
    info->update(source, &settings);
    std::this_thread::sleep_for(500ms);
    const int64_t afterSwitch = fake->frames;
    std::this_thread::sleep_for(500ms);
    CHECK(fake->frames == afterSwitch, "after switching, the other receiver's audio stops");
    playing = one.get();
    std::this_thread::sleep_for(1000ms);
    CHECK(fake->frames > afterSwitch + 48000 / 4, "audio of the newly picked receiver arrives");

    // the picked receiver is removed in the app
    dir.Set({ { "bbb", "Two" } });
    std::this_thread::sleep_for(500ms);
    info->get_properties(source);
    texts = fake->texts;
    CHECK(texts.find("was removed") != std::string::npos && texts.find("(removed receiver)") != std::string::npos, "a removed receiver is reported");

    info->destroy(source);
    stop = true;
    service.join();
    std::printf("%s (%d failures)\n", failures ? "FAILED" : "PASSED", failures);
    return failures ? 1 : 0;
}
