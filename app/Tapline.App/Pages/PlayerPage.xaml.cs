using Microsoft.UI.Xaml.Controls;
using Tapline.App.Services;

namespace Tapline.App.Pages;

/// <summary>The mini player, the song popup and the keys (the tray app's own settings, per user).</summary>
public sealed partial class PlayerPage : UserControl, IPage
{
    bool _loading;

    public PlayerPage()
    {
        InitializeComponent();
        AppSettings.Changed += () => DispatcherQueue.TryEnqueue(() => { if (Visibility == Microsoft.UI.Xaml.Visibility.Visible) Reload(); });
    }

    public void Reload()
    {
        _loading = true;
        ShowPlayer.IsOn = AppSettings.MiniPlayer;
        OnTop.IsOn = AppSettings.MiniPlayerOnTop;
        Select(PopupMode, AppSettings.Popup);
        Select(PopupPosition, AppSettings.PopupPosition);
        Select(PopupSeconds, AppSettings.PopupSeconds.ToString());
        HideFullScreen.IsOn = AppSettings.PopupHideFullScreen;
        HideWithPlayer.IsOn = AppSettings.PopupHideWithPlayer;
        MediaKeys.IsOn = AppSettings.MediaKeys;
        Hotkeys.IsOn = AppSettings.Hotkeys;
        VolumeKeys.IsOn = AppSettings.VolumeKeys;
        _loading = false;
    }

    static void Select(ComboBox box, string tag) =>
        box.SelectedItem = box.Items.OfType<ComboBoxItem>().FirstOrDefault(i => (string)i.Tag == tag) ?? box.Items[0];

    static string Tag(ComboBox box) => (box.SelectedItem as ComboBoxItem)?.Tag as string ?? "";

    void Changed(object sender, object e)
    {
        if (_loading) return;
        _loading = true;
        if (sender == ShowPlayer) AppSettings.MiniPlayer = ShowPlayer.IsOn;
        else if (sender == OnTop) AppSettings.MiniPlayerOnTop = OnTop.IsOn;
        else if (sender == PopupMode) AppSettings.Popup = Tag(PopupMode);
        else if (sender == PopupPosition) AppSettings.PopupPosition = Tag(PopupPosition);
        else if (sender == PopupSeconds && int.TryParse(Tag(PopupSeconds), out var s)) AppSettings.PopupSeconds = s;
        else if (sender == HideFullScreen) AppSettings.PopupHideFullScreen = HideFullScreen.IsOn;
        else if (sender == HideWithPlayer) AppSettings.PopupHideWithPlayer = HideWithPlayer.IsOn;
        else if (sender == MediaKeys) AppSettings.MediaKeys = MediaKeys.IsOn;
        else if (sender == Hotkeys) AppSettings.Hotkeys = Hotkeys.IsOn;
        else if (sender == VolumeKeys) AppSettings.VolumeKeys = VolumeKeys.IsOn;
        _loading = false;
    }
}
