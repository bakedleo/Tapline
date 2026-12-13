#pragma once

#include "tapline/audio_ring.h"

#include <atomic>
#include <cstdint>
#include <mutex>
#include <string>

namespace tapline::core
{
    // The writer side of the OBS feed (shared memory, see shared/include/tapline/audio_ring.h).
    class AudioRingWriter
    {
    public:
        // global: Global\TaplineAudio (the service); otherwise Local\TaplineAudio (console runs)
        explicit AudioRingWriter(bool global);
        ~AudioRingWriter();

        bool IsOpen() const noexcept { return m_header != nullptr; }

        // interleaved float; split into blocks; dueNs on the steady (QPC) clock
        void Write(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs, bool silent = false) noexcept;
        void Flush() noexcept;
        void SetFlags(uint32_t set, uint32_t clear) noexcept;
        void SetSender(const std::string& name) noexcept;
        void Heartbeat() noexcept;
        // the sender's volume as a linear gain (0: muted), for OBS sources whose fader follows it
        void SetSenderGain(float gain) noexcept;
        int Readers() const noexcept;

    private:
        void* m_mapping = nullptr;
        tapline_ring_header* m_header = nullptr;
        std::mutex m_mtx;
    };

    int64_t SteadyNowNs() noexcept;
}
