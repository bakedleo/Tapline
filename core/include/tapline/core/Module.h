#pragma once

#include "tapline/core/Rpc.h"
#include "tapline/core/Settings.h"

#include <memory>

#include <winsock2.h>
#include <windows.h>
#include "LayerCake.h"
#include <string>

class DnsSD;   // AppleCore (engine/sonoraplay/inc/dnssd.h)

namespace tapline::core
{
    class FeedDirectoryWriter;

    // What the service hands every feature module. Shared Apple pieces live here, so a later module
    // (AirDrop, AirPlay sending, ...) reuses them instead of starting its own.
    struct ModuleContext
    {
        Settings& settings;
        IRpcRegistry& rpc;
        SharedPtr<DnsSD> dnsSD;                // mDNS / DNS-SD (Windows DnsService API, or Bonjour if forced)
        std::shared_ptr<FeedDirectoryWriter> feedDirectory; // the OBS feeds' directory (receivers by name)
        bool globalObjects = true;             // shared memory in Global\ (the service), else Local\ (console runs)
        bool console = false;                  // the service runs in a console (development)
    };

    // A feature: AirPlay receive today; later AirDrop, AirPlay send, ...
    class IFeatureModule
    {
    public:
        virtual ~IFeatureModule() = default;

        // short id, also its settings section prefix and RPC namespace ("airplay")
        virtual std::string Id() const = 0;

        // registers settings defaults and RPC methods; called before Start
        virtual void Configure(ModuleContext& context) = 0;
        virtual void Start() = 0;
        virtual void Stop() noexcept = 0;

        // health checks shown on the Advanced page: [{ "id", "label", "ok", "detail" }]
        virtual json Health() { return json::array(); }
        // live state for the Overview page
        virtual json Status() { return json::object(); }
    };

    using ModuleFactory = std::unique_ptr<IFeatureModule> (*)();
}
