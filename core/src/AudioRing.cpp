#include "tapline/core/AudioRing.h"

#include <spdlog/spdlog.h>
#include <windows.h>
#include <sddl.h>
#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstring>

namespace tapline::core
{
    namespace
    {
        // SYSTEM and Administrators: all; everyone signed in (OBS runs as the user): read
        constexpr wchar_t ReadOnlySddl[] = L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GR;;;AU)";
        // the audio rings: the OBS source also writes back (that it is open, its fader, that OBS is live), so
        // interactively signed-in users may write; AudioRingWriter trusts nothing it reads from there
        constexpr wchar_t RingSddl[] = L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GR;;;AU)(A;;GRGW;;;IU)";

        // as tapline_ring_block, without the header's block count
        tapline_block* RingBlock(tapline_ring_header* header, int64_t seq) noexcept
        {
            return &reinterpret_cast<tapline_block*>(header + 1)[static_cast<uint64_t>(seq) % TAPLINE_RING_BLOCKS];
        }
    }

    int64_t SteadyNowNs() noexcept
    {
        return std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
    }

    namespace
    {
        void* CreateShared(const std::wstring& name, uint64_t size, const wchar_t* sddl = ReadOnlySddl)
        {
            PSECURITY_DESCRIPTOR sd = nullptr;
            ::ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &sd, nullptr);
            SECURITY_ATTRIBUTES sa{ sizeof(sa), sd, FALSE };
            void* mapping = ::CreateFileMappingW(INVALID_HANDLE_VALUE, sd ? &sa : nullptr, PAGE_READWRITE,
                static_cast<DWORD>(size >> 32), static_cast<DWORD>(size), name.c_str());
            ::LocalFree(sd);
            return mapping;
        }

        void CopyText(char* dst, size_t size, const std::string& text)
        {
            std::memset(dst, 0, size);
            size_t n = std::min(text.size(), size - 1);

            // don't cut a UTF-8 character in two
            while (n > 0 && n < text.size() && (static_cast<unsigned char>(text[n]) & 0xC0) == 0x80)
            {
                --n;
            }
            std::memcpy(dst, text.data(), n);
        }
    }

    FeedDirectoryWriter::FeedDirectoryWriter(bool global)
        : m_global(global)
    {
        const uint64_t size = sizeof(tapline_directory);
        m_mapping = CreateShared(global ? TAPLINE_DIR_NAME_GLOBAL : TAPLINE_DIR_NAME_LOCAL, size);

        if (!m_mapping)
        {
            spdlog::error("obs feed: can't create the receiver directory {}: {}", global ? "Global" : "Local", ::GetLastError());
            return;
        }
        m_dir = static_cast<tapline_directory*>(::MapViewOfFile(m_mapping, FILE_MAP_ALL_ACCESS, 0, 0, size));

        if (!m_dir)
        {
            ::CloseHandle(m_mapping);
            m_mapping = nullptr;
            return;
        }
        std::memset(m_dir, 0, sizeof(tapline_directory));
        m_dir->version = TAPLINE_DIR_VERSION;
        m_dir->service_pid = ::GetCurrentProcessId();
        m_dir->heartbeat_ns = SteadyNowNs();
        std::atomic_thread_fence(std::memory_order_release);
        m_dir->magic = TAPLINE_DIR_MAGIC;
    }

    FeedDirectoryWriter::~FeedDirectoryWriter()
    {
        if (m_dir)
        {
            m_dir->heartbeat_ns = 0;
            m_dir->count = 0;
            ::UnmapViewOfFile(m_dir);
        }
        if (m_mapping)
        {
            ::CloseHandle(m_mapping);
        }
    }

    void FeedDirectoryWriter::Set(const std::vector<std::pair<std::string, std::string>>& receivers) noexcept
    {
        if (!m_dir)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_dir->change = m_dir->change + 1;   // odd: being written
        std::atomic_thread_fence(std::memory_order_release);

        const size_t count = std::min<size_t>(receivers.size(), TAPLINE_MAX_RECEIVERS);

        for (size_t i = 0; i < TAPLINE_MAX_RECEIVERS; ++i)
        {
            tapline_dir_entry& e = m_dir->entries[i];
            CopyText(e.id, sizeof(e.id), i < count ? receivers[i].first : std::string());
            CopyText(e.name, sizeof(e.name), i < count ? receivers[i].second : std::string());
        }
        m_dir->count = static_cast<uint32_t>(count);
        std::atomic_thread_fence(std::memory_order_release);
        m_dir->change = m_dir->change + 1;   // even: done
    }

    void FeedDirectoryWriter::Heartbeat() noexcept
    {
        if (m_dir)
        {
            m_dir->heartbeat_ns = SteadyNowNs();
        }
    }

    NowPlayingWriter::NowPlayingWriter(bool global, const std::string& id)
    {
        const std::wstring name = std::wstring(global ? TAPLINE_META_NAME_GLOBAL : TAPLINE_META_NAME_LOCAL) + L"." +
            std::wstring(id.begin(), id.end());
        m_mapping = CreateShared(name, TAPLINE_META_SIZE);

        if (!m_mapping)
        {
            spdlog::error("now playing: can't create the shared memory: {}", ::GetLastError());
            return;
        }
        m_meta = static_cast<tapline_meta*>(::MapViewOfFile(m_mapping, FILE_MAP_ALL_ACCESS, 0, 0, TAPLINE_META_SIZE));

        if (!m_meta)
        {
            ::CloseHandle(m_mapping);
            m_mapping = nullptr;
            return;
        }
        std::memset(m_meta, 0, TAPLINE_META_HEADER_SIZE);
        m_meta->version = TAPLINE_META_VERSION;
        m_meta->heartbeat_ns = SteadyNowNs();
        std::atomic_thread_fence(std::memory_order_release);
        m_meta->magic = TAPLINE_META_MAGIC;
    }

    NowPlayingWriter::~NowPlayingWriter()
    {
        if (m_meta)
        {
            m_meta->heartbeat_ns = 0;
            ::UnmapViewOfFile(m_meta);
        }
        if (m_mapping)
        {
            ::CloseHandle(m_mapping);
        }
    }

    void NowPlayingWriter::Begin() noexcept
    {
        m_meta->change = m_meta->change + 1;
        std::atomic_thread_fence(std::memory_order_release);
    }

    void NowPlayingWriter::End() noexcept
    {
        std::atomic_thread_fence(std::memory_order_release);
        m_meta->change = m_meta->change + 1;
    }

    void NowPlayingWriter::SetTrack(const std::string& title, const std::string& artist, const std::string& album) noexcept
    {
        if (!m_meta)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (title == m_meta->title && artist == m_meta->artist && album == m_meta->album)
        {
            return;
        }
        Begin();
        CopyText(m_meta->title, sizeof(m_meta->title), title);
        CopyText(m_meta->artist, sizeof(m_meta->artist), artist);
        CopyText(m_meta->album, sizeof(m_meta->album), album);
        m_meta->track_version = m_meta->track_version + 1;
        End();
    }

    void NowPlayingWriter::SetArt(const uint8_t* data, size_t size, const std::string& type) noexcept
    {
        if (!m_meta)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (size > TAPLINE_META_ART_MAX)
        {
            spdlog::info("now playing: cover of {} bytes left out (too large)", size);
            size = 0;
        }
        Begin();
        if (size > 0 && data)
        {
            std::memcpy(tapline_meta_art(m_meta), data, size);
        }
        m_meta->art_size = static_cast<uint32_t>(data ? size : 0);
        CopyText(m_meta->art_type, sizeof(m_meta->art_type), type);
        m_meta->art_version = m_meta->art_version + 1;
        End();
    }

    void NowPlayingWriter::SetProgress(bool playing, int64_t positionMs, int64_t durationMs) noexcept
    {
        if (!m_meta)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);
        const int64_t now = SteadyNowNs();
        const bool has = positionMs >= 0 && durationMs > 0;

        // the sender's position comes in whole seconds: keep the anchor while it agrees with the prediction
        const int64_t predicted = m_positionMs + (m_playing ? (now - m_atNs) / 1'000'000 : 0);
        const bool moved = !has || !m_hasProgress || durationMs != m_durationMs || std::llabs(predicted - positionMs) > 1500;

        if (playing == m_playing && has == m_hasProgress && !moved)
        {
            return;
        }
        if (has && !moved)
        {
            positionMs = predicted;   // the play state changed: anchor where the prediction is
        }
        m_playing = playing;
        m_hasProgress = has;
        m_positionMs = has ? positionMs : 0;
        m_durationMs = has ? durationMs : 0;
        m_atNs = now;

        Begin();
        m_meta->position_ms = m_positionMs;
        m_meta->position_at_ns = m_atNs;
        m_meta->duration_ms = m_durationMs;
        m_meta->flags = (playing ? TAPLINE_META_PLAYING : 0u) | (has ? TAPLINE_META_PROGRESS : 0u);
        End();
    }

    void NowPlayingWriter::Heartbeat() noexcept
    {
        if (m_meta)
        {
            m_meta->heartbeat_ns = SteadyNowNs();
        }
    }

    bool AudioRingWriter::ObsLive() const noexcept
    {
        if (!m_header || m_header->obs_live_s == 0)
        {
            return false;
        }
        const uint32_t now = static_cast<uint32_t>(::GetTickCount64() / 1000);
        return now - m_header->obs_live_s <= 5;
    }

    bool AudioRingWriter::TakeFader(uint32_t& lastSeq, float& gain) const noexcept
    {
        if (!m_header)
        {
            return false;
        }
        const uint32_t seq = m_header->fader_seq;

        if (seq == lastSeq)
        {
            return false;
        }
        lastSeq = seq;
        gain = m_header->fader_gain;
        return std::isfinite(gain);
    }

    void NowPlayingWriter::RequestShow() noexcept
    {
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (m_meta)
        {
            Begin();
            m_meta->show_count = m_meta->show_count + 1;
            End();
        }
    }

    AudioRingWriter::AudioRingWriter(bool global, const std::string& id)
    {
        const uint64_t size = TAPLINE_RING_SIZE;
        const std::wstring name = std::wstring(global ? TAPLINE_RING_NAME_GLOBAL : TAPLINE_RING_NAME_LOCAL) + L"." +
            std::wstring(id.begin(), id.end());   // ids are [0-9a-z]
        m_mapping = CreateShared(name, size, RingSddl);

        if (!m_mapping)
        {
            spdlog::error("obs feed: can't create the shared memory {}: {}", global ? "Global" : "Local", ::GetLastError());
            return;
        }
        m_header = static_cast<tapline_ring_header*>(::MapViewOfFile(m_mapping, FILE_MAP_ALL_ACCESS, 0, 0, size));

        if (!m_header)
        {
            spdlog::error("obs feed: can't map the shared memory: {}", ::GetLastError());
            return;
        }
        // a new writer: start over (readers notice the new magic/sequence and resync)
        const int32_t readers = m_header->magic == TAPLINE_RING_MAGIC ? m_header->readers : 0;
        std::memset(m_header, 0, sizeof(tapline_ring_header));
        m_header->version = TAPLINE_RING_VERSION;
        m_header->block_count = TAPLINE_RING_BLOCKS;
        m_header->block_frames = TAPLINE_BLOCK_FRAMES;
        m_header->service_pid = ::GetCurrentProcessId();
        m_header->readers = readers;
        m_header->heartbeat_ns = SteadyNowNs();

        for (uint32_t i = 0; i < TAPLINE_RING_BLOCKS; ++i)
        {
            RingBlock(m_header, i)->seq = TAPLINE_SEQ_WRITING;
        }
        std::atomic_thread_fence(std::memory_order_release);
        m_header->magic = TAPLINE_RING_MAGIC;
        spdlog::info("obs feed: shared memory ready ({} KB)", size / 1024);
    }

    AudioRingWriter::~AudioRingWriter()
    {
        if (m_header)
        {
            m_header->heartbeat_ns = 0;
            m_header->flags = 0;
            ::UnmapViewOfFile(m_header);
        }
        if (m_mapping)
        {
            ::CloseHandle(m_mapping);
        }
    }

    void AudioRingWriter::Write(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs, bool silent) noexcept
    {
        if (!m_header || !samples || !frames || channels == 0 || sampleRate == 0)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);
        const uint16_t outChannels = static_cast<uint16_t>(std::min<uint32_t>(channels, TAPLINE_MAX_CHANNELS));

        while (frames)
        {
            const uint32_t count = static_cast<uint32_t>(std::min<size_t>(frames, TAPLINE_BLOCK_FRAMES));
            const int64_t seq = m_writeSeq;
            tapline_block* block = RingBlock(m_header, seq);

            block->seq = TAPLINE_SEQ_WRITING;
            std::atomic_thread_fence(std::memory_order_release);

            block->due_ns = dueNs;
            block->sample_rate = sampleRate;
            block->channels = outChannels;
            block->flags = silent ? TAPLINE_BLOCK_SILENT : 0;
            block->frames = count;
            block->flush_epoch = m_flushEpoch;

            if (channels == outChannels)
            {
                std::memcpy(block->data, samples, sizeof(float) * count * channels);
            }
            else
            {
                for (uint32_t f = 0; f < count; ++f)
                {
                    for (uint16_t c = 0; c < outChannels; ++c)
                    {
                        block->data[f * outChannels + c] = samples[f * channels + c];
                    }
                }
            }
            std::atomic_thread_fence(std::memory_order_release);
            block->seq = seq;
            m_writeSeq = seq + 1;
            m_header->write_seq = m_writeSeq;

            samples += static_cast<size_t>(count) * channels;
            frames -= count;
            dueNs += static_cast<int64_t>(count) * 1'000'000'000LL / sampleRate;
        }
    }

    void AudioRingWriter::Flush() noexcept
    {
        if (!m_header)
        {
            return;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_header->flush_seq = m_writeSeq;
        std::atomic_thread_fence(std::memory_order_release);
        m_header->flush_epoch = ++m_flushEpoch;
    }

    void AudioRingWriter::SetFlags(uint32_t set, uint32_t clear) noexcept
    {
        if (m_header)
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            m_header->flags = (m_header->flags & ~clear) | set;
        }
    }

    void AudioRingWriter::SetSender(const std::string& name) noexcept
    {
        if (m_header)
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            std::memset(m_header->sender, 0, sizeof(m_header->sender));
            std::memcpy(m_header->sender, name.data(), std::min(name.size(), sizeof(m_header->sender) - 1));
        }
    }

    void AudioRingWriter::SetSenderGain(float gain) noexcept
    {
        if (m_header)
        {
            m_header->sender_gain = gain;
            SetFlags(TAPLINE_FLAG_SENDER_GAIN, 0);
        }
    }

    void AudioRingWriter::Heartbeat() noexcept
    {
        if (m_header)
        {
            m_header->heartbeat_ns = SteadyNowNs();
        }
    }

    int AudioRingWriter::Readers() const noexcept
    {
        return m_header ? m_header->readers : 0;
    }
}
