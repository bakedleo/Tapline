#pragma once

#include <nlohmann/json.hpp>

#include <atomic>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <vector>

namespace tapline::core
{
    using json = nlohmann::json;

    // JSON-RPC 2.0 over a local named pipe (\\.\pipe\<name>), one JSON message per line (UTF-8, '\n').
    //
    // Requests: {"jsonrpc":"2.0","id":1,"method":"settings.get","params":{...}}
    // Notifications from the service: {"jsonrpc":"2.0","method":"meters","params":{...}} to clients that called
    // "events.subscribe".
    //
    // The pipe is local only (remote clients are rejected). Its ACL allows SYSTEM, Administrators and
    // interactively signed-in users.
    class RpcError : public std::runtime_error
    {
    public:
        RpcError(int code, const std::string& message) : std::runtime_error(message), code(code) {}
        const int code;
    };

    class IRpcRegistry
    {
    public:
        using Handler = std::function<json(const json& params)>;

        virtual ~IRpcRegistry() = default;
        virtual void Register(const std::string& method, Handler handler) = 0;
        virtual void Broadcast(const std::string& method, const json& params) = 0;
    };

    class RpcServer : public IRpcRegistry
    {
    public:
        explicit RpcServer(std::wstring pipeName);
        ~RpcServer();

        void Register(const std::string& method, Handler handler) override;
        void Broadcast(const std::string& method, const json& params) override;

        void Start();
        void Stop();

        size_t ClientCount() const;

    private:
        struct Client;

        void AcceptLoop();
        void ClientLoop(std::shared_ptr<Client> client);
        json Dispatch(const json& request, Client& client);

        const std::wstring m_pipeName;
        std::atomic_bool m_stop{ false };
        std::thread m_acceptThread;
        void* m_stopEvent = nullptr;

        mutable std::mutex m_mtx;
        std::map<std::string, Handler> m_handlers;
        std::vector<std::shared_ptr<Client>> m_clients;
        std::vector<std::pair<std::shared_ptr<Client>, std::thread>> m_clientThreads;
    };

    // a client for tools and tests (the tray app has its own in C#)
    class RpcClient
    {
    public:
        explicit RpcClient(const std::wstring& pipeName, unsigned timeoutMs = 2000);
        ~RpcClient();

        json Call(const std::string& method, const json& params = json::object());

    private:
        void* m_pipe = nullptr;
        int m_nextId = 1;
        std::string m_buffer;
    };
}
