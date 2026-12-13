using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class ReceiverPage : UserControl, IPage
{
    bool _loading;
    string _savedName = "";

    public ReceiverPage() => InitializeComponent();

    public async void Reload()
    {
        _loading = true;
        try
        {
            var r = await Receivers.GetAsync();
            _savedName = SpeakerName.Text = r?["name"]?.GetValue<string>() ?? "";
            var appearAs = r?["appearAs"]?.GetValue<string>() ?? "speaker";
            AppearAs.SelectedItem = AppearAs.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == appearAs) ?? AppearAs.Items[0];
            var formats = r?["formats"]?.GetValue<string>() ?? "any";
            Formats.SelectedItem = Formats.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == formats) ?? Formats.Items[0];
            Ap2.IsOn = r?["airplay2"]?.GetValue<bool>() ?? true;
            Ap1.IsOn = r?["airplay1"]?.GetValue<bool>() ?? true;
            var hasPassword = r?["hasPassword"]?.GetValue<bool>() ?? false;
            Who.SelectedIndex = hasPassword ? 1 : 0;
            Password.Visibility = hasPassword ? Visibility.Visible : Visibility.Collapsed;
            Password.PlaceholderText = hasPassword ? "(unchanged)" : "Password";

            var adapters = await ServiceClient.Instance.CallAsync("network.adapters") as JsonArray;
            Adapter.Items.Clear();
            Adapter.Items.Add("All private networks");
            foreach (var a in adapters ?? new JsonArray())
                Adapter.Items.Add($"{a!["name"]} ({a["ipv4"]})");
            Adapter.SelectedIndex = 0;
        }
        catch (ServiceException) { }
        finally { _loading = false; }
    }

    async Task SaveName()
    {
        var name = SpeakerName.Text.Trim();
        if (_loading || name.Length == 0 || name == _savedName) return;
        _savedName = name;
        await Ui.TryShow(XamlRoot, async () =>
        {
            try { await Receivers.SetAsync(new JsonObject { ["name"] = name }); }
            catch (ServiceException) { SpeakerName.Text = _savedName = (await Receivers.GetAsync())?["name"]?.GetValue<string>() ?? ""; throw; }
        });
    }

    async void Name_LostFocus(object sender, RoutedEventArgs e) => await SaveName();

    async void Name_KeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key == Windows.System.VirtualKey.Enter) await SaveName();
    }

    async void AppearAs_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading || AppearAs.SelectedItem is not ComboBoxItem item) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["appearAs"] = (string)item.Tag }));
    }

    async void Formats_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading || Formats.SelectedItem is not ComboBoxItem item) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["formats"] = (string)item.Tag }));
    }

    async void Toggle_Changed(object sender, RoutedEventArgs e)
    {
        if (_loading) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["airplay2"] = Ap2.IsOn, ["airplay1"] = Ap1.IsOn }));
    }

    async void Who_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading) return;
        Password.Visibility = Who.SelectedIndex == 1 ? Visibility.Visible : Visibility.Collapsed;
        if (Who.SelectedIndex == 0)
            await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["password"] = "" }));
        else
            Password.Focus(FocusState.Programmatic);
    }

    async void Password_LostFocus(object sender, RoutedEventArgs e)
    {
        if (_loading || Who.SelectedIndex != 1 || Password.Password.Length == 0) return;
        var password = Password.Password;
        Password.Password = "";
        Password.PlaceholderText = "(unchanged)";
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["password"] = password }));
    }
}
