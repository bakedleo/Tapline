using System.Runtime.InteropServices;
using Microsoft.UI.Dispatching;
using Windows.Media;
using Windows.Storage.Streams;

namespace Tapline.App.Services;

/// <summary>
/// Keys for AirPlay:
///  - a Windows media session (System Media Transport Controls): the keyboard's Play/Pause, Next, Previous and
///    Stop keys, the Windows media flyout, the lock screen and headset buttons reach the sender. "Playing" only
///    while AirPlay audio flows, so the keys go back to Spotify or a browser when it stops.
///  - Ctrl+Alt+M (mini player), Ctrl+Alt+Up/Down (AirPlay volume): RegisterHotKey, no hook.
///  - opt-in: the keyboard's volume keys change the AirPlay volume while receiving (a low-level keyboard hook,
///    which passes every key through when nothing is received).
/// </summary>
public sealed class MediaKeys
{
    public static MediaKeys Instance { get; } = new();

    const int HotkeyMiniPlayer = 1, HotkeyVolumeUp = 2, HotkeyVolumeDown = 3;
    DispatcherQueue? _ui;
    SystemMediaTransportControls? _smtc;
    IntPtr _hotkeyWindow;
    WndProc? _wndProc;           // kept alive for the native window
    LowLevelKeyboardProc? _hookProc;
    IntPtr _hook;
    DateTime _stoppedAt = DateTime.MinValue;
    bool _wasReceiving;
    int _shownArtwork = -2;
    double _beforeMute = -15;

    /// <summary>Called on the UI thread once the main window exists.</summary>
    public void Start(IntPtr mainWindow)
    {
        _ui = DispatcherQueue.GetForCurrentThread();
        try
        {
            _smtc = SystemMediaTransportControlsInterop.GetForWindow(mainWindow);
            _smtc.ButtonPressed += (_, e) => _ui.TryEnqueue(() => OnButton(e.Button));
            _smtc.PlaybackPositionChangeRequested += (s, e) => _ui.TryEnqueue(() => { _ = NowPlaying.Instance.SeekTo((long)e.RequestedPlaybackPosition.TotalMilliseconds); });
            _smtc.IsPlayEnabled = _smtc.IsPauseEnabled = _smtc.IsNextEnabled = _smtc.IsPreviousEnabled = _smtc.IsStopEnabled = true;
        }
        catch (Exception)
        {
            _smtc = null;
        }
        CreateHotkeyWindow();
        NowPlaying.Instance.Changed += () => _ui.TryEnqueue(Update);
        AppSettings.Changed += () => _ui.TryEnqueue(ApplySettings);
        ApplySettings();
        NowPlaying.Instance.AddUser();
    }

    void ApplySettings()
    {
        UnregisterHotKey(_hotkeyWindow, HotkeyMiniPlayer);
        UnregisterHotKey(_hotkeyWindow, HotkeyVolumeUp);
        UnregisterHotKey(_hotkeyWindow, HotkeyVolumeDown);
        if (AppSettings.Hotkeys)
        {
            const uint mods = 0x0001 | 0x0002 | 0x4000;   // Alt, Ctrl, no repeat
            RegisterHotKey(_hotkeyWindow, HotkeyMiniPlayer, mods, 0x4D);       // M
            RegisterHotKey(_hotkeyWindow, HotkeyVolumeUp, 0x0001 | 0x0002, 0x26);   // Up (repeats)
            RegisterHotKey(_hotkeyWindow, HotkeyVolumeDown, 0x0001 | 0x0002, 0x28); // Down
        }
        if (AppSettings.VolumeKeys && _hook == IntPtr.Zero)
        {
            _hookProc = HookProc;
            _hook = SetWindowsHookEx(13, _hookProc, GetModuleHandle(null), 0);   // WH_KEYBOARD_LL
        }
        else if (!AppSettings.VolumeKeys && _hook != IntPtr.Zero)
        {
            UnhookWindowsHookEx(_hook);
            _hook = IntPtr.Zero;
        }
        Update();
    }

    void OnButton(SystemMediaTransportControlsButton button)
    {
        var command = button switch
        {
            SystemMediaTransportControlsButton.Play => "play",
            SystemMediaTransportControlsButton.Pause => "pause",
            SystemMediaTransportControlsButton.Stop => "pause",   // pauses the sender; doesn't disconnect
            SystemMediaTransportControlsButton.Next => "nextitem",
            SystemMediaTransportControlsButton.Previous => "previtem",
            _ => null,
        };
        if (command != null) _ = NowPlaying.Instance.Command(command);
    }

    void Update()
    {
        if (_smtc == null) return;
        var np = NowPlaying.Instance;
        if (_wasReceiving && !np.Receiving) _stoppedAt = DateTime.UtcNow;
        _wasReceiving = np.Receiving;
        // the session: on while receiving and for a minute after a pause (Play resumes it), then given back
        var active = AppSettings.MediaKeys && np.CanControl && (np.Receiving || DateTime.UtcNow - _stoppedAt < TimeSpan.FromMinutes(1));
        _smtc.IsEnabled = active;
        if (!active) return;
        _smtc.PlaybackStatus = np.Receiving ? MediaPlaybackStatus.Playing : MediaPlaybackStatus.Paused;
        var display = _smtc.DisplayUpdater;
        display.Type = MediaPlaybackType.Music;
        display.MusicProperties.Title = np.Title.Length > 0 ? np.Title : "AirPlay";
        display.MusicProperties.Artist = np.Artist;
        display.MusicProperties.AlbumTitle = np.Album;
        if (np.ArtworkVersion != _shownArtwork)
        {
            _shownArtwork = np.ArtworkVersion;
            if (np.Artwork is byte[] art)
            {
                display.Thumbnail = RandomAccessStreamReference.CreateFromStream(new MemoryStream(art).AsRandomAccessStream());
            }
            else display.Thumbnail = null;
        }
        display.Update();
        if (np.DurationMs > 0 && np.PositionMs >= 0)
        {
            _smtc.UpdateTimelineProperties(new SystemMediaTransportControlsTimelineProperties
            {
                StartTime = TimeSpan.Zero,
                EndTime = TimeSpan.FromMilliseconds(np.DurationMs),
                MinSeekTime = TimeSpan.Zero,
                MaxSeekTime = TimeSpan.FromMilliseconds(np.DurationMs),
                Position = TimeSpan.FromMilliseconds(np.PositionMs),
            });
        }
    }

    void Volume(int direction)
    {
        var np = NowPlaying.Instance;
        if (!np.Connected) return;   // no sender: nothing to change
        _ = np.StepVolume(direction);
        App.ShowVolume(np.VolumeDb);
    }

    void ToggleMute()
    {
        var np = NowPlaying.Instance;
        if (np.VolumeDb <= -144) _ = np.SetVolume(_beforeMute);
        else { _beforeMute = np.VolumeDb; _ = np.SetVolume(-144); }
        App.ShowVolume(np.VolumeDb);
    }

    // the volume keys while AirPlay audio is received (opt-in); every other key, and these when nothing plays, pass on
    IntPtr HookProc(int code, IntPtr wParam, IntPtr lParam)
    {
        if (code >= 0 && NowPlaying.Instance.Receiving)
        {
            var vk = Marshal.ReadInt32(lParam);
            var down = wParam == 0x0100 || wParam == 0x0104;   // WM_KEYDOWN, WM_SYSKEYDOWN
            if (vk is 0xAD or 0xAE or 0xAF)
            {
                if (down)
                    _ui?.TryEnqueue(() => { if (vk == 0xAD) ToggleMute(); else Volume(vk == 0xAF ? 1 : -1); });
                return 1;
            }
        }
        return CallNextHookEx(IntPtr.Zero, code, wParam, lParam);
    }

    void CreateHotkeyWindow()
    {
        _wndProc = (hwnd, msg, wParam, lParam) =>
        {
            if (msg == 0x0312)   // WM_HOTKEY
            {
                switch ((int)wParam)
                {
                    case HotkeyMiniPlayer: AppSettings.MiniPlayer = !AppSettings.MiniPlayer; break;
                    case HotkeyVolumeUp: Volume(1); break;
                    case HotkeyVolumeDown: Volume(-1); break;
                }
                return IntPtr.Zero;
            }
            return DefWindowProc(hwnd, msg, wParam, lParam);
        };
        var wc = new WNDCLASSEX
        {
            cbSize = (uint)Marshal.SizeOf<WNDCLASSEX>(),
            lpfnWndProc = Marshal.GetFunctionPointerForDelegate(_wndProc),
            hInstance = GetModuleHandle(null),
            lpszClassName = "TaplineHotkeys",
        };
        RegisterClassEx(ref wc);
        _hotkeyWindow = CreateWindowEx(0, "TaplineHotkeys", "", 0, 0, 0, 0, 0, new IntPtr(-3), IntPtr.Zero, wc.hInstance, IntPtr.Zero);   // HWND_MESSAGE
    }

    delegate IntPtr WndProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
    delegate IntPtr LowLevelKeyboardProc(int code, IntPtr wParam, IntPtr lParam);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct WNDCLASSEX
    {
        public uint cbSize, style;
        public IntPtr lpfnWndProc;
        public int cbClsExtra, cbWndExtra;
        public IntPtr hInstance, hIcon, hCursor, hbrBackground;
        public string? lpszMenuName, lpszClassName;
        public IntPtr hIconSm;
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern ushort RegisterClassEx(ref WNDCLASSEX wc);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateWindowEx(uint exStyle, string cls, string name, uint style, int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);
    [DllImport("user32.dll")] static extern IntPtr DefWindowProc(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool RegisterHotKey(IntPtr hwnd, int id, uint mods, uint vk);
    [DllImport("user32.dll")] static extern bool UnregisterHotKey(IntPtr hwnd, int id);
    [DllImport("user32.dll")] static extern IntPtr SetWindowsHookEx(int id, LowLevelKeyboardProc proc, IntPtr module, uint thread);
    [DllImport("user32.dll")] static extern bool UnhookWindowsHookEx(IntPtr hook);
    [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr hook, int code, IntPtr wParam, IntPtr lParam);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern IntPtr GetModuleHandle(string? name);
}
