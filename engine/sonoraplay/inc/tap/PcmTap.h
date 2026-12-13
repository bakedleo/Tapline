// Tapline: the tap point of the receiver engine.
//
// Every decoded block of audio is handed to the tap at unity gain (before the sender's volume), with the
// moment it is due at the speakers. Tapline's AirPlay module feeds the OBS path from here. The engine's own
// speaker output is unchanged, except that its gain is asked from the tap (SpeakerGain), so the sender's
// volume can be switched off for the speakers.
//
// Several receivers run in one process: each has its own tap, found by the receiver's config value "TapId"
// (an int64 the receiver sets; Install registers the tap under it). Call sites pass their config.
//
// All functions are thread-safe and cheap when no tap is installed.

#pragma once

#include "LayerCake.h"
#include "audio/PlaySound.h"

#include <cstddef>
#include <cstdint>
#include <memory>

namespace Tap
{
    class IPcmTap
    {
    public:
        virtual ~IPcmTap() = default;

        // interleaved float samples (-1..1), unity gain; dueNs: when the first frame is heard, on the
        // steady clock (QueryPerformanceCounter, nanoseconds)
        virtual void OnPcm(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept = 0;

        // the audio written so far won't be heard (pause, seek, next track, end of the session)
        virtual void OnFlush() noexcept = 0;

        // the gain of the engine's own speaker output for a sender volume (dB * 1000, -144000 = mute)
        virtual float SpeakerGain(int64_t milliDb, float engineGain) noexcept { return engineGain; }
    };

    // registers (or with nullptr removes) the tap of the receiver whose config has "TapId" = id
    void Install(int64_t id, std::shared_ptr<IPcmTap> tap) noexcept;
    std::shared_ptr<IPcmTap> Get(const SharedPtr<IValueCollection>& config) noexcept;

    // helpers for the engine's call sites
    void Pcm(const SharedPtr<IValueCollection>& config, const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept;
    void Pcm16(const SharedPtr<IValueCollection>& config, const int16_t* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept;
    void Flush(const SharedPtr<IValueCollection>& config) noexcept;
    float SpeakerGain(const SharedPtr<IValueCollection>& config, int64_t milliDb, float engineGain) noexcept;

    // the receiver's output options: "OutputExclusive" (bool) and "OutputBufferMs" (int) of its config,
    // the global ones (Audio::GetOutputOptions) for what it doesn't set
    Audio::OutputOptions OutputOptionsFor(const SharedPtr<IValueCollection>& config) noexcept;

    // the steady clock in ns (the clock dueNs is on)
    int64_t NowNs() noexcept;
}
