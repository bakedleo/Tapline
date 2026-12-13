#pragma once

#include <filesystem>

namespace tapline::core
{
    // %ProgramData%\Tapline (created on first use)
    std::filesystem::path DataDir();
    // %ProgramData%\Tapline\logs
    std::filesystem::path LogDir();
    // %ProgramData%\Tapline\config.json
    std::filesystem::path SettingsPath();
    // the folder of the running executable
    std::filesystem::path ExeDir();

    std::string ToUtf8(const std::wstring& text);
    std::wstring FromUtf8(const std::string& text);
}
