#include "SongShare.h"

#include <spdlog/spdlog.h>

#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <winhttp.h>

#include <algorithm>
#include <cctype>
#include <chrono>
#include <sstream>

#pragma comment(lib, "winhttp.lib")
#pragma comment(lib, "ws2_32.lib")

namespace tapline::airplay
{
    namespace
    {
        constexpr size_t CacheSize = 500;
        constexpr auto RetryAfterError = std::chrono::minutes(2);

        std::wstring Wide(const std::string& s)
        {
            if (s.empty())
            {
                return {};
            }
            const int n = ::MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
            std::wstring out(n, L'\0');
            ::MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), out.data(), n);
            return out;
        }

        std::string UrlEncode(const std::string& s)
        {
            static const char* hex = "0123456789ABCDEF";
            std::string out;

            for (unsigned char c : s)
            {
                if (std::isalnum(c) || c == '-' || c == '_' || c == '.' || c == '~')
                {
                    out += static_cast<char>(c);
                }
                else
                {
                    out += '%';
                    out += hex[c >> 4];
                    out += hex[c & 15];
                }
            }
            return out;
        }

        std::string UrlDecode(const std::string& s)
        {
            std::string out;

            for (size_t i = 0; i < s.size(); ++i)
            {
                if (s[i] == '+')
                {
                    out += ' ';
                }
                else if (s[i] == '%' && i + 2 < s.size() && std::isxdigit(static_cast<unsigned char>(s[i + 1])) &&
                    std::isxdigit(static_cast<unsigned char>(s[i + 2])))
                {
                    out += static_cast<char>(std::stoi(s.substr(i + 1, 2), nullptr, 16));
                    i += 2;
                }
                else
                {
                    out += s[i];
                }
            }
            return out;
        }

        // GET over HTTPS with WinHTTP (the system's TLS and proxy settings); false on any failure
        bool HttpGet(const std::string& url, std::string& body, int& status)
        {
            status = 0;
            body.clear();
            const std::wstring wurl = Wide(url);
            URL_COMPONENTS parts{ sizeof(parts) };
            wchar_t host[256]{}, path[2048]{};
            parts.lpszHostName = host;
            parts.dwHostNameLength = 256;
            parts.lpszUrlPath = path;
            parts.dwUrlPathLength = 2048;
            wchar_t extra[2048]{};
            parts.lpszExtraInfo = extra;
            parts.dwExtraInfoLength = 2048;

            if (!::WinHttpCrackUrl(wurl.c_str(), 0, 0, &parts))
            {
                return false;
            }
            const std::wstring agent = Wide(std::string("Tapline/") + TAPLINE_VERSION);
            HINTERNET session = ::WinHttpOpen(agent.c_str(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                WINHTTP_NO_PROXY_NAME, WINHTTP_NO_PROXY_BYPASS, 0);

            if (!session)
            {
                return false;
            }
            ::WinHttpSetTimeouts(session, 5000, 5000, 8000, 8000);
            bool ok = false;
            HINTERNET connect = ::WinHttpConnect(session, host, parts.nPort, 0);

            if (connect)
            {
                const std::wstring target = std::wstring(path) + extra;
                HINTERNET request = ::WinHttpOpenRequest(connect, L"GET", target.c_str(), nullptr, WINHTTP_NO_REFERER,
                    WINHTTP_DEFAULT_ACCEPT_TYPES, parts.nScheme == INTERNET_SCHEME_HTTPS ? WINHTTP_FLAG_SECURE : 0);

                if (request && ::WinHttpSendRequest(request, WINHTTP_NO_ADDITIONAL_HEADERS, 0, WINHTTP_NO_REQUEST_DATA, 0, 0, 0) &&
                    ::WinHttpReceiveResponse(request, nullptr))
                {
                    DWORD code = 0, size = sizeof(code);
                    ::WinHttpQueryHeaders(request, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_HEADER_NAME_BY_INDEX,
                        &code, &size, WINHTTP_NO_HEADER_INDEX);
                    status = static_cast<int>(code);
                    DWORD available = 0;

                    while (::WinHttpQueryDataAvailable(request, &available) && available > 0 && body.size() < 4 * 1024 * 1024)
                    {
                        std::string chunk(available, '\0');
                        DWORD read = 0;

                        if (!::WinHttpReadData(request, chunk.data(), available, &read) || read == 0)
                        {
                            break;
                        }
                        body.append(chunk.data(), read);
                    }
                    ok = true;
                }
                if (request)
                {
                    ::WinHttpCloseHandle(request);
                }
                ::WinHttpCloseHandle(connect);
            }
            ::WinHttpCloseHandle(session);
            return ok;
        }

        // for comparing titles and artists: lower case, no "(feat. ...)", "[...]", " - Remastered ...", punctuation
        std::string Normalize(std::string s)
        {
            std::string out;
            int depth = 0;

            // " - 2011 Remaster", " - Single Version": what follows " - " is a version note
            const auto dash = s.find(" - ");

            if (dash != std::string::npos && dash > 0)
            {
                s = s.substr(0, dash);
            }
            for (unsigned char c : s)
            {
                if (c == '(' || c == '[')
                {
                    ++depth;
                }
                else if ((c == ')' || c == ']') && depth > 0)
                {
                    --depth;
                }
                else if (depth == 0)
                {
                    if (c >= 0x80 || std::isalnum(c))
                    {
                        out += static_cast<char>(c < 0x80 ? std::tolower(c) : c);
                    }
                    else if (!out.empty() && out.back() != ' ')
                    {
                        out += ' ';
                    }
                }
            }
            // "Song feat Someone": the featured artist is often left out by the other side
            for (const char* cut : { " feat ", " ft ", " featuring " })
            {
                const auto at = (" " + out + " ").find(cut);   // index in the padded text = index of the space before in out + 1

                if (at != std::string::npos && at > 0)
                {
                    out = out.substr(0, at - 1);
                }
            }
            // "Haute & Freddy" = "Haute and Freddy" (the "&" is already a space)
            for (std::string::size_type at; (at = (" " + out + " ").find(" and ")) != std::string::npos;)
            {
                out.erase(at, out.size() > at + 3 ? 4 : 3);   // "and " (or a last "and")
            }
            while (!out.empty() && out.back() == ' ')
            {
                out.pop_back();
            }
            return out;
        }

        int Match(const std::string& a, const std::string& b)
        {
            const std::string x = Normalize(a), y = Normalize(b);

            if (x.empty() || y.empty())
            {
                return 0;
            }
            if (x == y)
            {
                return 3;
            }
            return x.find(y) != std::string::npos || y.find(x) != std::string::npos ? 2 : 0;
        }

        std::string CountryCode(const std::string& configured)
        {
            if (configured.size() == 2)
            {
                std::string c = configured;
                std::transform(c.begin(), c.end(), c.begin(), [](unsigned char ch) { return static_cast<char>(std::toupper(ch)); });
                return c;
            }
            wchar_t iso[8]{};

            if (::GetGeoInfoW(::GetUserGeoID(GEOCLASS_NATION), GEO_ISO2, iso, 8, 0) > 0)
            {
                std::string c;

                for (wchar_t ch : std::wstring(iso))
                {
                    c += static_cast<char>(ch);
                }
                if (c.size() == 2)
                {
                    return c;
                }
            }
            return "US";
        }

        void Close(uintptr_t s)
        {
            if (s != ~uintptr_t{ 0 })
            {
                ::closesocket(static_cast<SOCKET>(s));
            }
        }

        struct WsaInit
        {
            WsaInit()
            {
                WSADATA data;
                ::WSAStartup(MAKEWORD(2, 2), &data);
            }
            ~WsaInit() { ::WSACleanup(); }
        };
    }

    json SearchLinks(const std::string& title, const std::string& artist)
    {
        const std::string q = UrlEncode(artist.empty() ? title : artist + " " + title);
        return {
            { "spotify", "https://open.spotify.com/search/" + q },
            { "appleMusic", "https://music.apple.com/search?term=" + q },
            { "youtube", "https://www.youtube.com/results?search_query=" + q },
            { "youtubeMusic", "https://music.youtube.com/search?q=" + q },
            { "amazonMusic", "https://music.amazon.com/search/" + q },
            { "deezer", "https://www.deezer.com/search/" + q },
            { "tidal", "https://listen.tidal.com/search?q=" + q },
            { "soundcloud", "https://soundcloud.com/search?q=" + q },
        };
    }

    json ShareDefaults()
    {
        return {
            { "lookup", true },
            { "country", "" },
            { "songLinkKey", "" },
            { "chatText", "Now playing: {title} by {artist} · {link}" },
            { "chatTextNoLink", "Now playing: {title} by {artist}" },
            { "notPlayingText", "Nothing is playing right now." },
            { "lan", false },
            { "http", { { "enabled", true }, { "port", 8765 } } },
            { "udp", { { "enabled", true }, { "port", 8766 } } },
            { "announce", { { "enabled", false }, { "host", "127.0.0.1" }, { "port", 4242 }, { "action", "Tapline song" } } },
        };
    }

    std::string FormatSong(const std::string& format, const json& song)
    {
        std::string out;

        for (size_t i = 0; i < format.size(); ++i)
        {
            if (format[i] == '{')
            {
                const auto end = format.find('}', i);

                if (end != std::string::npos)
                {
                    const std::string key = format.substr(i + 1, end - i - 1);

                    if (song.contains(key) && song[key].is_string())
                    {
                        out += song[key].get<std::string>();
                        i = end;
                        continue;
                    }
                    if (song.contains("links") && song["links"].contains(key) && song["links"][key].is_string())
                    {
                        out += song["links"][key].get<std::string>();
                        i = end;
                        continue;
                    }
                }
            }
            out += format[i];
        }
        return out;
    }

    // ---- LinkResolver

    LinkResolver::LinkResolver()
        : m_thread([this] { Worker(); })
    {
    }

    LinkResolver::~LinkResolver()
    {
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            m_stop = true;
        }
        m_cv.notify_all();

        if (m_thread.joinable())
        {
            m_thread.join();
        }
    }

    void LinkResolver::SetEnabled(bool enabled, const std::string& country, const std::string& songLinkKey)
    {
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (country != m_country || songLinkKey != m_songLinkKey)
        {
            m_cache.clear();
            m_order.clear();
        }
        m_enabled = enabled;
        m_country = country;
        m_songLinkKey = songLinkKey;
    }

    std::string LinkResolver::Key(const std::string& title, const std::string& artist)
    {
        return Normalize(title) + "\n" + Normalize(artist);
    }

    json LinkResolver::Get(const std::string& title, const std::string& artist, const std::string& album)
    {
        if (title.empty())
        {
            return { { "lookup", "off" }, { "link", "" }, { "links", json::object() } };
        }
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (!m_enabled)
        {
            return { { "lookup", "off" }, { "link", "" }, { "links", json::object() } };
        }
        const std::string key = Key(title, artist);
        const auto it = m_cache.find(key);

        if (it != m_cache.end())
        {
            const json& cached = it->second;

            // a failed lookup is tried again after a while (offline, rate limited)
            const bool retry = cached.value("lookup", "") == "error" &&
                std::chrono::steady_clock::now().time_since_epoch().count() > cached.value("retryAt", int64_t{ 0 });

            if (!retry)
            {
                json out = cached;
                out.erase("retryAt");
                return out;
            }
        }
        const bool queued = std::any_of(m_queue.begin(), m_queue.end(), [&](const auto& q) { return Key(std::get<0>(q), std::get<1>(q)) == key; });

        if (!queued)
        {
            m_queue.emplace_back(title, artist, album);
            m_cv.notify_all();
        }
        return { { "lookup", "pending" }, { "link", "" }, { "links", json::object() } };
    }

    void LinkResolver::Worker()
    {
        for (;;)
        {
            std::tuple<std::string, std::string, std::string> job;
            {
                std::unique_lock<std::mutex> lock(m_mtx);
                m_cv.wait(lock, [this] { return m_stop || !m_queue.empty(); });

                if (m_stop)
                {
                    return;
                }
                job = m_queue.front();
            }
            json result;

            try
            {
                result = Resolve(std::get<0>(job), std::get<1>(job), std::get<2>(job));
            }
            catch (const std::exception& e)
            {
                spdlog::warn("share: lookup failed: {}", e.what());
                result = { { "lookup", "error" }, { "link", "" }, { "links", json::object() } };
            }
            if (result.value("lookup", "") == "error")
            {
                result["retryAt"] = (std::chrono::steady_clock::now() + RetryAfterError).time_since_epoch().count();
            }
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                const std::string key = Key(std::get<0>(job), std::get<1>(job));

                if (!m_cache.count(key))
                {
                    m_order.push_back(key);
                }
                m_cache[key] = result;

                while (m_order.size() > CacheSize)
                {
                    m_cache.erase(m_order.front());
                    m_order.pop_front();
                }
                if (!m_queue.empty())
                {
                    m_queue.pop_front();
                }
            }
            if (onResolved)
            {
                onResolved();
            }
        }
    }

    json LinkResolver::Resolve(const std::string& title, const std::string& artist, const std::string& album)
    {
        std::string country;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            country = CountryCode(m_country);
        }
        json out = { { "lookup", "notFound" }, { "link", "" }, { "links", json::object() } };

        // 1. the track in the Apple catalogue (iTunes Search API: no key)
        std::string body;
        int status = 0;
        const std::string term = artist.empty() ? title : artist + " " + Normalize(title);
        const std::string search = "https://itunes.apple.com/search?media=music&entity=song&limit=15&country=" + country + "&term=" + UrlEncode(term);

        if (!HttpGet(search, body, status) || status != 200)
        {
            spdlog::info("share: iTunes search for \"{}\" failed (HTTP {})", term, status);
            out["lookup"] = "error";
            return out;
        }
        int best = 0;
        std::string appleUrl;
        int64_t trackId = 0;

        // the best match among catalogue results (title and artist must match; the album counts extra)
        const auto pick = [&](const std::string& text) {
            const json found = json::parse(text, nullptr, false);

            if (!found.is_object() || !found.contains("results") || !found["results"].is_array())
            {
                return;
            }
            for (const auto& r : found["results"])
            {
                if (!r.is_object() || !r.contains("trackName") || !r["trackName"].is_string())
                {
                    continue;
                }
                const int t = Match(title, r.value("trackName", ""));
                const int a = artist.empty() ? 2 : Match(artist, r.value("artistName", ""));

                if (t < 2 || a < 2)
                {
                    continue;
                }
                const int score = t + a + (Match(album, r.value("collectionName", "")) >= 2 ? 1 : 0);

                if (score > best)
                {
                    best = score;
                    appleUrl = r.value("trackViewUrl", "");
                    trackId = r.value("trackId", int64_t{ 0 });
                }
            }
        };
        pick(body);

        // Apple's search index misses some tracks (new releases): the title alone, then the artist's whole catalogue
        if (appleUrl.empty() && !artist.empty())
        {
            const std::string byTitle = "https://itunes.apple.com/search?media=music&entity=song&limit=50&country=" + country + "&term=" + UrlEncode(Normalize(title));

            if (HttpGet(byTitle, body, status) && status == 200)
            {
                pick(body);
            }
        }
        if (appleUrl.empty() && !artist.empty())
        {
            const std::string artists = "https://itunes.apple.com/search?media=music&entity=musicArtist&limit=5&country=" + country + "&term=" + UrlEncode(artist);

            if (HttpGet(artists, body, status) && status == 200)
            {
                const json found = json::parse(body, nullptr, false);

                if (found.is_object() && found.contains("results") && found["results"].is_array())
                {
                    for (const auto& r : found["results"])
                    {
                        if (!appleUrl.empty() || !r.is_object() || Match(artist, r.value("artistName", "")) < 2 || !r.contains("artistId"))
                        {
                            continue;
                        }
                        const std::string songs = "https://itunes.apple.com/lookup?entity=song&limit=200&country=" + country +
                            "&id=" + std::to_string(r.value("artistId", int64_t{ 0 }));
                        std::string catalogue;

                        if (HttpGet(songs, catalogue, status) && status == 200)
                        {
                            pick(catalogue);
                        }
                    }
                }
            }
        }
        if (appleUrl.empty())
        {
            spdlog::info("share: no catalogue match for \"{}\" by \"{}\"", title, artist);
            return out;
        }
        out["lookup"] = "found";
        out["link"] = appleUrl;
        out["links"]["appleMusic"] = appleUrl;

        // 2. the same track on the other services. Odesli's public API needs a key since July 2026 (the setting
        // "songLinkKey"); without one, song.link's own page for the Apple Music track lists what it found
        std::string key;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            key = m_songLinkKey;
        }
        if (!key.empty())
        {
            const std::string odesli = "https://api.song.link/v1-alpha.1/links?userCountry=" + country + "&key=" + UrlEncode(key) + "&url=" + UrlEncode(appleUrl);

            if (HttpGet(odesli, body, status) && status == 200)
            {
                const json links = json::parse(body, nullptr, false);

                if (links.is_object() && links.contains("linksByPlatform") && links["linksByPlatform"].is_object())
                {
                    out["link"] = links.value("pageUrl", out["link"].get<std::string>());

                    for (const auto& [platform, value] : links["linksByPlatform"].items())
                    {
                        if (value.is_object() && value.contains("url") && value["url"].is_string())
                        {
                            out["links"][platform] = value["url"];
                        }
                    }
                }
            }
            else
            {
                spdlog::info("share: song.link API failed (HTTP {})", status);
            }
        }
        if (trackId != 0 && out["links"].size() <= 1)
        {
            const std::string page = "https://song.link/i/" + std::to_string(trackId);

            if (HttpGet(page, body, status) && status == 200)
            {
                out["link"] = page;
                const std::string marker = "<script id=\"__NEXT_DATA__\" type=\"application/json\">";
                const auto at = body.find(marker);
                const auto stop = at == std::string::npos ? std::string::npos : body.find("</script>", at);

                if (stop != std::string::npos)
                {
                    const json data = json::parse(body.substr(at + marker.size(), stop - at - marker.size()), nullptr, false);
                    const json::json_pointer where("/props/pageProps/pageData/sections");
                    const json sections = data.is_object() && data.contains(where) ? data.at(where) : json::array();

                    for (const auto& section : sections)
                    {
                        if (!section.is_object() || !section.contains("links") || !section["links"].is_array())
                        {
                            continue;
                        }
                        for (const auto& link : section["links"])
                        {
                            if (link.is_object() && link.contains("platform") && link.contains("url") && link["url"].is_string() &&
                                link["platform"].is_string() && !out["links"].contains(link["platform"].get<std::string>()))
                            {
                                out["links"][link["platform"].get<std::string>()] = link["url"];
                            }
                        }
                    }
                }
            }
            else
            {
                spdlog::info("share: song.link page failed (HTTP {}); Apple Music link only", status);
            }
        }
        // 3. Deezer has an open search API: a direct link when song.link had none
        if (!out["links"].contains("deezer"))
        {
            const std::string q = "artist:\"" + artist + "\" track:\"" + Normalize(title) + "\"";

            if (HttpGet("https://api.deezer.com/search?limit=10&q=" + UrlEncode(q), body, status) && status == 200)
            {
                const json d = json::parse(body, nullptr, false);

                if (d.is_object() && d.contains("data") && d["data"].is_array())
                {
                    for (const auto& r : d["data"])
                    {
                        if (r.is_object() && Match(title, r.value("title", "")) >= 2 && r.contains("artist") && r["artist"].is_object() &&
                            Match(artist, r["artist"].value("name", "")) >= 2 && r.contains("link") && r["link"].is_string())
                        {
                            out["links"]["deezer"] = r["link"];
                            break;
                        }
                    }
                }
            }
        }
        spdlog::info("share: \"{}\" by \"{}\": {} links", title, artist, out["links"].size());
        return out;
    }

    // ---- SongServer

    SongServer::SongServer(Provider song, ListProvider list)
        : m_song(std::move(song))
        , m_list(std::move(list))
    {
        static WsaInit wsa;
    }

    SongServer::~SongServer()
    {
        Stop();
    }

    void SongServer::Stop() noexcept
    {
        Close(m_http.exchange(~uintptr_t{ 0 }));
        Close(m_udp.exchange(~uintptr_t{ 0 }));

        if (m_httpThread.joinable())
        {
            m_httpThread.join();
        }
        if (m_udpThread.joinable())
        {
            m_udpThread.join();
        }
    }

    void SongServer::Configure(const json& share)
    {
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            const auto sockets = [](const json& s) { return json{ s.value("lan", false), s.value("http", json()), s.value("udp", json()) }; };

            if (!m_settings.is_null() && sockets(m_settings) == sockets(share))
            {
                m_settings = share;   // only texts changed
                return;
            }
        }
        Stop();
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_settings = share;
        m_httpError.clear();
        m_udpError.clear();

        const bool lan = share.value("lan", false);
        const auto open = [&](int type, int port, std::string& error) -> uintptr_t {
            SOCKET s = ::socket(AF_INET, type, type == SOCK_STREAM ? IPPROTO_TCP : IPPROTO_UDP);

            if (s == INVALID_SOCKET)
            {
                error = "no socket";
                return ~uintptr_t{ 0 };
            }
            BOOL exclusive = TRUE;
            ::setsockopt(s, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, reinterpret_cast<const char*>(&exclusive), sizeof(exclusive));
            sockaddr_in addr{};
            addr.sin_family = AF_INET;
            addr.sin_port = htons(static_cast<u_short>(port));
            addr.sin_addr.s_addr = htonl(lan ? INADDR_ANY : INADDR_LOOPBACK);

            if (::bind(s, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0 || (type == SOCK_STREAM && ::listen(s, 16) != 0))
            {
                error = "port " + std::to_string(port) + " is in use (error " + std::to_string(::WSAGetLastError()) + ")";
                ::closesocket(s);
                return ~uintptr_t{ 0 };
            }
            return static_cast<uintptr_t>(s);
        };
        const json http = share.value("http", json::object());
        const json udp = share.value("udp", json::object());

        if (http.value("enabled", true))
        {
            const uintptr_t s = open(SOCK_STREAM, http.value("port", 8765), m_httpError);

            if (s != ~uintptr_t{ 0 })
            {
                m_http = s;
                m_httpThread = std::thread([this, s] { HttpLoop(s); });
                spdlog::info("song API: HTTP on {}:{}", lan ? "all addresses" : "127.0.0.1", http.value("port", 8765));
            }
            else
            {
                spdlog::warn("song API: HTTP: {}", m_httpError);
            }
        }
        if (udp.value("enabled", true))
        {
            const uintptr_t s = open(SOCK_DGRAM, udp.value("port", 8766), m_udpError);

            if (s != ~uintptr_t{ 0 })
            {
                m_udp = s;
                m_udpThread = std::thread([this, s] { UdpLoop(s); });
                spdlog::info("song API: UDP on {}:{}", lan ? "all addresses" : "127.0.0.1", udp.value("port", 8766));
            }
            else
            {
                spdlog::warn("song API: UDP: {}", m_udpError);
            }
        }
    }

    json SongServer::Health() const
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        const json http = m_settings.value("http", json::object());
        const json udp = m_settings.value("udp", json::object());
        const std::string where = m_settings.value("lan", false) ? "this PC and the network" : "this PC";
        return {
            { "http", { { "enabled", http.value("enabled", true) }, { "listening", m_http != ~uintptr_t{ 0 } }, { "port", http.value("port", 8765) }, { "error", m_httpError } } },
            { "udp", { { "enabled", udp.value("enabled", true) }, { "listening", m_udp != ~uintptr_t{ 0 } }, { "port", udp.value("port", 8766) }, { "error", m_udpError } } },
            { "reachableFrom", where },
        };
    }

    std::string SongServer::Answer(const std::string& path, const std::map<std::string, std::string>& query, std::string& contentType, int& status)
    {
        const auto arg = [&](const char* name) { const auto it = query.find(name); return it == query.end() ? std::string() : it->second; };
        status = 200;

        if (path == "/receivers")
        {
            contentType = "application/json; charset=utf-8";
            return m_list().dump();
        }
        if (path == "/song" || path == "/song.json" || path == "/song.txt" || path == "/")
        {
            const json song = m_song(arg("receiver"));

            if (song.is_null())
            {
                status = 404;
                contentType = "text/plain; charset=utf-8";
                return "unknown receiver";
            }
            const bool text = path == "/song.txt" || arg("format") == "text";

            if (text)
            {
                contentType = "text/plain; charset=utf-8";
                return song.value("text", "");
            }
            contentType = "application/json; charset=utf-8";
            return song.dump();
        }
        status = 404;
        contentType = "text/plain; charset=utf-8";
        return "Tapline song API: GET /song, /song.txt or /receivers (see docs/SONG-API.md)";
    }

    void SongServer::HttpLoop(uintptr_t listener)
    {
        for (;;)
        {
            const SOCKET client = ::accept(static_cast<SOCKET>(listener), nullptr, nullptr);

            if (client == INVALID_SOCKET)
            {
                return;   // closed by Stop()
            }
            DWORD timeout = 2000;
            ::setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, reinterpret_cast<const char*>(&timeout), sizeof(timeout));
            std::string request;
            char buf[2048];

            while (request.find("\r\n\r\n") == std::string::npos && request.size() < 16384)
            {
                const int n = ::recv(client, buf, sizeof(buf), 0);

                if (n <= 0)
                {
                    break;
                }
                request.append(buf, n);
            }
            int status = 400;
            std::string type = "text/plain; charset=utf-8";
            std::string body = "bad request";
            std::istringstream line(request.substr(0, request.find("\r\n")));
            std::string method, target;
            line >> method >> target;

            if (method == "GET" || method == "HEAD")
            {
                std::string path = target;
                std::map<std::string, std::string> query;
                const auto q = target.find('?');

                if (q != std::string::npos)
                {
                    path = target.substr(0, q);
                    std::istringstream params(target.substr(q + 1));
                    std::string pair;

                    while (std::getline(params, pair, '&'))
                    {
                        const auto eq = pair.find('=');
                        query[UrlDecode(pair.substr(0, eq))] = eq == std::string::npos ? "" : UrlDecode(pair.substr(eq + 1));
                    }
                }
                try
                {
                    body = Answer(path, query, type, status);
                }
                catch (const std::exception& e)
                {
                    status = 500;
                    body = e.what();
                }
            }
            const char* reason = status == 200 ? "OK" : status == 404 ? "Not Found" : status == 500 ? "Internal Server Error" : "Bad Request";
            std::string response = "HTTP/1.1 " + std::to_string(status) + " " + reason + "\r\nContent-Type: " + type +
                "\r\nContent-Length: " + std::to_string(body.size()) +
                "\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";

            if (method != "HEAD")
            {
                response += body;
            }
            ::send(client, response.data(), static_cast<int>(response.size()), 0);
            ::shutdown(client, SD_SEND);
            ::closesocket(client);
        }
    }

    void SongServer::UdpLoop(uintptr_t socket)
    {
        const SOCKET s = static_cast<SOCKET>(socket);
        char buf[4096];

        for (;;)
        {
            sockaddr_in from{};
            int fromLen = sizeof(from);
            const int n = ::recvfrom(s, buf, sizeof(buf) - 1, 0, reinterpret_cast<sockaddr*>(&from), &fromLen);

            if (n < 0)
            {
                if (::WSAGetLastError() == WSAECONNRESET)
                {
                    continue;   // an earlier reply's port was closed: not an error of this socket
                }
                return;   // closed by Stop()
            }
            // a JSON request { "request": "song" | "receivers", "receiver": "...", "format": "json" | "text" },
            // or plain text: "song", "!song", "song <receiver>", "receivers"
            std::string text(buf, n);
            std::string kind = "song", receiver, format = "json";
            const json request = json::parse(text, nullptr, false);

            if (request.is_object())
            {
                kind = request.value("request", "song");
                receiver = request.value("receiver", "");
                format = request.value("format", "json");
            }
            else
            {
                while (!text.empty() && (text.back() == '\n' || text.back() == '\r' || text.back() == ' '))
                {
                    text.pop_back();
                }
                const auto space = text.find(' ');
                kind = text.substr(0, space);

                if (space != std::string::npos)
                {
                    receiver = text.substr(space + 1);
                }
                if (!kind.empty() && kind[0] == '!')
                {
                    kind.erase(0, 1);
                    format = "text";
                }
            }
            std::string reply;

            try
            {
                if (kind == "receivers")
                {
                    reply = m_list().dump();
                }
                else
                {
                    const json song = m_song(receiver);
                    reply = song.is_null() ? json{ { "error", "unknown receiver" } }.dump()
                        : format == "text" ? song.value("text", "") : song.dump();
                }
            }
            catch (const std::exception& e)
            {
                reply = json{ { "error", e.what() } }.dump();
            }
            ::sendto(s, reply.data(), static_cast<int>(std::min<size_t>(reply.size(), 65000)), 0, reinterpret_cast<sockaddr*>(&from), fromLen);
        }
    }

    void SongServer::Announce(const json& announce, const json& song)
    {
        if (!announce.value("enabled", false))
        {
            return;
        }
        static WsaInit wsa;
        const std::string host = announce.value("host", "127.0.0.1");
        const int port = announce.value("port", 4242);

        // Streamer.bot's UDP server: { "request": "DoAction", "action": { "name": ... }, "args": { ... } }
        json args = json::object();

        for (const auto& [key, value] : song.items())
        {
            if (value.is_string() || value.is_boolean() || value.is_number())
            {
                args[key] = value;
            }
        }
        if (song.contains("links") && song["links"].is_object())
        {
            for (const auto& [key, value] : song["links"].items())
            {
                args[key] = value;
            }
        }
        const std::string message = json{ { "request", "DoAction" }, { "action", { { "name", announce.value("action", "Tapline song") } } },
            { "args", args } }.dump();

        addrinfo hints{};
        hints.ai_family = AF_INET;
        hints.ai_socktype = SOCK_DGRAM;
        addrinfo* result = nullptr;

        if (::getaddrinfo(host.c_str(), std::to_string(port).c_str(), &hints, &result) != 0 || !result)
        {
            spdlog::warn("song API: can't resolve {} for the announcement", host);
            return;
        }
        const SOCKET s = ::socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);

        if (s != INVALID_SOCKET)
        {
            ::sendto(s, message.data(), static_cast<int>(message.size()), 0, result->ai_addr, static_cast<int>(result->ai_addrlen));
            ::closesocket(s);
        }
        ::freeaddrinfo(result);
    }
}
