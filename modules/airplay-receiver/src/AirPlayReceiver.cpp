#include "tapline/airplay/AirPlayReceiver.h"
#include "ObsFeed.h"

#include "tapline/core/Network.h"
#include "tapline/core/Paths.h"

#include "LayerCake.h"
#include "RaopServer.h"
#include "dnssd.h"
#include "audio/PlaySound.h"
#include "tap/PcmTap.h"

#include <spdlog/spdlog.h>
#include <windows.h>

#include <algorithm>
#include <atomic>
#include <cmath>
#include <set>
#include <chrono>
#include <condition_variable>
#include <fstream>
#include <mutex>
#include <random>
#include <thread>

using namespace std::chrono_literals;
using tapline::core::json;

namespace tapline::airplay
{
    namespace
    {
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
    }

    class ReceiverModule final
        : public core::IFeatureModule
        , public IRaopEvents
        , public Tap::IPcmTap
        , public std::enable_shared_from_this<ReceiverModule>
    {
    public:
        std::string Id() const override { return "airplay"; }

        void Configure(core::ModuleContext& context) override
        {
            m_context = &context;
            m_feed = std::make_unique<ObsFeed>(context.obsFeed);

            context.settings.RegisterDefaults("receiver", {
                { "name", DefaultSpeakerName() },
                { "airplay2", true },
                { "airplay1", true },
                { "password", "" },
                { "newSender", "takeover" },
                { "adapter", "" },
                { "appearAs", "speaker" },
            });
            context.settings.RegisterDefaults("speakers", {
                { "device", "default" },
                { "followVolume", true },
                { "offsetMs", 0 },
                { "exclusive", false },
                { "latency", "balanced" },
            });
            context.settings.RegisterDefaults("obs", {
                { "enabled", true },
                { "followVolume", false },
                { "gainDb", -6.0 },
                { "followMute", true },
                { "limiter", true },
                { "timing", "speakers" },
                { "paused", false },
            });

            context.settings.Subscribe([this](const std::string& section, const json&) {
                if (section == "receiver")
                {
                    RequestRestart();
                }
                else if (section == "speakers")
                {
                    ApplySpeakers();
                    RequestRestart();
                }
                else if (section == "obs")
                {
                    ApplyObs();
                }
            });
            RegisterRpc(context.rpc);
        }

        void Start() override
        {
            m_engineConfig = MakeShared<ValueCollection>();
            LoadIdentity();
            ApplyReceiver();
            ApplySpeakers();
            ApplyObs();

            m_tapHolder = std::shared_ptr<Tap::IPcmTap>(this, [](Tap::IPcmTap*) {});
            Tap::Install(m_tapHolder);

            m_stop = false;
            m_worker = std::thread([this] { WorkerLoop(); });
            RequestRestart();
        }

        void Stop() noexcept override
        {
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                m_stop = true;
            }
            m_cv.notify_all();

            if (m_worker.joinable())
            {
                m_worker.join();
            }
            Tap::Install(nullptr);
            SaveIdentity();
        }

        json Status() override
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            const auto now = std::chrono::steady_clock::now();
            const bool receiving = now - m_lastAudio < 1500ms && m_lastAudio.time_since_epoch().count() != 0;

            std::string info;
            std::string sender;

            if (auto server = Server())
            {
                info = server->GetConnectionInfo();
                sender = server->GetSenderDetails();
            }
            return {
                { "running", m_serverUp.load() },
                { "receiving", receiving },
                { "connection", info },
                { "sender", sender },
                { "senderAddress", m_dacp.remoteIP },
                { "track", m_track.track },
                { "artist", m_track.artist },
                { "album", m_track.album },
                { "hasArtwork", !m_artwork.empty() },
                { "senderVolumeDb", static_cast<double>(SenderVolume()) / 1000.0 },
                { "name", m_context->settings.Get("receiver").value("name", "") },
                { "port", VariantValue::Key("RaopPort").TryGet<int>(m_engineConfig).value_or(0) },
            };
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
            list.push_back({ { "id", "receiver" }, { "label", "AirPlay receiver" }, { "ok", m_serverUp.load() },
                { "detail", m_serverUp ? "Advertised as \"" + m_context->settings.Get("receiver").value("name", "") + "\"" : m_lastError } });
            return list;
        }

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
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                m_lastAudio = std::chrono::steady_clock::now();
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
            spdlog::info("airplay: receiver {}", success ? "advertised" : "failed to start");
        }

        void OnSetCurrentDacpID(DacpID&& dacpID) noexcept override
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            m_dacp = std::move(dacpID);

            if (m_context->obsFeed)
            {
                m_context->obsFeed->SetSender(m_dacp.remoteIP);
            }
        }

        void OnSetCurrentDmapInfo(DmapInfo&& dmapInfo) noexcept override
        {
            const std::lock_guard<std::mutex> guard(m_stateMtx);
            m_track = std::move(dmapInfo);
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
                m_statusDirty = true;
            }
            catch (...)
            {
            }
        }

    private:
        int64_t SenderVolume() const noexcept
        {
            try
            {
                return m_engineConfig ? VariantValue::Key("Volume").TryGet<int64_t>(m_engineConfig).value_or(0) : 0;
            }
            catch (...)
            {
                return 0;
            }
        }

        std::shared_ptr<RaopServer> Server()
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            return m_server;
        }

        void RegisterRpc(core::IRpcRegistry& rpc)
        {
            rpc.Register("airplay.status", [this](const json&) { return Status(); });
            rpc.Register("airplay.artwork", [this](const json&) {
                const std::lock_guard<std::mutex> guard(m_stateMtx);
                return json{ { "version", m_artworkVersion }, { "type", m_artworkType }, { "data", Base64(m_artwork) } };
            });
            rpc.Register("airplay.remote", [this](const json& params) {
                const std::string cmd = params.value("command", "");
                static const std::set<std::string> allowed{ "playpause", "play", "pause", "nextitem", "previtem", "volumeup", "volumedown" };

                if (!allowed.count(cmd))
                {
                    throw core::RpcError(-32602, "unknown command");
                }
                auto server = Server();
                bool ok = false;

                if (server)
                {
                    DacpID dacp;
                    {
                        const std::lock_guard<std::mutex> guard(m_stateMtx);
                        dacp = m_dacp;
                    }
                    ok = dacp.airPlay2 ? server->SendAirPlay2Command(cmd) : (dacp.id != 0 && RaopServer::SendDacpCommand(dacp, cmd) == 0);
                }
                return json{ { "ok", ok } };
            });
            rpc.Register("airplay.setVolume", [this](const json& params) {
                // the speakers' level from the tray (dB, -30..0; below -30 = mute), as if the sender had set it
                const double db = params.value("db", 0.0);
                const int64_t milliDb = db <= -30.0 ? -144000 : std::llround(std::clamp(db, -30.0, 0.0) * 1000.0);
                VariantValue::Key("Volume").Set(m_engineConfig, milliDb);
                return json{ { "volumeDb", milliDb / 1000.0 } };
            });
            rpc.Register("airplay.disconnect", [this](const json&) {
                RequestRestart();
                return json{ { "ok", true } };
            });
            rpc.Register("airplay.restart", [this](const json&) {
                RequestRestart();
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
            rpc.Register("obs.testChime", [this](const json&) {
                m_feed->PlayChime();
                return json{ { "ok", true } };
            });
        }

        // "Appear as": the model the receiver advertises; iOS draws the receiver's icon from it. Tested on an
        // iPhone (13 Dec 2026): only the HomePod models get their own icon; Mac and AirPort Express models still
        // show the generic speaker, so they aren't offered (an earlier "imac" etc. falls back to the speaker).
        // Apple TV models are left out: iOS would offer video and mirroring, which Tapline doesn't take.
        static std::string ModelFor(const std::string& appearAs)
        {
            if (appearAs == "homepod") return "AudioAccessory1,1";
            if (appearAs == "homepodmini") return "AudioAccessory5,1";
            return "ShairportQt";
        }

        void ApplyReceiver()
        {
            const json r = m_context->settings.Get("receiver");
            auto& c = m_engineConfig;

            VariantValue::Key("APname").Set(c, r.value("name", DefaultSpeakerName()));
            const std::string password = r.value("password", "");
            VariantValue::Key("HasPassword").Set(c, !password.empty());
            VariantValue::Key("Password").Set(c, password);
            VariantValue::Key("EnableAirPlay2").Set(c, r.value("airplay2", true));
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
                spdlog::info("airplay: created a new speaker identity");
            }
        }

        void ApplySpeakers()
        {
            const json s = m_context->settings.Get("speakers");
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
            VariantValue::Key("OutputBufferMs").Set(c, bufferMs);

            Audio::OutputOptions options;
            options.exclusive = s.value("exclusive", false);
            options.bufferMs = bufferMs;
            Audio::SetOutputOptions(options);
        }

        void ApplyObs()
        {
            const json o = m_context->settings.Get("obs");
            ObsFeed::Options options;
            options.enabled = o.value("enabled", true);
            options.paused = o.value("paused", false);
            // following the sender's volume is the OBS source's own option now (it moves the source's fader)
            options.followVolume = false;
            options.followMute = o.value("followMute", true);
            options.limiter = o.value("limiter", true);
            options.lowLatency = o.value("timing", "speakers") == "low-latency";
            options.gainDb = std::clamp(o.value("gainDb", -6.0f), -30.f, 6.f);
            m_feed->SetOptions(options);
        }

        void LoadIdentity()
        {
            const json identity = m_context->settings.Get("airplayIdentity");

            if (!identity.is_string())
            {
                return;
            }
            const std::string text = identity.get<std::string>();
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
                spdlog::info("airplay: speaker identity loaded");
            }
        }

        void SaveIdentity()
        {
            try
            {
                auto snapshot = MakeShared<ValueCollection>();

                for (const char* key : IdentityKeys)
                {
                    const VariantValue::Key k(key);

                    if (m_engineConfig && m_engineConfig->Has(k))
                    {
                        snapshot->Set(k, m_engineConfig->Get(k));
                    }
                }
                const auto json = ToJson(snapshot);

                if (json)
                {
                    const std::string text = StringifyStream<std::string>(json);
                    m_context->settings.SetRaw("airplayIdentity", text);
                }
            }
            catch (const std::exception& e)
            {
                spdlog::error("airplay: can't save the speaker identity: {}", e.what());
            }
        }

        void RequestRestart()
        {
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                m_restart = true;
            }
            m_cv.notify_all();
        }

        void WorkerLoop()
        {
            auto lastMeters = std::chrono::steady_clock::now();
            auto lastStatus = lastMeters;

            for (;;)
            {
                bool restart = false;
                {
                    std::unique_lock<std::mutex> lock(m_mtx);
                    m_cv.wait_for(lock, 50ms, [this] { return m_stop || m_restart; });

                    if (m_stop)
                    {
                        break;
                    }
                    restart = m_restart;
                    m_restart = false;
                }
                if (restart)
                {
                    RestartServer();
                }
                const auto now = std::chrono::steady_clock::now();

                if (m_context->obsFeed)
                {
                    m_context->obsFeed->Heartbeat();
                    m_context->obsFeed->SetSenderGain(ObsFeed::SenderVolumeToGain(SenderVolume()));
                }
                if (now - lastMeters >= 50ms)
                {
                    lastMeters = now;
                    m_context->rpc.Broadcast("meters", {
                        { "speakers", m_speakerPeak.exchange(0.f) },
                        { "obs", m_feed->TakePeak() },
                        { "obsReaders", m_context->obsFeed ? m_context->obsFeed->Readers() : 0 },
                    });
                }
                if (m_statusDirty.exchange(false) || now - lastStatus >= 1s)
                {
                    lastStatus = now;
                    m_context->rpc.Broadcast("airplay.status", Status());
                }
            }
            std::shared_ptr<RaopServer> server;
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                server.swap(m_server);
            }
            server.reset();
            m_serverUp = false;
        }

        void RestartServer()
        {
            std::shared_ptr<RaopServer> server;
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                server.swap(m_server);
            }
            server.reset();   // unpublishes it and ends its sessions
            m_serverUp = false;

            const json r = m_context->settings.Get("receiver");

            if (!r.value("airplay1", true) && !r.value("airplay2", true))
            {
                m_lastError = "AirPlay 1 and 2 are both switched off";
                spdlog::info("airplay: receiver off (both protocols switched off)");
                return;
            }
            try
            {
                ApplyReceiver();
                server = std::make_shared<RaopServer>(m_engineConfig, m_context->dnsSD, this);
                m_lastError.clear();
                SaveIdentity();
                const std::lock_guard<std::mutex> guard(m_mtx);
                m_server = std::move(server);
            }
            catch (const std::exception& e)
            {
                m_lastError = e.what();
                spdlog::error("airplay: can't start the receiver: {}", e.what());
            }
        }

        core::ModuleContext* m_context = nullptr;
        std::unique_ptr<ObsFeed> m_feed;
        SharedPtr<IValueCollection> m_engineConfig;
        std::shared_ptr<Tap::IPcmTap> m_tapHolder;

        std::mutex m_mtx;
        std::condition_variable m_cv;
        bool m_stop = false;
        bool m_restart = false;
        std::thread m_worker;
        std::shared_ptr<RaopServer> m_server;
        std::atomic_bool m_serverUp{ false };
        std::string m_lastError;

        std::atomic_bool m_speakersOff{ false };
        std::atomic_bool m_speakersFollowVolume{ true };
        std::atomic<float> m_speakerPeak{ 0.f };

        std::mutex m_stateMtx;
        std::chrono::steady_clock::time_point m_lastAudio{};
        DacpID m_dacp;
        DmapInfo m_track;
        std::vector<uint8_t> m_artwork;
        std::string m_artworkType;
        int m_artworkVersion = 0;
        std::atomic_bool m_statusDirty{ false };
    };

    std::unique_ptr<core::IFeatureModule> CreateReceiverModule()
    {
        return std::make_unique<ReceiverModule>();
    }
}
