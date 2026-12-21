#pragma once

#include "tapline/audio_ring.h"

#include <atomic>
#include <cstdint>
#include <mutex>
#include <string>
#include <utility>
#include <vector>

namespace tapline::core
{
    // The writer side of the OBS feed (shared memory, see shared/include/tapline/audio_ring.h).
    class AudioRingWriter
    {
    public:
        // global: Global\TaplineAudio.<id> (the service); otherwise Local\TaplineAudio.<id> (console runs)
        AudioRingWriter(bool global, const std::string& id);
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
        // the fader of an OBS source of this receiver, when it moved (seq changes): false if none since lastSeq
        bool TakeFader(uint32_t& lastSeq, float& gain) const noexcept;
        // an OBS reading this ring streams or records (within the last 5 s)
        bool ObsLive() const noexcept;

    private:
        void* m_mapping = nullptr;
        tapline_ring_header* m_header = nullptr;
        std::mutex m_mtx;
        // the writer's own position: OBS may write to the header, so these are never read back from it
        int64_t m_writeSeq = 0;
        uint32_t m_flushEpoch = 0;
    };

    // The directory of receivers (Global\TaplineReceivers): ids and names, for the OBS source's list.
    class FeedDirectoryWriter
    {
    public:
        explicit FeedDirectoryWriter(bool global);
        ~FeedDirectoryWriter();

        bool IsOpen() const noexcept { return m_dir != nullptr; }
        bool IsGlobal() const noexcept { return m_global; }

        // (id, name) in display order; at most TAPLINE_MAX_RECEIVERS
        void Set(const std::vector<std::pair<std::string, std::string>>& receivers) noexcept;
        void Heartbeat() noexcept;

    private:
        const bool m_global;
        void* m_mapping = nullptr;
        tapline_directory* m_dir = nullptr;
        std::mutex m_mtx;
    };

    // Now playing of one receiver (Global\TaplineMeta.<id>), for the OBS overlay source.
    class NowPlayingWriter
    {
    public:
        NowPlayingWriter(bool global, const std::string& id);
        ~NowPlayingWriter();
        NowPlayingWriter(const NowPlayingWriter&) = delete;
        NowPlayingWriter& operator=(const NowPlayingWriter&) = delete;

        bool IsOpen() const noexcept { return m_meta != nullptr; }

        void SetTrack(const std::string& title, const std::string& artist, const std::string& album) noexcept;
        void SetArt(const uint8_t* data, size_t size, const std::string& type) noexcept;
        // positionMs < 0 or durationMs <= 0: no progress
        void SetProgress(bool playing, int64_t positionMs, int64_t durationMs) noexcept;
        void Heartbeat() noexcept;
        // a chat bot asked for the song: overlays set to show then do so
        void RequestShow() noexcept;

    private:
        void Begin() noexcept;
        void End() noexcept;

        void* m_mapping = nullptr;
        tapline_meta* m_meta = nullptr;
        std::mutex m_mtx;
        // the progress last written, to move it on only when the sender's position differs from the prediction
        bool m_playing = false;
        bool m_hasProgress = false;
        int64_t m_positionMs = 0;
        int64_t m_atNs = 0;
        int64_t m_durationMs = 0;
    };

    int64_t SteadyNowNs() noexcept;
}
