using System.ComponentModel;
using System.Diagnostics;

namespace Tapline.App.Services;

/// <summary>Starts the Tapline service (Windows asks for permission).</summary>
public static class ServiceControl
{
    /// <summary>Asks Windows (with the UAC prompt) to treat the connected networks as private.</summary>
    public static async Task MakeNetworkPrivateAsync()
    {
        var psi = new ProcessStartInfo("powershell.exe",
            "-NoProfile -WindowStyle Hidden -Command \"Get-NetConnectionProfile | Where-Object NetworkCategory -eq 'Public' | Set-NetConnectionProfile -NetworkCategory Private\"")
        { UseShellExecute = true, Verb = "runas", WindowStyle = ProcessWindowStyle.Hidden };
        try
        {
            using var p = Process.Start(psi);
            if (p != null) await p.WaitForExitAsync();
        }
        catch (Win32Exception) { }
    }

    /// <summary>Empty when Windows took the request, else what went wrong.</summary>
    public static async Task<string> StartAsync()
    {
        try
        {
            using var p = Process.Start(new ProcessStartInfo("sc.exe", "start Tapline")
            {
                UseShellExecute = true,
                Verb = "runas",
                WindowStyle = ProcessWindowStyle.Hidden,
            });
            if (p == null) return "Windows could not start the service";
            await p.WaitForExitAsync();
            return p.ExitCode switch
            {
                0 or 1056 /* already running */ => "",
                1060 => "The Tapline service is not installed: install Tapline again",
                1058 => "The Tapline service is disabled in Windows Services",
                var code => $"The service did not start (error {code})",
            };
        }
        catch (Win32Exception e) when (e.NativeErrorCode == 1223)
        {
            return "Starting the service needs your permission";
        }
        catch (Exception e)
        {
            return e.Message;
        }
    }
}
