#pragma once

#include "tapline/core/Paths.h"
#include "tapline/core/Settings.h"

#include <cstdint>
#include <filesystem>

namespace tapline::updater
{
    // %ProgramData%\Tapline\updates: the service's downloads (pending\), the request to the update service
    // (request.json) and the last result (result.json)
    inline std::filesystem::path UpdatesDir() { return core::DataDir() / "updates"; }
    inline std::filesystem::path PendingDir() { return UpdatesDir() / "pending"; }
    inline std::filesystem::path RequestFile() { return UpdatesDir() / "request.json"; }
    inline std::filesystem::path ResultFile() { return UpdatesDir() / "result.json"; }

    constexpr wchar_t UpdateServiceName[] = L"TaplineUpdate";
    constexpr char ReleasesApi[] = "https://git.szehner.com/api/v1/repos/claude/tapline/releases";
    constexpr char ReleasesPage[] = "https://git.szehner.com/claude/tapline/releases";

    // the last run failed to install this version, less than a day ago: it isn't tried again by itself ("Install now"
    // still does), or a broken update would restart the service over and over
    inline bool InstallFailedRecently(const core::json& result, const std::string& version, int64_t now)
    {
        if (!result.is_object() || result.value("ok", true) || result.value("failedVersion", "") != version)
        {
            return false;
        }
        const int64_t at = result.value("time", int64_t{ 0 });
        return at <= now && now - at < 86400;
    }

    inline std::string MsiName(const std::string& version) { return "Tapline-" + version + "-x64.msi"; }
}
