#pragma once

#include "tapline/core/Paths.h"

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

    inline std::string MsiName(const std::string& version) { return "Tapline-" + version + "-x64.msi"; }
}
