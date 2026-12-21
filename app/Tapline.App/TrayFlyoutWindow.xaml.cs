using System.Runtime.InteropServices;
using System.Text.Json.Nodes;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>The flyout above the tray icon: now playing and the live controls.</summary>
public sealed partial class TrayFlyoutWindow : Window
{
    const int WidthDip = 320;
    bool _loading;
    CancellationTokenSource? _debounce;
    readonly Microsoft.UI.Dispatching.DispatcherQueueTimer _outside;
    long _hiddenAt = -10000;
    // the receiver the flyout controls: the one playing when it opened, else the one the settings window shows
    string? _receiver;

    JsonObject Param(JsonObject? more = null)
    {
        var p = more ?? new JsonObject();
        if (_receiver != null) p["receiver"] = _receiver;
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
        _outside.Tick += (_, _) => { if (PressedOutside()) HideFlyout(); };

        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "airplay.status" && p != null && (p["receiver"]?.GetValue<string>() ?? _receiver) == _receiver)
                DispatcherQueue.TryEnqueue(() => ShowStatus(p));
        };
    }

    public void Toggle()
    {
        if (AppWindow.IsVisible) { HideFlyout(); return; }
        // the press on the tray icon just closed it: this click means close, not open again
        if (Environment.TickCount64 - _hiddenAt < 400) return;
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        var scale = Content.XamlRoot?.RasterizationScale ?? 1.0;
        // as tall as its content (the last height it had; Fit corrects it once laid out)
        var heightDip = Panel.ActualHeight > 0 ? Panel.ActualHeight : 330;
        int w = (int)(WidthDip * scale), h = (int)(Math.Ceiling(heightDip) * scale), margin = (int)(12 * scale);
        AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(area.X + area.Width - w - margin, area.Y + area.Height - h - margin, w, h));
        AppWindow.Show();
        Activate();
        // Activate alone leaves the focus with the tray
        SetForegroundWindow(WinRT.Interop.WindowNative.GetWindowHandle(this));
        PressedOutside();   // forget the click that opened it
        _outside.Start();
        _ = Load();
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
        AppWindow.Hide();
    }

    async Task Load()
    {
        _loading = true;
        try
        {
            var list = await Receivers.RefreshAsync();
            _receiver = list.FirstOrDefault(r => r.Receiving)?.Id ?? Receivers.SelectedId;
            var settings = await ServiceClient.Instance.CallAsync("receivers.get", Param());
            StreamSlider.Value = settings?["obs"]?["gainDb"]?.GetValue<double>() ?? -6;
            PauseFeed.IsOn = settings?["obs"]?["paused"]?.GetValue<bool>() ?? false;
            MiniPlayer.IsOn = AppSettings.MiniPlayer;
            if (await ServiceClient.Instance.CallAsync("airplay.status", Param()) is JsonNode a) ShowStatus(a);
        }
        catch (ServiceException)
        {
            StatePill.Text = "Service off";
        }
        finally { _loading = false; }
    }

    void ShowStatus(JsonNode a)
    {
        var receiving = a["receiving"]?.GetValue<bool>() ?? false;
        var track = a["track"]?.GetValue<string>() ?? "";
        var sender = a["senderAddress"]?.GetValue<string>() ?? "";
        // no audio for 1.5 s with a song still shown: paused (or between songs)
        StatePill.Text = receiving ? "Playing" : track.Length > 0 && sender.Length > 0 ? "Paused" : "Waiting";
        Track.Text = track.Length > 0 ? track : receiving ? "Playing" : "Nothing playing";
        var name = a["name"]?.GetValue<string>() ?? "";
        var multiple = Receivers.List.Count > 1;
        Sub.Text = string.Join(" · ", new[] { multiple ? name : "", sender.Length > 0 ? "from " + sender : "" }.Where(s => s.Length > 0));
        var volume = a["senderVolumeDb"]?.GetValue<double>() ?? 0;
        var wasLoading = _loading;
        _loading = true;
        SpeakerSlider.Value = volume <= -144 ? -31 : Math.Clamp(volume, -30, 0);
        _loading = wasLoading;
    }

    async Task Debounced(Func<Task> action)
    {
        _debounce?.Cancel();
        var cts = _debounce = new CancellationTokenSource();
        try { await Task.Delay(100, cts.Token); } catch { return; }
        await Ui.Try(action);
    }

    async void Speaker_Changed(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (_loading) return;
        await Debounced(() => ServiceClient.Instance.CallAsync("airplay.setVolume", Param(new JsonObject { ["db"] = e.NewValue })));
    }

    async void Stream_Changed(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (_loading) return;
        await Debounced(() => ServiceClient.Instance.CallAsync("receivers.set", Param(new JsonObject { ["values"] = new JsonObject { ["obs"] = new JsonObject { ["gainDb"] = e.NewValue } } })));
    }

    async void Pause_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading) return;
        await Ui.Try(() => ServiceClient.Instance.CallAsync("receivers.set", Param(new JsonObject { ["values"] = new JsonObject { ["obs"] = new JsonObject { ["paused"] = PauseFeed.IsOn } } })));
    }

    async void Disconnect_Click(object sender, RoutedEventArgs e) =>
        await Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.disconnect", Param()));

    void MiniPlayer_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading) return;
        AppSettings.MiniPlayer = MiniPlayer.IsOn;
    }

    void Settings_Click(object sender, RoutedEventArgs e) => App.ShowSettings();
}
