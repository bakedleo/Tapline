using System.Text.Json.Nodes;

namespace Tapline.App.Services;

/// <summary>
/// What plays on the receiver the player controls (the one receiving, else the one the settings window shows):
/// title, artist, artwork, progress (interpolated between the service's updates), volume, and the commands
/// back to the sender. Used by the mini player, the song popup and the Windows media session.
/// </summary>
public sealed class NowPlaying
{
    public static NowPlaying Instance { get; } = new();

    public string? Receiver { get; private set; }
    public string ReceiverName { get; private set; } = "";
    public bool Receiving { get; private set; }
    public bool CanControl { get; private set; }
    public bool AirPlay2 { get; private set; }
    public string Seek { get; private set; } = "unknown";   // AirPlay 2: unknown | yes | no (15 s skips instead)
    public string Title { get; private set; } = "";
    public string Artist { get; private set; } = "";
    public string Album { get; private set; } = "";
    public string Sender { get; private set; } = "";
    /// <summary>Its server is up: iPhones can see it (Error says why not).</summary>
    public bool Running { get; private set; }
    public string Error { get; private set; } = "";
    public double VolumeDb { get; private set; }
    public long DurationMs { get; private set; }
    public byte[]? Artwork { get; private set; }
    /// <summary>Counts up whenever Artwork is another picture.</summary>
    public int ArtworkVersion { get; private set; }
    /// <summary>A sender is there (playing or paused).</summary>
    public bool Connected => Receiving || Sender.Length > 0 || Title.Length > 0;

    long _positionMs = -1;
    DateTime _positionAt;

    /// <summary>Anything changed (status, artwork).</summary>
    public event Action? Changed;
    /// <summary>A new title (after the first): the song popup.</summary>
    public event Action? TrackChanged;

    readonly object _gate = new();
    string _artKey = "";       // the receiver and version Artwork belongs to (or is being fetched for)
    string _lastTitle = "", _lastArtist = "";
    int _trackChange;
    readonly System.Threading.Timer _poll;
    int _users;

    NowPlaying()
    {
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "airplay.status" && p != null) OnStatus(p, false);
        };
        ServiceClient.Instance.ConnectionChanged += connected => { if (connected) _ = Refresh(); else Clear(); };
        _poll = new System.Threading.Timer(state => { if (_users > 0) _ = Refresh(); }, null, 1000, 2000);
    }

    /// <summary>Something shows it: refresh every 2 s (the progress, a receiver that started playing).</summary>
    public void AddUser() { Interlocked.Increment(ref _users); _ = Refresh(); }
    public void RemoveUser() => Interlocked.Decrement(ref _users);

    public long PositionMs => _positionMs < 0 ? -1 :
        Math.Min(DurationMs > 0 ? DurationMs : long.MaxValue, _positionMs + (Receiving ? (long)(DateTime.UtcNow - _positionAt).TotalMilliseconds : 0));

    public async Task Refresh()
    {
        try
        {
            var list = await Receivers.RefreshAsync();
            // stay with the receiver shown while it plays; else one that plays; else the shown one while its sender
            // is still there (paused); else the one the settings window shows
            var current = list.FirstOrDefault(r => r.Id == Receiver);
            var pick = current is { Receiving: true } ? current.Id
                : list.FirstOrDefault(r => r.Receiving)?.Id ?? (current != null && Connected ? current.Id : Receivers.SelectedId);
            if (pick == null) return;
            if (await ServiceClient.Instance.CallAsync("airplay.status", new JsonObject { ["receiver"] = pick }) is JsonNode s) OnStatus(s, true);
        }
        catch (ServiceException) { }
    }

    void Clear()
    {
        lock (_gate)
        {
            Receiving = CanControl = AirPlay2 = Running = false;
            Title = Artist = Album = Sender = Error = "";
            DurationMs = 0;
            _positionMs = -1;
            SetArt("", null);
        }
        Changed?.Invoke();
    }

    void SetArt(string key, byte[]? data)
    {
        _artKey = key;
        if (Artwork == null && data == null) return;
        Artwork = data;
        ArtworkVersion++;
    }

    void OnStatus(JsonNode s, bool picked)
    {
        var id = s["receiver"]?.GetValue<string>();
        var receiving = s["receiving"]?.GetValue<bool>() ?? false;
        string? fetch = null;
        var newTrack = 0;
        lock (_gate)
        {
            if (id != Receiver)
            {
                // another receiver's news: only if it plays and ours doesn't
                if (!picked && (Receiving || (!receiving && (Receiver != null || id != Receivers.SelectedId)))) return;
                Receiver = id;
                SetArt("", null);
                _positionMs = -1;
            }
            ReceiverName = s["name"]?.GetValue<string>() ?? "";
            Running = s["running"]?.GetValue<bool>() ?? false;
            Error = s["error"]?.GetValue<string>() ?? "";
            Receiving = receiving;
            CanControl = s["canControl"]?.GetValue<bool>() ?? false;
            AirPlay2 = s["airplay2"]?.GetValue<bool>() ?? false;
            Seek = s["seek"]?.GetValue<string>() ?? "unknown";
            Title = s["track"]?.GetValue<string>() ?? "";
            Artist = s["artist"]?.GetValue<string>() ?? "";
            Album = s["album"]?.GetValue<string>() ?? "";
            Sender = s["senderAddress"]?.GetValue<string>() ?? "";
            VolumeDb = s["senderVolumeDb"]?.GetValue<double>() ?? 0;
            var position = s["positionMs"]?.GetValue<long>() ?? -1;
            DurationMs = s["durationMs"]?.GetValue<long>() ?? 0;
            // keep the interpolated position unless the service's differs by more than 1.5 s (a seek, a skip)
            if (position < 0 || _positionMs < 0 || Math.Abs(position - PositionMs) > 1500)
            {
                _positionMs = position;
                _positionAt = DateTime.UtcNow;
            }
            var artKey = s["hasArtwork"]?.GetValue<bool>() == true ? $"{id}:{s["artworkVersion"]?.GetValue<int>() ?? 0}" : "";
            if (artKey.Length == 0) SetArt("", null);
            else if (artKey != _artKey) _artKey = fetch = artKey;   // the old cover stays until the new one is here

            // a new song; the artist arriving after the title is still the same one
            if (Title.Length > 0 && (Title != _lastTitle || (Artist != _lastArtist && _lastArtist.Length > 0)))
            {
                if (receiving)
                {
                    newTrack = ++_trackChange;
                    _lastTitle = Title;
                    _lastArtist = Artist;
                }
            }
            else if (Title.Length > 0) _lastArtist = Artist;
        }
        Changed?.Invoke();
        if (fetch != null) _ = FetchArt(id, fetch);
        if (newTrack > 0) _ = AnnounceTrack(newTrack);
    }

    async Task FetchArt(string? receiver, string key)
    {
        byte[]? bytes = null;
        var failed = false;
        try
        {
            var art = await ServiceClient.Instance.CallAsync("airplay.artwork", new JsonObject { ["receiver"] = receiver });
            var data = art?["data"]?.GetValue<string>();
            if (!string.IsNullOrEmpty(data)) bytes = Convert.FromBase64String(data);
        }
        catch (Exception) { failed = true; }
        lock (_gate)
        {
            if (_artKey != key) return;   // a newer cover, another receiver or none meanwhile
            SetArt(failed ? "" : key, bytes);   // failed: the next status tries again
        }
        Changed?.Invoke();
    }

    // the artist and the cover often follow the title a moment later: one announcement for all of them
    async Task AnnounceTrack(int change)
    {
        await Task.Delay(400);
        if (change == _trackChange && Receiving) TrackChanged?.Invoke();
    }

    JsonObject Param(JsonObject? more = null)
    {
        var p = more ?? new JsonObject();
        if (Receiver != null) p["receiver"] = Receiver;
        return p;
    }

    public Task Command(string command) =>
        Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.remote", Param(new JsonObject { ["command"] = command })));

    public async Task SeekTo(long ms)
    {
        _positionMs = ms;
        _positionAt = DateTime.UtcNow;
        Changed?.Invoke();
        await Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.remote", Param(new JsonObject { ["command"] = "seek", ["positionMs"] = ms })));
    }

    /// <summary>AirPlay volume in dB (-30..0, below -30 mute); the sender's slider follows.</summary>
    public async Task SetVolume(double db)
    {
        VolumeDb = db < -30 ? -144 : Math.Clamp(db, -30, 0);
        await Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.setVolume", Param(new JsonObject { ["db"] = db, ["sync"] = true })));
    }

    /// <summary>Volume steps as the sender's own buttons (16 over 30 dB).</summary>
    public Task StepVolume(int direction)
    {
        var db = VolumeDb <= -144 ? -31 : VolumeDb;
        db = direction > 0 ? (db < -30 ? -30 : Math.Min(0, db + 1.875)) : (db - 1.875 < -30 ? -144 : db - 1.875);
        return SetVolume(db);
    }

    /// <summary>0..100 for display.</summary>
    public static int Percent(double db) => db <= -30 ? 0 : (int)Math.Round((db + 30) / 30 * 100);
}
