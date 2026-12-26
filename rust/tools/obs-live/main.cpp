// The released OBS plugin, in a fake OBS, on a service that really runs (the Rust or the C++ one):
//   obs-live RECEIVER-ID SECONDS
// Tells what the source gets: how much, how loud, which tone, and jumps in the sound or its times.
extern "C" {
#include <obs-module.h>
}
#include "../../../tests/obs-harness/fakeobs.h"
#include "live.h"
#include <windows.h>
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>

extern "C" __declspec(dllimport) live_audio* live_audio();

int main(int argc, char** argv)
{
    if (argc < 3)
        return 2;
    const HMODULE plugin = ::LoadLibraryW(L"tapline-airplay.dll");
    const auto load = plugin ? reinterpret_cast<bool (*)()>(::GetProcAddress(plugin, "obs_module_load")) : nullptr;
    if (!load || !load()) {
        std::puts("the plugin doesn't load");
        return 1;
    }
    const fake_state* fake = fake_obs_state();
    const auto* info = static_cast<const obs_source_info*>(fake->info[0]);
    obs_data* settings = fake_data_create();
    info->get_defaults(settings);
    fake_data_set_string(settings, "receiver", argv[1]);
    fake_data_set_int(settings, "follow_volume", 1);
    void* source = info->create(settings, reinterpret_cast<obs_source_t*>(1));
    ::Sleep(500);
    info->get_properties(source);
    std::printf("%s\n", fake->texts);
    for (int i = 0, seconds = std::atoi(argv[2]); i < seconds; ++i) {
        ::Sleep(1000);
        std::printf("%2d s: %lld frames, fader %.3f\n", i + 1, static_cast<long long>(fake->frames), fake->volume);
        std::fflush(stdout);
    }
    info->destroy(source);

    const auto& a = *live_audio();
    int jumps = 0, gaps = 0;
    for (long n = 1; n < a.blocks; ++n) {
        const auto& last = a.block[n - 1];
        const double expected = last.timestamp + last.frames * 1e9 / last.rate;
        const double off = (static_cast<double>(a.block[n].timestamp) - expected) / 1e6;
        if (std::fabs(off) > 2.0 && ++gaps <= 8)
            std::printf("times jump by %.1f ms at frame %lld\n", off, static_cast<long long>(a.block[n].at));
    }
    float peak = 0;
    for (int64_t i = 0; i < a.frames; ++i)
        peak = (std::max)(peak, std::fabs(a.left[i]));
    // a tone of up to 1000 Hz can't move faster than this from one sample to the next
    const float limit = peak * 0.16f;
    for (int64_t i = 1; i < a.frames; ++i)
        if (std::fabs(a.left[i] - a.left[i - 1]) > limit && ++jumps <= 8)
            std::printf("sound jumps at frame %lld\n", static_cast<long long>(i));
    const int rate = a.blocks ? static_cast<int>(a.block[0].rate) : 0;
    std::printf("tones:");
    for (int64_t from = 0; rate && from + rate / 2 <= a.frames; from += rate / 2) {
        int crossings = 0;
        for (int64_t i = from + 1; i < from + rate / 2; ++i)
            crossings += a.left[i - 1] < 0 && a.left[i] >= 0;
        std::printf(" %d", crossings * 2);
    }
    std::printf(" Hz\n%lld frames at %d Hz, %ld blocks, peak %.4f, %d jumps in the sound, %d in the times\n",
        static_cast<long long>(a.frames), rate, a.blocks, peak, jumps, gaps);
    return 0;
}
