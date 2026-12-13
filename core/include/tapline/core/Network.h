#pragma once

#include <cstdint>
#include <string>
#include <vector>

namespace tapline::core
{
    struct NetworkAdapter
    {
        uint32_t ifIndex = 0;
        std::string name;      // "Ethernet"
        std::string ipv4;      // first IPv4 address
    };

    struct NetworkProfile
    {
        std::string name;
        bool isPublic = false;
    };

    // up adapters with an IPv4 address, loopback left out
    std::vector<NetworkAdapter> ListAdapters();

    // the networks Windows is connected to and their category (Public hides AirPlay behind the firewall)
    std::vector<NetworkProfile> ConnectedNetworks();
}
