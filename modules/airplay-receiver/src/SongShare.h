#pragma once

#include "tapline/core/Settings.h"

#include <atomic>
#include <condition_variable>
#include <deque>
#include <functional>
#include <map>
#include <mutex>
#include <string>
#include <thread>

// Song sharing: links to the playing track on other services (iTunes Search + Odesli/song.link), and a local
// query API (HTTP and UDP) so chat bots such as Streamer.bot can answer "!song". See docs/SONG-API.md.
namespace tapline::airplay
{
    using core::json;

    // the "share" settings section
    json ShareDefaults();

    // Finds share links for a track, once per track (cached), on its own thread.
    class LinkResolver
    {
    public:
        LinkResolver();
        ~LinkResolver();
        LinkResolver(const LinkResolver&) = delete;
        LinkResolver& operator=(const LinkResolver&) = delete;

        void SetEnabled(bool enabled, const std::string& country, const std::string& songLinkKey = {});

        // { "lookup": "off" | "pending" | "found" | "notFound" | "error", "link": song.link page, "links": { platform: url } };
        // "pending" schedules a lookup; onResolved(key) follows when it is done
        json Get(const std::string& title, const std::string& artist, const std::string& album);

        std::function<void()> onResolved;

    private:
        static std::string Key(const std::string& title, const std::string& artist);
        void Worker();
        json Resolve(const std::string& title, const std::string& artist, const std::string& album);

        std::mutex m_mtx;
        std::condition_variable m_cv;
        bool m_stop = false;
        bool m_enabled = true;
        std::string m_country;
        std::string m_songLinkKey;
        std::deque<std::tuple<std::string, std::string, std::string>> m_queue;
        std::map<std::string, json> m_cache;
        std::deque<std::string> m_order;   // cache keys, oldest first
        std::thread m_thread;
    };

    // The local song API: HTTP GET /song, /song.txt, /receivers and UDP request/response (see docs/SONG-API.md).
    class SongServer
    {
    public:
        // the song of a receiver (an id or a name; empty: the first one), as the API returns it; null if unknown
        using Provider = std::function<json(const std::string& receiver)>;
        using ListProvider = std::function<json()>;

        SongServer(Provider song, ListProvider list);
        ~SongServer();
        SongServer(const SongServer&) = delete;
        SongServer& operator=(const SongServer&) = delete;

        // (re)opens the sockets after a settings change
        void Configure(const json& share);
        void Stop() noexcept;

        // what Advanced shows: is each one listening, and on which address
        json Health() const;

        // sends the song to Streamer.bot's UDP server as a DoAction request (the "announce" settings)
        static void Announce(const json& announce, const json& song);

    private:
        void HttpLoop(uintptr_t socket);
        void UdpLoop(uintptr_t socket);
        std::string Answer(const std::string& path, const std::map<std::string, std::string>& query, std::string& contentType, int& status);

        Provider m_song;
        ListProvider m_list;
        mutable std::mutex m_mtx;
        json m_settings;
        std::atomic<uintptr_t> m_http{ ~uintptr_t{ 0 } };
        std::atomic<uintptr_t> m_udp{ ~uintptr_t{ 0 } };
        std::thread m_httpThread;
        std::thread m_udpThread;
        std::string m_httpError, m_udpError;
    };

    // search pages on the big services, for platforms without a direct link
    json SearchLinks(const std::string& title, const std::string& artist);

    // "{title} by {artist} · {link}" with the song's values
    std::string FormatSong(const std::string& format, const json& song);
}
