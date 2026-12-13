#include "tapline/core/Network.h"
#include "tapline/core/Paths.h"

#include <winsock2.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <netlistmgr.h>
#include <wrl/client.h>

namespace tapline::core
{
    std::vector<NetworkAdapter> ListAdapters()
    {
        std::vector<NetworkAdapter> result;
        ULONG size = 16 * 1024;
        std::vector<uint8_t> buffer(size);
        auto* addresses = reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buffer.data());
        ULONG rc = ::GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER, nullptr, addresses, &size);

        if (rc == ERROR_BUFFER_OVERFLOW)
        {
            buffer.resize(size);
            addresses = reinterpret_cast<IP_ADAPTER_ADDRESSES*>(buffer.data());
            rc = ::GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER, nullptr, addresses, &size);
        }
        if (rc != NO_ERROR)
        {
            return result;
        }
        for (auto* a = addresses; a; a = a->Next)
        {
            if (a->OperStatus != IfOperStatusUp || a->IfType == IF_TYPE_SOFTWARE_LOOPBACK || !a->FirstUnicastAddress)
            {
                continue;
            }
            NetworkAdapter adapter;
            adapter.ifIndex = a->IfIndex;
            adapter.name = ToUtf8(a->FriendlyName ? a->FriendlyName : L"");
            char ip[INET_ADDRSTRLEN]{};
            auto* sin = reinterpret_cast<sockaddr_in*>(a->FirstUnicastAddress->Address.lpSockaddr);
            ::inet_ntop(AF_INET, &sin->sin_addr, ip, sizeof(ip));
            adapter.ipv4 = ip;
            result.push_back(std::move(adapter));
        }
        return result;
    }

    std::vector<NetworkProfile> ConnectedNetworks()
    {
        std::vector<NetworkProfile> result;
        const HRESULT init = ::CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        {
            Microsoft::WRL::ComPtr<INetworkListManager> manager;

            if (SUCCEEDED(::CoCreateInstance(CLSID_NetworkListManager, nullptr, CLSCTX_ALL, IID_PPV_ARGS(&manager))))
            {
                Microsoft::WRL::ComPtr<IEnumNetworks> networks;

                if (SUCCEEDED(manager->GetNetworks(NLM_ENUM_NETWORK_CONNECTED, networks.GetAddressOf())))
                {
                    Microsoft::WRL::ComPtr<INetwork> network;
                    ULONG fetched = 0;

                    while (networks->Next(1, network.ReleaseAndGetAddressOf(), &fetched) == S_OK && fetched)
                    {
                        NetworkProfile profile;
                        BSTR name = nullptr;

                        if (SUCCEEDED(network->GetName(&name)) && name)
                        {
                            profile.name = ToUtf8(std::wstring(name, ::SysStringLen(name)));
                        }
                        ::SysFreeString(name);
                        NLM_NETWORK_CATEGORY category = NLM_NETWORK_CATEGORY_PUBLIC;
                        network->GetCategory(&category);
                        profile.isPublic = category == NLM_NETWORK_CATEGORY_PUBLIC;
                        result.push_back(std::move(profile));
                    }
                }
            }
        }
        if (SUCCEEDED(init))
        {
            ::CoUninitialize();
        }
        return result;
    }
}
