using System.Runtime.InteropServices;
using Microsoft.UI.Input;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Windows.UI;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>
/// The mini player: a small window that stays where you put it (always on top by default). It is shown and hidden
/// only by the "Show mini player" toggle (tray menu, settings, Ctrl+Alt+M), never by itself.
/// </summary>
public sealed partial class MiniPlayerWindow : Window
{
    const int WidthDip = 380, HeightDip = 150;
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
        Root.ActualThemeChanged += (_, _) => ApplyLook();
        Root.SizeChanged += (_, _) => QueueOutlines();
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
        ApplyLook();
    }

    /// <summary>Theme, colours and opacity from Settings > Player.</summary>
    void ApplyLook()
    {
        try { ApplyLookCore(); }
        catch (Exception e) { App.LogError("mini player look", e); }
    }

    void ApplyLookCore()
    {
        Shell.RequestedTheme = AppSettings.MiniTheme switch { "light" => ElementTheme.Light, "dark" => ElementTheme.Dark, _ => ElementTheme.Default };
        var dark = Root.ActualTheme == ElementTheme.Dark;
        var text = ParseColor(AppSettings.MiniText) ?? (dark ? Colors.White : Color.FromArgb(255, 26, 26, 26));
        var accent = ParseColor(AppSettings.MiniAccent) ?? SystemAccent(dark);
        // every brush in Root.Resources is the accent (slider fills, thumbs, the checked pin) or the text colour
        foreach (var (key, value) in Root.Resources)
        {
            if (value is not SolidColorBrush brush) continue;
            var k = (string)key;
            brush.Color = k == "MiniAccent" || k.StartsWith("SliderTrackValueFill") || k.StartsWith("SliderThumb") || k.StartsWith("ToggleButtonForegroundChecked")
                ? accent : text;
        }
        // blurred Windows background (no colour, 100%), or a colour over a clear window (opacity 0 = see-through;
        // without a colour of its own, the theme's background colour)
        var opacity = Math.Clamp(AppSettings.MiniBackgroundOpacity, 0, 100);
        var bg = ParseColor(AppSettings.MiniBackground) ?? (opacity < 100 ? (dark ? Color.FromArgb(255, 32, 32, 32) : Color.FromArgb(255, 243, 243, 243)) : null);
        _clear = bg.HasValue;
        EnsureSubclass();
        if (bg is { } c)
        {
            if (SystemBackdrop is not ClearBackdrop)
            {
                SystemBackdrop = new ClearBackdrop();
                // let the window's own pixels be see-through (DWM composes the whole client area with alpha)
                // (blur behind with an empty region: DWM then takes the alpha of every pixel, without blurring)
                var hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
                var blur = new BlurBehind { Flags = 3, Enable = true, BlurRegion = CreateRectRgn(-2, -2, -1, -1) };
                DwmEnableBlurBehindWindow(hwnd, ref blur);
                var margins = new Margins { Left = -1, Right = -1, Top = -1, Bottom = -1 };
                DwmExtendFrameIntoClientArea(hwnd, ref margins);
                InvalidateRect(hwnd, IntPtr.Zero, true);
            }
            Shell.Background = new SolidColorBrush(Color.FromArgb((byte)Math.Round(opacity * 2.55), c.R, c.G, c.B));
        }
        else
        {
            if (SystemBackdrop is not DesktopAcrylicBackdrop) SystemBackdrop = new DesktopAcrylicBackdrop();
            Shell.Background = null;
        }
        LookFrame(bg.HasValue);
    }

    // the window is all client area at every look (no frame eating into it), so the player keeps its size and
    // spacing; the blurred look keeps the frame styles for Windows' shadow and rounded corners
    void EnsureSubclass()
    {
        if (_noErase != null) return;
        var hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
                    _noErase = (h, msg, w, l, id, data) =>
                    {
                        // the window class paints its background white: paint it black instead, which the extended
                        // frame shows as clear (the XAML content draws everything on top)
                        if (_clear && msg == 0x0014 /* WM_ERASEBKGND */)
                        {
                            GetClientRect(h, out var rc);
                            FillRect(w, ref rc, GetStockObject(4 /* BLACK_BRUSH */));
                            return 1;
                        }
                        if (msg == 0x0083 /* WM_NCCALCSIZE */ && w != IntPtr.Zero)
                        {
                            return IntPtr.Zero;   // no frame: the whole window is client area
                        }
                        if (_clear && msg == 0x007C /* WM_STYLECHANGING */ && (int)w == -16 /* GWL_STYLE */)
                        {
                            // WinUI puts the caption style back now and then: keep it off
                            var change = Marshal.PtrToStructure<StyleStruct>(l);
                            change.New &= ~0x00C40000u;   // WS_CAPTION | WS_THICKFRAME
                            Marshal.StructureToPtr(change, l, false);
                        }
                        return DefSubclassProc(h, msg, w, l);
                    };
                    SetWindowSubclass(hwnd, _noErase, 1, IntPtr.Zero);
        SetWindowPos(hwnd, IntPtr.Zero, 0, 0, 0, 0, 0x0037 /* NOSIZE|NOMOVE|NOZORDER|NOACTIVATE|FRAMECHANGED */);
    }

    void LookFrame(bool clear)
    {
        var bg = clear ? (Color?)Colors.Black : null;
        // a see-through player: no border line, shadow or rounded frame from Windows
        var hwndLook = WinRT.Interop.WindowNative.GetWindowHandle(this);
        var borderColor = bg.HasValue ? 0xFFFFFFFEu /* DWMWA_COLOR_NONE */ : 0xFFFFFFFFu /* default */;
        DwmSetWindowAttribute(hwndLook, 34 /* DWMWA_BORDER_COLOR */, ref borderColor, 4);
        // no frame styles at all (a frameless window has no shadow); the drag area still moves it
        const long frameStyles = 0x00C00000 /* WS_CAPTION */ | 0x00040000 /* WS_THICKFRAME */;
        var style = GetWindowLongPtr(hwndLook, -16 /* GWL_STYLE */);
        if (bg.HasValue && (style & frameStyles) != 0) _frameStyles = style & frameStyles;
        var wanted = bg.HasValue ? style & ~frameStyles : style | _frameStyles;
        if (wanted != style)
        {
            SetWindowLongPtr(hwndLook, -16, wanted);
            SetWindowPos(hwndLook, IntPtr.Zero, 0, 0, 0, 0, 0x0027 /* NOSIZE|NOMOVE|NOZORDER|FRAMECHANGED */ | 0x0010 /* NOACTIVATE */);
        }
        // and no drop shadow (Windows still draws one around a frameless window; with the frame styles gone,
        // switching off its non-client rendering draws nothing instead)
        var ncPolicy = bg.HasValue ? 1u /* DWMNCRP_DISABLED */ : 0u /* DWMNCRP_USEWINDOWSTYLE */;
        DwmSetWindowAttribute(hwndLook, 2 /* DWMWA_NCRENDERING_POLICY */, ref ncPolicy, 4);
        // rounded corners: the background's own (see-through player), or the window's (blurred: none, small or normal)
        var radius = Math.Clamp(AppSettings.MiniCorners, 0, 30);
        Shell.CornerRadius = new CornerRadius(bg.HasValue ? radius : 0);
        var corners = bg.HasValue || radius == 0 ? 1u /* DWMWCP_DONOTROUND */ : radius <= 4 ? 3u /* DWMWCP_ROUNDSMALL */ : 2u /* DWMWCP_ROUND */;
        DwmSetWindowAttribute(hwndLook, 33 /* DWMWA_WINDOW_CORNER_PREFERENCE */, ref corners, 4);
        SetWindowOpacity(AppSettings.MiniOpacity);
        QueueOutlines();
    }


    // ---- outlines: for each outlined element, copies of its shape in the outline colour, shifted around a circle,
    // under the controls (a VisualSurface of the element as the mask of a colour brush) ----

    Microsoft.UI.Composition.ContainerVisual? _outlineRoot;
    bool _outlinesQueued;

    IEnumerable<(FrameworkElement Element, string Kind)> Outlined() => new (FrameworkElement, string)[]
    {
        (TitleText, "text"), (ArtistText, "text"), (CurText, "text"), (DurText, "text"), (Hint, "text"),
        (PinGlyph, "icons"), (SettingsGlyph, "icons"), (CloseGlyph, "icons"), (PrevGlyph, "icons"), (PlayGlyph, "icons"),
        (NextGlyph, "icons"), (VolumeGlyph, "icons"),
        (SeekBar, "lines"), (VolumeBar, "lines"),
        (ArtBox, "art"),
    };

    void QueueOutlines()
    {
        if (_outlinesQueued) return;
        _outlinesQueued = true;
        DispatcherQueue.TryEnqueue(Microsoft.UI.Dispatching.DispatcherQueuePriority.Low, () => { _outlinesQueued = false; BuildOutlines(); });
    }

    void BuildOutlines()
    {
        try { BuildOutlinesCore(); }
        catch (Exception e) { App.LogError("mini player outlines", e); }
    }

    void BuildOutlinesCore()
    {
        var compositor = Microsoft.UI.Xaml.Hosting.ElementCompositionPreview.GetElementVisual(OutlineLayer).Compositor;
        if (_outlineRoot == null)
        {
            _outlineRoot = compositor.CreateContainerVisual();
            Microsoft.UI.Xaml.Hosting.ElementCompositionPreview.SetElementChildVisual(OutlineLayer, _outlineRoot);
            foreach (var (element, _) in Outlined()) element.SizeChanged += (_, _) => QueueOutlines();
        }
        _outlineRoot.Children.RemoveAll();
        foreach (var (element, kind) in Outlined())
        {
            var width = Math.Clamp(AppSettings.OutlineWidth(kind), 0, 8);
            var size = element.ActualSize;
            if (width <= 0 || element.Visibility != Visibility.Visible || size.X <= 0 || size.Y <= 0) continue;
            // text: its own alpha mask (a visual surface of a TextBlock comes out as a solid box)
            Microsoft.UI.Composition.CompositionBrush shape;
            if (element is TextBlock text) shape = text.GetAlphaMask();
            else
            {
                var surface = compositor.CreateVisualSurface();
                surface.SourceVisual = Microsoft.UI.Xaml.Hosting.ElementCompositionPreview.GetElementVisual(element);
                surface.SourceSize = size;
                var surfaceBrush = compositor.CreateSurfaceBrush(surface);
                surfaceBrush.Stretch = Microsoft.UI.Composition.CompositionStretch.None;
                shape = surfaceBrush;
            }
            var brush = compositor.CreateMaskBrush();
            brush.Source = compositor.CreateColorBrush(ParseColor(AppSettings.OutlineColor(kind)) ?? Colors.Black);
            brush.Mask = shape;
            var at = element.TransformToVisual(OutlineLayer).TransformPoint(new Windows.Foundation.Point(0, 0));
            // rings every ~0.75 px out to the width, 16 directions each: a solid edge without gaps
            for (var r = width; r > 0.01; r -= 0.75)
            {
                for (var i = 0; i < 16; i++)
                {
                    var angle = i * Math.PI / 8;
                    var sprite = compositor.CreateSpriteVisual();
                    sprite.Brush = brush;
                    sprite.Size = size;
                    sprite.Offset = new System.Numerics.Vector3((float)(at.X + Math.Cos(angle) * r), (float)(at.Y + Math.Sin(angle) * r), 0);
                    _outlineRoot.Children.InsertAtTop(sprite);
                }
            }
        }
    }

    public static Color? ParseColor(string hex)
    {
        hex = hex.Trim().TrimStart('#');
        if (hex.Length != 6 || !uint.TryParse(hex, System.Globalization.NumberStyles.HexNumber, null, out var v)) return null;
        return Color.FromArgb(255, (byte)(v >> 16), (byte)(v >> 8), (byte)v);
    }

    static Color SystemAccent(bool dark)
    {
        var ui = new Windows.UI.ViewManagement.UISettings();
        return ui.GetColorValue(dark ? Windows.UI.ViewManagement.UIColorType.AccentLight2 : Windows.UI.ViewManagement.UIColorType.AccentDark1);
    }

    // the whole window, see-through (a layered window); 100 = opaque
    void SetWindowOpacity(int percent)
    {
        var hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
        var style = GetWindowLongPtr(hwnd, GWL_EXSTYLE);
        percent = Math.Clamp(percent, 20, 100);
        if (percent >= 100)
        {
            if ((style & WS_EX_LAYERED) != 0) SetWindowLongPtr(hwnd, GWL_EXSTYLE, style & ~WS_EX_LAYERED);
            return;
        }
        if ((style & WS_EX_LAYERED) == 0) SetWindowLongPtr(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED);
        SetLayeredWindowAttributes(hwnd, 0, (byte)Math.Round(percent * 2.55), LWA_ALPHA);
    }

    [StructLayout(LayoutKind.Sequential)] struct Margins { public int Left, Right, Top, Bottom; }
    [DllImport("dwmapi.dll")] static extern int DwmSetWindowAttribute(IntPtr hwnd, int attribute, ref uint value, int size);
    [DllImport("dwmapi.dll")] static extern int DwmExtendFrameIntoClientArea(IntPtr hwnd, ref Margins margins);
    [StructLayout(LayoutKind.Sequential)] struct BlurBehind { public uint Flags; [MarshalAs(UnmanagedType.Bool)] public bool Enable; public IntPtr BlurRegion; [MarshalAs(UnmanagedType.Bool)] public bool TransitionOnMaximized; }
    [DllImport("dwmapi.dll")] static extern int DwmEnableBlurBehindWindow(IntPtr hwnd, ref BlurBehind blur);
    [DllImport("gdi32.dll")] static extern IntPtr CreateRectRgn(int l, int t, int r, int b);
    delegate IntPtr SubclassProc(IntPtr h, uint msg, IntPtr w, IntPtr l, UIntPtr id, IntPtr data);
    SubclassProc? _noErase;   // kept alive while the window lives
    [DllImport("comctl32.dll")] static extern bool SetWindowSubclass(IntPtr h, SubclassProc proc, uint id, IntPtr data);
    [DllImport("comctl32.dll")] static extern IntPtr DefSubclassProc(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern bool InvalidateRect(IntPtr h, IntPtr rect, bool erase);
    [StructLayout(LayoutKind.Sequential)] struct Rect { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr h, out Rect rc);
    [DllImport("user32.dll")] static extern int FillRect(IntPtr dc, ref Rect rc, IntPtr brush);
    [DllImport("gdi32.dll")] static extern IntPtr GetStockObject(int index);

    long _frameStyles;
    bool _clear;
    [StructLayout(LayoutKind.Sequential)] struct StyleStruct { public uint Old; public uint New; }
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);

    const int GWL_EXSTYLE = -20;
    const long WS_EX_LAYERED = 0x80000;
    const uint LWA_ALPHA = 2;
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")] static extern long GetWindowLongPtr(IntPtr h, int i);
    [DllImport("user32.dll", EntryPoint = "SetWindowLongPtrW")] static extern long SetWindowLongPtr(IntPtr h, int i, long v);
    [DllImport("user32.dll")] static extern bool SetLayeredWindowAttributes(IntPtr h, uint key, byte alpha, uint flags);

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
        if (TitleText.Text != np.Title || ArtistText.Text != string.Join(" · ", new[] { np.Artist, np.Album }.Where(s => s.Length > 0))) QueueOutlines();
        TitleText.Text = np.Title.Length > 0 ? np.Title : np.Receiving ? "Playing" : "Nothing playing";
        ArtistText.Text = string.Join(" · ", new[] { np.Artist, np.Album }.Where(s => s.Length > 0));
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
