using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Tapline.App.Services;

namespace Tapline.App;

public static class Program
{
    [STAThread]
    static int Main(string[] args)
    {
        // the elevated helper of the OBS page: no window, just the file work
        if (args.Length >= 2 && args[0] == "--obs-plugin")
            return ObsManager.HandleElevatedCommand(args[1]);

        WinRT.ComWrappersSupport.InitializeComWrappers();
        Application.Start(p =>
        {
            SynchronizationContext.SetSynchronizationContext(new DispatcherQueueSynchronizationContext(DispatcherQueue.GetForCurrentThread()));
            _ = new App();
        });
        return 0;
    }
}
