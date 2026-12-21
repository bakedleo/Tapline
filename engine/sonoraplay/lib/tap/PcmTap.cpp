// Tapline: see inc/tap/PcmTap.h
#include "tap/PcmTap.h"

#include <atomic>
#include <chrono>
#include <map>
#include <mutex>
#include <vector>

namespace Tap
{
    namespace
    {
        std::mutex g_mtx;
        std::map<int64_t, std::shared_ptr<IPcmTap>> g_taps;
        std::atomic_int g_count{ 0 };
    }

    void Install(int64_t id, std::shared_ptr<IPcmTap> tap) noexcept
    {
        try
        {
            const std::lock_guard<std::mutex> guard(g_mtx);

            if (tap)
            {
                g_taps[id] = std::move(tap);
            }
            else
            {
                g_taps.erase(id);
            }
            g_count = static_cast<int>(g_taps.size());
        }
        catch (...)
        {
        }
    }

    std::shared_ptr<IPcmTap> Get(const SharedPtr<IValueCollection>& config) noexcept
    {
        if (g_count == 0 || !config)
        {
            return {};
        }
        try
        {
            const auto id = VariantValue::Key("TapId").TryGet<int64_t>(config);

            if (!id)
            {
                return {};
            }
            const std::lock_guard<std::mutex> guard(g_mtx);
            const auto it = g_taps.find(*id);
            return it != g_taps.end() ? it->second : nullptr;
        }
        catch (...)
        {
            return {};
        }
    }

    void Pcm(const SharedPtr<IValueCollection>& config, const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept
    {
        if (auto tap = Get(config); tap && samples && frames)
        {
            tap->OnPcm(samples, frames, sampleRate, channels, dueNs);
        }
    }

    void Pcm16(const SharedPtr<IValueCollection>& config, const int16_t* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept
    {
        auto tap = Get(config);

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

    void Flush(const SharedPtr<IValueCollection>& config) noexcept
    {
        if (auto tap = Get(config))
        {
            tap->OnFlush();
        }
    }

    float SpeakerGain(const SharedPtr<IValueCollection>& config, int64_t milliDb, float engineGain) noexcept
    {
        if (auto tap = Get(config))
        {
            return tap->SpeakerGain(milliDb, engineGain);
        }
        return engineGain;
    }

    Audio::OutputOptions OutputOptionsFor(const SharedPtr<IValueCollection>& config) noexcept
    {
        Audio::OutputOptions options;

        try
        {
            options = Audio::GetOutputOptions();

            if (config)
            {
                if (auto exclusive = VariantValue::Key("OutputExclusive").TryGet<bool>(config))
                {
                    options.exclusive = *exclusive;
                }
                if (auto bufferMs = VariantValue::Key("OutputBufferMs").TryGet<int>(config))
                {
                    options.bufferMs = *bufferMs;
                }
                // a changed speaker setting reaches the running playback
                options.current = [config](std::string& device, bool& exclusive, int& bufferMs)
                {
                    device = VariantValue::Key("AudioDevice").TryGet<std::string>(config).value_or(device);
                    exclusive = VariantValue::Key("OutputExclusive").TryGet<bool>(config).value_or(exclusive);
                    bufferMs = VariantValue::Key("OutputBufferMs").TryGet<int>(config).value_or(bufferMs);
                };
            }
        }
        catch (...)
        {
        }
        return options;
    }

    int64_t NowNs() noexcept
    {
        return std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
    }
}
