// Tapline: see inc/tap/PcmTap.h
#include "tap/PcmTap.h"

#include <atomic>
#include <chrono>
#include <mutex>
#include <vector>

namespace Tap
{
    namespace
    {
        std::mutex g_mtx;
        std::shared_ptr<IPcmTap> g_tap;
        std::atomic_bool g_installed{ false };
    }

    void Install(std::shared_ptr<IPcmTap> tap) noexcept
    {
        const std::lock_guard<std::mutex> guard(g_mtx);
        g_tap = std::move(tap);
        g_installed = static_cast<bool>(g_tap);
    }

    std::shared_ptr<IPcmTap> Get() noexcept
    {
        if (!g_installed)
        {
            return {};
        }
        const std::lock_guard<std::mutex> guard(g_mtx);
        return g_tap;
    }

    void Pcm(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept
    {
        if (auto tap = Get(); tap && samples && frames)
        {
            tap->OnPcm(samples, frames, sampleRate, channels, dueNs);
        }
    }

    void Pcm16(const int16_t* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept
    {
        auto tap = Get();

        if (!tap || !samples || !frames)
        {
            return;
        }
        try
        {
            thread_local std::vector<float> buffer;
            const size_t count = frames * channels;
            buffer.resize(count);

            for (size_t i = 0; i < count; ++i)
            {
                buffer[i] = samples[i] * (1.f / 32768.f);
            }
            tap->OnPcm(buffer.data(), frames, sampleRate, channels, dueNs);
        }
        catch (...)
        {
        }
    }

    void Flush() noexcept
    {
        if (auto tap = Get())
        {
            tap->OnFlush();
        }
    }

    float SpeakerGain(int64_t milliDb, float engineGain) noexcept
    {
        if (auto tap = Get())
        {
            return tap->SpeakerGain(milliDb, engineGain);
        }
        return engineGain;
    }

    int64_t NowNs() noexcept
    {
        return std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
    }
}
