using System.Diagnostics;
using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class AdvancedPage : UserControl, IPage
{
    int _loading;        // reloads under way (they can overlap)
    int _healthRequest;

    public AdvancedPage() => InitializeComponent();

    static void Select(ComboBox box, string tag) =>
        box.SelectedItem = box.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == tag) ?? box.Items[0];

    static string Tag(ComboBox box) => (string)((ComboBoxItem)box.SelectedItem).Tag;

    public async void Reload()
    {
        _loading++;
        try
        {
            var all = await Receivers.GetAsync();
            Select(Latency, all?["speakers"]?["latency"]?.GetValue<string>() ?? "balanced");
            Select(Timing, all?["obs"]?["timing"]?.GetValue<string>() ?? "speakers");
            Exclusive.IsOn = all?["speakers"]?["exclusive"]?.GetValue<bool>() ?? false;
            await LoadHealth();
        }
        catch (ServiceException) { }
        finally { _loading--; }
    }

    async Task LoadHealth()
    {
        var request = ++_healthRequest;
        var list = new List<(string label, bool ok, string detail, string? action)>();

        if (await ServiceClient.Instance.CallAsync("service.health") is JsonArray health)
            foreach (var h in health)
                list.Add((h!["label"]!.GetValue<string>(), h["ok"]!.GetValue<bool>(), h["detail"]!.GetValue<string>(),
                          h["id"]!.GetValue<string>() == "network" && !h["ok"]!.GetValue<bool>() ? "private" : null));

        // the running service must be the installed one (an upgrade that couldn't restart it shows here)
        var appVersion = typeof(App).Assembly.GetName().Version is Version av ? $"{av.Major}.{av.Minor}.{av.Build}" : "?";
        var serviceVersion = (await ServiceClient.Instance.CallAsync("service.info"))?["version"]?.GetValue<string>() ?? "?";
        list.Add(("Version", serviceVersion == appVersion, serviceVersion == appVersion ? $"Tapline {appVersion}" :
            $"App {appVersion}, but the running service is {serviceVersion}: restart the Tapline service", null));

        var plugin = ObsManager.InstalledVersion(ObsManager.SharedDll);
        var obs = ObsManager.FindObs();
        list.Add(("OBS plugin", plugin != null, plugin == null ? "Not installed (see OBS Studio)" :
            $"{plugin} installed" + (obs?.Version is string v ? $" for OBS {v}" : ""), null));

        if (request != _healthRequest) return;   // a newer reload shows its own
        HealthList.Children.Clear();
        var first = true;
        foreach (var (label, ok, detail, action) in list)
        {
            object right;
            if (action == "private")
            {
                var b = new Button { Content = "Make private", Style = (Style)Application.Current.Resources["AccentButtonStyle"] };
                b.Click += MakePrivate_Click;
                right = b;
            }
            else
            {
                right = new Border
                {
                    Style = (Style)Application.Current.Resources[ok ? "Pill" : "PillCaution"],
                    Child = new TextBlock { Text = ok ? "OK" : "Check", FontSize = 12, FontWeight = Microsoft.UI.Text.FontWeights.SemiBold },
                };
            }
            HealthList.Children.Add(new SettingRow { Glyph = ok ? "\uE73E" : "\uE7BA", Header = label, Description = detail, Action = right, Separator = !first });
            first = false;
        }
    }

    async void Latency_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading > 0) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["speakers"] = new JsonObject { ["latency"] = Tag(Latency) } }));
    }

    async void Timing_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading > 0) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["obs"] = new JsonObject { ["timing"] = Tag(Timing) } }));
    }

    async void Exclusive_Toggled(object sender, RoutedEventArgs e)
    {
        if (_loading > 0) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["speakers"] = new JsonObject { ["exclusive"] = Exclusive.IsOn } }));
    }

    async void MakePrivate_Click(object sender, RoutedEventArgs e)
    {
        // asks Windows (with the UAC prompt) to treat the connected networks as private
        var psi = new ProcessStartInfo("powershell.exe",
            "-NoProfile -WindowStyle Hidden -Command \"Get-NetConnectionProfile | Where-Object NetworkCategory -eq 'Public' | Set-NetConnectionProfile -NetworkCategory Private\"")
        { UseShellExecute = true, Verb = "runas", WindowStyle = ProcessWindowStyle.Hidden };
        try
        {
            using var p = Process.Start(psi);
            if (p != null) await p.WaitForExitAsync();
        }
        catch (System.ComponentModel.Win32Exception) { }
        Reload();
    }

    void Logs_Click(object sender, RoutedEventArgs e)
    {
        var dir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "Tapline", "logs");
        if (Directory.Exists(dir)) Process.Start(new ProcessStartInfo("explorer.exe", $"\"{dir}\"") { UseShellExecute = true });
    }
}
