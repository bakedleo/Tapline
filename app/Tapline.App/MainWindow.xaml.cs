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
        AppWindow.Resize(new Windows.Graphics.SizeInt32(1040, 760));

        // closing the window only hides it: reception goes on in the service, the tray icon stays
        AppWindow.Closing += (s, e) => { e.Cancel = true; AppWindow.Hide(); };

        ServiceClient.Instance.ConnectionChanged += connected => DispatcherQueue.TryEnqueue(() => UpdateServiceBar(connected));
        UpdateServiceBar(ServiceClient.Instance.IsConnected);
        Show("routing");
    }

    void UpdateServiceBar(bool connected)
    {
        ServiceBar.IsOpen = !connected;
        Scroller.Margin = new Thickness(0, connected ? 0 : 64, 0, 0);
        if (connected) Current?.Reload();
    }

    IPage? Current => Nav.SelectedItem is NavigationViewItem item ? PageFor((string)item.Tag) : null;

    IPage PageFor(string tag) => tag switch
    {
        "overview" => OverviewPage,
        "obs" => ObsPage,
        "receiver" => ReceiverPage,
        "advanced" => AdvancedPage,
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
        foreach (var page in new UIElement[] { OverviewPage, RoutingPage, ObsPage, ReceiverPage, AdvancedPage })
            page.Visibility = page == (UIElement)PageFor(tag) ? Visibility.Visible : Visibility.Collapsed;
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
