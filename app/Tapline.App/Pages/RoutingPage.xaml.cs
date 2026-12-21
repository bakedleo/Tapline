using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class RoutingPage : UserControl, IPage
{
    bool _loading;
    CancellationTokenSource? _gainDebounce;

    public record DeviceItem(string Id, string Name);

    public RoutingPage()
    {
        InitializeComponent();
        ServiceClient.Instance.Notification += OnNotification;
        ServiceClient.Instance.ConnectionChanged += connected => { if (!connected) DispatcherQueue.TryEnqueue(() => SpeakerMeter.Value = ObsMeter.Value = 0); };
    }

    void OnNotification(string method, JsonNode? p)
    {
        if (method != "meters" || p == null || !Receivers.IsSelected(p)) return;
        DispatcherQueue.TryEnqueue(() =>
        {
            SpeakerMeter.Value = Meter.ToPercent(p["speakers"]?.GetValue<double>() ?? 0);
            ObsMeter.Value = Meter.ToPercent(p["obs"]?.GetValue<double>() ?? 0);
        });
    }

    public async void Reload()
    {
        _loading = true;
        try
        {
            var devices = await ServiceClient.Instance.CallAsync("audio.devices");
            var settings = await Receivers.GetAsync();
            if (devices is JsonArray list)
            {
                var items = list.Select(d => new DeviceItem(d!["id"]!.GetValue<string>(), d["name"]!.GetValue<string>())).ToList();
                Device.ItemsSource = items;
                var current = settings?["speakers"]?["device"]?.GetValue<string>() ?? "default";
                Device.SelectedItem = items.FirstOrDefault(i => i.Id == current) ?? items.FirstOrDefault();
            }
            var s = settings?["speakers"];
            SpeakerFollow.IsOn = s?["followVolume"]?.GetValue<bool>() ?? true;
            var o = settings?["obs"];
            ObsEnabled.IsOn = o?["enabled"]?.GetValue<bool>() ?? true;
            ObsMute.IsOn = o?["followMute"]?.GetValue<bool>() ?? true;
            ObsFaderToSender.IsOn = o?["faderToSender"]?.GetValue<bool>() ?? false;
            ObsLimiter.IsOn = o?["limiter"]?.GetValue<bool>() ?? true;
            ObsGain.Value = o?["gainDb"]?.GetValue<double>() ?? -6;
            ObsGainText.Text = Meter.FormatDb(ObsGain.Value);
        }
        catch (ServiceException) { }
        finally { _loading = false; }
    }

    async void Device_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading || Device.SelectedItem is not DeviceItem item) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["speakers"] = new JsonObject { ["device"] = item.Id } }));
    }

    async void SpeakerFollow_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["speakers"] = new JsonObject { ["followVolume"] = SpeakerFollow.IsOn } }));
    }

    async void Obs_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["obs"] = new JsonObject
        {
            ["enabled"] = ObsEnabled.IsOn,
            ["followMute"] = ObsMute.IsOn,
            ["faderToSender"] = ObsFaderToSender.IsOn,
            ["limiter"] = ObsLimiter.IsOn,
        } }));
    }

    async void ObsGain_Changed(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        ObsGainText.Text = Meter.FormatDb(e.NewValue);
        if (_loading) return;
        _gainDebounce?.Cancel();
        var cts = _gainDebounce = new CancellationTokenSource();
        try { await Task.Delay(120, cts.Token); } catch { return; }
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["obs"] = new JsonObject { ["gainDb"] = e.NewValue } }));
    }
}
