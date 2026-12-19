using System.Runtime.InteropServices;
using Microsoft.UI.Input;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media.Imaging;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>
/// The mini player: a small window that stays where you put it (always on top by default). It is shown and hidden
/// only by the "Show mini player" toggle (tray menu, settings, Ctrl+Alt+M), never by itself.
/// </summary>
public sealed partial class MiniPlayerWindow : Window
{
    const int WidthDip = 380, HeightDip = 178;
    readonly DispatcherTimer _tick = new() { Interval = TimeSpan.FromMilliseconds(500) };
    bool _updating, _seeking, _shown;
    DateTime _volumeHeldUntil;
    CancellationTokenSource? _volumeDebounce;
    int _shownArtwork = -2;

    public MiniPlayerWindow()
    {
        InitializeComponent();
        var presenter = OverlappedPresenter.Create();
        presenter.IsMaximizable = false;
        presenter.IsMinimizable = false;
        presenter.IsResizable = false;
        presenter.SetBorderAndTitleBar(true, false);
        AppWindow.SetPresenter(presenter);
        AppWindow.SetIcon(Path.Combine(AppContext.BaseDirectory, "Assets", "Tapline.ico"));
        AppWindow.Title = "Tapline mini player";
        AppWindow.IsShownInSwitchers = false;
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(DragArea);
        AppWindow.Closing += (_, e) => { e.Cancel = true; AppSettings.MiniPlayer = false; };
        AppWindow.Changed += (_, e) =>
        {
            if (e.DidPositionChange && AppWindow.IsVisible)
            {
                AppSettings.MiniPlayerX = AppWindow.Position.X;
                AppSettings.MiniPlayerY = AppWindow.Position.Y;
            }
        };
        SeekBar.AddHandler(UIElement.PointerPressedEvent, new PointerEventHandler((_, _) => _seeking = true), true);
        SeekBar.AddHandler(UIElement.PointerReleasedEvent, new PointerEventHandler((_, _) => EndSeek()), true);
        SeekBar.AddHandler(UIElement.PointerCaptureLostEvent, new PointerEventHandler((_, _) => EndSeek()), true);

        NowPlaying.Instance.Changed += () => DispatcherQueue.TryEnqueue(Render);
        _tick.Tick += (_, _) => { RenderPosition(); KeepOnTop(); };
        AppSettings.Changed += () => DispatcherQueue.TryEnqueue(Apply);
    }

    /// <summary>Follows the "Show mini player" setting.</summary>
    public void Apply()
    {
        if (AppSettings.MiniPlayer && !_shown)
        {
            _shown = true;
            Place();
            AppWindow.Show(false);
            NowPlaying.Instance.AddUser();
            _tick.Start();
            Render();
        }
        else if (!AppSettings.MiniPlayer && _shown)
        {
            _shown = false;
            AppWindow.Hide();
            NowPlaying.Instance.RemoveUser();
            _tick.Stop();
        }
        PinButton.IsChecked = AppSettings.MiniPlayerOnTop;
        KeepOnTop();
    }

    public bool IsShown => _shown;

    void Place()
    {
        var scale = Content.XamlRoot?.RasterizationScale ?? GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(this)) / 96.0;
        int w = (int)(WidthDip * scale), h = (int)(HeightDip * scale);
        int x = AppSettings.MiniPlayerX, y = AppSettings.MiniPlayerY;
        var area = DisplayArea.GetFromPoint(new Windows.Graphics.PointInt32(x, y), DisplayAreaFallback.None)?.WorkArea;
        if (x == int.MinValue || area == null)
        {
            // first time (or its monitor is gone): bottom right, above the tray
            var work = DisplayArea.Primary.WorkArea;
            x = work.X + work.Width - w - (int)(16 * scale);
            y = work.Y + work.Height - h - (int)(16 * scale);
        }
        AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(x, y, w, h));
    }

    // always on top, except over a full-screen app or game (it drops behind it)
    void KeepOnTop()
    {
        if (AppWindow.Presenter is not OverlappedPresenter p) return;
        var onTop = AppSettings.MiniPlayerOnTop && !FullScreen.AppInFront();
        if (p.IsAlwaysOnTop != onTop) p.IsAlwaysOnTop = onTop;
    }

    static string Time(long ms) => ms < 0 ? "0:00" : $"{ms / 60000}:{ms / 1000 % 60:00}";

    void Render()
    {
        var np = NowPlaying.Instance;
        _updating = true;
        TitleText.Text = np.Title.Length > 0 ? np.Title : np.Receiving ? "Playing" : "Nothing playing";
        ArtistText.Text = string.Join(" · ", new[] { np.Artist, np.Album }.Where(s => s.Length > 0));
        FromText.Text = np.Sender.Length > 0 || np.Receiving
            ? $"{(np.Sender.Length > 0 ? "from " + np.Sender : "")}{(Receivers.List.Count > 1 ? " · " + np.ReceiverName : "")} · AirPlay {(np.AirPlay2 ? 2 : 1)}".TrimStart(' ', '·')
            : "";
        var control = np.Receiving && np.CanControl;
        PrevButton.IsEnabled = NextButton.IsEnabled = PlayButton.IsEnabled = np.CanControl;
        PlayGlyph.Glyph = np.Receiving ? "\uE769" : "\uE768";
        SeekBar.IsEnabled = control && np.DurationMs > 0;
        Hint.Visibility = control && np.AirPlay2 && np.Seek == "no" ? Visibility.Visible : Visibility.Collapsed;
        if (DateTime.UtcNow > _volumeHeldUntil) VolumeBar.Value = NowPlaying.Percent(np.VolumeDb);
        VolumeBar.IsEnabled = np.CanControl || np.Receiving;
        VolumeGlyph.Glyph = np.VolumeDb <= -144 ? "\uE74F" : "\uE767";
        if (np.ArtworkVersion != _shownArtwork)
        {
            _shownArtwork = np.ArtworkVersion;
            _ = ShowArtwork(np.Artwork);
        }
        _updating = false;
        RenderPosition();
    }

    async Task ShowArtwork(byte[]? data)
    {
        if (data == null) { Art.Source = null; ArtLogo.Visibility = Visibility.Visible; return; }
        try
        {
            var image = new BitmapImage();
            using var stream = new MemoryStream(data);
            await image.SetSourceAsync(stream.AsRandomAccessStream());
            Art.Source = image;
            ArtLogo.Visibility = Visibility.Collapsed;
        }
        catch { Art.Source = null; ArtLogo.Visibility = Visibility.Visible; }
    }

    void RenderPosition()
    {
        if (_seeking) return;
        var np = NowPlaying.Instance;
        _updating = true;
        SeekBar.Maximum = Math.Max(1, np.DurationMs / 1000.0);
        SeekBar.Value = Math.Max(0, np.PositionMs / 1000.0);
        CurText.Text = Time(np.PositionMs);
        DurText.Text = Time(np.DurationMs);
        _updating = false;
    }

    void Seek_ValueChanged(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (_updating) return;
        CurText.Text = Time((long)(e.NewValue * 1000));
        if (!_seeking) _ = NowPlaying.Instance.SeekTo((long)(e.NewValue * 1000));   // keyboard
    }

    void EndSeek()
    {
        if (!_seeking) return;
        _seeking = false;
        _ = NowPlaying.Instance.SeekTo((long)(SeekBar.Value * 1000));
    }

    async void Volume_ValueChanged(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (_updating) return;
        _volumeHeldUntil = DateTime.UtcNow.AddSeconds(2);
        _volumeDebounce?.Cancel();
        var cts = _volumeDebounce = new CancellationTokenSource();
        try { await Task.Delay(120, cts.Token); } catch { return; }
        var db = e.NewValue <= 0 ? -144 : -30 + e.NewValue / 100 * 30;
        await NowPlaying.Instance.SetVolume(db);
    }

    void Play_Click(object sender, RoutedEventArgs e) => _ = NowPlaying.Instance.Command("playpause");
    void Prev_Click(object sender, RoutedEventArgs e) => _ = NowPlaying.Instance.Command("previtem");
    void Next_Click(object sender, RoutedEventArgs e) => _ = NowPlaying.Instance.Command("nextitem");
    void Pin_Click(object sender, RoutedEventArgs e) => AppSettings.MiniPlayerOnTop = PinButton.IsChecked == true;
    void Settings_Click(object sender, RoutedEventArgs e) => App.ShowSettings("player");
    void Close_Click(object sender, RoutedEventArgs e) => AppSettings.MiniPlayer = false;

    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr hwnd);
}

/// <summary>A full-screen app, a game or a presentation is in front (the mini player and popup step back).</summary>
public static class FullScreen
{
    [DllImport("shell32.dll")] static extern int SHQueryUserNotificationState(out int state);

    public static bool AppInFront()
    {
        // QUNS_BUSY (2), QUNS_RUNNING_D3D_FULL_SCREEN (3), QUNS_PRESENTATION_MODE (4)
        return SHQueryUserNotificationState(out var state) == 0 && state is 2 or 3 or 4;
    }
}
