using System.Diagnostics;
using System.Text.Json;
using Microsoft.Win32;

namespace Tapline.App.Services;

/// <summary>
/// Finds OBS Studio and installs, repairs or removes the Tapline AirPlay plugin:
/// the shared folder C:\ProgramData\obs-studio\plugins\tapline-airplay (needs admin: done by an elevated
/// copy of this app, "Tapline.exe --obs-plugin install|remove"), and portable OBS folders.
/// </summary>
public static class ObsManager
{
    public const string PluginName = "tapline-airplay";
    public const int TestedObsMajorMin = 30;
    public const int TestedObsMajorMax = 33;

    public static string SharedPluginDir =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "obs-studio", "plugins", PluginName);

    // the plugin files shipped with the app: <app>\obs-plugin\tapline-airplay\{bin\64bit, data}
    public static string BundledPluginDir => Path.Combine(AppContext.BaseDirectory, "obs-plugin", PluginName);

    static string PortableListPath =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "Tapline", "obs-portable.json");

    public record ObsInstall(string Directory, string? Version, bool Running);

    public static ObsInstall? FindObs()
    {
        string? dir = null;
        foreach (var view in new[] { RegistryView.Registry64, RegistryView.Registry32 })
        {
            using var hklm = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, view);
            using var key = hklm.OpenSubKey(@"SOFTWARE\OBS Studio");
            if (key?.GetValue(null) is string path && Directory.Exists(path)) { dir = path; break; }
        }
        if (dir == null)
        {
            var guess = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), "obs-studio");
            if (Directory.Exists(guess)) dir = guess;
        }
        if (dir == null) return null;
        return new ObsInstall(dir, ObsVersion(dir), IsObsRunning());
    }

    public static string? ObsVersion(string obsDir)
    {
        var exe = Path.Combine(obsDir, "bin", "64bit", "obs64.exe");
        if (!File.Exists(exe)) return null;
        var info = FileVersionInfo.GetVersionInfo(exe);
        return info.ProductVersion ?? info.FileVersion;
    }

    public static bool IsObsRunning() => Process.GetProcessesByName("obs64").Length > 0;

    public static string? InstalledVersion(string dllPath) =>
        File.Exists(dllPath) ? FileVersionInfo.GetVersionInfo(dllPath).FileVersion : null;

    public static string SharedDll => Path.Combine(SharedPluginDir, "bin", "64bit", PluginName + ".dll");
    public static string BundledDll => Path.Combine(BundledPluginDir, "bin", "64bit", PluginName + ".dll");

    public static bool IsTested(string? obsVersion)
    {
        if (obsVersion == null || !int.TryParse(obsVersion.Split('.')[0], out var major)) return true;
        return major >= TestedObsMajorMin && major <= TestedObsMajorMax;
    }

    // --- shared folder (elevated) ---

    /// <summary>Runs the elevated helper; false if the user said no to the UAC prompt or it failed.</summary>
    public static async Task<bool> RunElevatedAsync(string action)
    {
        var exe = Environment.ProcessPath!;
        var psi = new ProcessStartInfo(exe, $"--obs-plugin {action}") { UseShellExecute = true, Verb = "runas" };
        try
        {
            using var process = Process.Start(psi);
            if (process == null) return false;
            await process.WaitForExitAsync();
            return process.ExitCode == 0;
        }
        catch (System.ComponentModel.Win32Exception)
        {
            return false;   // UAC prompt declined
        }
    }

    /// <summary>The elevated helper's work: install (or repair) / remove the shared plugin.</summary>
    public static int HandleElevatedCommand(string action)
    {
        try
        {
            switch (action)
            {
                case "install":
                    CopyPlugin(BundledPluginDir, SharedPluginDir);
                    return 0;
                case "remove":
                    if (Directory.Exists(SharedPluginDir)) Directory.Delete(SharedPluginDir, true);
                    return 0;
                case "remove-portable-all":
                    // uninstall: the portable copies the app recorded
                    foreach (var dir in PortableFolders())
                    {
                        try { RemovePortable(dir); } catch { }
                    }
                    return 0;
                default:
                    return 2;
            }
        }
        catch
        {
            return 1;
        }
    }

    static void CopyPlugin(string from, string to)
    {
        if (!Directory.Exists(from)) throw new DirectoryNotFoundException(from);
        Directory.CreateDirectory(to);
        foreach (var file in Directory.EnumerateFiles(from, "*", SearchOption.AllDirectories))
        {
            var target = Path.Combine(to, Path.GetRelativePath(from, file));
            Directory.CreateDirectory(Path.GetDirectoryName(target)!);
            File.Copy(file, target, true);
        }
    }

    // --- portable OBS ---

    public static bool IsObsFolder(string dir) =>
        File.Exists(Path.Combine(dir, "bin", "64bit", "obs64.exe"));

    static string PortableDll(string obsDir) => Path.Combine(obsDir, "obs-plugins", "64bit", PluginName + ".dll");
    static string PortableData(string obsDir) => Path.Combine(obsDir, "data", "obs-plugins", PluginName);

    public static void InstallPortable(string obsDir)
    {
        if (!IsObsFolder(obsDir)) throw new InvalidOperationException("That folder doesn't contain bin\\64bit\\obs64.exe.");
        Directory.CreateDirectory(Path.GetDirectoryName(PortableDll(obsDir))!);
        File.Copy(BundledDll, PortableDll(obsDir), true);
        var data = Path.Combine(BundledPluginDir, "data");
        if (Directory.Exists(data)) CopyPlugin(data, PortableData(obsDir));
        var list = PortableFolders();
        if (!list.Contains(obsDir, StringComparer.OrdinalIgnoreCase)) list.Add(obsDir);
        SavePortable(list);
    }

    public static void RemovePortable(string obsDir)
    {
        if (File.Exists(PortableDll(obsDir))) File.Delete(PortableDll(obsDir));
        if (Directory.Exists(PortableData(obsDir))) Directory.Delete(PortableData(obsDir), true);
        var list = PortableFolders();
        list.RemoveAll(d => string.Equals(d, obsDir, StringComparison.OrdinalIgnoreCase));
        SavePortable(list);
    }

    public static string? PortableVersion(string obsDir) => InstalledVersion(PortableDll(obsDir));

    /// <summary>Brings portable copies up to the bundled version (after a Tapline update).</summary>
    public static void UpdatePortableCopies()
    {
        var bundled = InstalledVersion(BundledDll);
        foreach (var dir in PortableFolders())
        {
            try
            {
                if (IsObsFolder(dir) && PortableVersion(dir) != bundled) InstallPortable(dir);
            }
            catch { }
        }
    }

    public static List<string> PortableFolders()
    {
        try
        {
            if (File.Exists(PortableListPath))
                return JsonSerializer.Deserialize<List<string>>(File.ReadAllText(PortableListPath)) ?? new();
        }
        catch { }
        return new();
    }

    static void SavePortable(List<string> list)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(PortableListPath)!);
        File.WriteAllText(PortableListPath, JsonSerializer.Serialize(list));
    }
}
