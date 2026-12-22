using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Controls;
using Tapline.App.Services;
using Windows.ApplicationModel.DataTransfer;

namespace Tapline.App.Pages;

/// <summary>The Apple Music link of the playing track, chat texts, and the song API for chat bots (settings section "share").</summary>
public sealed partial class SharePage : UserControl, IPage
{
    int _loading;   // reloads under way (they can overlap)
    string _chat = "";
    int _httpPort = 8765;

    public SharePage()
    {
        InitializeComponent();
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "airplay.status" && p != null && Receivers.IsSelected(p))
                DispatcherQueue.TryEnqueue(() => ShowSong(p["share"], p["track"]?.GetValue<string>() ?? ""));
        };
    }

    public async void Reload()
    {
        _loading++;
        try
        {
            var s = await ServiceClient.Instance.CallAsync("settings.get", new JsonObject { ["section"] = "share" });
            Lookup.IsOn = s?["lookup"]?.GetValue<bool>() ?? true;
            Country.Text = s?["country"]?.GetValue<string>() ?? "";
            ChatText.Text = s?["chatText"]?.GetValue<string>() ?? "";
            ChatTextNoLink.Text = s?["chatTextNoLink"]?.GetValue<string>() ?? "";
            NotPlaying.Text = s?["notPlayingText"]?.GetValue<string>() ?? "";
            HttpEnabled.IsOn = s?["http"]?["enabled"]?.GetValue<bool>() ?? true;
            HttpPort.Value = _httpPort = s?["http"]?["port"]?.GetValue<int>() ?? 8765;
            UdpEnabled.IsOn = s?["udp"]?["enabled"]?.GetValue<bool>() ?? true;
            UdpPort.Value = s?["udp"]?["port"]?.GetValue<int>() ?? 8766;
            Lan.IsOn = s?["lan"]?.GetValue<bool>() ?? false;
            AnnounceEnabled.IsOn = s?["announce"]?["enabled"]?.GetValue<bool>() ?? false;
            AnnounceAction.Text = s?["announce"]?["action"]?.GetValue<string>() ?? "Tapline song";
            AnnounceHost.Text = s?["announce"]?["host"]?.GetValue<string>() ?? "127.0.0.1";
            AnnouncePort.Value = s?["announce"]?["port"]?.GetValue<int>() ?? 4242;
            ShowUrls();

            if (await ServiceClient.Instance.CallAsync("airplay.status", Receivers.Param()) is JsonNode a)
                ShowSong(a["share"], a["track"]?.GetValue<string>() ?? "");
        }
        catch (ServiceException) { }
        finally { _loading--; }
    }

    string ReceiverQuery()
    {
        var name = Receivers.List.FirstOrDefault(r => r.Id == Receivers.SelectedId)?.Name;
        return Receivers.List.Count > 1 && name != null ? "?receiver=" + Uri.EscapeDataString(name) : "";
    }

    string TextUrl => $"http://127.0.0.1:{_httpPort}/song.txt{ReceiverQuery()}";
    string JsonUrl => $"http://127.0.0.1:{_httpPort}/song{ReceiverQuery()}";

    void ShowUrls()
    {
        UrlRow.Description = TextUrl;
        JsonUrlRow.Description = JsonUrl + "  (Fetch URL with \"Parse result as JSON\": %song.title%, %song.artist%, %song.link%)";
    }

    string? _shownSong;

    void ShowSong(JsonNode? share, string track)
    {
        // every status (once a second) comes here: rebuild only for something new, so the buttons stay clickable
        var song = track + "\n" + share?.ToJsonString();
        if (song == _shownSong) return;
        _shownSong = song;
        _chat = share?["text"]?.GetValue<string>() ?? "";
        ChatRow.Description = _chat.Length > 0 ? _chat : "What !song answers";
        LinkList.Children.Clear();
        var lookup = share?["lookup"]?.GetValue<string>() ?? "off";
        var link = share?["link"]?.GetValue<string>() ?? "";

        if (track.Length == 0)
        {
            AddRow("Apple Music", "Shown here while a track with a title plays", null);
            return;
        }
        if (link.Length == 0)
        {
            AddRow("Apple Music", lookup switch
            {
                "pending" => "Looking up…",
                "notFound" => "This track wasn't found in Apple's catalogue",
                "error" => "The lookup failed (offline?); it is tried again in a few minutes",
                _ => "The lookup is off",
            }, null);
            return;
        }
        AddRow("Apple Music", link, link);
    }

    void AddRow(string header, string description, string? url)
    {
        object? action = null;
        if (url != null)
        {
            var copy = new Button { Content = "Copy" };
            copy.Click += (_, _) => Copy(url);
            var open = new Button { Content = "Open" };
            open.Click += async (_, _) => await Windows.System.Launcher.LaunchUriAsync(new Uri(url));
            action = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { copy, open } };
        }
        LinkList.Children.Add(new SettingRow { Glyph = "\uE8D6", Header = header, Description = description, Action = action, Separator = true });
    }

    static void Copy(string text)
    {
        var data = new DataPackage();
        data.SetText(text);
        Clipboard.SetContent(data);
    }

    void CopyChat_Click(object sender, RoutedEventArgs e) => Copy(_chat);
    void CopyUrl_Click(object sender, RoutedEventArgs e) => Copy(TextUrl);
    void CopyJsonUrl_Click(object sender, RoutedEventArgs e) => Copy(JsonUrl);

    JsonObject Values() => new()
    {
        ["lookup"] = Lookup.IsOn,
        ["country"] = Country.Text.Trim().ToUpperInvariant(),
        ["chatText"] = ChatText.Text,
        ["chatTextNoLink"] = ChatTextNoLink.Text,
        ["notPlayingText"] = NotPlaying.Text,
        ["lan"] = Lan.IsOn,
        ["http"] = new JsonObject { ["enabled"] = HttpEnabled.IsOn, ["port"] = double.IsNaN(HttpPort.Value) ? 8765 : (int)HttpPort.Value },
        ["udp"] = new JsonObject { ["enabled"] = UdpEnabled.IsOn, ["port"] = double.IsNaN(UdpPort.Value) ? 8766 : (int)UdpPort.Value },
        ["announce"] = new JsonObject
        {
            ["enabled"] = AnnounceEnabled.IsOn,
            ["action"] = AnnounceAction.Text.Trim(),
            ["host"] = AnnounceHost.Text.Trim(),
            ["port"] = double.IsNaN(AnnouncePort.Value) ? 4242 : (int)AnnouncePort.Value,
        },
    };

    async Task Save()
    {
        if (_loading > 0) return;
        var values = Values();
        _httpPort = values["http"]!["port"]!.GetValue<int>();
        ShowUrls();
        await Ui.Try(() => ServiceClient.Instance.SetSettingsAsync("share", values));
    }

    async void Text_LostFocus(object sender, RoutedEventArgs e) => await Save();
    async void Lookup_Toggled(object sender, RoutedEventArgs e) => await Save();
    async void Api_Toggled(object sender, RoutedEventArgs e) => await Save();

    async void TestAnnounce_Click(object sender, RoutedEventArgs e)
    {
        await Save();
        await Ui.TryShow(XamlRoot, () => ServiceClient.Instance.CallAsync("share.testAnnounce", Receivers.Param()));
    }
}
