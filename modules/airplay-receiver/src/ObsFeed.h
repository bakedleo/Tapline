#pragma once

#include "tapline/core/AudioRing.h"

#include <atomic>
#include <cstdint>
#include <memory>
#include <mutex>
#include <vector>

namespace tapline::airplay
{
    // The OBS path: unity-gain PCM from the engine -> own gain (optionally following the sender) ->
    // peak limiter -> the shared-memory ring read by the Tapline AirPlay source in OBS.
    class ObsFeed
    {
    public:
        struct Options
        {
            bool enabled = true;
            bool paused = false;
            bool followVolume = false;
            bool followMute = true;
            bool limiter = true;
            bool lowLatency = false;
            float gainDb = -6.f;
        };

        explicit ObsFeed(std::shared_ptr<core::AudioRingWriter> ring);

        void SetOptions(const Options& options);
        Options GetOptions() const;

        // sender volume, dB * 1000 (-144000: mute)
        void SetSenderVolume(int64_t milliDb) noexcept { m_senderVolume = milliDb; }

        void Process(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept;
        void Flush() noexcept;

        // a short chime, for "Play test chime"
        void PlayChime() noexcept;

        // the peak since the last call (0..1, after gain), for the level meter
        float TakePeak() noexcept;

        static float DbToGain(float db) noexcept;
        static float SenderVolumeToGain(int64_t milliDb) noexcept;

    private:
        float CurrentGain() const noexcept;

        const std::shared_ptr<core::AudioRingWriter> m_ring;
        mutable std::mutex m_mtx;
        Options m_options;
        std::atomic<int64_t> m_senderVolume{ 0 };
        std::atomic<float> m_peak{ 0.f };
        float m_limiterGain = 1.f;
        std::vector<float> m_scratch;
    };
}
