#include "ObsFeed.h"

#include <algorithm>
#include <cmath>
#include <numbers>

namespace tapline::airplay
{
    namespace
    {
        constexpr float LimiterThreshold = 0.891251f;   // -1 dBFS
    }

    ObsFeed::ObsFeed(std::shared_ptr<core::AudioRingWriter> ring)
        : m_ring(std::move(ring))
    {
    }

    void ObsFeed::SetOptions(const Options& options)
    {
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            m_options = options;
        }
        if (m_ring)
        {
            uint32_t set = 0, clear = 0;
            (options.enabled && !options.paused ? set : clear) |= TAPLINE_FLAG_FEED_ENABLED;
            (options.lowLatency ? set : clear) |= TAPLINE_FLAG_LOW_LATENCY;
            m_ring->SetFlags(set, clear);
        }
    }

    ObsFeed::Options ObsFeed::GetOptions() const
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        return m_options;
    }

    float ObsFeed::DbToGain(float db) noexcept
    {
        return std::pow(10.f, db / 20.f);
    }

    float ObsFeed::SenderVolumeToGain(int64_t milliDb) noexcept
    {
        return milliDb <= -144000 ? 0.f : static_cast<float>(std::pow(10.0, milliDb * 0.00005));
    }

    float ObsFeed::CurrentGain() const noexcept
    {
        // m_mtx held
        if (!m_options.enabled || m_options.paused)
        {
            return 0.f;
        }
        const int64_t volume = m_senderVolume;

        if (m_options.followMute && volume <= -144000)
        {
            return 0.f;
        }
        float gain = DbToGain(m_options.gainDb);

        if (m_options.followVolume)
        {
            gain *= SenderVolumeToGain(volume);
        }
        return gain;
    }

    void ObsFeed::Process(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept
    {
        if (!m_ring || !samples || !frames || !channels)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (!m_options.enabled)
        {
            return;
        }
        const float gain = CurrentGain();
        const size_t count = frames * channels;

        try
        {
            m_scratch.resize(count);
        }
        catch (...)
        {
            return;
        }
        // limiter: instant attack per frame, ~100 ms release
        const float release = 1.f - std::exp(-1.f / (0.1f * static_cast<float>(sampleRate)));
        float peak = 0.f;
        bool silent = true;

        for (size_t f = 0; f < frames; ++f)
        {
            float framePeak = 0.f;

            for (uint16_t c = 0; c < channels; ++c)
            {
                const float v = samples[f * channels + c] * gain;
                m_scratch[f * channels + c] = v;
                framePeak = std::max(framePeak, std::fabs(v));
            }
            if (m_options.limiter)
            {
                const float needed = framePeak > LimiterThreshold ? LimiterThreshold / framePeak : 1.f;

                // drops at once, recovers slowly, never above what this frame allows
                m_limiterGain = needed < m_limiterGain ? needed : std::min(needed, m_limiterGain + (1.f - m_limiterGain) * release);
                if (m_limiterGain < 0.9999f)
                {
                    for (uint16_t c = 0; c < channels; ++c)
                    {
                        m_scratch[f * channels + c] *= m_limiterGain;
                    }
                    framePeak *= m_limiterGain;
                }
            }
            else
            {
                // hard clip, never above full scale
                for (uint16_t c = 0; c < channels; ++c)
                {
                    m_scratch[f * channels + c] = std::clamp(m_scratch[f * channels + c], -1.f, 1.f);
                }
            }
            peak = std::max(peak, framePeak);

            if (framePeak > 0.f)
            {
                silent = false;
            }
        }
        float prev = m_peak.load();
        while (peak > prev && !m_peak.compare_exchange_weak(prev, peak))
        {
        }
        m_ring->Write(m_scratch.data(), frames, sampleRate, channels,
            m_options.lowLatency ? core::SteadyNowNs() : dueNs, silent);
    }

    void ObsFeed::Flush() noexcept
    {
        if (m_ring)
        {
            m_ring->Flush();
        }
    }

    void ObsFeed::PlayChime() noexcept
    {
        constexpr uint32_t rate = 48000;
        constexpr size_t frames = rate * 3 / 4;
        std::vector<float> pcm(frames * 2);
        const float notes[] = { 880.f, 1318.5f };

        for (size_t i = 0; i < frames; ++i)
        {
            const float t = static_cast<float>(i) / rate;
            const float f = t < 0.25f ? notes[0] : notes[1];
            const float env = std::exp(-6.f * (t < 0.25f ? t : t - 0.25f)) * std::min(1.f, static_cast<float>(i % (rate / 4)) / 240.f);
            const float v = 0.35f * env * std::sin(2.f * std::numbers::pi_v<float> * f * t);
            pcm[i * 2] = v;
            pcm[i * 2 + 1] = v;
        }
        // the chime is played at its own level (not the feed's gain), so it's heard even with the feed at -30 dB
        if (m_ring)
        {
            m_ring->Write(pcm.data(), frames, rate, 2, core::SteadyNowNs() + 50'000'000LL);
        }
    }

    float ObsFeed::TakePeak() noexcept
    {
        return m_peak.exchange(0.f);
    }
}
