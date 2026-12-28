// The service's side of the shared memory (shared/include/tapline/audio_ring.h), as far as the test needs it: the list
// of receivers, their sound, and what is playing. The real one is rust/service/src/obs_feed.rs. These have the local
// names, as a service in a console.
#pragma once

#include "tapline/audio_ring.h"

#include <windows.h>
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <string>
#include <utility>
#include <vector>

namespace tapline::test
{
    // the clock of the ring (QPC)
    inline int64_t SteadyNowNs()
    {
        return std::chrono::duration_cast<std::chrono::nanoseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
    }

    // Zeroed shared memory, seen as a T at its beginning.
    template <class T>
    class Shared
    {
    public:
        Shared(const std::wstring& name, uint64_t size)
        {
            m_mapping = ::CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE, static_cast<DWORD>(size >> 32),
                static_cast<DWORD>(size), name.c_str());
            if (m_mapping)
                m_view = static_cast<T*>(::MapViewOfFile(m_mapping, FILE_MAP_ALL_ACCESS, 0, 0, static_cast<size_t>(size)));
            if (!m_view)
                std::abort();
        }
        ~Shared()
        {
            m_view->heartbeat_ns = 0;
            ::UnmapViewOfFile(m_view);
            ::CloseHandle(m_mapping);
        }
        Shared(const Shared&) = delete;
        Shared& operator=(const Shared&) = delete;

        void Heartbeat() { m_view->heartbeat_ns = SteadyNowNs(); }

    protected:
        // the seqlock of the directory and of the song: odd while it is written
        template <class F>
        void Change(F&& write)
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            m_view->change = m_view->change + 1;
            std::atomic_thread_fence(std::memory_order_release);
            write();
            std::atomic_thread_fence(std::memory_order_release);
            m_view->change = m_view->change + 1;
        }

        template <size_t N>
        static void CopyText(char (&to)[N], const std::string& text)
        {
            std::memset(to, 0, N);
            std::memcpy(to, text.data(), (std::min)(text.size(), N - 1));
        }

        void* m_mapping = nullptr;
        T* m_view = nullptr;
        std::mutex m_mtx;
    };

    inline std::wstring NameWithId(const wchar_t* name, const std::string& id)
    {
        return std::wstring(name) + L"." + std::wstring(id.begin(), id.end());
    }

    class DirectoryWriter : public Shared<tapline_directory>
    {
    public:
        DirectoryWriter() : Shared(TAPLINE_DIR_NAME_LOCAL, sizeof(tapline_directory))
        {
            m_view->version = TAPLINE_DIR_VERSION;
            m_view->service_pid = ::GetCurrentProcessId();
            Heartbeat();
            m_view->magic = TAPLINE_DIR_MAGIC;
        }

        // (id, name) in the order of the list
        void Set(const std::vector<std::pair<std::string, std::string>>& receivers)
        {
            Change([&] {
                for (size_t i = 0; i < TAPLINE_MAX_RECEIVERS; ++i) {
                    CopyText(m_view->entries[i].id, i < receivers.size() ? receivers[i].first : "");
                    CopyText(m_view->entries[i].name, i < receivers.size() ? receivers[i].second : "");
                }
                m_view->count = static_cast<uint32_t>(receivers.size());
            });
        }
    };

    class SongWriter : public Shared<tapline_meta>
    {
    public:
        explicit SongWriter(const std::string& id) : Shared(NameWithId(TAPLINE_META_NAME_LOCAL, id), TAPLINE_META_SIZE)
        {
            m_view->version = TAPLINE_META_VERSION;
            Heartbeat();
            m_view->magic = TAPLINE_META_MAGIC;
        }

        void SetTrack(const std::string& title, const std::string& artist, const std::string& album)
        {
            Change([&] {
                CopyText(m_view->title, title);
                CopyText(m_view->artist, artist);
                CopyText(m_view->album, album);
                m_view->track_version = m_view->track_version + 1;
            });
        }

        void SetArt(const std::vector<uint8_t>& picture, const std::string& type)
        {
            if (picture.size() > TAPLINE_META_ART_MAX)
                std::abort();
            Change([&] {
                std::memcpy(tapline_meta_art(m_view), picture.data(), picture.size());
                m_view->art_size = static_cast<uint32_t>(picture.size());
                CopyText(m_view->art_type, type);
                m_view->art_version = m_view->art_version + 1;
            });
        }

        void SetProgress(bool playing, int64_t positionMs, int64_t durationMs)
        {
            Change([&] {
                m_view->position_ms = positionMs;
                m_view->position_at_ns = SteadyNowNs();
                m_view->duration_ms = durationMs;
                m_view->flags = (playing ? TAPLINE_META_PLAYING : 0u) | TAPLINE_META_PROGRESS;
            });
        }

        // a chat bot asks for the song
        void RequestShow()
        {
            Change([&] { m_view->show_count = m_view->show_count + 1; });
        }
    };

    class RingWriter : public Shared<tapline_ring_header>
    {
    public:
        explicit RingWriter(const std::string& id) : Shared(NameWithId(TAPLINE_RING_NAME_LOCAL, id), TAPLINE_RING_SIZE)
        {
            m_view->version = TAPLINE_RING_VERSION;
            m_view->block_count = TAPLINE_RING_BLOCKS;
            m_view->block_frames = TAPLINE_BLOCK_FRAMES;
            m_view->service_pid = ::GetCurrentProcessId();
            for (uint32_t i = 0; i < TAPLINE_RING_BLOCKS; ++i)
                Block(i)->seq = TAPLINE_SEQ_WRITING;
            Heartbeat();
            m_view->magic = TAPLINE_RING_MAGIC;
        }

        void SetFlags(uint32_t flags)
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            m_view->flags = m_view->flags | flags;
        }

        // the sender's volume as a linear gain
        void SetSenderGain(float gain)
        {
            m_view->sender_gain = gain;
            SetFlags(TAPLINE_FLAG_SENDER_GAIN);
        }

        // one block of interleaved stereo
        void Write(const std::vector<float>& samples, uint32_t rate, int64_t dueNs)
        {
            const uint32_t frames = static_cast<uint32_t>(samples.size() / 2);
            if (frames > TAPLINE_BLOCK_FRAMES)
                std::abort();
            tapline_block* block = Block(m_next);
            block->seq = TAPLINE_SEQ_WRITING;
            std::atomic_thread_fence(std::memory_order_release);
            block->due_ns = dueNs;
            block->sample_rate = rate;
            block->channels = 2;
            block->flags = 0;
            block->frames = frames;
            block->flush_epoch = 0;
            std::memcpy(block->data, samples.data(), sizeof(float) * frames * 2);
            std::atomic_thread_fence(std::memory_order_release);
            block->seq = m_next++;
            m_view->write_seq = m_next;
        }

        // the fader of the source in OBS, if it has moved since `seq`
        bool TakeFader(uint32_t& seq, float& gain) const
        {
            if (m_view->fader_seq == seq)
                return false;
            seq = m_view->fader_seq;
            gain = m_view->fader_gain;
            return std::isfinite(gain);
        }

    private:
        tapline_block* Block(int64_t seq) { return tapline_ring_block(m_view, seq); }

        int64_t m_next = 0;
    };
}
