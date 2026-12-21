using System.Runtime.InteropServices;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Input;
using Microsoft.Windows.AppNotifications;
using Microsoft.Windows.AppNotifications.Builder;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>
/// The card that slides in when the song changes (Tapline's own: no focus, no Notification Center history), or a
/// Windows notification if chosen. Also shows the AirPlay volume when the volume keys or hotkeys change it.
/// </summary>
public sealed partial class SongPopupWindow : Window
{
    const int WidthDip = 330, HeightDip = 80;
    readonly DispatcherTimer _hide = new();
    bool _hover;
    bool _showsSong;      // the card shows the song (not the volume)
    int _shownArtwork = -1;
    static bool _notificationsReady;

    public SongPopupWindow()
    {
        InitializeComponent();
        var presenter = OverlappedPresenter.CreateForContextMenu();
        presenter.IsAlwaysOnTop = true;
        AppWindow.SetPresenter(presenter);
        AppWindow.IsShownInSwitchers = false;
        // never takes the focus away from a game or the text you type
        var hwnd = WinRT.Interop.WindowNative.GetWindowHandle(this);
        SetWindowLongPtr(hwnd, -20, GetWindowLongPtr(hwnd, -20) | 0x08000000 | 0x80);   // WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
        _hide.Tick += (_, _) => { if (!_hover) { _hide.Stop(); AppWindow.Hide(); } };
        NowPlaying.Instance.TrackChanged += () => DispatcherQueue.TryEnqueue(OnTrackChanged);
        // the artist or the cover that arrives while the card is up
        NowPlaying.Instance.Changed += () => DispatcherQueue.TryEnqueue(() => { if (_showsSong && AppWindow.IsVisible && NowPlaying.Instance.Title.Length > 0) ShowSong(); });
    }

    void OnTrackChanged()
    {
        var np = NowPlaying.Instance;
        if (AppSettings.Popup == "off" || np.Title.Length == 0) return;
        if (AppSettings.PopupHideFullScreen && FullScreen.AppInFront()) return;
        if (AppSettings.PopupHideWithPlayer && App.MiniPlayerShown) return;
        if (AppSettings.Popup == "windows") { Notify(np); return; }
        ShowSong();
        ShowFor(AppSettings.PopupSeconds);
    }

    void ShowSong()
    {
        var np = NowPlaying.Instance;
        _showsSong = true;
        Caption.Text = "Now playing via AirPlay";
        TitleText.Text = np.Title;
        ArtistText.Text = np.Artist;
        ArtBox.Visibility = Visibility.Visible;
        if (np.ArtworkVersion == _shownArtwork) return;
        _shownArtwork = np.ArtworkVersion;
        ArtBox.Show(np.Artwork);
    }

    /// <summary>The AirPlay volume after a key press (on-screen level).</summary>
    public void ShowVolume(double db)
    {
        _showsSong = false;
        Caption.Text = "AirPlay volume";
        TitleText.Text = db <= -144 ? "Muted" : NowPlaying.Percent(db) + "%";
        ArtistText.Text = NowPlaying.Instance.ReceiverName;
        ArtBox.Visibility = Visibility.Collapsed;
        ShowFor(1.5);
    }

    void ShowFor(double seconds)
    {
        Place();
        AppWindow.Show(false);
        _hide.Stop();
        _hide.Interval = TimeSpan.FromSeconds(seconds);
        _hide.Start();
    }

    void Place()
    {
        var scale = GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(this)) / 96.0;
        int w = (int)(WidthDip * scale), h = (int)(HeightDip * scale), m = (int)(12 * scale);
        var work = DisplayArea.Primary.WorkArea;
        int x = work.X + work.Width - w - m, y = work.Y + work.Height - h - m;
        var player = App.MiniPlayerBounds;
        var overlaps = player is { } b && x < b.X + b.Width && b.X < x + w && y < b.Y + b.Height && b.Y < y + h;
        if (AppSettings.PopupPosition == "topright") y = work.Y + m;
        else if ((AppSettings.PopupPosition == "player" || overlaps) && player is { } p)
        {
            x = p.X + (p.Width - w) / 2;
            y = p.Y - h - m < work.Y ? p.Y + p.Height + m : p.Y - h - m;
        }
        AppWindow.MoveAndResize(new Windows.Graphics.RectInt32(x, y, w, h));
    }

    static void Notify(NowPlaying np)
    {
        try
        {
            if (!_notificationsReady)
            {
                AppNotificationManager.Default.Register();
                _notificationsReady = true;
            }
            var builder = new AppNotificationBuilder().AddText(np.Title).AddText(np.Artist.Length > 0 ? np.Artist : "Now playing via AirPlay");
            if (np.Artwork != null)
            {
                var file = Path.Combine(Path.GetTempPath(), "Tapline-artwork.jpg");
                File.WriteAllBytes(file, np.Artwork);
                builder.SetAppLogoOverride(new Uri(file));
            }
            AppNotificationManager.Default.Show(builder.BuildNotification());
        }
        catch (Exception) { }
    }

    void Root_PointerEntered(object sender, PointerRoutedEventArgs e) => _hover = true;
    void Root_PointerExited(object sender, PointerRoutedEventArgs e) { _hover = false; _hide.Stop(); _hide.Interval = TimeSpan.FromSeconds(2); _hide.Start(); }
    void Root_Tapped(object sender, TappedRoutedEventArgs e) { AppWindow.Hide(); AppSettings.MiniPlayer = true; }

    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr hwnd);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")] static extern nint GetWindowLongPtr(IntPtr hwnd, int index);
    [DllImport("user32.dll", EntryPoint = "SetWindowLongPtrW")] static extern nint SetWindowLongPtr(IntPtr hwnd, int index, nint value);
}
