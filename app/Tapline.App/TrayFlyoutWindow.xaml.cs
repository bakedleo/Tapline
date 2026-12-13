using System.Text.Json.Nodes;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>The flyout above the tray icon: now playing and the live controls.</summary>
public sealed partial class TrayFlyoutWindow : Window
{
    const int WidthDip = 320, HeightDip = 292;
    bool _loading;
    CancellationTokenSource? _debounce;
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
        Activated += (_, e) => { if (e.WindowActivationState == WindowActivationState.Deactivated) HideFlyout(); };

        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "airplay.status" && p != null && (p["receiver"]?.GetValue<string>() ?? _receiver) == _receiver)
                DispatcherQueue.TryEnqueue(() => ShowStatus(p));
        };
    }

    public void Toggle()
    {
        if (AppWindow.IsVisible) { HideFlyout(); return; }
        var area = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary).WorkArea;
        var scale = Content.XamlRoot?.RasterizationScale ?? 1.0;
        int w = (int)(WidthDip * scale), h = (int)(HeightDip * scale), margin = (int)(12 * scale);
        AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(area.X + area.Width - w - margin, area.Y + area.Height - h - margin, w, h));
        AppWindow.Show();
        Activate();
        _ = Load();
    }

    public void HideFlyout()
    {
        if (AppWindow.IsVisible) AppWindow.Hide();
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
        StatePill.Text = receiving ? "Receiving" : "Waiting";
        var track = a["track"]?.GetValue<string>() ?? "";
        Track.Text = track.Length > 0 ? track : receiving ? "Playing" : "Nothing playing";
        var sender = a["senderAddress"]?.GetValue<string>() ?? "";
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

    void Settings_Click(object sender, RoutedEventArgs e) => App.ShowSettings();
}
