#pragma once

#include "tapline/core/AudioRing.h"
#include "tapline/core/Module.h"
#include "tapline/core/Rpc.h"
#include "tapline/core/Settings.h"

#include <memory>
#include <vector>

namespace tapline::service
{
    // Owns the shared core (settings, RPC pipe, DNS-SD, OBS feed) and the feature modules.
    class ServiceHost
    {
    public:
        explicit ServiceHost(bool console);
        ~ServiceHost();

        void Start();
        void Stop() noexcept;

    private:
        void RegisterRpc();

        const bool m_console;
        core::Settings m_settings;
        core::RpcServer m_rpc;
        std::shared_ptr<core::FeedDirectoryWriter> m_feeds;
        std::unique_ptr<core::ModuleContext> m_context;
        std::vector<std::unique_ptr<core::IFeatureModule>> m_modules;
    };
}
