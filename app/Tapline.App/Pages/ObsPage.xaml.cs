using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class ObsPage : UserControl, IPage
{
    readonly Dictionary<string, int> _sources = new();   // by receiver: the page counts them all

    void ShowSources()
    {
        var count = _sources.Where(s => Receivers.List.Any(r => r.Id == s.Key)).Sum(s => s.Value);
        SourcesText.Text = count == 0 ? "none open" : count == 1 ? "1 source" : $"{count} sources";
    }

    void ShowPill(string text, string style)
    {
        ObsPill.Text = text;
        ObsBox.Style = (Style)Application.Current.Resources[style];
    }

    public ObsPage()
    {
        InitializeComponent();
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "meters" && p != null)
                DispatcherQueue.TryEnqueue(() =>
                {
                    _sources[p["receiver"]?.GetValue<string>() ?? ""] = p["obsReaders"]?.GetValue<int>() ?? 0;
                    ShowSources();
                });
        };
        ServiceClient.Instance.ConnectionChanged += connected => { if (!connected) DispatcherQueue.TryEnqueue(() => { _sources.Clear(); ShowSources(); }); };
    }

    public void Reload()
    {
        var obs = ObsManager.FindObs();
        if (obs == null)
        {
            ObsRow.Header = "OBS Studio";
            ObsRow.Description = "Not found. The plugin can still be installed: OBS picks it up when you install it.";
            ShowPill("Not installed", "PillNeutral");
        }
        else
        {
            ObsRow.Header = $"OBS Studio {obs.Version}";
            ObsRow.Description = $"Installed in {obs.Directory} · {(obs.Running ? "running" : "not running")}";
            if (ObsManager.IsTested(obs.Version)) ShowPill("Detected", "Pill");
            else ShowPill("Untested version", "PillCaution");
        }

        var installed = ObsManager.InstalledVersion(ObsManager.SharedDll);
        var bundled = ObsManager.InstalledVersion(ObsManager.BundledDll);
        if (installed == null)
        {
            PluginRow.Header = "Tapline AirPlay plugin";
            PluginRow.Description = $"Not installed · goes to {ObsManager.SharedPluginDir}";
            InstallButton.Content = "Install";
            RemoveButton.Visibility = Visibility.Collapsed;
        }
        else
        {
            PluginRow.Header = $"Tapline AirPlay plugin {installed}";
            var tested = obs == null || ObsManager.IsTested(obs.Version) ? "tested with this OBS version" : "not tested with this OBS version";
            PluginRow.Description = installed == bundled || bundled == null
                ? $"{ObsManager.SharedPluginDir} · {tested}"
                : $"{ObsManager.SharedPluginDir} · version {bundled} is ready to install";
            InstallButton.Content = installed == bundled ? "Repair" : "Update";
            RemoveButton.Visibility = Visibility.Visible;
        }
        InstallButton.IsEnabled = bundled != null;

        // portable copies: every row but the last ("Add to portable OBS…")
        while (PortableList.Children.Count > 1) PortableList.Children.RemoveAt(0);
        var index = 0;
        foreach (var dir in ObsManager.PortableFolders())
        {
            var remove = new Button { Content = "Remove", Tag = dir };
            remove.Click += RemovePortable_Click;
            var version = ObsManager.PortableVersion(dir);
            PortableList.Children.Insert(index++, new SettingRow
            {
                Glyph = "\uE8B7",
                Header = dir,
                Description = version != null ? $"Plugin {version}, kept up to date by Tapline" : "Plugin missing: add it again",
                Action = remove,
            });
        }
        if (PortableList.Children.Count > 1 && PortableList.Children[^1] is SettingRow last) last.Separator = true;
    }

    void Say(string title, string message, InfoBarSeverity severity)
    {
        Notice.Title = title;
        Notice.Message = message;
        Notice.Severity = severity;
        Notice.IsOpen = true;
    }

    async void Install_Click(object sender, RoutedEventArgs e)
    {
        var result = await ObsManager.RunElevatedAsync("install");
        if (result == ObsManager.Outcome.Done) Say("Plugin installed", ObsManager.IsObsRunning() ? "Restart OBS to use Tapline." : "Open OBS and add Sources → + → Tapline AirPlay.", InfoBarSeverity.Success);
        else if (result == ObsManager.Outcome.Declined) Say("The plugin was not installed", "Windows asks for permission to write to the shared OBS plugin folder.", InfoBarSeverity.Warning);
        else Say("The plugin was not installed", $"Its files could not be written to {ObsManager.SharedPluginDir}. Close OBS and try again.", InfoBarSeverity.Error);
        Reload();
    }

    async void Remove_Click(object sender, RoutedEventArgs e)
    {
        var result = await ObsManager.RunElevatedAsync("remove");
        if (result == ObsManager.Outcome.Done) Say("Plugin removed", "Scenes keep the Tapline AirPlay source, shown as unavailable, until you delete it.", InfoBarSeverity.Informational);
        else if (result == ObsManager.Outcome.InUse) Say("The plugin was not removed", "OBS is using it. Close OBS and try again.", InfoBarSeverity.Warning);
        else if (result == ObsManager.Outcome.Declined) Say("The plugin was not removed", "Windows asks for permission to change the shared OBS plugin folder.", InfoBarSeverity.Warning);
        else Say("The plugin was not removed", $"Its files in {ObsManager.SharedPluginDir} could not be deleted.", InfoBarSeverity.Error);
        Reload();
    }

    async void AddPortable_Click(object sender, RoutedEventArgs e)
    {
        var picker = new Windows.Storage.Pickers.FolderPicker();
        picker.FileTypeFilter.Add("*");
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(App.MainWindow!));
        var folder = await picker.PickSingleFolderAsync();
        if (folder == null) return;
        try
        {
            ObsManager.InstallPortable(folder.Path);
            Say("Added to portable OBS", folder.Path, InfoBarSeverity.Success);
        }
        catch (Exception ex)
        {
            Say("Not added", ex.Message, InfoBarSeverity.Error);
        }
        Reload();
    }

    void RemovePortable_Click(object sender, RoutedEventArgs e)
    {
        try { ObsManager.RemovePortable((string)((Button)sender).Tag); }
        catch (Exception ex) { Say("Not removed", ex.Message, InfoBarSeverity.Error); }
        Reload();
    }

    async void Chime_Click(object sender, RoutedEventArgs e) =>
        await Ui.Try(() => ServiceClient.Instance.CallAsync("obs.testChime", Receivers.Param()));
}
