#include "tapline/core/Log.h"
#include "tapline/core/Paths.h"

#include <spdlog/spdlog.h>
#include <spdlog/sinks/rotating_file_sink.h>
#include <spdlog/sinks/stdout_color_sinks.h>
#include <vector>

namespace tapline::core
{
    void InitLogging(const std::string& name, bool console, bool debug)
    {
        std::vector<spdlog::sink_ptr> sinks;

        try
        {
            const auto file = LogDir() / FromUtf8(name + ".log");
            sinks.push_back(std::make_shared<spdlog::sinks::rotating_file_sink_mt>(file.string(), 2 * 1024 * 1024, 5));
        }
        catch (...)
        {
        }
        if (console)
        {
            sinks.push_back(std::make_shared<spdlog::sinks::stdout_color_sink_mt>());
        }
        auto logger = std::make_shared<spdlog::logger>(name, sinks.begin(), sinks.end());
        logger->set_level(debug ? spdlog::level::debug : spdlog::level::info);
        logger->flush_on(spdlog::level::info);
        spdlog::set_default_logger(logger);
        spdlog::set_pattern("%Y-%m-%d %H:%M:%S.%e [%t] %^%l%$ %v");
        spdlog::flush_every(std::chrono::seconds(2));
    }
}
