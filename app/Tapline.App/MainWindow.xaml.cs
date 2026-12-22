using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Tapline.App.Services;

namespace Tapline.App;

public sealed partial class MainWindow : Window
{
    public MainWindow()
    {
        InitializeComponent();
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(TitleBar);
        AppWindow.SetIcon(Path.Combine(AppContext.BaseDirectory, "Assets", "Tapline.ico"));
        var scale = GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(this)) / 96.0;
        AppWindow.Resize(new Windows.Graphics.SizeInt32((int)(1040 * scale), (int)(760 * scale)));
        if (AppWindow.Presenter is OverlappedPresenter presenter)
        {
            presenter.PreferredMinimumWidth = (int)(760 * scale);
            presenter.PreferredMinimumHeight = (int)(480 * scale);
        }

        // closing the window only hides it: reception goes on in the service, the tray icon stays
        AppWindow.Closing += (s, e) => { e.Cancel = true; AppWindow.Hide(); };

        ServiceClient.Instance.ConnectionChanged += connected => DispatcherQueue.TryEnqueue(() => UpdateServiceBar(connected));
        Receivers.Changed += () => DispatcherQueue.TryEnqueue(ShowReceivers);
        UpdateServiceBar(ServiceClient.Instance.IsConnected);
        Show("routing");
    }

    void UpdateServiceBar(bool connected)
    {
        ServiceBar.IsOpen = !connected;
        Scroller.Margin = new Thickness(0, connected ? 0 : 64, 0, 0);
        // nothing here can be saved without the service (the OBS and Player pages have settings of their own)
        foreach (var page in new Control[] { OverviewPage, RoutingPage, ReceiverPage, SharePage, UpdatesPage }) page.IsEnabled = connected;
        AdvancedPage.ServiceControlsEnabled = connected;
        EnableReceiverBar();
        if (connected) _ = LoadReceivers();
    }

    async void StartService_Click(object sender, RoutedEventArgs e)
    {
        StartService.IsEnabled = false;
        var error = await ServiceControl.StartAsync();
        StartService.IsEnabled = true;
        ServiceBar.Message = error.Length > 0 ? error : "Settings can't be changed until it runs again.";
    }

    [System.Runtime.InteropServices.DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr hwnd);

    bool _showingReceivers;
    string? _shownId;

    async Task LoadReceivers()
    {
        try { await Receivers.RefreshAsync(); }
        catch (ServiceException) { }
        Current?.Reload();
    }

    void EnableReceiverBar()
    {
        var connected = ServiceClient.Instance.IsConnected;
        ReceiverPicker.IsEnabled = connected;
        AddReceiver.IsEnabled = connected && Receivers.List.Count < Receivers.Max;
        RemoveReceiver.IsEnabled = connected && Receivers.List.Count > 1;
    }

    // the picker follows the list; when the selected receiver changes, the page shows the new one
    void ShowReceivers()
    {
        _showingReceivers = true;
        var list = Receivers.List;
        // new items close an open list: only when they differ
        if (ReceiverPicker.ItemsSource is not List<Receivers.Item> shown || !shown.Select(r => (r.Id, r.Name)).SequenceEqual(list.Select(r => (r.Id, r.Name))))
            ReceiverPicker.ItemsSource = list.ToList();
        ReceiverPicker.SelectedItem = ((List<Receivers.Item>)ReceiverPicker.ItemsSource).FirstOrDefault(r => r.Id == Receivers.SelectedId);
        EnableReceiverBar();
        _showingReceivers = false;
        if (Receivers.SelectedId != _shownId)
        {
            _shownId = Receivers.SelectedId;
            Current?.Reload();
        }
    }

    void ReceiverPicker_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (_showingReceivers || ReceiverPicker.SelectedItem is not Receivers.Item item) return;
        Receivers.SelectedId = item.Id;
    }

    async void AddReceiver_Click(object sender, RoutedEventArgs e)
    {
        var name = new TextBox { PlaceholderText = "For example: Studio", MaxLength = 50 };
        var dialog = new ContentDialog
        {
            XamlRoot = Content.XamlRoot,
            Title = "Add an AirPlay receiver",
            Content = new StackPanel
            {
                Spacing = 10,
                Children =
                {
                    new TextBlock { Text = "iPhones and Macs list it under this name. It gets its own speakers and its own OBS feed (pick it in the Tapline AirPlay source in OBS).", TextWrapping = TextWrapping.Wrap },
                    name,
                },
            },
            PrimaryButtonText = "Add",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Primary,
        };
        if (await dialog.ShowAsync() != ContentDialogResult.Primary) return;
        await Ui.TryShow(Content.XamlRoot, () => Receivers.AddAsync(name.Text.Trim()));
    }

    async void RemoveReceiver_Click(object sender, RoutedEventArgs e)
    {
        if (ReceiverPicker.SelectedItem is not Receivers.Item item) return;
        var dialog = new ContentDialog
        {
            XamlRoot = Content.XamlRoot,
            Title = $"Remove \"{item.Name}\"?",
            Content = new TextBlock { Text = "It disappears from the AirPlay list, and OBS sources that use it go quiet. Its settings are deleted.", TextWrapping = TextWrapping.Wrap },
            PrimaryButtonText = "Remove",
            CloseButtonText = "Cancel",
            DefaultButton = ContentDialogButton.Close,
        };
        if (await dialog.ShowAsync() != ContentDialogResult.Primary) return;
        await Ui.TryShow(Content.XamlRoot, () => Receivers.RemoveAsync(item.Id));
    }

    IPage? Current => Nav.SelectedItem is NavigationViewItem item ? PageFor((string)item.Tag) : null;

    IPage PageFor(string tag) => tag switch
    {
        "overview" => OverviewPage,
        "obs" => ObsPage,
        "receiver" => ReceiverPage,
        "advanced" => AdvancedPage,
        "share" => SharePage,
        "player" => PlayerPage,
        "updates" => UpdatesPage,
        _ => RoutingPage,
    };

    public void Show(string tag)
    {
        foreach (var item in Nav.MenuItems.OfType<NavigationViewItem>())
        {
            if ((string)item.Tag == tag) { Nav.SelectedItem = item; break; }
        }
    }

    void Nav_SelectionChanged(NavigationView sender, NavigationViewSelectionChangedEventArgs args)
    {
        var tag = (string)((NavigationViewItem)args.SelectedItem).Tag;
        foreach (var page in new UIElement[] { OverviewPage, RoutingPage, ObsPage, ReceiverPage, SharePage, PlayerPage, UpdatesPage, AdvancedPage })
            page.Visibility = page == (UIElement)PageFor(tag) ? Visibility.Visible : Visibility.Collapsed;
        // the OBS Studio page is about OBS itself, not about one receiver
        ReceiverBar.Visibility = tag is "obs" or "player" or "updates" ? Visibility.Collapsed : Visibility.Visible;
        PageFor(tag).Reload();
    }

    public void BringToFront()
    {
        AppWindow.Show();
        if (AppWindow.Presenter is OverlappedPresenter p && p.State == OverlappedPresenterState.Minimized) p.Restore();
        Activate();
    }
}

public interface IPage
{
    void Reload();
}
