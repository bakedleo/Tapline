using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

/// <summary>Update status and settings (the service's "updates" section; the service checks and installs).</summary>
public sealed partial class UpdatesPage : UserControl, IPage
{
    int _loading;   // reloads under way (they can overlap)
    string _page = "";

    public UpdatesPage()
    {
        InitializeComponent();
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "update.status" && p != null) DispatcherQueue.TryEnqueue(() => Show(p));
        };
    }

    public async void Reload()
    {
        _loading++;
        try
        {
            var s = await ServiceClient.Instance.CallAsync("settings.get", new JsonObject { ["section"] = "updates" });
            Select(CheckFrequency, s?["check"]?.GetValue<string>() ?? "daily");
            Select(Mode, s?["mode"]?.GetValue<string>() ?? "install");
            Select(Channel, s?["channel"]?.GetValue<string>() ?? "prerelease");
            if (await ServiceClient.Instance.CallAsync("update.status") is JsonNode status) Show(status);
        }
        catch (ServiceException) { }
        finally { _loading--; }
    }

    static void Select(ComboBox box, string tag) =>
        box.SelectedItem = box.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == tag) ?? box.Items[0];

    void Show(JsonNode s)
    {
        var state = s["state"]?.GetValue<string>() ?? "idle";
        var current = s["current"]?.GetValue<string>() ?? "";
        var latest = s["latest"]?.GetValue<string>() ?? "";
        var error = s["error"]?.GetValue<string>() ?? "";
        _page = s["page"]?.GetValue<string>() ?? "";
        StateText.Text = s["text"]?.GetValue<string>() ?? "";
        var detail = $"You have {current}";
        if (state is "ready" or "waiting" or "installing") detail += " · signature verified";
        if (state == "waiting") detail += " · installs when nothing is playing";
        if (error.Length > 0) detail += " · " + error;
        var last = s["lastResult"];
        if (last?["ok"]?.GetValue<bool>() == false && last["error"]?.GetValue<string>() is string e && e.Length > 0 && state is not "installing")
            detail += " · last install: " + e;
        DetailText.Text = detail;
        PageLink.Visibility = latest.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        InstallButton.Visibility = state is "ready" or "available" or "waiting" ? Visibility.Visible : Visibility.Collapsed;
        InstallButton.IsEnabled = state != "waiting";
        InstallButton.Content = state == "waiting" ? "Waiting for playback to stop" : "Install now";
        CheckButton.IsEnabled = state is not ("checking" or "downloading" or "installing");
        var lastCheck = s["lastCheck"]?.GetValue<long>() ?? 0;
        CheckRow.Description = lastCheck > 0 ? "Last checked " + DateTimeOffset.FromUnixTimeSeconds(lastCheck).ToLocalTime().ToString("g") : "Never checked";
        var previous = s["previousVersion"]?.GetValue<string>() ?? "";
        PreviousRow.Description = previous.Length > 0 ? $"{previous} is kept for going back" : "None kept yet (one is kept from the next automatic update on)";
        RollbackButton.IsEnabled = previous.Length > 0 && state != "installing";
        RollbackButton.Content = previous.Length > 0 ? $"Reinstall {previous}" : "Reinstall previous version";
    }

    async void Setting_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading > 0) return;
        static string Tag(ComboBox b) => (b.SelectedItem as ComboBoxItem)?.Tag as string ?? "";
        await Ui.Try(() => ServiceClient.Instance.SetSettingsAsync("updates", new JsonObject
        {
            ["check"] = Tag(CheckFrequency),
            ["mode"] = Tag(Mode),
            ["channel"] = Tag(Channel),
        }));
    }

    async void Check_Click(object sender, RoutedEventArgs e)
    {
        await Ui.Try(async () => { if (await ServiceClient.Instance.CallAsync("update.check") is JsonNode s) Show(s); });
    }

    async void Install_Click(object sender, RoutedEventArgs e) =>
        await Ui.TryShow(Content.XamlRoot, async () => { if (await ServiceClient.Instance.CallAsync("update.install") is JsonNode s) Show(s); });

    async void Rollback_Click(object sender, RoutedEventArgs e)
    {
        var dialog = new ContentDialog
        {
            XamlRoot = Content.XamlRoot,
            Title = "Reinstall the previous version?",
            Content = new TextBlock { Text = "Tapline goes back to " + RollbackButton.Content.ToString()!.Replace("Reinstall ", "") + " as soon as nothing is playing. The version you leave isn't offered again; later ones are.", TextWrapping = TextWrapping.Wrap },
            PrimaryButtonText = "Reinstall",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Close,
        };
        if (await dialog.ShowAsync() != ContentDialogResult.Primary) return;
        await Ui.TryShow(Content.XamlRoot, () => ServiceClient.Instance.CallAsync("update.rollback"));
    }

    void PageLink_Click(object sender, RoutedEventArgs e)
    {
        if (_page.StartsWith("https://")) System.Diagnostics.Process.Start(new System.Diagnostics.ProcessStartInfo(_page) { UseShellExecute = true });
    }
}
