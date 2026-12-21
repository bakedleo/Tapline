#include "tapline/core/Rpc.h"
#include "tapline/core/Paths.h"

#include <spdlog/spdlog.h>
#include <windows.h>
#include <sddl.h>

#include <condition_variable>
#include <deque>

namespace tapline::core
{
    namespace
    {
        constexpr DWORD BufferSize = 64 * 1024;
        constexpr size_t MaxLine = 1024 * 1024;
        // what may wait for a client that doesn't read (a hung app); past it the client is disconnected
        constexpr size_t MaxQueuedMessages = 4096;
        constexpr size_t MaxQueuedBytes = 32 * 1024 * 1024;

        // SYSTEM, Administrators, interactive users: read/write; nobody else, no network
        constexpr wchar_t PipeSddl[] = L"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)(D;;GA;;;NU)";

        bool WriteAll(HANDLE pipe, HANDLE event, const std::string& data)
        {
            OVERLAPPED ov{};
            ov.hEvent = event;
            DWORD written = 0;

            if (!::WriteFile(pipe, data.data(), static_cast<DWORD>(data.size()), nullptr, &ov))
            {
                if (::GetLastError() != ERROR_IO_PENDING)
                {
                    return false;
                }
            }
            if (!::GetOverlappedResult(pipe, &ov, &written, TRUE))
            {
                return false;
            }
            return written == data.size();
        }
    }

    struct RpcServer::Client
    {
        HANDLE pipe = INVALID_HANDLE_VALUE;
        HANDLE writeEvent = nullptr;
        std::atomic_bool subscribed{ false };
        std::atomic_bool closed{ false };
        std::atomic_bool done{ false };   // its thread has finished

        // the messages to write: Send only queues them (the caller never waits for the client), WriteLoop writes
        std::mutex queueMtx;
        std::condition_variable queueCv;
        std::deque<std::string> queue;
        size_t queuedBytes = 0;

        bool Send(const json& message)
        {
            std::string line = message.dump(-1, ' ', false, json::error_handler_t::replace) + "\n";
            bool tooSlow = false;
            {
                const std::lock_guard<std::mutex> guard(queueMtx);

                if (closed)
                {
                    return false;
                }
                tooSlow = queue.size() >= MaxQueuedMessages || (!queue.empty() && queuedBytes + line.size() > MaxQueuedBytes);

                if (!tooSlow)
                {
                    queuedBytes += line.size();
                    queue.push_back(std::move(line));
                }
            }
            if (tooSlow)
            {
                spdlog::warn("rpc: a client stopped reading, disconnecting it");
                Close();
                return false;
            }
            queueCv.notify_one();
            return true;
        }

        void WriteLoop()
        {
            for (;;)
            {
                std::string line;
                {
                    std::unique_lock<std::mutex> lock(queueMtx);
                    queueCv.wait(lock, [this] { return closed || !queue.empty(); });

                    if (closed)
                    {
                        return;
                    }
                    line = std::move(queue.front());
                    queue.pop_front();
                    queuedBytes -= line.size();
                }
                if (!WriteAll(pipe, writeEvent, line))
                {
                    Close();
                    return;
                }
            }
        }

        // ends the connection: pending and later reads and writes fail
        void Close()
        {
            {
                const std::lock_guard<std::mutex> guard(queueMtx);

                if (closed.exchange(true))
                {
                    return;
                }
                queue.clear();
                queuedBytes = 0;
            }
            queueCv.notify_all();
            ::CancelIoEx(pipe, nullptr);
            ::DisconnectNamedPipe(pipe);
        }

        ~Client()
        {
            if (pipe != INVALID_HANDLE_VALUE)
            {
                ::CloseHandle(pipe);
            }
            if (writeEvent)
            {
                ::CloseHandle(writeEvent);
            }
        }
    };

    RpcServer::RpcServer(std::wstring pipeName)
        : m_pipeName(L"\\\\.\\pipe\\" + std::move(pipeName))
    {
        m_stopEvent = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
    }

    RpcServer::~RpcServer()
    {
        Stop();
        ::CloseHandle(m_stopEvent);
    }

    void RpcServer::Register(const std::string& method, Handler handler)
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_handlers[method] = std::move(handler);
    }

    void RpcServer::Broadcast(const std::string& method, const json& params)
    {
        std::vector<std::shared_ptr<Client>> clients;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            clients = m_clients;
        }
        const json message{ { "jsonrpc", "2.0" }, { "method", method }, { "params", params } };

        for (auto& client : clients)
        {
            if (client->subscribed && !client->closed)
            {
                client->Send(message);
            }
        }
    }

    size_t RpcServer::ClientCount() const
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        return m_clients.size();
    }

    void RpcServer::Start()
    {
        m_stop = false;
        ::ResetEvent(m_stopEvent);

        Register("rpc.ping", [](const json&) { return json{ { "pong", true } }; });
        Register("rpc.methods", [this](const json&) {
            json list = json::array();
            const std::lock_guard<std::mutex> guard(m_mtx);
            for (auto& [name, handler] : m_handlers)
            {
                list.push_back(name);
            }
            return list;
        });
        m_acceptThread = std::thread([this] { AcceptLoop(); });
    }

    void RpcServer::Stop()
    {
        if (!m_acceptThread.joinable())
        {
            return;
        }
        m_stop = true;
        ::SetEvent(m_stopEvent);
        m_acceptThread.join();

        std::vector<std::pair<std::shared_ptr<Client>, std::thread>> threads;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);

            for (auto& client : m_clients)
            {
                client->Close();
            }
            threads.swap(m_clientThreads);
        }
        for (auto& [client, thread] : threads)
        {
            if (thread.joinable())
            {
                thread.join();
            }
        }
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_clients.clear();
    }

    void RpcServer::AcceptLoop()
    {
        PSECURITY_DESCRIPTOR sd = nullptr;
        ::ConvertStringSecurityDescriptorToSecurityDescriptorW(PipeSddl, SDDL_REVISION_1, &sd, nullptr);
        SECURITY_ATTRIBUTES sa{ sizeof(sa), sd, FALSE };
        HANDLE connectEvent = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);

        while (!m_stop)
        {
            HANDLE pipe = ::CreateNamedPipeW(m_pipeName.c_str(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES, BufferSize, BufferSize, 0, sd ? &sa : nullptr);

            if (pipe == INVALID_HANDLE_VALUE)
            {
                spdlog::error("rpc: CreateNamedPipe failed: {}", ::GetLastError());
                if (::WaitForSingleObject(m_stopEvent, 1000) == WAIT_OBJECT_0)
                {
                    break;
                }
                continue;
            }
            OVERLAPPED ov{};
            ::ResetEvent(connectEvent);
            ov.hEvent = connectEvent;
            bool connected = ::ConnectNamedPipe(pipe, &ov) != FALSE;

            if (!connected)
            {
                const DWORD err = ::GetLastError();

                if (err == ERROR_PIPE_CONNECTED)
                {
                    connected = true;
                }
                else if (err == ERROR_IO_PENDING)
                {
                    HANDLE handles[] = { connectEvent, m_stopEvent };
                    const DWORD wait = ::WaitForMultipleObjects(2, handles, FALSE, INFINITE);

                    if (wait == WAIT_OBJECT_0)
                    {
                        DWORD dummy = 0;
                        connected = ::GetOverlappedResult(pipe, &ov, &dummy, FALSE) != FALSE;
                    }
                    else
                    {
                        ::CancelIoEx(pipe, &ov);
                        DWORD dummy = 0;
                        ::GetOverlappedResult(pipe, &ov, &dummy, TRUE);
                    }
                }
            }
            if (!connected || m_stop)
            {
                ::CloseHandle(pipe);
                continue;
            }
            auto client = std::make_shared<Client>();
            client->pipe = pipe;
            client->writeEvent = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);

            const std::lock_guard<std::mutex> guard(m_mtx);

            // the threads of clients that have left
            std::erase_if(m_clientThreads, [](auto& entry) {
                if (!entry.first->done)
                {
                    return false;
                }
                entry.second.join();
                return true;
            });
            m_clients.push_back(client);
            m_clientThreads.emplace_back(client, std::thread([this, client] { ClientLoop(client); }));
        }
        ::CloseHandle(connectEvent);
        ::LocalFree(sd);
    }

    void RpcServer::ClientLoop(std::shared_ptr<Client> client)
    {
        HANDLE readEvent = ::CreateEventW(nullptr, TRUE, FALSE, nullptr);
        std::string buffer;
        std::vector<char> chunk(BufferSize);
        std::thread writer([&client] { client->WriteLoop(); });

        while (!m_stop && !client->closed)
        {
            OVERLAPPED ov{};
            ov.hEvent = readEvent;
            ::ResetEvent(readEvent);
            DWORD read = 0;

            if (!::ReadFile(client->pipe, chunk.data(), static_cast<DWORD>(chunk.size()), nullptr, &ov) &&
                ::GetLastError() != ERROR_IO_PENDING)
            {
                break;
            }
            HANDLE handles[] = { readEvent, m_stopEvent };

            if (::WaitForMultipleObjects(2, handles, FALSE, INFINITE) != WAIT_OBJECT_0)
            {
                ::CancelIoEx(client->pipe, &ov);
                ::GetOverlappedResult(client->pipe, &ov, &read, TRUE);
                break;
            }
            if (!::GetOverlappedResult(client->pipe, &ov, &read, FALSE) || read == 0)
            {
                break;
            }
            buffer.append(chunk.data(), read);

            if (buffer.size() > MaxLine && buffer.find('\n') == std::string::npos)
            {
                spdlog::warn("rpc: a client sent an oversized message, disconnecting it");
                break;
            }
            size_t pos;

            while ((pos = buffer.find('\n')) != std::string::npos)
            {
                const std::string line = buffer.substr(0, pos);
                buffer.erase(0, pos + 1);

                if (line.find_first_not_of(" \r\t") == std::string::npos)
                {
                    continue;
                }
                json response;

                try
                {
                    response = Dispatch(json::parse(line), *client);
                }
                catch (const json::exception&)
                {
                    response = { { "jsonrpc", "2.0" }, { "id", nullptr },
                        { "error", { { "code", -32700 }, { "message", "parse error" } } } };
                }
                if (!response.is_null() && !client->Send(response))
                {
                    break;
                }
            }
        }
        client->Close();
        writer.join();
        ::CloseHandle(readEvent);

        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            std::erase(m_clients, client);
        }
        client->done = true;
    }

    json RpcServer::Dispatch(const json& request, Client& client)
    {
        const json id = request.contains("id") ? request["id"] : json();
        const std::string method = request.value("method", "");
        const json params = request.contains("params") ? request["params"] : json::object();

        auto error = [&](int code, const std::string& message) {
            return json{ { "jsonrpc", "2.0" }, { "id", id }, { "error", { { "code", code }, { "message", message } } } };
        };

        if (method == "events.subscribe")
        {
            client.subscribed = params.value("on", true);
            return { { "jsonrpc", "2.0" }, { "id", id }, { "result", { { "subscribed", client.subscribed.load() } } } };
        }
        Handler handler;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            const auto it = m_handlers.find(method);

            if (it == m_handlers.end())
            {
                return error(-32601, "method not found: " + method);
            }
            handler = it->second;
        }
        try
        {
            json result = handler(params);
            return id.is_null() ? json() : json{ { "jsonrpc", "2.0" }, { "id", id }, { "result", result } };
        }
        catch (const RpcError& e)
        {
            return error(e.code, e.what());
        }
        catch (const std::exception& e)
        {
            spdlog::warn("rpc: {} failed: {}", method, e.what());
            return error(-32000, e.what());
        }
    }

    RpcClient::RpcClient(const std::wstring& pipeName, unsigned timeoutMs)
    {
        const std::wstring name = L"\\\\.\\pipe\\" + pipeName;

        // WaitNamedPipe fails at once while no instance exists (the server is starting): retry until the timeout
        const ULONGLONG deadline = ::GetTickCount64() + timeoutMs;

        while (!::WaitNamedPipeW(name.c_str(), timeoutMs))
        {
            if (::GetTickCount64() >= deadline)
            {
                throw std::runtime_error("the Tapline service is not running");
            }
            ::Sleep(20);
        }
        m_pipe = ::CreateFileW(name.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING, 0, nullptr);

        if (m_pipe == INVALID_HANDLE_VALUE)
        {
            m_pipe = nullptr;
            throw std::runtime_error("can't connect to the Tapline service: " + std::to_string(::GetLastError()));
        }
    }

    RpcClient::~RpcClient()
    {
        if (m_pipe)
        {
            ::CloseHandle(m_pipe);
        }
    }

    json RpcClient::Call(const std::string& method, const json& params)
    {
        const int id = m_nextId++;
        const std::string line = json{ { "jsonrpc", "2.0" }, { "id", id }, { "method", method }, { "params", params } }.dump() + "\n";
        DWORD written = 0;

        if (!::WriteFile(m_pipe, line.data(), static_cast<DWORD>(line.size()), &written, nullptr))
        {
            throw std::runtime_error("write to the service failed");
        }
        for (;;)
        {
            size_t pos = m_buffer.find('\n');

            while (pos != std::string::npos)
            {
                json message = json::parse(m_buffer.substr(0, pos));
                m_buffer.erase(0, pos + 1);

                if (message.contains("id") && message["id"] == id)
                {
                    if (message.contains("error"))
                    {
                        throw RpcError(message["error"].value("code", -1), message["error"].value("message", "error"));
                    }
                    return message["result"];
                }
                pos = m_buffer.find('\n');
            }
            char chunk[8192];
            DWORD read = 0;

            if (!::ReadFile(m_pipe, chunk, sizeof(chunk), &read, nullptr) || read == 0)
            {
                throw std::runtime_error("the service closed the connection");
            }
            m_buffer.append(chunk, read);
        }
    }
}
