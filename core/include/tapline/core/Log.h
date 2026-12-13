#pragma once

#include <string>

namespace tapline::core
{
    // spdlog to %ProgramData%\Tapline\logs\<name>.log (rotating, 5 x 2 MB), and to the console if asked
    void InitLogging(const std::string& name, bool console, bool debug);
}
