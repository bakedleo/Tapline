using H.NotifyIcon;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.Win32;
using Tapline.App.Services;

namespace Tapline.App;

/// <summary>
/// Tapline.exe: tray icon and settings for the Tapline service. Runs per user (started at sign-in with --tray).
///   Tapline.exe                 open the settings window (or bring the running one forward)
///   Tapline.exe --tray          start in the tray only
///   Tapline.exe --obs-plugin install|remove   elevated helper used by the OBS page (exit code 0 = done)
/// </summary>
public partial class App : Application
{
    public static MainWindow? MainWindow { get; private set; }
    static TrayFlyoutWindow? _flyout;
    static MiniPlayerWindow? _miniPlayer;
    static SongPopupWindow? _popup;
    ToggleMenuFlyoutItem? _miniPlayerItem;
    TaskbarIcon? _tray;
    Mutex? _single;

    public App()
    {
        InitializeComponent();
        // a crash leaves its reason in %LOCALAPPDATA%\Tapline\app-crash.log
        // the tray app keeps running after a failed event handler (it is logged)
        UnhandledException += (_, e) =>
        {
            LogError("unhandled", e.Exception);
            if (_launched) e.Handled = true;
        };
    }

    static bool _launched;

    public static void LogError(string where, Exception e)
    {
        try
        {
            var dir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Tapline");
            Directory.CreateDirectory(dir);
            File.AppendAllText(Path.Combine(dir, "app-crash.log"), $"{DateTime.Now:u} {where}: {e}\n\n");
        }
        catch { }
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        var argv = Environment.GetCommandLineArgs();
        _single = new Mutex(true, @"Local\Tapline.App", out var first);
        if (!first)
        {
            // another copy runs: ask it to show its window, and leave
            if (!argv.Contains("--tray")) SignalShow();
            Exit();
            return;
        }
        ListenForShow();
        ServiceClient.Instance.Start();
        ObsManager.UpdatePortableCopies();

        MainWindow = new MainWindow();
        _flyout = new TrayFlyoutWindow();
        _miniPlayer = new MiniPlayerWindow();
        _popup = new SongPopupWindow();
        CreateTray();
        MediaKeys.Instance.Start(WinRT.Interop.WindowNative.GetWindowHandle(MainWindow));
        _miniPlayer.Apply();
        AppSettings.Changed += () => MainWindow.DispatcherQueue.TryEnqueue(() => { if (_miniPlayerItem != null) _miniPlayerItem.IsChecked = AppSettings.MiniPlayer; });
        if (argv.Contains("--mini-player")) AppSettings.MiniPlayer = true;
        _launched = true;

        // --page NAME opens on that page (overview, routing, obs, receiver, advanced); --flyout opens the tray flyout
        var pageIndex = Array.IndexOf(argv, "--page");
        if (pageIndex > 0 && pageIndex + 1 < argv.Length) MainWindow.Show(argv[pageIndex + 1]);
        if (argv.Contains("--flyout")) _flyout.Toggle();
        else if (!argv.Contains("--tray")) MainWindow.BringToFront();
    }

    void CreateTray()
    {
        var menu = new MenuFlyout();
        var open = new MenuFlyoutItem { Text = "Open Tapline" };
        open.Click += (_, _) => ShowSettings();
        _miniPlayerItem = new ToggleMenuFlyoutItem { Text = "Show mini player", IsChecked = AppSettings.MiniPlayer };
        // the tray menu is a Win32 popup menu (ContextMenuMode.PopupMenu): the item doesn't flip IsChecked by itself
        _miniPlayerItem.Click += (_, _) => AppSettings.MiniPlayer = !AppSettings.MiniPlayer;
        var exit = new MenuFlyoutItem { Text = "Exit (reception continues)" };
        exit.Click += (_, _) => Quit();
        menu.Items.Add(open);
        menu.Items.Add(_miniPlayerItem);
        menu.Items.Add(new MenuFlyoutSeparator());
        menu.Items.Add(exit);

        _tray = new TaskbarIcon
        {
            ToolTipText = "Tapline",
            Icon = new System.Drawing.Icon(TrayIconPath()),
            ContextMenuMode = ContextMenuMode.PopupMenu,
            ContextFlyout = menu,
            NoLeftClickDelay = true,
        };
        _tray.LeftClickCommand = new Command(() => _flyout?.Toggle());
        _tray.ForceCreate();

        // follow light/dark taskbar
        SystemEvents.UserPreferenceChanged += (_, _) =>
            MainWindow?.DispatcherQueue.TryEnqueue(() => { if (_tray != null) _tray.Icon = new System.Drawing.Icon(TrayIconPath()); });
    }

    /// <summary>Ends the tray app; the service keeps receiving.</summary>
    public static void Quit()
    {
        AppSettings.Flush();
        (Current as App)?._tray?.Dispose();
        Environment.Exit(0);
    }

    static string TrayIconPath()
    {
        var light = Registry.GetValue(@"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize", "SystemUsesLightTheme", 0) is int v && v == 1;
        return Path.Combine(AppContext.BaseDirectory, "Assets", light ? "TrayLight.ico" : "TrayDark.ico");
    }

    public static bool MiniPlayerShown => _miniPlayer?.IsShown ?? false;

    public static Windows.Graphics.RectInt32? MiniPlayerBounds =>
        _miniPlayer is { IsShown: true } p ? new Windows.Graphics.RectInt32(p.AppWindow.Position.X, p.AppWindow.Position.Y, p.AppWindow.Size.Width, p.AppWindow.Size.Height) : null;

    public static void ShowVolume(double db) => _popup?.ShowVolume(db);

    public static void ShowSettings(string? page = null)
    {
        _flyout?.HideFlyout();
        if (MainWindow == null) return;
        if (page != null) MainWindow.Show(page);
        MainWindow.BringToFront();
    }

    // a second launch (e.g. from the Start menu) shows the running app's window
    static readonly string ShowEventName = @"Local\Tapline.App.Show";

    static void SignalShow()
    {
        try { using var e = EventWaitHandle.OpenExisting(ShowEventName); e.Set(); } catch { }
    }

    void ListenForShow()
    {
        var e = new EventWaitHandle(false, EventResetMode.AutoReset, ShowEventName);
        var dispatcher = Microsoft.UI.Dispatching.DispatcherQueue.GetForCurrentThread();
        new Thread(() =>
        {
            while (e.WaitOne()) dispatcher.TryEnqueue(() => ShowSettings());
        }) { IsBackground = true }.Start();
    }
}

sealed class Command(Action action) : System.Windows.Input.ICommand
{
    public event EventHandler? CanExecuteChanged { add { } remove { } }
    public bool CanExecute(object? parameter) => true;
    public void Execute(object? parameter) => action();
}
