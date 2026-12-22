// The TaplineUpdate service (LocalSystem, demand start) and the installer run it starts.
//
// The Tapline service (NT SERVICE\Tapline, allowed to start this service and nothing more) downloads an update to
// %ProgramData%\Tapline\updates\pending and writes request.json. This service copies the files into a folder only
// SYSTEM and administrators can write, verifies them there against the release key built into this program, copies
// itself next to them and starts that copy (--apply-update), which runs Windows Installer (that replaces this
// program and restarts the Tapline service) and then opens the tray app again for the signed-in user.

#include "tapline/updater/Updater.h"

#include "Minisign.h"
#include "UpdateFiles.h"

#include <windows.h>
#include <aclapi.h>
#include <sddl.h>
#include <userenv.h>
#include <wtsapi32.h>

#include <cstdio>
#include <ctime>
#include <fstream>
#include <thread>

namespace tapline::updater
{
    namespace fs = std::filesystem;
    using core::json;

    namespace
    {
        SERVICE_STATUS_HANDLE g_handle = nullptr;
        SERVICE_STATUS g_status{};

        void Report(DWORD state, DWORD exitCode = NO_ERROR)
        {
            g_status.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
            g_status.dwCurrentState = state;
            g_status.dwWin32ExitCode = exitCode;
            g_status.dwControlsAccepted = state == SERVICE_RUNNING ? SERVICE_ACCEPT_STOP : 0;
            g_status.dwWaitHint = state == SERVICE_RUNNING || state == SERVICE_STOPPED ? 0 : 30000;
            ::SetServiceStatus(g_handle, &g_status);
        }

        void Log(const std::string& text)
        {
            std::error_code ec;
            fs::create_directories(core::LogDir(), ec);
            std::ofstream out(core::LogDir() / "update.log", std::ios::app);
            char stamp[32];
            const std::time_t now = std::time(nullptr);
            std::tm tm{};
            localtime_s(&tm, &now);
            std::strftime(stamp, sizeof(stamp), "%Y-%m-%d %H:%M:%S", &tm);
            out << stamp << " [" << ::GetCurrentProcessId() << "] " << text << "\n";
        }

        json ReadJson(const fs::path& file)
        {
            std::ifstream in(file);
            json j = in ? json::parse(in, nullptr, false) : json();
            return j.is_object() ? j : json::object();
        }

        void WriteResult(const json& result)
        {
            std::ofstream out(ResultFile(), std::ios::trunc);
            out << result.dump(2);
        }

        // %ProgramData%\TaplineUpdate: SYSTEM and administrators only (not the Tapline service's account)
        fs::path SecureDir()
        {
            const fs::path dir = core::DataDir().parent_path() / "TaplineUpdate";
            std::error_code ec;
            fs::create_directories(dir, ec);
            PSECURITY_DESCRIPTOR sd = nullptr;

            if (::ConvertStringSecurityDescriptorToSecurityDescriptorW(L"D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", SDDL_REVISION_1, &sd, nullptr))
            {
                BOOL present = FALSE, defaulted = FALSE;
                PACL dacl = nullptr;
                ::GetSecurityDescriptorDacl(sd, &present, &dacl, &defaulted);
                ::SetNamedSecurityInfoW(const_cast<wchar_t*>(dir.c_str()), SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, nullptr, nullptr, dacl, nullptr);
                ::LocalFree(sd);
            }
            return dir;
        }

        fs::path ExePath()
        {
            std::wstring path(MAX_PATH, L'\0');
            path.resize(::GetModuleFileNameW(nullptr, path.data(), MAX_PATH));
            return path;
        }

        bool Copy(const fs::path& from, const fs::path& to)
        {
            std::error_code ec;
            fs::create_directories(to.parent_path(), ec);
            return fs::copy_file(from, to, fs::copy_options::overwrite_existing, ec) && !ec;
        }

        // installs or rolls back; returns an error text, empty when the installer run was started
        std::string Prepare(std::string& requested)
        {
            const json request = ReadJson(RequestFile());
            std::error_code ec;
            fs::remove(RequestFile(), ec);
            const std::string action = request.value("action", "");
            const std::string version = request.value("version", "");
            requested = action == "install" ? version : std::string();
            Log("request: " + action + " " + version);

            if (version.empty() || version.find_first_not_of("0123456789.") != std::string::npos)
            {
                return "bad request";
            }
            const fs::path secure = SecureDir();
            fs::path msi;

            if (action == "install")
            {
                if (CompareVersions(version, TAPLINE_VERSION) <= 0)
                {
                    return "version " + version + " is not newer than " + TAPLINE_VERSION;
                }
                // copy first, then verify the copies (the pending folder can be written by the Tapline service)
                const fs::path incoming = secure / "incoming";
                fs::remove_all(incoming, ec);

                for (const std::string name : { MsiName(version), std::string("SHA256SUMS"), std::string("SHA256SUMS.minisig") })
                {
                    if (!Copy(PendingDir() / name, incoming / name))
                    {
                        return "could not copy " + name;
                    }
                }
                std::string error;
                msi = incoming / MsiName(version);

                if (!VerifyRelease(msi, incoming / "SHA256SUMS", incoming / "SHA256SUMS.minisig", version, error))
                {
                    fs::remove_all(incoming, ec);
                    return "verification failed: " + error;
                }
                Log("verified " + MsiName(version));
            }
            else if (action == "rollback")
            {
                // the previous installer was verified when it was installed, and has been in the secure folder since
                msi = secure / "previous" / MsiName(version);

                if (!fs::exists(msi))
                {
                    return "no installer of " + version + " is kept";
                }
            }
            else
            {
                return "unknown action";
            }
            const fs::path apply = secure / "apply.exe";

            if (!Copy(ExePath(), apply))
            {
                return "could not copy the updater";
            }
            std::wstring command = L"\"" + apply.wstring() + L"\" --apply-update " + core::FromUtf8(action) + L" \"" + msi.wstring() + L"\" " +
                core::FromUtf8(version);
            STARTUPINFOW si{ sizeof(si) };
            PROCESS_INFORMATION pi{};

            if (!::CreateProcessW(nullptr, command.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB,
                    nullptr, secure.c_str(), &si, &pi))
            {
                return "could not start the installer (" + std::to_string(::GetLastError()) + ")";
            }
            ::CloseHandle(pi.hThread);
            ::CloseHandle(pi.hProcess);
            return {};
        }

        DWORD WINAPI Control(DWORD control, DWORD, LPVOID, LPVOID)
        {
            return control == SERVICE_CONTROL_INTERROGATE || control == SERVICE_CONTROL_STOP ? NO_ERROR : ERROR_CALL_NOT_IMPLEMENTED;
        }

        void WINAPI ServiceMain(DWORD, LPWSTR*)
        {
            g_handle = ::RegisterServiceCtrlHandlerExW(UpdateServiceName, Control, nullptr);

            if (!g_handle)
            {
                return;
            }
            Report(SERVICE_RUNNING);

            try
            {
                std::string requested;
                const std::string error = Prepare(requested);

                if (!error.empty())
                {
                    Log("not installed: " + error);
                    json result = ReadJson(ResultFile());
                    result["ok"] = false;
                    result["error"] = error;
                    result["failedVersion"] = requested;
                    result["time"] = static_cast<int64_t>(std::time(nullptr));
                    WriteResult(result);
                }
            }
            catch (const std::exception& e)
            {
                Log(std::string("failed: ") + e.what());
            }
            Report(SERVICE_STOPPED);
        }

        // the installed folder: where the Tapline service's program is
        fs::path InstallDir()
        {
            fs::path dir;
            SC_HANDLE scm = ::OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CONNECT);
            SC_HANDLE service = scm ? ::OpenServiceW(scm, L"Tapline", SERVICE_QUERY_CONFIG) : nullptr;
            DWORD needed = 0;

            if (service)
            {
                ::QueryServiceConfigW(service, nullptr, 0, &needed);
                std::vector<uint8_t> buffer(needed);
                auto* config = reinterpret_cast<QUERY_SERVICE_CONFIGW*>(buffer.data());

                if (::QueryServiceConfigW(service, config, needed, &needed))
                {
                    std::wstring path = config->lpBinaryPathName;

                    if (!path.empty() && path[0] == L'"')
                    {
                        path = path.substr(1, path.find(L'"', 1) - 1);
                    }
                    dir = fs::path(path).parent_path();
                }
                ::CloseServiceHandle(service);
            }
            if (scm) ::CloseServiceHandle(scm);
            return dir;
        }

        // the tray app for the user at the console (it was ended by the installer)
        void StartTrayApp()
        {
            const fs::path app = InstallDir() / "Tapline.exe";
            const DWORD session = ::WTSGetActiveConsoleSessionId();
            HANDLE token = nullptr;

            if (session == 0xFFFFFFFF || !fs::exists(app) || !::WTSQueryUserToken(session, &token))
            {
                Log("tray app not started (no signed-in user)");
                return;
            }
            void* environment = nullptr;
            ::CreateEnvironmentBlock(&environment, token, FALSE);
            std::wstring command = L"\"" + app.wstring() + L"\" --tray";
            STARTUPINFOW si{ sizeof(si) };
            si.lpDesktop = const_cast<wchar_t*>(L"winsta0\\default");
            PROCESS_INFORMATION pi{};

            if (::CreateProcessAsUserW(token, nullptr, command.data(), nullptr, nullptr, FALSE, CREATE_UNICODE_ENVIRONMENT, environment,
                    app.parent_path().c_str(), &si, &pi))
            {
                ::CloseHandle(pi.hThread);
                ::CloseHandle(pi.hProcess);
                Log("tray app started");
            }
            else
            {
                Log("tray app not started (" + std::to_string(::GetLastError()) + ")");
            }
            if (environment) ::DestroyEnvironmentBlock(environment);
            ::CloseHandle(token);
        }

        // a plugin DLL that OBS has loaded can't be replaced, but it can be renamed: OBS keeps the old one until it
        // restarts, the installer writes the new one
        std::vector<std::pair<fs::path, fs::path>> MoveLoadedPlugin()
        {
            std::vector<std::pair<fs::path, fs::path>> movedFiles;   // from, to
            wchar_t data[MAX_PATH]{};
            ::GetEnvironmentVariableW(L"ProgramData", data, MAX_PATH);
            const fs::path plugin = fs::path(data) / "obs-studio" / "plugins" / "tapline-airplay";

            for (const fs::path dir : { plugin, plugin / "bin" / "64bit" })
            {
                std::error_code ec;

                for (const auto& old : fs::directory_iterator(dir, ec))
                {
                    if (old.path().extension() == ".old")
                    {
                        fs::remove(old.path(), ec);   // fails while an OBS still has it
                    }
                }
                const fs::path dll = dir / "tapline-airplay.dll";

                if (fs::exists(dll, ec))
                {
                    const fs::path moved = dir / ("tapline-airplay." + std::to_string(::GetTickCount64()) + ".old");
                    fs::rename(dll, moved, ec);
                    Log(std::string("plugin moved aside: ") + (ec ? "failed" : "ok"));

                    if (!ec)
                    {
                        movedFiles.emplace_back(dll, moved);
                    }
                }
            }
            return movedFiles;
        }

        // afterwards: a failed installation gets its plugin back; else the old files go (those OBS has: next time)
        void FinishMovedPlugin(const std::vector<std::pair<fs::path, fs::path>>& movedFiles)
        {
            for (const auto& [dll, moved] : movedFiles)
            {
                std::error_code ec;

                if (fs::exists(dll, ec))
                {
                    fs::remove(moved, ec);
                }
                else
                {
                    fs::rename(moved, dll, ec);
                    Log(std::string("plugin put back: ") + (ec ? "failed" : "ok"));
                }
            }
        }
    }

    int RunUpdateService()
    {
        SERVICE_TABLE_ENTRYW table[] = { { const_cast<LPWSTR>(UpdateServiceName), ServiceMain }, { nullptr, nullptr } };
        return ::StartServiceCtrlDispatcherW(table) ? 0 : 1;
    }

    int ApplyUpdate(int argc, wchar_t** argv)
    {
        if (argc < 5)
        {
            return 2;
        }
        const std::string action = core::ToUtf8(argv[2]);
        const fs::path msi = argv[3];
        const std::string version = core::ToUtf8(argv[4]);
        const fs::path secure = msi.parent_path().parent_path();
        Log("installing " + version + " (" + action + ")");

        // the Tapline service may still be stopping its request: let it settle
        std::this_thread::sleep_for(std::chrono::seconds(2));
        const auto movedPlugin = MoveLoadedPlugin();

        wchar_t system[MAX_PATH]{};
        ::GetSystemDirectoryW(system, MAX_PATH);
        const fs::path log = core::LogDir() / "update-msi.log";
        std::wstring command = L"\"" + (fs::path(system) / L"msiexec.exe").wstring() + L"\" /i \"" + msi.wstring() + L"\" /qn /norestart /l*v \"" +
            log.wstring() + L"\"";
        STARTUPINFOW si{ sizeof(si) };
        PROCESS_INFORMATION pi{};
        DWORD code = 1;

        if (::CreateProcessW(nullptr, command.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW, nullptr, nullptr, &si, &pi))
        {
            ::WaitForSingleObject(pi.hProcess, INFINITE);
            ::GetExitCodeProcess(pi.hProcess, &code);
            ::CloseHandle(pi.hThread);
            ::CloseHandle(pi.hProcess);
        }
        const bool ok = code == 0 || code == 3010;
        Log("Windows Installer finished: " + std::to_string(code));
        FinishMovedPlugin(movedPlugin);

        json result = ReadJson(ResultFile());
        result["time"] = static_cast<int64_t>(std::time(nullptr));
        result["action"] = action;
        result["version"] = version;
        result["ok"] = ok;
        result["failedVersion"] = ok || action != "install" ? std::string() : version;
        result["error"] = ok ? "" : "Windows Installer failed (" + std::to_string(code) + "), see update-msi.log";

        if (ok)
        {
            // keep this installer as "current" and the one before as "previous" (for Reinstall previous version)
            std::error_code ec;
            const fs::path current = secure / "current";
            const fs::path previous = secure / "previous";
            const std::string from = result.value("installedVersion", "");

            if (action == "install")
            {
                fs::remove_all(previous, ec);

                if (fs::exists(current, ec))
                {
                    fs::rename(current, previous, ec);
                }
                fs::create_directories(current, ec);
                fs::copy_file(msi, current / msi.filename(), fs::copy_options::overwrite_existing, ec);
                fs::remove_all(secure / "incoming", ec);
                result["previousVersion"] = from;
            }
            else
            {
                // after a rollback there is no earlier one; the newer one can be found by the check again
                fs::remove_all(current, ec);
                fs::rename(previous, current, ec);
                result["previousVersion"] = "";
            }
            result["installedVersion"] = version;
            std::error_code ec2;
            fs::remove_all(PendingDir(), ec2);
        }
        WriteResult(result);
        StartTrayApp();
        return ok ? 0 : 1;
    }
}
