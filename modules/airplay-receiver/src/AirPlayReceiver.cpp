#include "tapline/airplay/AirPlayReceiver.h"
#include "ObsFeed.h"

#include "tapline/core/Network.h"
#include "tapline/core/Paths.h"

#include "LayerCake.h"
#include "RaopServer.h"
#include "dnssd.h"
#include "audio/PlaySound.h"
#include "tap/PcmTap.h"
#include "SongShare.h"

#include <spdlog/spdlog.h>
#include <windows.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <mutex>
#include <random>
#include <map>
#include <set>
#include <thread>

using namespace std::chrono_literals;
using tapline::core::json;

// AirPlay receive: 1 to 10 receivers, each an engine instance (RaopServer) with its own name, speakers,
// identity and OBS feed (shared-memory ring). Settings: the section "receivers" = { "list": [ entry, ... ] },
// an entry as in ReceiverDefaults() plus "id" and "identity" (the engine's keys, which never leave the service).
namespace tapline::airplay
{
    namespace
    {
        constexpr size_t MaxReceivers = TAPLINE_MAX_RECEIVERS;

        // the engine's identity: kept across restarts, so iPhones see the same speaker (and its pairing) again
        const char* const IdentityKeys[] = { "HWaddress", "AirPlay2Key", "AirPlay2Pi", "AirPlay2Psi" };

        std::string DefaultSpeakerName()
        {
            wchar_t name[MAX_COMPUTERNAME_LENGTH + 1]{};
            DWORD len = MAX_COMPUTERNAME_LENGTH + 1;
            std::string pc;

            if (::GetComputerNameW(name, &len))
            {
                pc = core::ToUtf8(std::wstring(name, len));
            }
            std::string lower = pc;
            std::transform(lower.begin(), lower.end(), lower.begin(), [](unsigned char c) { return static_cast<char>(std::tolower(c)); });

            if (pc.empty() || lower.rfind("desktop-", 0) == 0 || lower.rfind("laptop-", 0) == 0 || lower.rfind("win-", 0) == 0)
            {
                return "Tapline";
            }
            return pc;
        }

        // one receiver's settings (without "id" and "identity")
        json ReceiverDefaults()
        {
            return {
                { "name", DefaultSpeakerName() },
                { "appearAs", "speaker" },
                { "airplay2", true },
                { "airplay1", true },
                { "password", "" },
                { "speakers", {
                    { "device", "default" },
                    { "deviceName", "" },   // what the app calls it while it is unplugged
                    { "followVolume", true },
                    { "offsetMs", 0 },
                    { "exclusive", false },
                    { "latency", "balanced" },
                } },
                { "obs", {
                    { "enabled", true },
                    { "gainDb", -6.0 },
                    { "followMute", true },
                    { "limiter", true },
                    { "timing", "speakers" },
                    { "paused", false },
                    { "faderToSender", false },
                } },
            };
        }

        std::string NewId()
        {
            static const char* chars = "0123456789abcdefghijklmnopqrstuvwxyz";
            std::random_device rd;
            std::string id;

            for (int i = 0; i < 8; ++i)
            {
                id += chars[rd() % 36];
            }
            return id;
        }

        bool IsValidId(const std::string& id)
        {
            return !id.empty() && id.size() < TAPLINE_ID_CHARS &&
                std::all_of(id.begin(), id.end(), [](char c) { return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'z'); });
        }

        std::string Trim(std::string s)
        {
            const auto first = s.find_first_not_of(" \t\r\n");
            const auto last = s.find_last_not_of(" \t\r\n");
            return first == std::string::npos ? std::string() : s.substr(first, last - first + 1);
        }

        std::string Base64(const std::vector<uint8_t>& data)
        {
            static const char* table = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            std::string out;
            out.reserve((data.size() + 2) / 3 * 4);

            for (size_t i = 0; i < data.size(); i += 3)
            {
                const uint32_t n = (uint32_t(data[i]) << 16) | (i + 1 < data.size() ? uint32_t(data[i + 1]) << 8 : 0) |
                    (i + 2 < data.size() ? data[i + 2] : 0);
                out += table[(n >> 18) & 63];
                out += table[(n >> 12) & 63];
                out += i + 1 < data.size() ? table[(n >> 6) & 63] : '=';
                out += i + 2 < data.size() ? table[n & 63] : '=';
            }
            return out;
        }

        // "Appear as": the model the receiver advertises; iOS draws the receiver's icon from it. Tested on an
        // iPhone (13 Dec 2026): only the HomePod models get their own icon; Mac and AirPort Express models still
        // show the generic speaker, so they aren't offered (an earlier "imac" etc. falls back to the speaker).
        // Apple TV models are left out: iOS would offer video and mirroring, which Tapline doesn't take.
        std::string ModelFor(const std::string& appearAs)
        {
            if (appearAs == "homepod") return "AudioAccessory1,1";
            if (appearAs == "homepodmini") return "AudioAccessory5,1";
            return "ShairportQt";
        }

        // what the app may see of an entry: no identity, no password (only whether there is one)
        json Public(const json& entry)
        {
            json e = entry;
            e.erase("identity");
            e["hasPassword"] = !entry.value("password", std::string()).empty();
            e["password"] = "";
            return e;
        }
    }

    // One AirPlay receiver: an engine instance, its speakers and its OBS feed.
    class Receiver final
        : public IRaopEvents
        , public Tap::IPcmTap
    {
    public:
        Receiver(core::ModuleContext& context, json entry)
            : m_context(context)
            , m_id(entry.value("id", std::string()))
            , m_tapId(++s_nextTapId)
            , m_entry(std::move(entry))
        {
            m_ring = std::make_shared<core::AudioRingWriter>(context.globalObjects, m_id);
            m_feed = std::make_unique<ObsFeed>(m_ring);
            m_nowPlaying = std::make_unique<core::NowPlayingWriter>(context.globalObjects, m_id);
            m_engineConfig = MakeShared<ValueCollection>();
            VariantValue::Key("TapId").Set(m_engineConfig, m_tapId);
            LoadIdentity();
            ApplySpeakers();
            ApplyObs();
        }

        ~Receiver() override
        {
            Stop();
        }

        Receiver(const Receiver&) = delete;
        Receiver& operator=(const Receiver&) = delete;

        const std::string& Id() const noexcept { return m_id; }

        json Entry() const
        {
            const std::lock_guard<std::mutex> guard(m_entryMtx);
            return m_entry;
        }

        std::string Name() const
        {
            const std::lock_guard<std::mutex> guard(m_entryMtx);
            return m_entry.value("name", std::string());
        }

        void Start()
        {
            m_tapHolder = std::shared_ptr<Tap::IPcmTap>(this, [](Tap::IPcmTap*) {});
            Tap::Install(m_tapId, m_tapHolder);
            m_restart = true;
        }

        void Stop() noexcept
        {
            Tap::Install(m_tapId, nullptr);
            std::shared_ptr<RaopServer> server;
            {
                const std::lock_guard<std::mutex> guard(m_serverMtx);
                server.swap(m_server);
            }
            server.reset();
            m_serverUp = false;
        }

        // new settings for this receiver; a change of the name or the protocols restarts it, the speakers' and the OBS
        // feed's settings reach a running session
        void Apply(json entry)
        {
            json old;
            {
                const std::lock_guard<std::mutex> guard(m_entryMtx);
                old = m_entry;
                m_entry = std::move(entry);
            }
            const json now = Entry();
            ApplySpeakers();
            ApplyObs();

            for (const char* key : { "name", "appearAs", "airplay1", "airplay2", "password" })
            {
                if (old.value(key, json()) != now.value(key, json()))
                {
                    m_restart = true;
                    break;
                }
            }
        }

        void RequestRestart() noexcept { m_restart = true; }

        // the identity the engine uses (created by it on the first start), as JSON text for the settings
        std::string IdentityText() const
        {
            try
            {
                auto snapshot = MakeShared<ValueCollection>();

                for (const char* key : IdentityKeys)
                {
                    const VariantValue::Key k(key);

                    if (m_engineConfig->Has(k))
                    {
                        snapshot->Set(k, m_engineConfig->Get(k));
                    }
                }
                const auto text = ToJson(snapshot);
                return text ? StringifyStream<std::string>(text) : std::string();
            }
            catch (const std::exception& e)
            {
                spdlog::error("airplay[{}]: can't read the speaker identity: {}", m_id, e.what());
                return {};
            }
        }

        // the module's worker, every 50 ms; true when the identity changed (to be saved)
        bool Tick()
        {
            bool identityChanged = false;

            if (m_restart.exchange(false))
            {
                const std::string before = IdentityText();
                RestartServer();
                identityChanged = IdentityText() != before;
            }
            m_ring->Heartbeat();
            m_ring->SetSenderGain(ObsFeed::SenderVolumeToGain(SenderVolume()));
            m_ring->SetFlags(Receiving(5s) ? TAPLINE_FLAG_SESSION : 0, Receiving(5s) ? 0 : TAPLINE_FLAG_SESSION);

            // now playing (the OBS overlay): the position from the sender's progress, if it sends one
            m_nowPlaying->Heartbeat();
            DropOldCover();
            int duration = 0, position = 0;
            std::string client;
            auto server = Server();
            const bool progress = server && server->GetProgress(duration, position, client) && duration > 0;

            // the sender has gone (no audio session for 2 s after one): forget its song, cover and controls, so the
            // apps, the mini player and the OBS overlay all clear
            {
                const auto now = std::chrono::steady_clock::now();
                const bool connected = server && !server->GetConnectionInfo().empty();

                if (connected)
                {
                    m_hadSession = true;
                    m_lastSession = now;
                }
                else if (m_hadSession && now - m_lastSession > 2s)
                {
                    m_hadSession = false;
                    ClearSender();
                }
            }
            m_nowPlaying->SetProgress(Receiving(1500ms), progress ? int64_t{ position } * 1000 : -1, progress ? int64_t{ duration } * 1000 : 0);

            // was "seek to position" taken? (AirPlay 2) If not after 3 s, this sender gets 15 s skips instead
            {
                std::string senderKey;
                {
                    const std::lock_guard<std::mutex> guard(m_stateMtx);
                    senderKey = m_dacp.remoteIP + "/" + std::to_string(m_dacp.id);
                }
                const std::lock_guard<std::mutex> guard(m_seekMtx);

                if (senderKey != m_seekSender)
                {
                    m_seekSender = senderKey;
                    m_seekWorks = -1;
                    m_seekCheck.pending = false;
                }
            }
            SeekCheck check;
            {
                const std::lock_guard<std::mutex> guard(m_seekMtx);
                check = m_seekCheck;
            }
            if (check.pending && progress)
            {
                const int64_t at = int64_t{ position } * 1000;
                const bool distant = std::abs(check.targetMs - check.fromMs) >= 4000;   // a small move can't be told apart
                const bool arrived = distant && std::abs(at - check.targetMs) < 4000;
                const bool late = std::chrono::steady_clock::now() - check.sent > 3s;

                if (arrived || late || !distant)
                {
                    {
                        const std::lock_guard<std::mutex> guard(m_seekMtx);
                        m_seekCheck.pending = false;
                    }
                    if (arrived)
                    {
                        m_seekWorks = 1;
                        spdlog::info("receiver {}: the sender takes seeking", m_id);
                        MarkStatusDirty();
                    }
                    else if (distant)
                    {
                        m_seekWorks = 0;
                        spdlog::info("receiver {}: the sender ignored a seek: 15 s skips from now on", m_id);
                        SkipBy(check.targetMs - at);
                        MarkStatusDirty();
                    }
                }
            }

            // "OBS fader sets the AirPlay volume": the user moved the fader of an OBS source of this receiver
            float fader = 0.f;

            const auto now = std::chrono::steady_clock::now();

            if (m_ring->TakeFader(m_faderSeq, fader) && m_faderToSender && server && Receiving(5s))
            {
                const double db = fader <= 0.f ? -144.0 : 20.0 * std::log10(static_cast<double>(fader));
                const double senderDb = db < -30.0 ? -144.0 : std::min(db, 0.0);
                // while the fader is dragged, steps start from what we sent last (not from a volume the sender
                // may echo late), so the phone's slider only moves the fader's way
                const bool dragging = now < m_faderHoldUntil;
                const bool sent = server->SendAirPlay2Volume(senderDb, dragging ? m_faderDb : std::numeric_limits<double>::quiet_NaN());

                // the sender moves its slider but doesn't send the volume back (as with a HomePod, the receiver
                // applies it itself): set it here too, so the speakers (and the OBS follow) get it
                if (sent)
                {
                    m_faderDb = senderDb;
                    m_faderMilliDb = SetVolume(senderDb);
                    m_faderHoldUntil = now + 1500ms;
                }
                spdlog::info("receiver {}: OBS fader {:.1f} dB -> sender volume {:.1f} dB ({})", m_id, db, senderDb, sent ? "sent" : "not sent: AirPlay 2 senders only");
            }
            // for a moment after a fader move, the fader's volume wins over late volume messages from the sender
            else if (now < m_faderHoldUntil && SenderVolume() != m_faderMilliDb)
            {
                VariantValue::Key("Volume").Set(m_engineConfig, m_faderMilliDb);
            }
            return identityChanged;
        }

        json Meters()
        {
            return {
                { "receiver", m_id },
                { "speakers", m_speakerPeak.exchange(0.f) },
                { "obs", m_feed->TakePeak() },
                { "obsReaders", m_ring->Readers() },
            };
        }

        bool TakeStatusDirty() noexcept { return m_statusDirty.exchange(false); }
        void MarkStatusDirty() noexcept { m_statusDirty = true; }

        // the track (title, artist, album) and whether audio is arriving, for sharing
        DmapInfo Track()
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            return m_track;
        }

        bool IsReceiving() const noexcept { return Receiving(1500ms); }

        void RequestShow() noexcept
        {
            if (m_nowPlaying)
            {
                m_nowPlaying->RequestShow();
            }
        }

        json Status()
        {
            std::string info;
            std::string sender;
            int duration = 0, position = 0;
            bool progressOk = false;

            if (auto server = Server())
            {
                info = server->GetConnectionInfo();
                sender = server->GetSenderDetails();
                std::string client;
                progressOk = server->GetProgress(duration, position, client) && duration > 0 && Receiving(1500ms);
            }
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            return {
                { "receiver", m_id },
                { "name", Name() },
                { "running", m_serverUp.load() },
                { "receiving", Receiving(1500ms) },
                { "connection", info },
                { "sender", sender },
                { "senderAddress", m_dacp.remoteIP },
                { "track", m_track.track },
                { "artist", m_track.artist },
                { "album", m_track.album },
                { "hasArtwork", !m_artwork.empty() },
                { "artworkVersion", m_artworkVersion },
                { "airplay2", m_dacp.airPlay2 },
                { "canControl", m_dacp.airPlay2 || m_dacp.id != 0 },
                { "seek", m_seekWorks < 0 ? "unknown" : m_seekWorks ? "yes" : "no" },
                { "positionMs", progressOk ? int64_t{ position } * 1000 : -1 },
                { "durationMs", progressOk ? int64_t{ duration } * 1000 : 0 },
                { "senderVolumeDb", static_cast<double>(SenderVolume()) / 1000.0 },
                { "port", VariantValue::Key("RaopPort").TryGet<int>(m_engineConfig).value_or(0) },
                { "error", m_serverUp ? std::string() : LastError() },
            };
        }

        // receiving now or in the last 30 s (a pause between songs), or an OBS with its source is live
        bool InUse() { return Receiving(30s) || m_ring->ObsLive(); }

        json Health()
        {
            const std::string name = Name();
            return { { "id", "receiver:" + m_id }, { "label", "AirPlay receiver \"" + name + "\"" }, { "ok", m_serverUp.load() },
                { "detail", m_serverUp ? "Advertised" : LastError() } };
        }

        json Artwork()
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            return json{ { "version", m_artworkVersion }, { "type", m_artworkType }, { "data", Base64(m_artwork) } };
        }

        bool Remote(const std::string& cmd)
        {
            auto server = Server();

            if (!server)
            {
                return false;
            }
            DacpID dacp;
            {
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                dacp = m_dacp;
            }
            return dacp.airPlay2 ? server->SendAirPlay2Command(cmd) : (dacp.id != 0 && RaopServer::SendDacpCommand(dacp, cmd) == 0);
        }

        // the mini player's seek bar. AirPlay 1: DACP playingtime. AirPlay 2: MediaRemote "seek to position" (24),
        // which not every sender takes: if the position doesn't get there, 15 s skips (12, 13) instead from then on
        bool Seek(int64_t ms)
        {
            auto server = Server();
            int duration = 0, position = 0;
            std::string client;

            if (!server || !server->GetProgress(duration, position, client))
            {
                return false;
            }
            ms = std::clamp<int64_t>(ms, 0, std::max(0, duration) * 1000LL);
            DacpID dacp;
            {
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                dacp = m_dacp;
            }
            if (!dacp.airPlay2)
            {
                return dacp.id != 0 && RaopServer::SendDacpCommand(dacp, "setproperty?dacp.playingtime=" + std::to_string(ms)) == 0;
            }
            if (m_seekWorks == 0)
            {
                return SkipBy(ms - int64_t{ position } * 1000);
            }
            const bool sent = server->SendAirPlay2Command("seek:" + std::to_string(ms));

            if (sent && m_seekWorks < 0)
            {
                const std::lock_guard<std::mutex> guard(m_seekMtx);
                m_seekCheck = { true, ms, int64_t{ position } * 1000, std::chrono::steady_clock::now() };
            }
            return sent;
        }

        // 15 s steps (AirPlay 2: MediaRemote skips; AirPlay 1: a playingtime)
        bool Skip(int direction)
        {
            DacpID dacp;
            {
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                dacp = m_dacp;
            }
            auto server = Server();

            if (!server)
            {
                return false;
            }
            if (dacp.airPlay2)
            {
                return server->SendAirPlay2Command(direction < 0 ? "skipbackward" : "skipforward");
            }
            int duration = 0, position = 0;
            std::string client;
            return server->GetProgress(duration, position, client) && Seek((int64_t{ position } + 15 * direction) * 1000);
        }

        bool SkipBy(int64_t deltaMs)
        {
            const int steps = static_cast<int>(std::min<int64_t>(20, (std::abs(deltaMs) + 7500) / 15000));
            bool ok = true;

            for (int i = 0; i < steps && ok; i++)
            {
                ok = Skip(deltaMs < 0 ? -1 : 1);

                if (i + 1 < steps)
                {
                    std::this_thread::sleep_for(60ms);
                }
            }
            return ok;
        }

        // the mini player's volume: the sender's slider moves too (AirPlay 2: event channel; AirPlay 1: DACP)
        int64_t SetSenderVolume(double db)
        {
            const int64_t milliDb = SetVolume(db);
            const double airplayDb = milliDb / 1000.0;
            DacpID dacp;
            {
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                dacp = m_dacp;
            }
            if (auto server = Server())
            {
                if (dacp.airPlay2)
                {
                    server->SendAirPlay2Volume(airplayDb);
                }
                else if (dacp.id != 0)
                {
                    char cmd[96];
                    snprintf(cmd, sizeof(cmd), "setproperty?dmcp.device-volume=%.6f", airplayDb);
                    RaopServer::SendDacpCommand(dacp, cmd);
                }
            }
            return milliDb;
        }

        // the speakers' level from the tray (dB, -30..0; below -30 = mute), as if the sender had set it
        int64_t SetVolume(double db)
        {
            const int64_t milliDb = db <= -30.0 ? -144000 : std::llround(std::clamp(db, -30.0, 0.0) * 1000.0);
            VariantValue::Key("Volume").Set(m_engineConfig, milliDb);
            return milliDb;
        }

        void Chime() { m_feed->PlayChime(); }

        // IPcmTap: engine threads
        void OnPcm(const float* samples, size_t frames, uint32_t sampleRate, uint16_t channels, int64_t dueNs) noexcept override
        {
            const int64_t volume = SenderVolume();
            m_feed->SetSenderVolume(volume);
            m_feed->Process(samples, frames, sampleRate, channels, dueNs);

            // the speakers' meter: what they play (after the sender's volume, if they follow it)
            float peak = 0.f;

            for (size_t i = 0; i < frames * channels; ++i)
            {
                peak = std::max(peak, std::fabs(samples[i]));
            }
            peak *= SpeakerGain(volume, ObsFeed::SenderVolumeToGain(volume));
            float prev = m_speakerPeak.load();
            while (peak > prev && !m_speakerPeak.compare_exchange_weak(prev, peak))
            {
            }
            if (peak > 0.f)
            {
                m_lastAudio = std::chrono::steady_clock::now().time_since_epoch().count();
            }
        }

        void OnFlush() noexcept override
        {
            m_feed->Flush();
        }

        float SpeakerGain(int64_t milliDb, float engineGain) noexcept override
        {
            if (m_speakersOff)
            {
                return 0.f;
            }
            return m_speakersFollowVolume ? engineGain : 1.f;
        }

        // IRaopEvents: engine threads
        void OnCreateRaopService(bool success) noexcept override
        {
            m_serverUp = success;
            m_statusDirty = true;
            spdlog::info("airplay[{}]: receiver {}", m_id, success ? "advertised" : "failed to start");
        }

        void OnSetCurrentDacpID(DacpID&& dacpID) noexcept override
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            m_dacp = std::move(dacpID);
            m_ring->SetSender(m_dacp.remoteIP);
            m_statusDirty = true;
        }

        void OnSetCurrentDmapInfo(DmapInfo&& dmapInfo) noexcept override
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            const bool newSong = !m_track.track.empty() && (dmapInfo.track != m_track.track || dmapInfo.artist != m_track.artist);
            m_track = std::move(dmapInfo);
            m_nowPlaying->SetTrack(m_track.track, m_track.artist, m_track.album);

            // the cover shown is the last song's, unless it came just before this title: gone in a second if none comes
            if (newSong && !m_artwork.empty())
            {
                const auto now = std::chrono::steady_clock::now();

                if (now - m_artworkAt < 3s)
                {
                    m_artworkAlbum = m_track.album;
                }
                else
                {
                    m_artworkDropAt = now + 1s;
                }
            }
            m_statusDirty = true;
        }

        void OnSetCurrentImage(const char* data, size_t dataLen, std::string&& imageType) noexcept override
        {
            try
            {
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                m_artwork.assign(reinterpret_cast<const uint8_t*>(data), reinterpret_cast<const uint8_t*>(data) + dataLen);
                m_artworkType = std::move(imageType);
                ++m_artworkVersion;
                m_artworkAt = std::chrono::steady_clock::now();
                m_artworkAlbum = m_track.album;
                m_artworkDropAt = {};
                m_nowPlaying->SetArt(m_artwork.data(), m_artwork.size(), m_artworkType);
                m_statusDirty = true;
            }
            catch (...)
            {
            }
        }

    private:
        // a new song without a cover of its own (some apps send none): the last song's goes, except within an album
        // (a sender may not send the same picture again)
        void DropOldCover()
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);

            if (m_artworkDropAt == std::chrono::steady_clock::time_point{} || std::chrono::steady_clock::now() < m_artworkDropAt)
            {
                return;
            }
            m_artworkDropAt = {};

            if (m_artwork.empty() || (!m_track.album.empty() && m_track.album == m_artworkAlbum))
            {
                return;
            }
            m_artwork.clear();
            m_artworkType.clear();
            ++m_artworkVersion;
            m_nowPlaying->SetArt(nullptr, 0, "");
            m_statusDirty = true;
        }

        void ClearSender()
        {
            spdlog::info("airplay[{}]: sender disconnected, clearing the song", m_id);
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            m_track = {};
            m_artworkDropAt = {};
            m_artwork.clear();
            m_artworkType.clear();
            ++m_artworkVersion;
            m_dacp = {};
            m_ring->SetSender("");
            m_nowPlaying->SetTrack("", "", "");
            m_nowPlaying->SetArt(nullptr, 0, "");
            m_lastAudio = 0;
            m_statusDirty = true;
        }

        bool Receiving(std::chrono::steady_clock::duration within) const noexcept
        {
            const int64_t last = m_lastAudio;
            return last != 0 && std::chrono::steady_clock::now().time_since_epoch().count() - last <
                std::chrono::duration_cast<std::chrono::steady_clock::duration>(within).count();
        }

        std::string LastError() const
        {
            const std::lock_guard<std::mutex> guard(m_serverMtx);
            return m_lastError;
        }

        int64_t SenderVolume() const noexcept
        {
            try
            {
                return VariantValue::Key("Volume").TryGet<int64_t>(m_engineConfig).value_or(0);
            }
            catch (...)
            {
                return 0;
            }
        }

        std::shared_ptr<RaopServer> Server()
        {
            const std::lock_guard<std::mutex> guard(m_serverMtx);
            return m_server;
        }

        void ApplyReceiver()
        {
            const json r = Entry();
            auto& c = m_engineConfig;

            VariantValue::Key("APname").Set(c, r.value("name", DefaultSpeakerName()));
            const std::string password = r.value("password", "");
            VariantValue::Key("HasPassword").Set(c, !password.empty());
            VariantValue::Key("Password").Set(c, password);
            VariantValue::Key("EnableAirPlay2").Set(c, r.value("airplay2", true));
            VariantValue::Key("EnableAirPlay1").Set(c, r.value("airplay1", true));
            VariantValue::Key("ForceNativeDnsSD").Set(c, true);
            VariantValue::Key("Model").Set(c, ModelFor(r.value("appearAs", std::string("speaker"))));
            VariantValue::Key("NoMediaControl").Set(c, false);

            if (!VariantValue::Key("Volume").Has(c))
            {
                VariantValue::Key("Volume").Set(c, int64_t{ 0 });
            }
            if (!VariantValue::Key("HWaddress").Has(c))
            {
                std::random_device rd;
                auto blob = MakeShared<BlobStream>();
                uint8_t b = 0;
                blob->Write(&b, 1, nullptr);

                while (blob->GetSize() != 6)
                {
                    b = static_cast<uint8_t>(rd() & 0xff);
                    blob->Write(&b, 1, nullptr);
                }
                VariantValue::Key("HWaddress").Set(c, blob);
                spdlog::info("airplay[{}]: created a new speaker identity", m_id);
            }
        }

        void ApplySpeakers()
        {
            const json s = Entry().value("speakers", json::object());
            const std::string device = s.value("device", "default");
            m_speakersOff = device == "off";
            m_speakersFollowVolume = s.value("followVolume", true);

            // latency presets of SonoraPlay: { StartFill, LowLevelRTP, LevelOffsetRTP, device buffer }
            const std::string latency = s.value("latency", "balanced");
            int startFill = 250, lowLevel = 24, levelOffset = 12, bufferMs = 20;

            if (latency == "minimal")
            {
                startFill = 100, lowLevel = 16, levelOffset = 8, bufferMs = 10;
            }
            else if (latency == "stable")
            {
                startFill = 700, lowLevel = 64, levelOffset = 32, bufferMs = 40;
            }
            auto& c = m_engineConfig;
            VariantValue::Key("AudioDevice").Set(c, m_speakersOff ? std::string("default") : device);
            VariantValue::Key("StartFill").Set(c, startFill);
            VariantValue::Key("LowLevelRTP").Set(c, lowLevel);
            VariantValue::Key("LevelOffsetRTP").Set(c, levelOffset);
            // the output options of this receiver (Tap::OutputOptionsFor)
            VariantValue::Key("OutputBufferMs").Set(c, bufferMs);
            VariantValue::Key("OutputExclusive").Set(c, s.value("exclusive", false));
        }

        void ApplyObs()
        {
            const json o = Entry().value("obs", json::object());
            ObsFeed::Options options;
            options.enabled = o.value("enabled", true);
            options.paused = o.value("paused", false);
            // following the sender's volume is the OBS source's own option (it moves the source's fader)
            options.followVolume = false;
            options.followMute = o.value("followMute", true);
            m_faderToSender = o.value("faderToSender", false);
            options.limiter = o.value("limiter", true);
            options.lowLatency = o.value("timing", "speakers") == "low-latency";
            options.gainDb = std::clamp(o.value("gainDb", -6.0f), -30.f, 6.f);
            m_feed->SetOptions(options);
        }

        void LoadIdentity()
        {
            const std::string text = Entry().value("identity", std::string());

            if (text.empty())
            {
                return;
            }
            auto stream = MakeShared<BlobStream>(text.size(), text.data());
            auto loaded = MakeShared<ValueCollection>();

            if (FromJson(loaded, stream))
            {
                for (const char* key : IdentityKeys)
                {
                    const VariantValue::Key k(key);

                    if (loaded->Has(k))
                    {
                        m_engineConfig->Set(k, loaded->Get(k));
                    }
                }
            }
        }

        void RestartServer()
        {
            std::shared_ptr<RaopServer> server;
            {
                const std::lock_guard<std::mutex> guard(m_serverMtx);
                server.swap(m_server);
            }
            server.reset();   // unpublishes it and ends its sessions
            m_serverUp = false;
            m_statusDirty = true;

            const json r = Entry();

            const bool password = !r.value("password", std::string()).empty();   // the engine has it with AirPlay 1 only

            if (!r.value("airplay1", true) && (password || !r.value("airplay2", true)))
            {
                const std::lock_guard<std::mutex> guard(m_serverMtx);
                m_lastError = r.value("airplay2", true) ? "A password needs AirPlay 1, which is switched off"
                    : "AirPlay 1 and 2 are both switched off";
                spdlog::info("airplay[{}]: receiver off: {}", m_id, m_lastError);
                return;
            }
            try
            {
                ApplyReceiver();
                server = std::make_shared<RaopServer>(m_engineConfig, m_context.dnsSD, this);
                const std::lock_guard<std::mutex> guard(m_serverMtx);
                m_lastError.clear();
                m_server = std::move(server);
            }
            catch (const std::exception& e)
            {
                const std::lock_guard<std::mutex> guard(m_serverMtx);
                m_lastError = e.what();
                spdlog::error("airplay[{}]: can't start the receiver: {}", m_id, e.what());
            }
        }

        static inline std::atomic<int64_t> s_nextTapId{ 0 };

        core::ModuleContext& m_context;
        const std::string m_id;
        const int64_t m_tapId;

        mutable std::mutex m_entryMtx;
        json m_entry;

        std::shared_ptr<core::AudioRingWriter> m_ring;
        std::unique_ptr<ObsFeed> m_feed;
        std::unique_ptr<core::NowPlayingWriter> m_nowPlaying;
        SharedPtr<IValueCollection> m_engineConfig;
        std::shared_ptr<Tap::IPcmTap> m_tapHolder;

        mutable std::mutex m_serverMtx;
        std::shared_ptr<RaopServer> m_server;
        std::string m_lastError;
        std::atomic_bool m_serverUp{ false };
        std::atomic_bool m_restart{ false };

        std::atomic_bool m_speakersOff{ false };
        std::atomic_bool m_speakersFollowVolume{ true };
        std::atomic_bool m_faderToSender{ false };
        // seeking (AirPlay 2): -1 not known yet, 0 the sender ignores it (skips instead), 1 it works
        std::atomic_int m_seekWorks{ -1 };
        struct SeekCheck { bool pending = false; int64_t targetMs = 0, fromMs = 0; std::chrono::steady_clock::time_point sent{}; };
        std::mutex m_seekMtx;   // the next two
        SeekCheck m_seekCheck;
        std::string m_seekSender;
        uint32_t m_faderSeq = 0;   // worker thread (Tick), as the next three
        double m_faderDb = 0.0;
        int64_t m_faderMilliDb = 0;
        std::chrono::steady_clock::time_point m_faderHoldUntil{};
        std::atomic<float> m_speakerPeak{ 0.f };
        std::atomic<int64_t> m_lastAudio{ 0 };
        bool m_hadSession = false;   // Tick thread
        std::chrono::steady_clock::time_point m_lastSession;

        std::mutex m_stateMtx;
        DacpID m_dacp;
        DmapInfo m_track;
        std::vector<uint8_t> m_artwork;
        std::string m_artworkType;
        int m_artworkVersion = 0;
        std::string m_artworkAlbum;   // the album the cover came for
        std::chrono::steady_clock::time_point m_artworkAt{}, m_artworkDropAt{};
        std::atomic_bool m_statusDirty{ true };
    };

    class ReceiverModule final : public core::IFeatureModule
    {
    public:
        std::string Id() const override { return "airplay"; }

        void Configure(core::ModuleContext& context) override
        {
            m_context = &context;
            context.settings.RegisterDefaults("share", ShareDefaults());
            context.settings.Subscribe([this](const std::string& section, const json& value) {
                if (section == "share")
                {
                    ApplyShare(value);
                }
            });
            RegisterRpc(context.rpc);
        }

        void Start() override
        {
            json list = LoadList();
            {
                const std::lock_guard<std::mutex> guard(m_mtx);

                for (auto& entry : list)
                {
                    m_receivers.push_back(std::make_shared<Receiver>(*m_context, entry));
                }
                for (auto& r : m_receivers)
                {
                    r->Start();
                }
            }
            SaveList();
            PublishDirectory();

            // song sharing: links (online lookup) and the local song API for chat bots
            m_links = std::make_unique<LinkResolver>();
            m_links->onResolved = [this] {
                for (auto& r : Receivers())
                {
                    r->MarkStatusDirty();
                }
            };
            m_songs = std::make_unique<SongServer>(
                [this](const std::string& receiver) { return SongFor(receiver, true); },
                [this] {
                    json list = json::array();
                    for (auto& r : Receivers())
                    {
                        list.push_back({ { "id", r->Id() }, { "name", r->Name() }, { "playing", r->IsReceiving() } });
                    }
                    return list;
                });
            ApplyShare(m_context->settings.Get("share"));

            m_stop = false;
            m_worker = std::thread([this] { WorkerLoop(); });
        }

        void Stop() noexcept override
        {
            {
                const std::lock_guard<std::mutex> guard(m_workerMtx);
                m_stop = true;
            }
            m_cv.notify_all();

            if (m_worker.joinable())
            {
                m_worker.join();
            }
            m_songs.reset();
            m_links.reset();
            std::vector<std::shared_ptr<Receiver>> receivers;
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                receivers.swap(m_receivers);
            }
            for (auto& r : receivers)
            {
                r->Stop();
            }
        }

        bool Busy() override
        {
            for (auto& r : Receivers())
            {
                if (r->InUse())
                {
                    return true;
                }
            }
            return false;
        }

        json Status() override
        {
            json list = json::array();

            for (auto& r : Receivers())
            {
                list.push_back(StatusOf(*r));
            }
            return { { "receivers", list } };
        }

        json Health() override
        {
            json list = json::array();
            const auto networks = core::ConnectedNetworks();
            bool anyPublic = false;
            std::string publicName;

            for (auto& n : networks)
            {
                if (n.isPublic)
                {
                    anyPublic = true;
                    publicName = n.name;
                }
            }
            list.push_back({ { "id", "network" }, { "label", "Network" }, { "ok", !anyPublic && !networks.empty() },
                { "detail", networks.empty() ? "Not connected" :
                    anyPublic ? "\"" + publicName + "\" is Public: AirPlay is hidden" : "Private network" } });

            for (auto& r : Receivers())
            {
                list.push_back(r->Health());
            }
            if (m_songs)
            {
                const json h = m_songs->Health();

                for (const char* kind : { "http", "udp" })
                {
                    const json& k = h[kind];

                    if (!k.value("enabled", false))
                    {
                        continue;
                    }
                    const bool ok = k.value("listening", false);
                    const std::string name = std::string(kind) == "http" ? "HTTP" : "UDP";
                    list.push_back({ { "id", std::string("song-") + kind }, { "label", "Song API (" + name + ")" }, { "ok", ok },
                        { "detail", ok ? "Port " + std::to_string(k.value("port", 0)) + ", from " + h.value("reachableFrom", "")
                                       : k.value("error", std::string("not listening")) } });
                }
            }
            return list;
        }

    private:
        std::vector<std::shared_ptr<Receiver>> Receivers()
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            return m_receivers;
        }

        void ApplyShare(const json& share)
        {
            {
                const std::lock_guard<std::mutex> guard(m_shareMtx);
                m_share = share;
            }
            if (m_links)
            {
                m_links->SetEnabled(share.value("lookup", true), share.value("country", ""));
            }
            if (m_songs)
            {
                m_songs->Configure(share);
            }
            for (auto& r : Receivers())
            {
                r->MarkStatusDirty();
            }
        }

        json Share()
        {
            const std::lock_guard<std::mutex> guard(m_shareMtx);
            return m_share;
        }

        // what the song API returns for a receiver (flat keys, so Streamer.bot's "Parse result as JSON" gets
        // %song.title%, %song.artist%, %song.link%, ...)
        json Song(Receiver& r)
        {
            const DmapInfo track = r.Track();
            const json found = m_links ? m_links->Get(track.track, track.artist, track.album) : json{ { "lookup", "off" }, { "link", "" } };
            json song = {
                { "receiver", r.Name() },
                { "receiverId", r.Id() },
                { "playing", r.IsReceiving() },
                { "title", track.track },
                { "artist", track.artist },
                { "album", track.album },
                { "lookup", found.value("lookup", "off") },
                { "link", found.value("link", "") },
            };
            const json share = Share();
            song["text"] = track.track.empty() ? share.value("notPlayingText", "")
                : FormatSong(song["link"].get<std::string>().empty() ? share.value("chatTextNoLink", "") : share.value("chatText", ""), song);
            return song;
        }

        // by id or by name (any case); empty: the one that plays, else one with a song (paused), else the first; null if there's no such receiver
        // asked: a chat bot asked (the song API), so overlays set to show on !song do
        json SongFor(const std::string& receiver, bool asked = false)
        {
            const auto lower = [](std::string v) {
                std::transform(v.begin(), v.end(), v.begin(), [](unsigned char c) { return static_cast<char>(std::tolower(c)); });
                return v;
            };
            const auto all = Receivers();
            std::string wanted = receiver;

            if (wanted.empty())
            {
                auto pick = std::find_if(all.begin(), all.end(), [](auto& r) { return r->IsReceiving(); });

                if (pick == all.end())
                {
                    pick = std::find_if(all.begin(), all.end(), [](auto& r) { return !r->Track().track.empty(); });
                }
                if (pick == all.end())
                {
                    pick = all.begin();
                }
                if (pick != all.end())
                {
                    wanted = (*pick)->Id();
                }
            }
            for (auto& r : all)
            {
                if (r->Id() == wanted || lower(r->Name()) == lower(wanted))
                {
                    if (asked)
                    {
                        r->RequestShow();
                    }
                    return Song(*r);
                }
            }
            return nullptr;
        }

        json StatusOf(Receiver& r)
        {
            json status = r.Status();
            const json song = Song(r);
            status["share"] = { { "lookup", song["lookup"] }, { "link", song["link"] }, { "text", song["text"] } };
            return status;
        }

        // Streamer.bot's UDP server gets each new track once, when its link is found (or after 5 s without)
        void AnnounceTracks()
        {
            const json announce = Share().value("announce", json::object());

            if (!announce.value("enabled", false))
            {
                return;
            }
            const auto now = std::chrono::steady_clock::now();

            for (auto& r : Receivers())
            {
                const DmapInfo track = r->Track();
                const std::string key = track.track + "\n" + track.artist;
                auto& state = m_announced[r->Id()];

                if (track.track.empty() || !r->IsReceiving())
                {
                    continue;
                }
                if (key != state.key)
                {
                    state.key = key;
                    state.since = now;
                    state.sent = false;
                }
                if (state.sent)
                {
                    continue;
                }
                const json song = Song(*r);

                if (song.value("lookup", "") == "pending" && now - state.since < 5s)
                {
                    continue;
                }
                SongServer::Announce(announce, song);
                state.sent = true;
            }
        }

        // the receiver named by params["receiver"] (an id), or the first one
        std::shared_ptr<Receiver> Find(const json& params)
        {
            const std::string id = params.is_object() ? params.value("receiver", std::string()) : std::string();
            const std::lock_guard<std::mutex> guard(m_mtx);

            if (id.empty())
            {
                return m_receivers.empty() ? nullptr : m_receivers.front();
            }
            for (auto& r : m_receivers)
            {
                if (r->Id() == id)
                {
                    return r;
                }
            }
            throw core::RpcError(-32602, "unknown receiver: " + id);
        }

        // an entry in the shape of the defaults, with an id (and identity, if it has one)
        static json Conform(const json& value, const std::string& id)
        {
            json entry = core::Settings::Conform(ReceiverDefaults(), value.is_object() ? value : json::object());
            entry["id"] = id;
            entry["identity"] = value.is_object() && value.contains("identity") && value["identity"].is_string()
                ? value["identity"].get<std::string>() : std::string();
            entry["name"] = Trim(entry.value("name", std::string()));

            // the icons iOS shows (an "imac" etc. of 0.1.3/0.1.4 becomes the speaker)
            const std::string appearAs = entry.value("appearAs", std::string());

            if (appearAs != "homepod" && appearAs != "homepodmini")
            {
                entry["appearAs"] = "speaker";
            }

            if (entry["name"].get<std::string>().empty())
            {
                entry["name"] = DefaultSpeakerName();
            }
            return entry;
        }

        // the receivers from the settings; the single receiver of 0.1.x moves over as the first one
        json LoadList()
        {
            auto& settings = m_context->settings;
            const json stored = settings.Get("receivers");
            json list = json::array();
            std::set<std::string> ids;

            if (stored.is_object() && stored.contains("list") && stored["list"].is_array())
            {
                for (auto& item : stored["list"])
                {
                    std::string id = item.is_object() ? item.value("id", std::string()) : std::string();

                    if (!IsValidId(id) || ids.count(id))
                    {
                        id = NewId();
                    }
                    if (list.size() < MaxReceivers)
                    {
                        ids.insert(id);
                        list.push_back(Conform(item, id));
                    }
                }
            }
            if (list.empty())
            {
                // 0.1.x: sections "receiver", "speakers", "obs" and the identity text "airplayIdentity"
                json old = settings.Get("receiver");
                old["speakers"] = settings.Get("speakers");
                old["obs"] = settings.Get("obs");
                const json identity = settings.Get("airplayIdentity");

                if (identity.is_string())
                {
                    old["identity"] = identity.get<std::string>();
                }
                list.push_back(Conform(old, NewId()));
                spdlog::info("airplay: receiver \"{}\" set up from the earlier settings", list[0].value("name", ""));
            }
            for (const char* section : { "receiver", "speakers", "obs", "airplayIdentity" })
            {
                settings.Remove(section);
            }
            UniqueNames(list);
            return list;
        }

        // AirPlay names must differ (Bonjour would rename one of them on the network)
        static void UniqueNames(json& list)
        {
            std::set<std::string> seen;

            for (auto& entry : list)
            {
                const std::string base = entry.value("name", std::string());
                std::string name = base;

                for (int n = 2; seen.count(name); ++n)
                {
                    name = base + " " + std::to_string(n);
                }
                entry["name"] = name;
                seen.insert(name);
            }
        }

        void SaveList()
        {
            json list = json::array();

            for (auto& r : Receivers())
            {
                json entry = r->Entry();
                entry["identity"] = r->IdentityText();
                list.push_back(entry);
            }
            m_context->settings.SetRaw("receivers", { { "list", list } });
        }

        void PublishDirectory()
        {
            if (!m_context->feedDirectory)
            {
                return;
            }
            std::vector<std::pair<std::string, std::string>> list;

            for (auto& r : Receivers())
            {
                list.emplace_back(r->Id(), r->Name());
            }
            m_context->feedDirectory->Set(list);
        }

        json PublicList()
        {
            json list = json::array();

            for (auto& r : Receivers())
            {
                json entry = Public(r->Entry());
                const json status = r->Status();
                entry["running"] = status["running"];
                entry["receiving"] = status["receiving"];
                entry["sender"] = status["sender"];
                list.push_back(entry);
            }
            return list;
        }

        void ListChanged()
        {
            SaveList();
            PublishDirectory();
            m_context->rpc.Broadcast("receivers.changed", { { "receivers", PublicList() } });
        }

        void RegisterRpc(core::IRpcRegistry& rpc)
        {
            rpc.Register("receivers.list", [this](const json&) { return PublicList(); });
            rpc.Register("receivers.get", [this](const json& params) { return Public(Find(params)->Entry()); });

            rpc.Register("receivers.set", [this](const json& params) {
                auto receiver = Find(params);

                if (!params.contains("values") || !params["values"].is_object())
                {
                    throw core::RpcError(-32602, "receivers.set needs values");
                }
                json values = params["values"];
                values.erase("id");
                values.erase("identity");

                if (values.contains("password") && values.contains("keepPassword"))
                {
                    values.erase("password");
                }
                json merged = receiver->Entry();
                merged.merge_patch(values);
                json entry = Conform(merged, receiver->Id());
                entry["identity"] = receiver->Entry().value("identity", std::string());

                // the name must differ from the other receivers'
                const std::string name = entry.value("name", std::string());

                for (auto& other : Receivers())
                {
                    if (other != receiver && other->Name() == name)
                    {
                        throw core::RpcError(-32602, "Another receiver is already called \"" + name + "\"");
                    }
                }
                receiver->Apply(entry);
                ListChanged();
                return Public(receiver->Entry());
            });

            rpc.Register("receivers.add", [this](const json& params) {
                std::shared_ptr<Receiver> receiver;
                {
                    const std::lock_guard<std::mutex> guard(m_mtx);

                    if (m_receivers.size() >= MaxReceivers)
                    {
                        throw core::RpcError(-32602, "Tapline has " + std::to_string(MaxReceivers) + " receivers already");
                    }
                    std::set<std::string> names;
                    std::set<std::string> ids;

                    for (auto& r : m_receivers)
                    {
                        names.insert(r->Name());
                        ids.insert(r->Id());
                    }
                    std::string base = Trim(params.value("name", std::string()));

                    if (base.empty())
                    {
                        base = DefaultSpeakerName();
                    }
                    std::string name = base;

                    for (int n = 2; names.count(name); ++n)
                    {
                        name = base + " " + std::to_string(n);
                    }
                    std::string id = NewId();

                    while (ids.count(id))
                    {
                        id = NewId();
                    }
                    json entry = Conform({ { "name", name } }, id);
                    receiver = std::make_shared<Receiver>(*m_context, entry);
                    m_receivers.push_back(receiver);
                }
                receiver->Start();
                spdlog::info("airplay: receiver \"{}\" added", receiver->Name());
                ListChanged();
                return Public(receiver->Entry());
            });

            rpc.Register("receivers.remove", [this](const json& params) {
                auto receiver = Find(params);
                {
                    const std::lock_guard<std::mutex> guard(m_mtx);

                    if (m_receivers.size() <= 1)
                    {
                        throw core::RpcError(-32602, "Tapline needs at least one receiver");
                    }
                    m_receivers.erase(std::remove(m_receivers.begin(), m_receivers.end(), receiver), m_receivers.end());
                }
                // the worker may hold it for a moment: it stops when the last reference goes
                receiver->Stop();
                spdlog::info("airplay: receiver \"{}\" removed", receiver->Name());
                ListChanged();
                return json{ { "ok", true } };
            });

            rpc.Register("airplay.status", [this](const json& params) { return StatusOf(*Find(params)); });
            rpc.Register("share.song", [this](const json& params) { return Song(*Find(params)); });

            // console runs only: pretend the sender sent this track (tests of the share path without an iPhone)
            if (m_context->console)
            {
                rpc.Register("airplay.testTrack", [this](const json& params) {
                    auto r = Find(params);
                    if (params.value("cover", false))
                    {
                        r->OnSetCurrentImage("test", 4, "JPEG");
                    }
                    r->OnSetCurrentDmapInfo(DmapInfo{ params.value("album", ""), params.value("title", ""), params.value("artist", "") });
                    return Song(*r);
                });
            }
            // the links of any track (a check of the online lookup): "pending" first, then the result
            rpc.Register("share.lookup", [this](const json& params) {
                return m_links ? m_links->Get(params.value("title", ""), params.value("artist", ""), params.value("album", "")) : json();
            });
            rpc.Register("share.testAnnounce", [this](const json& params) {
                json announce = Share().value("announce", json::object());
                announce["enabled"] = true;
                SongServer::Announce(announce, Song(*Find(params)));
                return json{ { "ok", true } };
            });
            rpc.Register("airplay.artwork", [this](const json& params) { return Find(params)->Artwork(); });

            rpc.Register("airplay.remote", [this](const json& params) {
                const std::string cmd = params.value("command", "");
                static const std::set<std::string> allowed{ "playpause", "play", "pause", "stop", "nextitem", "previtem", "volumeup", "volumedown" };
                auto r = Find(params);

                if (cmd == "seek")
                {
                    return json{ { "ok", r->Seek(params.value("positionMs", int64_t{ 0 })) } };
                }
                if (cmd == "skipforward" || cmd == "skipbackward")
                {
                    return json{ { "ok", r->Skip(cmd == "skipforward" ? 1 : -1) } };
                }
                if (!allowed.count(cmd))
                {
                    throw core::RpcError(-32602, "unknown command");
                }
                return json{ { "ok", r->Remote(cmd) } };
            });
            rpc.Register("airplay.setVolume", [this](const json& params) {
                // "sync": the sender's own slider follows (the mini player); else only Tapline's level (tray flyout)
                auto r = Find(params);
                const double db = params.value("db", 0.0);
                return json{ { "volumeDb", (params.value("sync", false) ? r->SetSenderVolume(db) : r->SetVolume(db)) / 1000.0 } };
            });
            rpc.Register("airplay.disconnect", [this](const json& params) {
                Find(params)->RequestRestart();
                Wake();
                return json{ { "ok", true } };
            });
            rpc.Register("airplay.restart", [this](const json& params) {
                Find(params)->RequestRestart();
                Wake();
                return json{ { "ok", true } };
            });
            rpc.Register("obs.testChime", [this](const json& params) {
                Find(params)->Chime();
                return json{ { "ok", true } };
            });
            rpc.Register("audio.devices", [](const json&) {
                json list = json::array({ { { "id", "default" }, { "name", "Windows default" } } });

                for (auto& [id, name] : Audio::ListDevices())
                {
                    list.push_back({ { "id", id }, { "name", name } });
                }
                list.push_back({ { "id", "off" }, { "name", "Off" } });
                return list;
            });
            rpc.Register("network.adapters", [](const json&) {
                json list = json::array();

                for (auto& a : core::ListAdapters())
                {
                    list.push_back({ { "index", a.ifIndex }, { "name", a.name }, { "ipv4", a.ipv4 } });
                }
                return list;
            });
        }

        void Wake()
        {
            m_cv.notify_all();
        }

        void WorkerLoop()
        {
            auto lastStatus = std::chrono::steady_clock::now();

            for (;;)
            {
                {
                    std::unique_lock<std::mutex> lock(m_workerMtx);
                    m_cv.wait_for(lock, 50ms, [this] { return m_stop; });

                    if (m_stop)
                    {
                        break;
                    }
                }
                const auto now = std::chrono::steady_clock::now();
                const bool statusTime = now - lastStatus >= 1s;
                bool identityChanged = false;

                if (statusTime)
                {
                    lastStatus = now;
                }
                if (m_context->feedDirectory)
                {
                    m_context->feedDirectory->Heartbeat();
                }
                for (auto& r : Receivers())
                {
                    identityChanged |= r->Tick();
                    m_context->rpc.Broadcast("meters", r->Meters());

                    if (r->TakeStatusDirty() || statusTime)
                    {
                        m_context->rpc.Broadcast("airplay.status", StatusOf(*r));
                    }
                }
                if (identityChanged)
                {
                    SaveList();
                }
                if (statusTime)
                {
                    AnnounceTracks();
                }
            }
        }

        core::ModuleContext* m_context = nullptr;

        std::mutex m_shareMtx;
        json m_share;
        std::unique_ptr<LinkResolver> m_links;
        std::unique_ptr<SongServer> m_songs;
        struct Announced
        {
            std::string key;
            std::chrono::steady_clock::time_point since;
            bool sent = false;
        };
        std::map<std::string, Announced> m_announced;   // worker thread only

        std::mutex m_mtx;
        std::vector<std::shared_ptr<Receiver>> m_receivers;

        std::mutex m_workerMtx;
        std::condition_variable m_cv;
        bool m_stop = false;
        std::thread m_worker;
    };

    std::unique_ptr<core::IFeatureModule> CreateReceiverModule()
    {
        return std::make_unique<ReceiverModule>();
    }
}
