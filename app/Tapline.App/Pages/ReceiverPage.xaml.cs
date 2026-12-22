using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Tapline.App.Services;

namespace Tapline.App.Pages;

public sealed partial class ReceiverPage : UserControl, IPage
{
    int _loading;   // reloads under way (they can overlap)
    bool _hasPassword;
    string _savedName = "";

    public ReceiverPage() => InitializeComponent();

    public async void Reload()
    {
        _loading++;
        try
        {
            var r = await Receivers.GetAsync();
            _savedName = SpeakerName.Text = r?["name"]?.GetValue<string>() ?? "";
            var appearAs = r?["appearAs"]?.GetValue<string>() ?? "speaker";
            AppearAs.SelectedItem = AppearAs.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == appearAs) ?? AppearAs.Items[0];
            Ap2.IsOn = r?["airplay2"]?.GetValue<bool>() ?? true;
            Ap1.IsOn = r?["airplay1"]?.GetValue<bool>() ?? true;
            var hasPassword = _hasPassword = r?["hasPassword"]?.GetValue<bool>() ?? false;
            Who.SelectedIndex = hasPassword ? 1 : 0;
            Password.Visibility = hasPassword ? Visibility.Visible : Visibility.Collapsed;
            Password.PlaceholderText = hasPassword ? "(unchanged)" : "Password";
            ShowWarning();
        }
        catch (ServiceException) { }
        finally { _loading--; }
    }

    // what the choices here lead to, when it isn't what one would expect
    void ShowWarning()
    {
        AccessWarning.Text =
            Who.SelectedIndex == 1 && !_hasPassword ? "No password is set yet: until you type one and press Enter, anyone on this network can play."
            : !Ap1.IsOn && !Ap2.IsOn ? "AirPlay 1 and 2 are both off: iPhones and Macs can't see this receiver."
            : _hasPassword && !Ap1.IsOn ? "A password works with AirPlay 1 only. Turn on AirPlay 1, or iPhones and Macs can't see this receiver."
            : "";
        AccessWarning.Visibility = AccessWarning.Text.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
    }

    async Task SaveName()
    {
        var name = SpeakerName.Text.Trim();
        if (_loading > 0 || name.Length == 0 || name == _savedName) return;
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
        if (_loading > 0 || AppearAs.SelectedItem is not ComboBoxItem item) return;
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["appearAs"] = (string)item.Tag }));
    }

    async void Toggle_Changed(object sender, RoutedEventArgs e)
    {
        if (_loading > 0) return;
        ShowWarning();
        await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["airplay2"] = Ap2.IsOn, ["airplay1"] = Ap1.IsOn }));
    }

    async void Who_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_loading > 0) return;
        Password.Visibility = Who.SelectedIndex == 1 ? Visibility.Visible : Visibility.Collapsed;
        if (Who.SelectedIndex == 0) _hasPassword = false;
        Password.Password = "";
        Password.PlaceholderText = _hasPassword ? "(unchanged)" : "Password";
        ShowWarning();
        if (Who.SelectedIndex == 0)
            await Ui.Try(() => Receivers.SetAsync(new JsonObject { ["password"] = "" }));
        else
            Password.Focus(FocusState.Programmatic);
    }

    async void Password_LostFocus(object sender, RoutedEventArgs e) => await SavePassword();

    async void Password_KeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key == Windows.System.VirtualKey.Enter) await SavePassword();
    }

    async Task SavePassword()
    {
        if (_loading > 0 || Who.SelectedIndex != 1 || Password.Password.Length == 0) return;
        var password = Password.Password;
        Password.Password = "";
        await Ui.TryShow(XamlRoot, async () =>
        {
            await Receivers.SetAsync(new JsonObject { ["password"] = password });
            _hasPassword = true;
            Password.PlaceholderText = "(unchanged)";
        });
        ShowWarning();
    }
}
