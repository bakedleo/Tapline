#include "tapline/core/Paths.h"

#include <windows.h>
#include <shlobj.h>
#include <string>

namespace tapline::core
{
    std::filesystem::path DataDir()
    {
        PWSTR known = nullptr;
        std::filesystem::path base;

        if (SUCCEEDED(::SHGetKnownFolderPath(FOLDERID_ProgramData, 0, nullptr, &known)))
        {
            base = known;
        }
        ::CoTaskMemFree(known);

        if (base.empty())
        {
            base = L"C:\\ProgramData";
        }
        auto dir = base / L"Tapline";
        std::error_code ec;
        std::filesystem::create_directories(dir, ec);
        return dir;
    }

    std::filesystem::path LogDir()
    {
        auto dir = DataDir() / L"logs";
        std::error_code ec;
        std::filesystem::create_directories(dir, ec);
        return dir;
    }

    std::filesystem::path SettingsPath()
    {
        return DataDir() / L"config.json";
    }

    std::filesystem::path ExeDir()
    {
        std::wstring buffer(MAX_PATH, L'\0');

        for (;;)
        {
            const DWORD len = ::GetModuleFileNameW(nullptr, buffer.data(), static_cast<DWORD>(buffer.size()));

            if (len < buffer.size())
            {
                buffer.resize(len);
                break;
            }
            buffer.resize(buffer.size() * 2);
        }
        return std::filesystem::path(buffer).parent_path();
    }

    std::string ToUtf8(const std::wstring& text)
    {
        if (text.empty())
        {
            return {};
        }
        const int len = ::WideCharToMultiByte(CP_UTF8, 0, text.data(), static_cast<int>(text.size()), nullptr, 0, nullptr, nullptr);
        std::string result(static_cast<size_t>(len), '\0');
        ::WideCharToMultiByte(CP_UTF8, 0, text.data(), static_cast<int>(text.size()), result.data(), len, nullptr, nullptr);
        return result;
    }

    std::wstring FromUtf8(const std::string& text)
    {
        if (text.empty())
        {
            return {};
        }
        const int len = ::MultiByteToWideChar(CP_UTF8, 0, text.data(), static_cast<int>(text.size()), nullptr, 0);
        std::wstring result(static_cast<size_t>(len), L'\0');
        ::MultiByteToWideChar(CP_UTF8, 0, text.data(), static_cast<int>(text.size()), result.data(), len);
        return result;
    }
}
