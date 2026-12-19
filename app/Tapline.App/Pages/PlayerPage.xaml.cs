using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Tapline.App.Services;

namespace Tapline.App.Pages;

/// <summary>The mini player, the song popup and the keys (the tray app's own settings, per user).</summary>
public sealed partial class PlayerPage : UserControl, IPage
{
    bool _loading = true;   // until the first Reload (the sliders fire while the page loads)

    public PlayerPage()
    {
        InitializeComponent();
        WireColor(BgColor, () => AppSettings.MiniBackground, v => AppSettings.MiniBackground = v, "Blurred (default)");
        WireColor(TextColor, () => AppSettings.MiniText, v => AppSettings.MiniText = v, "Theme (default)");
        WireColor(OutlineTextColor, () => AppSettings.OutlineColor("text"), v => AppSettings.SetOutlineColor("text", v), "Black (default)");
        WireColor(OutlineIconsColor, () => AppSettings.OutlineColor("icons"), v => AppSettings.SetOutlineColor("icons", v), "Black (default)");
        WireColor(OutlineLinesColor, () => AppSettings.OutlineColor("lines"), v => AppSettings.SetOutlineColor("lines", v), "Black (default)");
        WireColor(OutlineArtColor, () => AppSettings.OutlineColor("art"), v => AppSettings.SetOutlineColor("art", v), "Black (default)");
        WireColor(AccentColor, () => AppSettings.MiniAccent, v => AppSettings.MiniAccent = v, "Windows accent (default)");
        AppSettings.Changed += () => DispatcherQueue.TryEnqueue(() => { if (Visibility == Microsoft.UI.Xaml.Visibility.Visible) Reload(); });
    }

    public void Reload()
    {
        _loading = true;
        ShowPlayer.IsOn = AppSettings.MiniPlayer;
        OnTop.IsOn = AppSettings.MiniPlayerOnTop;
        Select(MiniTheme, AppSettings.MiniTheme);
        BgOpacity.Value = AppSettings.MiniBackgroundOpacity;
        BgOpacityText.Text = $"{AppSettings.MiniBackgroundOpacity}%";
        BgOpacity.IsEnabled = true;
        OutlineTextWidth.Value = AppSettings.OutlineWidth("text");
        OutlineTextText.Text = OutlineLabel(AppSettings.OutlineWidth("text"));
        OutlineIconsWidth.Value = AppSettings.OutlineWidth("icons");
        OutlineIconsText.Text = OutlineLabel(AppSettings.OutlineWidth("icons"));
        OutlineLinesWidth.Value = AppSettings.OutlineWidth("lines");
        OutlineLinesText.Text = OutlineLabel(AppSettings.OutlineWidth("lines"));
        OutlineArtWidth.Value = AppSettings.OutlineWidth("art");
        OutlineArtText.Text = OutlineLabel(AppSettings.OutlineWidth("art"));
        Corners.Value = AppSettings.MiniCorners;
        CornersText.Text = $"{AppSettings.MiniCorners} px";
        WinOpacity.Value = AppSettings.MiniOpacity;
        WinOpacityText.Text = $"{AppSettings.MiniOpacity}%";
        foreach (var b in new[] { BgColor, TextColor, AccentColor, OutlineTextColor, OutlineIconsColor, OutlineLinesColor, OutlineArtColor }) (b.Tag as Action)?.Invoke();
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

    static string OutlineLabel(double width) => width <= 0 ? "Off" : $"{width:0.#} px";

    void ResetLook_Click(object sender, Microsoft.UI.Xaml.RoutedEventArgs e)
    {
        AppSettings.ResetMiniLook();
        Reload();
    }

    // a button showing the colour (or "default"); its flyout has a colour picker and "Use default"
    void WireColor(Button button, Func<string> get, Action<string> set, string defaultText)
    {
        var swatch = new Microsoft.UI.Xaml.Shapes.Rectangle { Width = 18, Height = 18, RadiusX = 3, RadiusY = 3, StrokeThickness = 1,
            Stroke = new SolidColorBrush(Microsoft.UI.Colors.Gray) };
        var label = new TextBlock { VerticalAlignment = Microsoft.UI.Xaml.VerticalAlignment.Center };
        button.Content = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { swatch, label } };
        var picker = new ColorPicker { IsAlphaEnabled = false, IsMoreButtonVisible = false, ColorSpectrumShape = ColorSpectrumShape.Ring };
        var useDefault = new Button { Content = "Use default", HorizontalAlignment = Microsoft.UI.Xaml.HorizontalAlignment.Right };
        var flyout = new Flyout { Content = new StackPanel { Spacing = 8, Children = { picker, useDefault } } };
        button.Flyout = flyout;
        string pending = "";
        var saveTimer = DispatcherQueue.CreateTimer();
        saveTimer.Interval = TimeSpan.FromMilliseconds(60);
        saveTimer.IsRepeating = false;
        void Show()
        {
            var color = MiniPlayerWindow.ParseColor(get());
            swatch.Visibility = color.HasValue ? Microsoft.UI.Xaml.Visibility.Visible : Microsoft.UI.Xaml.Visibility.Collapsed;
            if (color is { } c) swatch.Fill = new SolidColorBrush(c);
            label.Text = color.HasValue ? "#" + get().TrimStart('#').ToUpperInvariant() : defaultText;
        }
        button.Tag = (Action)Show;
        flyout.Opening += (_, _) =>
        {
            _loading = true;
            picker.Color = MiniPlayerWindow.ParseColor(get()) ?? Microsoft.UI.Colors.White;
            _loading = false;
        };
        picker.ColorChanged += (_, e) =>
        {
            if (_loading) return;
            pending = $"#{e.NewColor.R:X2}{e.NewColor.G:X2}{e.NewColor.B:X2}";
            // live preview: saved 60 ms after the last change (dragging doesn't write the file on every move)
            saveTimer.Stop();
            saveTimer.Start();
        };
        saveTimer.Tick += (_, _) => Save();
        void Save()
        {
            if (pending.Length == 0) return;
            _loading = true;
            set(pending);
            pending = "";
            _loading = false;
            Show();
            BgOpacity.IsEnabled = true;
        }
        flyout.Closed += (_, _) => Save();
        useDefault.Click += (_, _) =>
        {
            pending = "";
            _loading = true;
            set("");
            _loading = false;
            Show();
            BgOpacity.IsEnabled = true;
            flyout.Hide();
        };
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
        else if (sender == MiniTheme) AppSettings.MiniTheme = Tag(MiniTheme);
        else if (sender == BgOpacity) { AppSettings.MiniBackgroundOpacity = (int)BgOpacity.Value; BgOpacityText.Text = $"{(int)BgOpacity.Value}%"; }
        else if (sender == OutlineTextWidth) { AppSettings.SetOutlineWidth("text", OutlineTextWidth.Value); OutlineTextText.Text = OutlineLabel(OutlineTextWidth.Value); }
        else if (sender == OutlineIconsWidth) { AppSettings.SetOutlineWidth("icons", OutlineIconsWidth.Value); OutlineIconsText.Text = OutlineLabel(OutlineIconsWidth.Value); }
        else if (sender == OutlineLinesWidth) { AppSettings.SetOutlineWidth("lines", OutlineLinesWidth.Value); OutlineLinesText.Text = OutlineLabel(OutlineLinesWidth.Value); }
        else if (sender == OutlineArtWidth) { AppSettings.SetOutlineWidth("art", OutlineArtWidth.Value); OutlineArtText.Text = OutlineLabel(OutlineArtWidth.Value); }
        else if (sender == Corners) { AppSettings.MiniCorners = (int)Corners.Value; CornersText.Text = $"{(int)Corners.Value} px"; }
        else if (sender == WinOpacity) { AppSettings.MiniOpacity = (int)WinOpacity.Value; WinOpacityText.Text = $"{(int)WinOpacity.Value}%"; }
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
