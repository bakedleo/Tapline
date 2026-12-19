// TaplineService.exe: the Windows service (NT SERVICE\Tapline) that hosts Tapline's feature modules.
//
//   TaplineService.exe              run by the Service Control Manager
//   TaplineService.exe --console    run in a console (development; Ctrl+C stops it)
//   TaplineService.exe --install    register the service (development; setup.exe does this normally)
//   TaplineService.exe --uninstall  remove it
//   TaplineService.exe --call METHOD [JSON]   call the running service over its pipe (diagnostics)
//   TaplineService.exe --update-service       the TaplineUpdate service (LocalSystem; installs verified updates)
//   TaplineService.exe --apply-update ...     started by the TaplineUpdate service (runs Windows Installer)

#include "ServiceHost.h"

#include "tapline/core/Log.h"
#include "tapline/core/Rpc.h"
#include "tapline/core/Paths.h"
#include "tapline/updater/Updater.h"

#include <spdlog/spdlog.h>
#include <windows.h>

#include <condition_variable>
#include <cstdio>
#include <iostream>
#include <memory>
#include <mutex>
#include <string>

namespace
{
    constexpr wchar_t ServiceName[] = L"Tapline";
    constexpr wchar_t DisplayName[] = L"Tapline AirPlay Receiver";
    constexpr wchar_t Description[] = L"Receives AirPlay 1 and 2 audio, plays it on this PC and feeds the Tapline AirPlay source in OBS Studio.";

    SERVICE_STATUS_HANDLE g_statusHandle = nullptr;
    SERVICE_STATUS g_status{};
    std::mutex g_stopMtx;
    std::condition_variable g_stopCv;
    bool g_stopRequested = false;

    void ReportStatus(DWORD state, DWORD exitCode = NO_ERROR, DWORD waitHint = 0)
    {
        static DWORD checkPoint = 1;
        g_status.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
        g_status.dwCurrentState = state;
        g_status.dwWin32ExitCode = exitCode;
        g_status.dwWaitHint = waitHint;
        g_status.dwControlsAccepted = state == SERVICE_START_PENDING ? 0 : SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN;
        g_status.dwCheckPoint = (state == SERVICE_RUNNING || state == SERVICE_STOPPED) ? 0 : checkPoint++;
        ::SetServiceStatus(g_statusHandle, &g_status);
    }

    void RequestStop()
    {
        {
            const std::lock_guard<std::mutex> guard(g_stopMtx);
            g_stopRequested = true;
        }
        g_stopCv.notify_all();
    }

    void WaitForStop()
    {
        std::unique_lock<std::mutex> lock(g_stopMtx);
        g_stopCv.wait(lock, [] { return g_stopRequested; });
    }

    DWORD WINAPI ControlHandler(DWORD control, DWORD, LPVOID, LPVOID)
    {
        switch (control)
        {
        case SERVICE_CONTROL_STOP:
        case SERVICE_CONTROL_SHUTDOWN:
            ReportStatus(SERVICE_STOP_PENDING, NO_ERROR, 10000);
            RequestStop();
            return NO_ERROR;
        case SERVICE_CONTROL_INTERROGATE:
            return NO_ERROR;
        default:
            return ERROR_CALL_NOT_IMPLEMENTED;
        }
    }

    void WINAPI ServiceMain(DWORD, LPWSTR*)
    {
        g_statusHandle = ::RegisterServiceCtrlHandlerExW(ServiceName, ControlHandler, nullptr);

        if (!g_statusHandle)
        {
            return;
        }
        ReportStatus(SERVICE_START_PENDING, NO_ERROR, 10000);
        tapline::core::InitLogging("service", false, false);

        try
        {
            tapline::service::ServiceHost host(false);
            host.Start();
            ReportStatus(SERVICE_RUNNING);
            WaitForStop();
            host.Stop();
        }
        catch (const std::exception& e)
        {
            spdlog::critical("service failed: {}", e.what());
            spdlog::shutdown();
            ReportStatus(SERVICE_STOPPED, ERROR_SERVICE_SPECIFIC_ERROR);
            return;
        }
        spdlog::shutdown();
        ReportStatus(SERVICE_STOPPED);
    }

    BOOL WINAPI ConsoleHandler(DWORD)
    {
        RequestStop();
        return TRUE;
    }

    int RunConsole()
    {
        tapline::core::InitLogging("service-console", true, true);
        ::SetConsoleCtrlHandler(ConsoleHandler, TRUE);

        tapline::service::ServiceHost host(true);
        host.Start();
        spdlog::info("running in the console; press Ctrl+C to stop");
        WaitForStop();
        host.Stop();
        spdlog::shutdown();
        return 0;
    }

    int Install()
    {
        SC_HANDLE scm = ::OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CREATE_SERVICE);

        if (!scm)
        {
            std::wcerr << L"OpenSCManager failed (run as administrator): " << ::GetLastError() << L"\n";
            return 1;
        }
        std::wstring path(MAX_PATH, L'\0');
        path.resize(::GetModuleFileNameW(nullptr, path.data(), MAX_PATH));
        const std::wstring command = L"\"" + path + L"\"";

        SC_HANDLE service = ::CreateServiceW(scm, ServiceName, DisplayName, SERVICE_ALL_ACCESS, SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START, SERVICE_ERROR_NORMAL, command.c_str(), nullptr, nullptr, L"AudioSrv\0Dnscache\0\0",
            L"NT SERVICE\\Tapline", nullptr);

        if (!service)
        {
            std::wcerr << L"CreateService failed: " << ::GetLastError() << L"\n";
            ::CloseServiceHandle(scm);
            return 1;
        }
        SERVICE_DESCRIPTIONW description{ const_cast<LPWSTR>(Description) };
        ::ChangeServiceConfig2W(service, SERVICE_CONFIG_DESCRIPTION, &description);
        SERVICE_DELAYED_AUTO_START_INFO delayed{ TRUE };
        ::ChangeServiceConfig2W(service, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, &delayed);

        SC_ACTION actions[] = { { SC_ACTION_RESTART, 5000 }, { SC_ACTION_RESTART, 10000 }, { SC_ACTION_RESTART, 60000 } };
        SERVICE_FAILURE_ACTIONSW failure{ 86400, nullptr, nullptr, 3, actions };
        ::ChangeServiceConfig2W(service, SERVICE_CONFIG_FAILURE_ACTIONS, &failure);

        std::wcout << L"Service installed. The account NT SERVICE\\Tapline needs write access to %ProgramData%\\Tapline.\n";
        ::CloseServiceHandle(service);
        ::CloseServiceHandle(scm);
        return 0;
    }

    int Uninstall()
    {
        SC_HANDLE scm = ::OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CONNECT);
        SC_HANDLE service = scm ? ::OpenServiceW(scm, ServiceName, SERVICE_STOP | DELETE | SERVICE_QUERY_STATUS) : nullptr;

        if (!service)
        {
            std::wcerr << L"OpenService failed: " << ::GetLastError() << L"\n";
            if (scm) ::CloseServiceHandle(scm);
            return 1;
        }
        SERVICE_STATUS status{};
        ::ControlService(service, SERVICE_CONTROL_STOP, &status);
        const bool ok = ::DeleteService(service) != FALSE;
        ::CloseServiceHandle(service);
        ::CloseServiceHandle(scm);
        std::wcout << (ok ? L"Service removed.\n" : L"DeleteService failed.\n");
        return ok ? 0 : 1;
    }

    int Call(int argc, wchar_t** argv)
    {
        try
        {
            tapline::core::RpcClient client(L"Tapline");
            const std::string method = tapline::core::ToUtf8(argv[2]);
            const auto params = argc > 3 ? tapline::core::json::parse(tapline::core::ToUtf8(argv[3])) : tapline::core::json::object();
            std::cout << client.Call(method, params).dump(2) << "\n";
            return 0;
        }
        catch (const std::exception& e)
        {
            std::cerr << e.what() << "\n";
            return 1;
        }
    }
}

int wmain(int argc, wchar_t** argv)
{
    if (argc > 1)
    {
        const std::wstring arg = argv[1];

        if (arg == L"--console")
        {
            return RunConsole();
        }
        if (arg == L"--install")
        {
            return Install();
        }
        if (arg == L"--uninstall")
        {
            return Uninstall();
        }
        if (arg == L"--update-service")
        {
            return tapline::updater::RunUpdateService();
        }
        if (arg == L"--apply-update")
        {
            return tapline::updater::ApplyUpdate(argc, argv);
        }
        if (arg == L"--call" && argc > 2)
        {
            return Call(argc, argv);
        }
        std::wcerr << L"usage: TaplineService [--console | --install | --uninstall | --call METHOD [JSON]]\n";
        return 2;
    }
    SERVICE_TABLE_ENTRYW table[] = { { const_cast<LPWSTR>(ServiceName), ServiceMain }, { nullptr, nullptr } };

    if (!::StartServiceCtrlDispatcherW(table))
    {
        if (::GetLastError() == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT)
        {
            std::wcerr << L"This is the Tapline service. Use --console to run it here.\n";
        }
        return 1;
    }
    return 0;
}
