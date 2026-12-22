using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class RoutingPage : UserControl, IPage
{
    int _loading;   // reloads under way (they can overlap: a list filled by one must not save as a choice of the user)
    int _reload;
    string _device = "default";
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
        _loading++;
        var reload = ++_reload;
        try
        {
            var devices = await ServiceClient.Instance.CallAsync("audio.devices");
            var settings = await Receivers.GetAsync();
            if (reload != _reload) return;   // a newer one shows its own
            if (devices is JsonArray list)
            {
                var items = list.Select(d => new DeviceItem(d!["id"]!.GetValue<string>(), d["name"]!.GetValue<string>())).ToList();
                _device = settings?["speakers"]?["device"]?.GetValue<string>() ?? "default";
                var name = settings?["speakers"]?["deviceName"]?.GetValue<string>() ?? "";
                var current = items.FirstOrDefault(i => i.Id == _device);
                DeviceRow.Description = current != null ? "Follows Windows when you change your default"
                    : "Not connected now: the Windows default plays until it is back";
                if (current == null) items.Insert(1, current = new DeviceItem(_device, (name.Length > 0 ? name : "Your chosen speaker") + " (not connected)"));
                else if (_device is not ("default" or "off"))
                {
                    DeviceRow.Description = "While it isn't connected, the Windows default plays";
                    if (name != current.Name) _ = SaveDevice(current);   // so it can be named while it is unplugged
                }
                Device.ItemsSource = items;
                Device.SelectedItem = current;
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
        finally { _loading--; }
    }

    async void Device_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading > 0 || Device.SelectedItem is not DeviceItem item || item.Id == _device) return;
        _device = item.Id;
        await SaveDevice(item);
        Reload();
    }

    static Task SaveDevice(DeviceItem item) => Ui.Try(() => Receivers.SetAsync(new JsonObject { ["speakers"] = new JsonObject
    {
        ["device"] = item.Id,
        ["deviceName"] = item.Id is "default" or "off" ? "" : item.Name,
    } }));

    async void SpeakerFollow_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading > 0) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["speakers"] = new JsonObject { ["followVolume"] = SpeakerFollow.IsOn } }));
    }

    async void Obs_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading > 0) return;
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
        if (_loading > 0) return;
        _gainDebounce?.Cancel();
        var cts = _gainDebounce = new CancellationTokenSource();
        try { await Task.Delay(120, cts.Token); } catch { return; }
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["obs"] = new JsonObject { ["gainDb"] = e.NewValue } }));
    }
}
