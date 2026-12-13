using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media.Imaging;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class OverviewPage : UserControl, IPage
{
    int _artworkVersion = -1;

    public OverviewPage()
    {
        InitializeComponent();
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (p == null) return;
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
    }

    public async void Reload()
    {
        try
        {
            var settings = await ServiceClient.Instance.CallAsync("settings.get");
            var device = settings?["speakers"]?["device"]?.GetValue<string>() ?? "default";
            SpeakersRow.Description = device == "default" ? "Windows default output" : device == "off" ? "Off" : device;
            var status = await ServiceClient.Instance.CallAsync("service.status");
            if (status?["airplay"] is JsonNode a) ShowStatus(a);
        }
        catch (ServiceException) { }
    }

    async void ShowStatus(JsonNode a)
    {
        var receiving = a["receiving"]?.GetValue<bool>() ?? false;
        var connection = a["connection"]?.GetValue<string>() ?? "";
        StatePill.Text = receiving ? "Receiving" : string.IsNullOrEmpty(connection) ? "Waiting" : "Connected";
        var track = a["track"]?.GetValue<string>() ?? "";
        Track.Text = string.IsNullOrEmpty(track) ? (receiving ? "Playing" : "Nothing playing") : track;
        var artist = a["artist"]?.GetValue<string>() ?? "";
        var sender = a["senderAddress"]?.GetValue<string>() ?? "";
        Artist.Text = string.Join(" · ", new[] { artist, string.IsNullOrEmpty(sender) ? "" : "from " + sender }.Where(s => s.Length > 0));
        Connection.Text = connection;
        SenderVolume.Text = Meter.FormatDb(a["senderVolumeDb"]?.GetValue<double>() ?? 0) is var v && (a["senderVolumeDb"]?.GetValue<double>() ?? 0) <= -144 ? "mute" : v;
        var name = a["name"]?.GetValue<string>() ?? "";
        var running = a["running"]?.GetValue<bool>() ?? false;
        ServiceRow.Description = running ? $"Running · visible as \"{name}\"" : "Running · receiver not advertised (see Advanced)";

        if (a["hasArtwork"]?.GetValue<bool>() == true)
        {
            try
            {
                var art = await ServiceClient.Instance.CallAsync("airplay.artwork");
                var version = art?["version"]?.GetValue<int>() ?? 0;
                if (version != _artworkVersion && art?["data"]?.GetValue<string>() is string b64 && b64.Length > 0)
                {
                    _artworkVersion = version;
                    var bitmap = new BitmapImage();
                    using var stream = new MemoryStream(Convert.FromBase64String(b64)).AsRandomAccessStream();
                    await bitmap.SetSourceAsync(stream);
                    Artwork.Source = bitmap;
                }
            }
            catch { }
        }
        else
        {
            Artwork.Source = null;
            _artworkVersion = -1;
        }
    }

    async void Restart_Click(object sender, RoutedEventArgs e) =>
        await Ui.Try(() => ServiceClient.Instance.CallAsync("airplay.restart"));
}
