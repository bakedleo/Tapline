#include "ServiceHost.h"

#include "tapline/airplay/AirPlayReceiver.h"
#include "tapline/core/Paths.h"

#include "dnssd.h"

#include <spdlog/spdlog.h>
#include <windows.h>

namespace tapline::service
{
    ServiceHost::ServiceHost(bool console)
        : m_console(console)
        , m_settings(core::SettingsPath())
        , m_rpc(L"Tapline")
    {
    }

    ServiceHost::~ServiceHost()
    {
        Stop();
    }

    void ServiceHost::Start()
    {
        spdlog::info("Tapline service {} starting ({})", TAPLINE_VERSION, m_console ? "console" : "service");

        m_settings.RegisterDefaults("service", { { "debugLog", false } });

        // the OBS feed: Global\ for the service (OBS runs in the user's session); a console run without the
        // privilege for global objects falls back to Local\ (the plugin tries both)
        m_ring = std::make_shared<core::AudioRingWriter>(true);

        if (!m_ring->IsOpen())
        {
            m_ring = std::make_shared<core::AudioRingWriter>(false);
        }
        m_context = std::make_unique<core::ModuleContext>(core::ModuleContext{
            m_settings, m_rpc, MakeShared<DnsSD>(true), m_ring, m_console });

        // feature modules: AirPlay receive today; AirDrop, AirPlay send, ... plug in here
        m_modules.push_back(airplay::CreateReceiverModule());

        for (auto& module : m_modules)
        {
            module->Configure(*m_context);
        }
        m_settings.Load();
        m_settings.Save();   // writes the defaults of a first start, and drops unknown values
        RegisterRpc();
        m_rpc.Start();

        for (auto& module : m_modules)
        {
            try
            {
                module->Start();
                spdlog::info("module {} started", module->Id());
            }
            catch (const std::exception& e)
            {
                spdlog::error("module {} failed to start: {}", module->Id(), e.what());
            }
        }
    }

    void ServiceHost::Stop() noexcept
    {
        if (m_modules.empty())
        {
            return;
        }
        spdlog::info("Tapline service stopping");

        for (auto it = m_modules.rbegin(); it != m_modules.rend(); ++it)
        {
            (*it)->Stop();
        }
        m_rpc.Stop();
        m_modules.clear();
        m_ring.reset();
        spdlog::info("Tapline service stopped");
    }

    void ServiceHost::RegisterRpc()
    {
        m_rpc.Register("service.info", [this](const core::json&) {
            core::json modules = core::json::array();

            for (auto& m : m_modules)
            {
                modules.push_back(m->Id());
            }
            return core::json{ { "version", TAPLINE_VERSION }, { "pid", ::GetCurrentProcessId() },
                { "console", m_console }, { "modules", modules }, { "dataDir", core::ToUtf8(core::DataDir().wstring()) },
                { "obsFeed", m_ring && m_ring->IsOpen() } };
        });
        m_rpc.Register("service.status", [this](const core::json&) {
            core::json status = core::json::object();

            for (auto& m : m_modules)
            {
                status[m->Id()] = m->Status();
            }
            return status;
        });
        m_rpc.Register("service.health", [this](const core::json&) {
            core::json list = core::json::array();

            for (auto& m : m_modules)
            {
                for (auto& item : m->Health())
                {
                    list.push_back(item);
                }
            }
            list.push_back({ { "id", "obsfeed" }, { "label", "OBS feed" }, { "ok", m_ring && m_ring->IsOpen() },
                { "detail", m_ring && m_ring->IsOpen() ? "Shared memory ready" : "Shared memory could not be created" } });
            return list;
        });
        m_rpc.Register("settings.get", [this](const core::json& params) {
            const std::string section = params.value("section", "");
            auto all = m_settings.GetAll();
            all.erase("airplayIdentity");   // never leaves the service

            // the password never leaves the service either: the app sees whether there is one
            if (all.contains("receiver"))
            {
                auto& r = all["receiver"];
                r["hasPassword"] = !r.value("password", std::string()).empty();
                r["password"] = "";
            }
            return section.empty() ? all : (all.contains(section) ? all[section] : core::json::object());
        });
        m_rpc.Register("settings.set", [this](const core::json& params) {
            const std::string section = params.value("section", "");

            if (section.empty() || section == "airplayIdentity" || !params.contains("values") || !params["values"].is_object())
            {
                throw core::RpcError(-32602, "settings.set needs a section and values");
            }
            auto result = m_settings.Patch(section, params["values"]);
            m_rpc.Broadcast("settings.changed", { { "section", section }, { "values", result } });
            return result;
        });
    }
}
