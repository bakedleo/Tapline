// The source "Tapline Video" and the sound of the same receiver, in a fake OBS with real graphics:
//   obs-live-video RECEIVER-ID SECONDS [memory] [PICTURE.bmp every second: a folder, or -] [SCENE]
// SCENE: what happens to the sources, e.g. "0:-a,5:+a,9:a0,12:a1,15:never": "Tapline AirPlay" goes, comes, isn't in
// the scene any more, is again; "+w", "-w": a second "Tapline Video"; "hide", "show": the scene isn't seen; else the
// setting "Sound" of "Tapline Video". Then it's told what was heard, and from whom.
// Tells what is seen, when it changes, and how far the white flashes of the test pictures are from their tones.
extern "C" {
#include <obs-module.h>
}
#include "../../../tests/obs-harness/fakeobs.h"
#include "gfx.h"
#include "live.h"
#include <windows.h>
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

extern "C" __declspec(dllimport) live_audio* live_audio();
extern "C" __declspec(dllimport) uint64_t os_gettime_ns();

static void save(const std::string& file, int w, int h, const uint32_t* dots, uint32_t pw, uint32_t ph, float x, float y, float scale)
{
    // (where nothing is: a grey scene)
    std::vector<uint32_t> out(static_cast<size_t>(w) * h, 0xFF505860);
    for (int row = 0; row < h && dots; ++row)
        for (int column = 0; column < w; ++column) {
            const float px = (column + .5f - x) / scale, py = (row + .5f - y) / scale;
            if (px >= 0 && py >= 0 && px < pw && py < ph)
                out[static_cast<size_t>(row) * w + column] = dots[static_cast<size_t>(py) * pw + static_cast<size_t>(px)];
        }
    BITMAPFILEHEADER head{ 0x4D42, static_cast<DWORD>(54 + out.size() * 4), 0, 0, 54 };
    BITMAPINFOHEADER info{ 40, w, -h, 1, 32 };
    if (FILE* f = std::fopen(file.c_str(), "wb")) {
        std::fwrite(&head, sizeof(head), 1, f);
        std::fwrite(&info, sizeof(info), 1, f);
        std::fwrite(out.data(), 4, out.size(), f);
        std::fclose(f);
    }
}

int main(int argc, char** argv)
{
    if (argc < 3)
        return 2;
    const bool isMemory = argc > 3 && !std::strcmp(argv[3], "memory");
    const std::string folder = argc > 4 && std::strcmp(argv[4], "-") ? argv[4] : "";
    std::vector<std::pair<double, std::string>> scene;
    for (const char* at = argc > 5 ? argv[5] : ""; *at;) {
        const std::string step(at, std::strcspn(at, ","));
        at += step.size() + (at[step.size()] == ',');
        scene.emplace_back(std::atof(step.c_str()), step.substr(step.find(':') + 1));
    }
    if (!gfx_start(!isMemory))
        return 1;
    ::timeBeginPeriod(1);
    const HMODULE plugin = ::LoadLibraryW(L"tapline-airplay.dll");
    const auto load = plugin ? reinterpret_cast<bool (*)()>(::GetProcAddress(plugin, "obs_module_load")) : nullptr;
    if (!load || !load())
        return 1;
    const fake_state* fake = fake_obs_state();
    const obs_source_info *sound = nullptr, *video = nullptr;
    for (int i = 0; i < fake->sources; ++i) {
        const auto* info = static_cast<const obs_source_info*>(fake->info[i]);
        std::printf("source: %s (%s)\n", info->id, info->get_name(nullptr));
        if (i == 0)
            sound = info;
        if (!std::strcmp(info->id, "tapline_airplay_video"))
            video = info;
    }
    if (!video) {
        std::puts("this plugin has no video");
        return 1;
    }
    obs_data *soundSettings = fake_data_create(), *settings = fake_data_create();
    sound->get_defaults(soundSettings);
    fake_data_set_string(soundSettings, "receiver", argv[1]);
    void* soundSource = sound->create(soundSettings, reinterpret_cast<obs_source_t*>(1));
    if (sound->activate)
        sound->activate(soundSource);
    size_t steps = 0;
    video->get_defaults(settings);
    if (std::strcmp(argv[1], "any"))
        fake_data_set_string(settings, "receiver", argv[1]);
    void* source = video->create(settings, reinterpret_cast<obs_source_t*>(2));
    void* second = nullptr;
    video->activate(source);
    const int w = static_cast<int>(video->get_width(source)), h = static_cast<int>(video->get_height(source));

    // 60 pictures per second, each with the time of its beginning, as OBS does it. What it is too late for is left
    // out, also as in OBS: else all of this would run slower than the clock on a busy PC, and its steps with it.
    const uint64_t begin = os_gettime_ns(), step = 1000000000ull / 60;
    std::vector<uint64_t> flashes;
    std::string last;
    bool wasBright = false;
    uint32_t check = 0;
    long changed = 0, seen = 0;
    uint64_t leftOut = 0, lastSaved = UINT64_MAX;
    uint64_t busy = 0, longest = 0;
    const uint64_t count = std::strtoull(argv[2], nullptr, 10) * 60;
    for (uint64_t n = 0; n < count; ++n) {
        while (os_gettime_ns() < begin + n * step)
            ::Sleep(1);
        const uint64_t late = (os_gettime_ns() - begin) / step - n;
        n += late;
        leftOut += late;
        const uint64_t time = begin + n * step;
        for (; steps < scene.size() && scene[steps].first * 60 <= static_cast<double>(n); ++steps) {
            const std::string& what = scene[steps].second;
            std::printf("%6.2f s: --- %s\n", (time - begin) / 1e9, what.c_str());
            if (what == "+a" && !soundSource) {
                soundSource = sound->create(soundSettings, reinterpret_cast<obs_source_t*>(1));
                sound->activate(soundSource);
            } else if (what == "-a" && soundSource) {
                sound->destroy(soundSource);
                soundSource = nullptr;
            } else if (what == "a1" && soundSource)
                sound->activate(soundSource);
            else if (what == "a0" && soundSource)
                sound->deactivate(soundSource);
            else if (what == "+w" && !second) {
                second = video->create(settings, reinterpret_cast<obs_source_t*>(3));
                video->activate(second);
            } else if (what == "-w" && second) {
                video->destroy(second);
                second = nullptr;
            } else if (what == "hide" || what == "show") {
                fake_obs_state()->hidden = what == "hide";
                (what == "hide" ? video->deactivate : video->activate)(source);
            } else {
                fake_data_set_string(settings, "sound_from", what.c_str());
                video->update(source, settings);
            }
        }
        gfx_frame(time);
        const uint64_t before = os_gettime_ns();
        if (second)
            video->video_tick(second, 1.f / 60);
        video->video_tick(source, 1.f / 60);
        const uint64_t took = os_gettime_ns() - before;
        busy += took;
        longest = (std::max)(longest, took);
        video->video_render(source, nullptr);
        const uint32_t* dots = nullptr;
        uint32_t pw = 0, ph = 0;
        float x = 0, y = 0, scale = 1;
        const bool isSeen = gfx_take(&dots, &pw, &ph, &x, &y, &scale) != 0;
        video->get_properties(source);
        const char* status = std::strstr(fake->texts, "status");
        std::string text = isSeen ? std::to_string(pw) + " x " + std::to_string(ph) + " at " + std::to_string(static_cast<int>(x)) + ", " +
                                        std::to_string(static_cast<int>(y))
                                  : "nothing";
        text += std::string("; ") + (status ? std::string(status + 6, std::strcspn(status + 6, ".:")) : "");
        const char* from = std::strstr(fake->texts, "\nsoundThe ");
        if (!from)
            from = std::strstr(fake->texts, "\nsoundNo ");
        if (from && !scene.empty())
            text += "; " + std::string(from + 6, std::strcspn(from + 6, ".:"));
        if (text != last) {
            std::printf("%6.2f s: %s\n", (time - begin) / 1e9, text.c_str());
            std::fflush(stdout);
            last = text;
        }
        if (isSeen) {
            ++seen;
            uint32_t sum = 0;
            for (size_t i = 0; i < static_cast<size_t>(pw) * ph; i += 97)
                sum = sum * 31 + dots[i];
            changed += sum != check;
            check = sum;
            const uint32_t dot = dots[static_cast<size_t>(ph * 3 / 10) * pw + pw / 2];
            const bool isBright = (dot & 0xFF) > 200 && (dot >> 8 & 0xFF) > 200 && (dot >> 16 & 0xFF) > 200;
            if (isBright && !wasBright)
                flashes.push_back(time);
            wasBright = isBright;
        }
        if (!folder.empty() && n % 60 >= 30 && n / 60 != lastSaved) {
            lastSaved = n / 60;
            save(folder + "/" + std::to_string(n / 60) + ".bmp", w / 2, h / 2, isSeen ? dots : nullptr, pw, ph, x / 2, y / 2, scale / 2);
        }
    }
    video->destroy(source);
    if (second)
        video->destroy(second);
    if (soundSource)
        sound->destroy(soundSource);
    std::printf("%ld pictures of OBS with something in them, %ld of them new; the source took %.2f ms each, %.1f at most; %llu left out\n", seen, changed,
        busy / 1e6 / static_cast<double>(count - leftOut), longest / 1e6, static_cast<unsigned long long>(leftOut));

    if (!scene.empty()) {
        // everything on one line of time: what is missing, and what is there twice
        const auto& all = *live_audio();
        std::vector<std::pair<double, double>> parts;
        double of[3]{};
        for (long n = 0; n < all.blocks; ++n) {
            const auto& block = all.block[n];
            const double at = (static_cast<double>(block.timestamp) - static_cast<double>(begin)) / 1e9, length = static_cast<double>(block.frames) / block.rate;
            parts.emplace_back(at, at + length);
            of[block.source == 1 ? 1 : 2] += length;
        }
        std::sort(parts.begin(), parts.end());
        double twice = 0, end = parts.empty() ? 0 : parts[0].first;
        for (const auto& [from, to] : parts) {
            if (from - end > .003)
                std::printf("a gap of %.0f ms at %.2f s\n", (from - end) * 1000, end);
            twice += (std::max)(0., (std::min)(end, to) - from);
            end = (std::max)(end, to);
        }
        std::printf("sound from %.2f to %.2f s: %.2f s from \"Tapline AirPlay\", %.2f s from \"Tapline Video\"; %.0f ms of it twice\n",
            parts.empty() ? 0 : parts[0].first, end, of[1], of[2], twice * 1000);
        std::fflush(stdout);
    }

    // the beginnings of tones: something after a tenth of a second of silence
    const auto& a = *live_audio();
    std::vector<uint64_t> tones;
    int64_t quiet = 1 << 30;
    // (AAC puts a quiet echo before a tone)
    float peak = 0.02f;
    for (int64_t i = 0; i < a.frames; ++i)
        peak = (std::max)(peak, std::fabs(a.left[i]));
    for (long n = 0; n < a.blocks; ++n) {
        const auto& block = a.block[n];
        for (uint32_t i = 0; i < block.frames; ++i, ++quiet)
            if (std::fabs(a.left[block.at + i]) > peak / 2) {
                if (quiet > block.rate / 10)
                    tones.push_back(block.timestamp + i * 1000000000ull / block.rate);
                quiet = 0;
            }
    }
    for (const auto& [name, times] : { std::pair{ "flashes", &flashes }, std::pair{ "tones", &tones } }) {
        std::printf("%s at (ms):", name);
        for (const uint64_t time : *times)
            std::printf(" %.0f", time / 1e6);
        std::puts("");
    }
    std::printf("%zu flashes, %zu tones. A flash is seen after its tone by (ms):", flashes.size(), tones.size());
    for (const uint64_t flash : flashes) {
        double best = 1e9;
        for (const uint64_t tone : tones) {
            const double off = (static_cast<double>(flash) - static_cast<double>(tone)) / 1e6;
            if (std::fabs(off) < std::fabs(best))
                best = off;
        }
        if (std::fabs(best) < 500)
            std::printf(" %.0f", best);
    }
    std::puts("");
    std::fflush(stdout); // (the graphics may go before what is printed)
    return 0;
}
