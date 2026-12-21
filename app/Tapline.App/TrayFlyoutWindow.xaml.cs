using System.Runtime.InteropServices;
using System.Text.Json.Nodes;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>
/// The flyout above the tray icon: the state, now playing with its buttons, and the live controls. It follows
/// NowPlaying (the receiver that plays, else the one the settings window shows).
/// </summary>
public sealed partial class TrayFlyoutWindow : Window
{
    const int WidthDip = 360;
    bool _loading;
    readonly Microsoft.UI.Dispatching.DispatcherQueueTimer _outside;
    long _hiddenAt = -10000;
    readonly Microsoft.UI.Dispatching.DispatcherQueueTimer _tick;
    readonly LateSend _speakerSend = new(), _streamSend = new();   // each slider has its own: one never drops the other's change
    string? _settingsOf;     // the receiver Stream and Pause show
    int _shownArtwork = -1;
    string _startError = "";
    DateTime _startingUntil;

    JsonObject Param(JsonObject? more = null)
    {
        var p = more ?? new JsonObject();
        if (NowPlaying.Instance.Receiver is string receiver) p["receiver"] = receiver;
        return p;
    }

    public TrayFlyoutWindow()
    {
        InitializeComponent();
        var presenter = OverlappedPresenter.CreateForContextMenu();
        presenter.IsAlwaysOnTop = true;
        AppWindow.SetPresenter(presenter);
        AppWindow.IsShownInSwitchers = false;
        Panel.SizeChanged += (_, _) => Fit();
        Activated += (_, e) => { if (e.WindowActivationState == WindowActivationState.Deactivated) HideFlyout(); };

        // Windows can leave the focus with the tray, and then no Deactivated comes: also close on a press outside
        _outside = DispatcherQueue.CreateTimer();
        _outside.Interval = TimeSpan.FromMilliseconds(50);
        _outside.Tick += (_, _) => { if (PressedOutside()) HideFlyout(); else Fit(); };

        _tick = DispatcherQueue.CreateTimer();
        _tick.Interval = TimeSpan.FromMilliseconds(500);
        _tick.Tick += (_, _) => ShowProgress();

        NowPlaying.Instance.Changed += () => DispatcherQueue.TryEnqueue(() => { if (AppWindow.IsVisible) Render(); });
        ServiceClient.Instance.ConnectionChanged += _ => DispatcherQueue.TryEnqueue(() =>
        {
            _settingsOf = null;
            _startError = "";
            _startingUntil = default;
            if (AppWindow.IsVisible) Render();
        });
        Render();
    }

    public void Toggle()
    {
        if (AppWindow.IsVisible) { HideFlyout(); return; }
        // the press on the tray icon just closed it: this click means close, not open again
        if (Environment.TickCount64 - _hiddenAt < 400) return;
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        var scale = Content.XamlRoot?.RasterizationScale ?? 1.0;
        // as tall as its content (the last height it had; Fit corrects it once laid out)
        var heightDip = Panel.ActualHeight > 0 ? Panel.ActualHeight : 400;
        int w = (int)(WidthDip * scale), h = (int)(Math.Ceiling(heightDip) * scale), margin = (int)(12 * scale);
        AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(area.X + area.Width - w - margin, area.Y + area.Height - h - margin, w, h));
        AppWindow.Show();
        Activate();
        // Activate alone leaves the focus with the tray
        SetForegroundWindow(WinRT.Interop.WindowNative.GetWindowHandle(this));
        PressedOutside();   // forget the click that opened it
        _outside.Start();
        _tick.Start();
        _settingsOf = null;
        NowPlaying.Instance.AddUser();
        Render();
    }

    // a mouse button went down since the last call, and the pointer is not over the flyout
    bool PressedOutside()
    {
        var pressed = false;
        foreach (var button in new[] { 1 /* VK_LBUTTON */, 2 /* VK_RBUTTON */, 4 /* VK_MBUTTON */ })
            pressed |= (GetAsyncKeyState(button) & 1) != 0;
        if (!pressed || !GetCursorPos(out var p)) return false;
        var pos = AppWindow.Position;
        var size = AppWindow.Size;
        return p.X < pos.X || p.Y < pos.Y || p.X >= pos.X + size.Width || p.Y >= pos.Y + size.Height;
    }

    [StructLayout(LayoutKind.Sequential)] struct Point { public int X, Y; }
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] static extern short GetAsyncKeyState(int key);
    [DllImport("user32.dll")] static extern bool GetCursorPos(out Point point);

    // keep the bottom edge, take the content's height
    void Fit()
    {
        if (!AppWindow.IsVisible || Panel.ActualHeight <= 0) return;
        var scale = Content.XamlRoot?.RasterizationScale ?? 1.0;
        int h = (int)(Math.Ceiling(Panel.ActualHeight) * scale);
        if (Math.Abs(h - AppWindow.Size.Height) < 2) return;
        var bottom = AppWindow.Position.Y + AppWindow.Size.Height;
        AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(AppWindow.Position.X, bottom - h, AppWindow.Size.Width, h));
    }

    public void HideFlyout()
    {
        _outside.Stop();
        if (!AppWindow.IsVisible) return;
        _hiddenAt = Environment.TickCount64;
        _tick.Stop();
        NowPlaying.Instance.RemoveUser();
        AppWindow.Hide();
    }

    void Render()
    {
        var np = NowPlaying.Instance;
        var running = ServiceClient.Instance.IsConnected;
        var starting = !running && DateTime.UtcNow < _startingUntil;
        var from = Receivers.List.Count > 1 && np.ReceiverName.Length > 0 ? $" on {np.ReceiverName}" : "";
        var idle = false;

        if (!running) StatusText.Text = starting ? "Starting the service…" : "Service is not running";
        else if (np.Receiving) StatusText.Text = np.Sender.Length > 0 ? $"Playing from {np.Sender}{from}" : "Playing" + from;
        else if (np.Connected) StatusText.Text = "Paused" + from;
        else if (np.Receiver != null && !np.Running) StatusText.Text = np.Error.Length > 0 ? np.Error : "Starting the receiver…";
        else { StatusText.Text = "Ready for AirPlay"; idle = true; }
        var on = running && np.Connected;
        DotOn.Visibility = Visible(on);
        DotIdle.Visibility = Visible(idle);
        DotOff.Visibility = Visible(!on && !idle);

        TitleText.Text = np.Title.Length > 0 ? np.Title : np.Receiving ? "Playing" : "Nothing playing";
        ArtistText.Text = running ? (np.Connected ? np.Artist : $"Pick {(np.ReceiverName.Length > 0 ? $"\"{np.ReceiverName}\"" : "Tapline")} in the AirPlay list of an iPhone or Mac")
            : _startError.Length > 0 ? _startError : "Start the service to receive AirPlay";
        AlbumText.Text = np.Album;
        ArtistText.Visibility = Visible(ArtistText.Text.Length > 0);
        AlbumText.Visibility = Visible(np.Album.Length > 0);
        if (np.ArtworkVersion != _shownArtwork)
        {
            _shownArtwork = np.ArtworkVersion;
            Cover.Show(np.Artwork);
        }
        PlaybackRow.Visibility = Visible(np.CanControl && np.Connected);
        PlayGlyph.Glyph = np.Receiving ? "\uE769" : "\uE768";
        StartService.Visibility = Visible(!running);
        StartService.IsEnabled = !starting;
        ShowProgress();

        SpeakerSlider.IsEnabled = StreamSlider.IsEnabled = PauseFeed.IsEnabled = running;
        DisconnectButton.IsEnabled = running && np.Connected;
        MiniPlayerText.Text = AppSettings.MiniPlayer ? "Hide player" : "Mini player";
        if (!_speakerSend.Held)
        {
            _loading = true;
            SpeakerSlider.Value = np.VolumeDb <= -144 ? -31 : Math.Clamp(np.VolumeDb, -30, 0);
            _loading = false;
        }
        ShowLevels();
        if (running && np.Receiver != null && np.Receiver != _settingsOf) _ = LoadSettings(np.Receiver);
    }

    static Visibility Visible(bool visible) => visible ? Visibility.Visible : Visibility.Collapsed;

    static string Time(long ms) => ms < 0 ? "0:00" : $"{ms / 60000}:{ms / 1000 % 60:00}";

    void ShowProgress()
    {
        var np = NowPlaying.Instance;
        ProgressRow.Visibility = Visible(np.DurationMs > 0);
        if (np.DurationMs <= 0) return;
        ProgressLine.Maximum = np.DurationMs;
        ProgressLine.Value = Math.Max(0, np.PositionMs);
        PositionText.Text = Time(np.PositionMs);
        DurationText.Text = Time(np.DurationMs);
    }

    void ShowLevels()
    {
        SpeakerText.Text = SpeakerSlider.Value < -30 ? "Mute" : Meter.FormatDb(SpeakerSlider.Value);
        SpeakerGlyph.Glyph = SpeakerSlider.Value < -30 ? "\uE74F" : "\uE767";
        StreamText.Text = Meter.FormatDb(StreamSlider.Value);
    }

    // the OBS feed's level and pause of the receiver shown
    async Task LoadSettings(string receiver)
    {
        _settingsOf = receiver;
        try
        {
            var settings = await ServiceClient.Instance.CallAsync("receivers.get", new JsonObject { ["receiver"] = receiver });
            if (_settingsOf != receiver) return;
            _loading = true;
            if (!_streamSend.Held) StreamSlider.Value = settings?["obs"]?["gainDb"]?.GetValue<double>() ?? -6;
            PauseFeed.IsOn = settings?["obs"]?["paused"]?.GetValue<bool>() ?? false;
            _loading = false;
            ShowLevels();
        }
        catch (ServiceException) { if (_settingsOf == receiver) _settingsOf = null; }
    }

    static Task<JsonNode?> SetObs(JsonObject to, string key, JsonNode value)
    {
        to["values"] = new JsonObject { ["obs"] = new JsonObject { [key] = value } };
        return ServiceClient.Instance.CallAsync("receivers.set", to);
    }

    void Speaker_Changed(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (_loading) return;
        ShowLevels();
        _ = _speakerSend.Send(() => NowPlaying.Instance.SetVolume(e.NewValue));
    }

    void Stream_Changed(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (_loading) return;
        ShowLevels();
        var to = Param();   // the receiver it was moved for
        _ = _streamSend.Send(() => SetObs(to, "gainDb", e.NewValue));
    }

    async void Pause_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading) return;
        await Ui.Try(() => SetObs(Param(), "paused", PauseFeed.IsOn));
    }

    async void StartService_Click(object sender, RoutedEventArgs e)
    {
        _startError = "";
        _startingUntil = DateTime.UtcNow.AddSeconds(30);
        Render();
        _startError = await ServiceControl.StartAsync();
        if (_startError.Length > 0) _startingUntil = default;
        Render();
        if (_startError.Length > 0) return;
        await Task.Delay(TimeSpan.FromSeconds(30));   // still not there: offer it again
        if (AppWindow.IsVisible) Render();
    }

    void Previous_Click(object sender, RoutedEventArgs e) => _ = NowPlaying.Instance.Command("previtem");
    void Play_Click(object sender, RoutedEventArgs e) => _ = NowPlaying.Instance.Command("playpause");
    void Next_Click(object sender, RoutedEventArgs e) => _ = NowPlaying.Instance.Command("nextitem");

    async void Disconnect_Click(object sender, RoutedEventArgs e) =>
        await Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.disconnect", Param()));

    void MiniPlayer_Click(object sender, RoutedEventArgs e)
    {
        AppSettings.MiniPlayer = !AppSettings.MiniPlayer;
        HideFlyout();
    }

    void Settings_Click(object sender, RoutedEventArgs e) => App.ShowSettings();
    void Quit_Click(object sender, RoutedEventArgs e) => App.Quit();

    void Escape_Invoked(Microsoft.UI.Xaml.Input.KeyboardAccelerator sender, Microsoft.UI.Xaml.Input.KeyboardAcceleratorInvokedEventArgs args)
    {
        args.Handled = true;
        HideFlyout();
    }

    /// <summary>Sends a slider's value once it rests for 100 ms.</summary>
    sealed class LateSend
    {
        CancellationTokenSource? _wait;
        DateTime _heldUntil;

        /// <summary>Just moved here: the service's (older) value must not pull it back.</summary>
        public bool Held => DateTime.UtcNow < _heldUntil;

        public async Task Send(Func<Task> action)
        {
            _heldUntil = DateTime.UtcNow.AddSeconds(2);
            _wait?.Cancel();
            var wait = _wait = new CancellationTokenSource();
            try { await Task.Delay(100, wait.Token); } catch (OperationCanceledException) { return; }
            await Ui.Try(action);
        }
    }
}
