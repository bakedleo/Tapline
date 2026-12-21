using System.IO.Pipes;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Tapline.App.Services;

/// <summary>
/// JSON-RPC 2.0 client for the Tapline service's pipe (\\.\pipe\Tapline), one JSON message per line.
/// Reconnects by itself; raises Notification for "meters", "airplay.status", "settings.changed".
/// </summary>
public sealed class ServiceClient : IDisposable
{
    public static ServiceClient Instance { get; } = new();

    private readonly SemaphoreSlim _writeLock = new(1, 1);
    private readonly Dictionary<int, TaskCompletionSource<JsonNode?>> _pending = new();
    private readonly CancellationTokenSource _cts = new();
    private NamedPipeClientStream? _pipe;
    private StreamWriter? _writer;
    private int _nextId;
    private bool _started;

    public event Action<string, JsonNode?>? Notification;
    public event Action<bool>? ConnectionChanged;
    public bool IsConnected { get; private set; }

    public void Start()
    {
        if (_started) return;
        _started = true;
        _ = Task.Run(ConnectLoop);
    }

    private async Task ConnectLoop()
    {
        while (!_cts.IsCancellationRequested)
        {
            try
            {
                var pipe = new NamedPipeClientStream(".", "Tapline", PipeDirection.InOut, PipeOptions.Asynchronous);
                await pipe.ConnectAsync(2000, _cts.Token);
                _pipe = pipe;
                _writer = new StreamWriter(pipe, new UTF8Encoding(false)) { AutoFlush = true, NewLine = "\n" };
                SetConnected(true);
                await SendAsync(new JsonObject { ["jsonrpc"] = "2.0", ["id"] = Interlocked.Increment(ref _nextId), ["method"] = "events.subscribe", ["params"] = new JsonObject { ["on"] = true } });
                await ReadLoop(pipe);
            }
            catch (OperationCanceledException) when (_cts.IsCancellationRequested)
            {
                return;
            }
            catch
            {
            }
            SetConnected(false);
            FailPending();
            try { await Task.Delay(1500, _cts.Token); } catch { return; }
        }
    }

    private async Task ReadLoop(NamedPipeClientStream pipe)
    {
        using var reader = new StreamReader(pipe, new UTF8Encoding(false));
        while (!_cts.IsCancellationRequested)
        {
            var line = await reader.ReadLineAsync(_cts.Token);
            if (line == null) break;
            if (string.IsNullOrWhiteSpace(line)) continue;
            JsonNode? message;
            try { message = JsonNode.Parse(line); } catch { continue; }
            if (message == null) continue;

            if (message["id"] is JsonValue idValue && idValue.TryGetValue<int>(out var id))
            {
                TaskCompletionSource<JsonNode?>? tcs;
                lock (_pending) { _pending.Remove(id, out tcs); }
                if (tcs == null) continue;
                if (message["error"] is JsonNode error)
                    tcs.TrySetException(new ServiceException(error["message"]?.GetValue<string>() ?? "error"));
                else
                    tcs.TrySetResult(message["result"]?.DeepClone());
            }
            else if (message["method"]?.GetValue<string>() is string method)
            {
                // a handler's mistake must not end the connection
                try { Notification?.Invoke(method, message["params"]?.DeepClone()); }
                catch (Exception e) { App.LogError("notification " + method, e); }
            }
        }
    }

    private void SetConnected(bool connected)
    {
        if (IsConnected == connected) return;
        IsConnected = connected;
        ConnectionChanged?.Invoke(connected);
    }

    private void FailPending()
    {
        lock (_pending)
        {
            foreach (var tcs in _pending.Values) tcs.TrySetException(new ServiceException("The Tapline service is not running."));
            _pending.Clear();
        }
    }

    private async Task SendAsync(JsonObject message)
    {
        await _writeLock.WaitAsync();
        try
        {
            if (_writer == null) throw new ServiceException("The Tapline service is not running.");
            await _writer.WriteLineAsync(message.ToJsonString());
        }
        catch (Exception e) when (e is IOException or ObjectDisposedException or InvalidOperationException)
        {
            throw new ServiceException("The Tapline service is not running.");   // it stopped a moment ago
        }
        finally { _writeLock.Release(); }
    }

    public async Task<JsonNode?> CallAsync(string method, JsonObject? parameters = null, int timeoutMs = 5000)
    {
        if (!IsConnected) throw new ServiceException("The Tapline service is not running.");
        var id = Interlocked.Increment(ref _nextId);
        var tcs = new TaskCompletionSource<JsonNode?>(TaskCreationOptions.RunContinuationsAsynchronously);
        lock (_pending) { _pending[id] = tcs; }
        try
        {
            await SendAsync(new JsonObject { ["jsonrpc"] = "2.0", ["id"] = id, ["method"] = method, ["params"] = parameters ?? new JsonObject() });
        }
        catch
        {
            lock (_pending) { _pending.Remove(id); }
            throw;
        }
        var done = await Task.WhenAny(tcs.Task, Task.Delay(timeoutMs));
        if (done != tcs.Task)
        {
            lock (_pending) { _pending.Remove(id); }
            throw new ServiceException("The Tapline service did not answer.");
        }
        return await tcs.Task;
    }

    public Task<JsonNode?> SetSettingsAsync(string section, JsonObject values) =>
        CallAsync("settings.set", new JsonObject { ["section"] = section, ["values"] = values });

    public void Dispose()
    {
        _cts.Cancel();
        _pipe?.Dispose();
    }
}

public sealed class ServiceException(string message) : Exception(message);
