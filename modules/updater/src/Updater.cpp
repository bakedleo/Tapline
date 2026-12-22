// The "update" module: checks git.szehner.com's Tapline releases, downloads an update with its signed
// checksums, verifies it, and when nothing plays asks the TaplineUpdate service (LocalSystem) to install it.
// This service runs as NT SERVICE\Tapline and can't install anything itself.

#include "tapline/updater/Updater.h"

#include "Minisign.h"
#include "UpdateFiles.h"

#include <spdlog/spdlog.h>
#include <windows.h>
#include <winhttp.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <fstream>
#include <mutex>
#include <random>
#include <thread>

namespace tapline::updater
{
    namespace fs = std::filesystem;
    using core::json;
    using namespace std::chrono_literals;

    namespace
    {
        std::wstring Wide(const std::string& s) { return core::FromUtf8(s); }

        int64_t UnixNow()
        {
            return std::chrono::duration_cast<std::chrono::seconds>(std::chrono::system_clock::now().time_since_epoch()).count();
        }

        // GET into a string (sink == nullptr) or a file; follows redirects
        bool HttpGet(const std::string& url, std::string* body, const fs::path* file, int& status, std::string& error)
        {
            status = 0;
            const std::wstring wurl = Wide(url);
            URL_COMPONENTS parts{ sizeof(parts) };
            wchar_t host[256]{}, path[4096]{}, extra[4096]{};
            parts.lpszHostName = host;
            parts.dwHostNameLength = 256;
            parts.lpszUrlPath = path;
            parts.dwUrlPathLength = 4096;
            parts.lpszExtraInfo = extra;
            parts.dwExtraInfoLength = 4096;

            if (!::WinHttpCrackUrl(wurl.c_str(), 0, 0, &parts) || parts.nScheme != INTERNET_SCHEME_HTTPS)
            {
                error = "bad address";
                return false;
            }
            const std::wstring agent = Wide(std::string("Tapline/") + TAPLINE_VERSION);
            HINTERNET session = ::WinHttpOpen(agent.c_str(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_NO_PROXY_NAME, WINHTTP_NO_PROXY_BYPASS, 0);

            if (!session)
            {
                error = "no internet access";
                return false;
            }
            ::WinHttpSetTimeouts(session, 10000, 10000, 15000, 30000);
            bool ok = false;
            HINTERNET connect = ::WinHttpConnect(session, host, parts.nPort, 0);
            HINTERNET request = connect ? ::WinHttpOpenRequest(connect, L"GET", (std::wstring(path) + extra).c_str(), nullptr,
                WINHTTP_NO_REFERER, WINHTTP_DEFAULT_ACCEPT_TYPES, WINHTTP_FLAG_SECURE) : nullptr;

            if (request && ::WinHttpSendRequest(request, WINHTTP_NO_ADDITIONAL_HEADERS, 0, WINHTTP_NO_REQUEST_DATA, 0, 0, 0) &&
                ::WinHttpReceiveResponse(request, nullptr))
            {
                DWORD code = 0, size = sizeof(code);
                ::WinHttpQueryHeaders(request, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_HEADER_NAME_BY_INDEX,
                    &code, &size, WINHTTP_NO_HEADER_INDEX);
                status = static_cast<int>(code);
                std::ofstream out;

                if (file && status == 200)
                {
                    out.open(*file, std::ios::binary | std::ios::trunc);
                }
                ok = true;
                DWORD available = 0;
                uint64_t total = 0;

                while (::WinHttpQueryDataAvailable(request, &available) && available > 0)
                {
                    std::string chunk(available, '\0');
                    DWORD read = 0;

                    if (!::WinHttpReadData(request, chunk.data(), available, &read) || read == 0)
                    {
                        ok = false;
                        break;
                    }
                    total += read;

                    if (total > 512ull * 1024 * 1024)
                    {
                        error = "the download is too big";
                        ok = false;
                        break;
                    }
                    if (body)
                    {
                        body->append(chunk.data(), read);
                    }
                    else if (out)
                    {
                        out.write(chunk.data(), read);
                    }
                }
                if (out.is_open())
                {
                    out.close();
                    ok = ok && !out.fail();
                }
            }
            else
            {
                error = "could not reach " + std::string(core::ToUtf8(host));
            }
            if (request) ::WinHttpCloseHandle(request);
            if (connect) ::WinHttpCloseHandle(connect);
            ::WinHttpCloseHandle(session);
            return ok;
        }

        json ReadJson(const fs::path& file)
        {
            std::ifstream in(file);

            if (!in)
            {
                return json::object();
            }
            json j = json::parse(in, nullptr, false);
            return j.is_object() ? j : json::object();
        }

        void WriteJson(const fs::path& file, const json& j)
        {
            std::error_code ec;
            fs::create_directories(file.parent_path(), ec);
            const fs::path temp = file.wstring() + L".tmp";
            {
                std::ofstream out(temp, std::ios::trunc);
                out << j.dump(2);
            }
            fs::rename(temp, file, ec);
        }
    }

    class UpdaterModule final : public core::IFeatureModule
    {
    public:
        std::string Id() const override { return "update"; }

        void Configure(core::ModuleContext& context) override
        {
            m_context = &context;
            // check: daily | weekly | never; mode: install (when nothing plays) | ask | notify; channel: prerelease | stable
            context.settings.RegisterDefaults("updates", { { "check", "daily" }, { "mode", "install" }, { "channel", "prerelease" } });

            context.rpc.Register("update.status", [this](const json&) { return Status(); });
            context.rpc.Register("update.check", [this](const json&) {
                m_checkNow = true;
                Wake();
                return Status();
            });
            // "Install now": download if needed, then install as soon as nothing plays
            context.rpc.Register("update.install", [this](const json&) {
                {
                    const std::lock_guard<std::mutex> guard(m_mtx);

                    if (m_latest.empty())
                    {
                        throw core::RpcError(-32000, "No update is available.");
                    }
                    m_installRequested = true;
                }
                Wake();
                return Status();
            });
            context.rpc.Register("update.rollback", [this](const json&) {
                const json result = ReadJson(ResultFile());

                if (result.value("previousVersion", "").empty())
                {
                    throw core::RpcError(-32000, "No earlier version is kept.");
                }
                {
                    // the version left behind isn't offered again (a newer one is)
                    const std::lock_guard<std::mutex> guard(m_mtx);
                    m_skip = TAPLINE_VERSION;
                    m_latest.clear();
                }
                SaveState();
                m_rollbackRequested = true;
                Wake();
                return Status();
            });
        }

        void Start() override
        {
            std::error_code ec;
            fs::create_directories(PendingDir(), ec);
            LoadState();
            m_stop = false;
            m_thread = std::thread([this] { Run(); });
        }

        void Stop() noexcept override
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

        json Health() override
        {
            const json s = Status();
            const std::string state = s.value("state", "");
            const bool bad = state == "failed" || state == "error";
            return json::array({ { { "id", "updates" }, { "label", "Updates" }, { "ok", !bad },
                { "detail", bad ? s.value("error", std::string("failed")) : s.value("text", std::string()) } } });
        }

    private:
        void Wake()
        {
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                m_wake = true;
            }
            m_cv.notify_all();
        }

        json Settings() const { return m_context->settings.Get("updates"); }

        json Status()
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            const json result = ReadJson(ResultFile());
            std::string text;

            if (m_state == "checking") text = "Checking for updates";
            else if (m_state == "downloading") text = "Downloading Tapline " + m_latest;
            else if (m_state == "ready") text = "Tapline " + m_latest + " is ready";
            else if (m_state == "available") text = "Tapline " + m_latest + " is available";
            else if (m_state == "waiting") text = "Tapline " + m_latest + " installs when nothing is playing";
            else if (m_state == "installing") text = "Installing Tapline " + m_latest;
            else if (m_state == "failed") text = "Update " + m_latest + " failed verification";
            else if (m_state == "error") text = m_latest.empty() ? "The update check failed" : "Something went wrong with the update";
            else text = "Tapline is up to date";

            return {
                { "state", m_state },
                { "text", text },
                { "current", TAPLINE_VERSION },
                { "latest", m_latest },
                { "notes", m_notes },
                { "page", m_page.empty() ? std::string(ReleasesPage) : m_page },
                { "error", m_error },
                { "lastCheck", m_lastCheck },
                { "verified", m_state == "ready" || m_state == "waiting" || m_state == "installing" },
                { "previousVersion", result.value("previousVersion", "") },
                { "lastResult", result },
            };
        }

        void SetState(const std::string& state, const std::string& error = {})
        {
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                m_state = state;
                m_error = error;
            }
            m_context->rpc.Broadcast("update.status", Status());
            SaveState();
        }

        void LoadState()
        {
            const json s = ReadJson(UpdatesDir() / "state.json");
            m_lastCheck = s.value("lastCheck", int64_t{ 0 });
            m_latest = s.value("latest", "");
            m_notes = s.value("notes", "");
            m_page = s.value("page", "");
            m_assets = s.value("assets", json::object());
            m_skip = s.value("skip", "");
            m_state = "idle";

            if (!m_latest.empty() && CompareVersions(m_latest, TAPLINE_VERSION) <= 0)
            {
                m_latest.clear();   // installed meanwhile
            }
            if (!m_latest.empty())
            {
                std::string error;
                m_state = VerifyPending(error) ? "ready" : "available";
            }
            // a random delay for the daily check, so every receiver doesn't ask at the same second
            std::random_device rd;
            m_jitter = static_cast<int64_t>(rd() % 3600);
        }

        void SaveState()
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            WriteJson(UpdatesDir() / "state.json", { { "lastCheck", m_lastCheck }, { "latest", m_latest }, { "notes", m_notes },
                { "page", m_page }, { "assets", m_assets }, { "skip", m_skip } });
        }

        bool VerifyPending(std::string& error)
        {
            const std::string version = m_latest;
            return VerifyRelease(PendingDir() / MsiName(version), PendingDir() / "SHA256SUMS", PendingDir() / "SHA256SUMS.minisig", version, error);
        }

        void Run()
        {
            spdlog::info("updates: version {}, checks {}", TAPLINE_VERSION, Settings().value("check", "daily"));
            std::this_thread::sleep_for(2s);

            while (true)
            {
                {
                    std::unique_lock<std::mutex> lock(m_mtx);
                    m_cv.wait_for(lock, 30s, [this] { return m_stop || m_wake; });
                    m_wake = false;

                    if (m_stop)
                    {
                        return;
                    }
                }
                try
                {
                    Step();
                }
                catch (const std::exception& e)
                {
                    spdlog::error("updates: {}", e.what());
                    Fail(e.what());
                }
            }
        }

        void Step()
        {
            const json settings = Settings();
            const std::string check = settings.value("check", "daily");
            const std::string mode = settings.value("mode", "install");
            const int64_t interval = check == "weekly" ? 7 * 86400 : 86400;
            const int64_t now = UnixNow();

            if (m_rollbackRequested.exchange(false))
            {
                if (!Busy())
                {
                    StartUpdateService("rollback", ReadJson(ResultFile()).value("previousVersion", ""));
                }
                else
                {
                    spdlog::info("updates: rollback waits until nothing plays");
                    m_rollbackRequested = true;   // asked again every 30 s
                }
                return;
            }
            // the installer never finished (it stops this service when it does): not "installing" forever
            if (m_state == "installing" && std::chrono::steady_clock::now() - m_installingSince > InstallTimeout)
            {
                // kept for the next days too: not tried again by itself (InstallFailedRecently)
                json result = ReadJson(ResultFile());
                {
                    const std::lock_guard<std::mutex> guard(m_mtx);
                    result["failedVersion"] = m_latest;
                }
                result["ok"] = false;
                result["error"] = "The installer did not finish";
                result["time"] = now;
                WriteJson(ResultFile(), result);
                Fail("The installer did not finish");
            }
            const bool retry = m_state == "error" && check != "never" && std::chrono::steady_clock::now() >= m_retryAt;

            if (m_checkNow.exchange(false) || retry || (check != "never" && now - m_lastCheck > interval + m_jitter))
            {
                Check();
            }
            std::string latest;
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                latest = m_latest;
            }
            if (latest.empty() || m_state == "installing")
            {
                return;
            }
            const bool requested = m_installRequested;

            // "Install now" after a failed download: try it again at once
            if (requested && (m_state == "error" || m_state == "failed"))
            {
                std::string ignored;
                SetState(VerifyPending(ignored) ? "ready" : "available");
            }

            // download: always for install/ask, for notify only when asked
            if (m_state == "available" && (mode != "notify" || requested))
            {
                Download();
            }
            if (m_state != "ready" && m_state != "waiting")
            {
                return;
            }
            if (requested || (mode == "install" && !InstallFailedRecently(ReadJson(ResultFile()), latest, now)))
            {
                if (Busy())
                {
                    if (m_state != "waiting")
                    {
                        SetState("waiting");
                    }
                    return;
                }
                m_installRequested = false;
                StartUpdateService("install", latest);
            }
        }

        // an error to show; what the user asked for is over, and the check is tried again later
        void Fail(const std::string& error, const std::string& state = "error")
        {
            m_installRequested = false;
            m_retryAt = std::chrono::steady_clock::now() + RetryAfterError;
            SetState(state, error);
        }

        bool Busy() const { return m_context->busy && m_context->busy(); }

        void Check()
        {
            SetState("checking");
            const std::string channel = Settings().value("channel", "prerelease");
            std::string body, error;
            int status = 0;

            if (!HttpGet(std::string(ReleasesApi) + "?limit=20", &body, nullptr, status, error) || status != 200)
            {
                {
                    const std::lock_guard<std::mutex> guard(m_mtx);
                    m_lastCheck = UnixNow();
                }
                Fail(error.empty() ? "The release page answered " + std::to_string(status) : error);
                return;
            }
            const json releases = json::parse(body, nullptr, false);
            json best;
            std::string bestVersion = TAPLINE_VERSION;
            std::string skip;
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                skip = m_skip;
            }

            for (const auto& r : releases.is_array() ? releases : json::array())
            {
                if (!r.is_object() || r.value("draft", false) || (r.value("prerelease", false) && channel != "prerelease"))
                {
                    continue;
                }
                std::string version = r.value("tag_name", "");

                if (!version.empty() && (version[0] == 'v' || version[0] == 'V'))
                {
                    version.erase(0, 1);
                }
                json assets = json::object();

                for (const auto& a : r.value("assets", json::array()))
                {
                    assets[a.value("name", "")] = a.value("browser_download_url", "");
                }
                // only signed releases are offered
                if (!assets.contains(MsiName(version)) || !assets.contains("SHA256SUMS") || !assets.contains("SHA256SUMS.minisig"))
                {
                    continue;
                }
                if (CompareVersions(version, bestVersion) > 0 && (skip.empty() || CompareVersions(version, skip) > 0))
                {
                    bestVersion = version;
                    best = r;
                    best["_version"] = version;
                    best["_assets"] = assets;
                }
            }
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                m_lastCheck = UnixNow();

                if (best.is_null())
                {
                    m_latest.clear();
                }
                else if (best["_version"] != m_latest)
                {
                    m_latest = best["_version"];
                    m_notes = best.value("body", "");
                    m_page = best.value("html_url", "");
                    m_assets = best["_assets"];
                }
            }
            spdlog::info("updates: checked ({}): {}", channel, best.is_null() ? "up to date" : "version " + bestVersion + " is available");
            std::string verifyError;
            SetState(best.is_null() ? "idle" : VerifyPending(verifyError) ? "ready" : "available");
        }

        void Download()
        {
            std::string version;
            json assets;
            {
                const std::lock_guard<std::mutex> guard(m_mtx);
                version = m_latest;
                assets = m_assets;
            }
            SetState("downloading");
            std::error_code ec;
            fs::remove_all(PendingDir(), ec);
            fs::create_directories(PendingDir(), ec);

            for (const std::string name : { MsiName(version), std::string("SHA256SUMS"), std::string("SHA256SUMS.minisig") })
            {
                const std::string url = assets.value(name, "");
                const fs::path file = PendingDir() / name;
                int status = 0;
                std::string error;

                // only from the release server
                if (url.rfind("https://git.szehner.com/", 0) != 0 || !HttpGet(url, nullptr, &file, status, error) || status != 200)
                {
                    Fail("Download of " + name + " failed" + (error.empty() ? "" : ": " + error));
                    return;
                }
            }
            std::string error;

            if (!VerifyPending(error))
            {
                spdlog::error("updates: {} failed verification: {}", version, error);
                fs::remove_all(PendingDir(), ec);
                Fail(error, "failed");
                return;
            }
            spdlog::info("updates: {} downloaded and verified", version);
            SetState("ready");
        }

        void StartUpdateService(const std::string& action, const std::string& version)
        {
            WriteJson(RequestFile(), { { "action", action }, { "version", version }, { "from", TAPLINE_VERSION } });
            SC_HANDLE scm = ::OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CONNECT);
            SC_HANDLE service = scm ? ::OpenServiceW(scm, UpdateServiceName, SERVICE_START) : nullptr;
            const bool started = service && (::StartServiceW(service, 0, nullptr) || ::GetLastError() == ERROR_SERVICE_ALREADY_RUNNING);
            const DWORD err = ::GetLastError();
            if (service) ::CloseServiceHandle(service);
            if (scm) ::CloseServiceHandle(scm);

            if (!started)
            {
                spdlog::error("updates: could not start the TaplineUpdate service ({})", err);
                std::error_code ec;
                fs::remove(RequestFile(), ec);
                Fail("The Tapline updater service could not be started (" + std::to_string(err) + ")");
                return;
            }
            spdlog::info("updates: {} of {} handed to the TaplineUpdate service", action, version);
            m_installingSince = std::chrono::steady_clock::now();
            SetState("installing");
        }

        static constexpr auto RetryAfterError = 1h;
        static constexpr auto InstallTimeout = 15min;

        core::ModuleContext* m_context = nullptr;
        std::thread m_thread;
        std::mutex m_mtx;
        std::condition_variable m_cv;
        bool m_stop = false;
        std::atomic_bool m_checkNow{ false };
        std::atomic_bool m_installRequested{ false };
        std::atomic_bool m_rollbackRequested{ false };

        // the updater's thread
        std::chrono::steady_clock::time_point m_retryAt{};
        std::chrono::steady_clock::time_point m_installingSince{};

        // m_mtx
        bool m_wake = false;
        std::string m_state = "idle";   // idle checking available downloading ready waiting installing failed error
        std::string m_error;
        std::string m_latest;
        std::string m_notes;
        std::string m_page;
        std::string m_skip;   // rolled back from: not offered again
        json m_assets = json::object();
        int64_t m_lastCheck = 0;
        int64_t m_jitter = 0;
    };

    std::unique_ptr<core::IFeatureModule> CreateUpdaterModule()
    {
        return std::make_unique<UpdaterModule>();
    }
}
