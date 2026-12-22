using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class OverviewPage : UserControl, IPage
{
    string _artKey = "";
    string _shareLink = "";
    bool _hidden;   // the network is Public: Windows keeps AirPlay away
    readonly DispatcherTimer _networkTimer = new() { Interval = TimeSpan.FromSeconds(10) };

    void CopyShare_Click(object sender, RoutedEventArgs e)
    {
        var data = new Windows.ApplicationModel.DataTransfer.DataPackage();
        data.SetText(_shareLink);
        Windows.ApplicationModel.DataTransfer.Clipboard.SetContent(data);
    }

    public OverviewPage()
    {
        InitializeComponent();
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (p == null || !Receivers.IsSelected(p)) return;
            if (method == "meters")
                DispatcherQueue.TryEnqueue(() =>
                {
                    SpeakerMeter.Value = Meter.ToPercent(p["speakers"]?.GetValue<double>() ?? 0);
                    ObsMeter.Value = Meter.ToPercent(p["obs"]?.GetValue<double>() ?? 0);
                    var readers = p["obsReaders"]?.GetValue<int>() ?? 0;
                    ObsRow.Description = readers > 0 ? $"Tapline AirPlay source active in OBS ({readers})" : "No Tapline AirPlay source open in OBS";
                });
            else if (method == "airplay.status")
                DispatcherQueue.TryEnqueue(() => ShowStatus(p));
        };
        // the service comes back: the window reloads the page
        ServiceClient.Instance.ConnectionChanged += connected => { if (!connected) DispatcherQueue.TryEnqueue(ShowStopped); };
        ShowStopped();
        _networkTimer.Tick += (_, _) => { if (Visibility == Visibility.Visible && XamlRoot?.IsHostVisible == true) _ = CheckNetwork(); };
        _networkTimer.Start();
    }

    async Task CheckNetwork()
    {
        try
        {
            var health = await ServiceClient.Instance.CallAsync("service.health") as JsonArray;
            var network = health?.FirstOrDefault(h => h?["id"]?.GetValue<string>() == "network");
            var detail = network?["detail"]?.GetValue<string>() ?? "";
            _hidden = network?["ok"]?.GetValue<bool>() == false && detail.Contains("Public");
            NetworkBar.Message = "Windows treats this network as public and hides AirPlay on it. If it is your own, make it private.";
            NetworkBar.IsOpen = _hidden && ServiceClient.Instance.IsConnected;
        }
        catch (ServiceException) { }
    }

    async void MakePrivate_Click(object sender, RoutedEventArgs e)
    {
        await ServiceControl.MakeNetworkPrivateAsync();
        Reload();
    }

    void ShowPill(string text, string style)
    {
        StatePill.Text = text;
        StateBox.Style = (Style)Application.Current.Resources[style];
    }

    void ShowStopped()
    {
        if (ServiceClient.Instance.IsConnected) return;
        ShowPill("Service stopped", "PillCaution");
        Track.Text = "Nothing playing";
        Artist.Text = Connection.Text = "";
        SpeakerMeter.Value = ObsMeter.Value = 0;
        SenderVolume.Text = "–";
        NetworkBar.IsOpen = false;
        ObsRow.Description = "";
        ShareRow.Description = "Appears here for tracks with a title (see Song sharing)";
        CopyShare.IsEnabled = false;
        ServiceRow.Description = "Not running";
        _artKey = "";
        Artwork.Show(null);
    }

    public async void Reload()
    {
        try
        {
            await CheckNetwork();
            var receiver = await Receivers.GetAsync();
            var device = receiver?["speakers"]?["device"]?.GetValue<string>() ?? "default";
            if (device != "default" && device != "off" && await ServiceClient.Instance.CallAsync("audio.devices") is JsonArray devices)
                device = devices.FirstOrDefault(d => d?["id"]?.GetValue<string>() == device)?["name"]?.GetValue<string>()
                    ?? (receiver?["speakers"]?["deviceName"]?.GetValue<string>() is { Length: > 0 } saved ? saved : "Your chosen speaker") + " isn't connected: playing on the Windows default";
            SpeakersRow.Description = device == "default" ? "Windows default output" : device == "off" ? "Off" : device;
            if (await ServiceClient.Instance.CallAsync("airplay.status", Receivers.Param()) is JsonNode a) ShowStatus(a);
        }
        catch (ServiceException) { }
    }

    async void ShowStatus(JsonNode a)
    {
        if (!ServiceClient.Instance.IsConnected) return;   // a last message, handled late
        var receiving = a["receiving"]?.GetValue<bool>() ?? false;
        var connection = a["connection"]?.GetValue<string>() ?? "";
        ShowPill(receiving ? "Receiving" : string.IsNullOrEmpty(connection) ? "Waiting" : "Connected",
            receiving || !string.IsNullOrEmpty(connection) ? "Pill" : "PillNeutral");
        var track = a["track"]?.GetValue<string>() ?? "";
        Track.Text = string.IsNullOrEmpty(track) ? (receiving ? "Playing" : "Nothing playing") : track;
        var artist = a["artist"]?.GetValue<string>() ?? "";
        var sender = a["senderAddress"]?.GetValue<string>() ?? "";
        Artist.Text = string.Join(" · ", new[] { artist, string.IsNullOrEmpty(sender) ? "" : "from " + sender }.Where(s => s.Length > 0));
        // one detail per line (protocol, transport, format, bitrate, encryption, timing)
        Connection.Text = connection.Replace(" | ", "\n");
        var shareLink = a["share"]?["link"]?.GetValue<string>() ?? "";
        ShareRow.Description = shareLink.Length > 0 ? shareLink : (a["share"]?["lookup"]?.GetValue<string>() == "pending" ? "Looking up…" : "Appears here for tracks with a title (see Song sharing)");
        CopyShare.IsEnabled = shareLink.Length > 0;
        _shareLink = shareLink;
        SenderVolume.Text = !receiving && connection.Length == 0 && sender.Length == 0 ? "–" : Meter.FormatDb(a["senderVolumeDb"]?.GetValue<double>() ?? 0) is var v && (a["senderVolumeDb"]?.GetValue<double>() ?? 0) <= -144 ? "mute" : v;
        var name = a["name"]?.GetValue<string>() ?? "";
        var running = a["running"]?.GetValue<bool>() ?? false;
        ServiceRow.Description = running ? (_hidden ? $"Running as \"{name}\", hidden by Windows on this network" : $"Running · visible as \"{name}\"") : "Running · receiver off" + (a["error"]?.GetValue<string>() is { Length: > 0 } why ? ": " + why : "");

        var id = a["receiver"]?.GetValue<string>();
        var key = a["hasArtwork"]?.GetValue<bool>() == true ? $"{id}:{a["artworkVersion"]?.GetValue<int>() ?? 0}" : "";
        if (key == _artKey) return;
        _artKey = key;
        if (key.Length == 0) { Artwork.Show(null); return; }
        try
        {
            var art = await ServiceClient.Instance.CallAsync("airplay.artwork", new JsonObject { ["receiver"] = id });
            if (key != _artKey) return;   // another cover meanwhile
            Artwork.Show(art?["data"]?.GetValue<string>() is { Length: > 0 } b64 ? Convert.FromBase64String(b64) : null);
        }
        catch (Exception) { if (key == _artKey) _artKey = "?"; }   // tried again with the next status
    }

    async void Restart_Click(object sender, RoutedEventArgs e) =>
        await Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.restart", Receivers.Param()));
}
