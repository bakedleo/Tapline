using System.Diagnostics;
using System.Text.Json;
using Microsoft.Win32;

namespace Tapline.App.Services;

/// <summary>
/// Finds OBS Studio and installs, repairs or removes the Tapline AirPlay plugin:
/// the shared folder C:\ProgramData\obs-studio\plugins\tapline-airplay (needs admin: done by an elevated
/// copy of this app, "Tapline.exe --obs-plugin install|remove"), and portable OBS folders.
///
/// Layouts (OBS frontend/plugin-manager/PluginModuleLoader_Windows.cpp, OBS 33):
///   OBS 33+ : &lt;root&gt;\tapline-airplay\tapline-airplay.dll + &lt;root&gt;\tapline-airplay\data\
///             root = C:\ProgramData\obs-studio\plugins, or &lt;OBS folder&gt;\plugins for portable OBS
///   legacy  : ProgramData\...\tapline-airplay\bin\64bit\tapline-airplay.dll (OBS 30-32; OBS 33 shows it as "Legacy"),
///             portable &lt;OBS folder&gt;\obs-plugins\64bit + data\obs-plugins\tapline-airplay
/// The shared folder gets both (OBS 33 loads the new one first and skips the legacy copy);
/// a portable OBS gets the layout its version reads.
/// </summary>
public static class ObsManager
{
    public const string PluginName = "tapline-airplay";
    public const int TestedObsMajorMin = 30;
    public const int TestedObsMajorMax = 33;

    public static string SharedPluginDir =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "obs-studio", "plugins", PluginName);

    // the plugin files shipped with the app: <app>\obs-plugin\tapline-airplay\{tapline-airplay.dll, data, bin\64bit}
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

    public const int NewLayoutObsMajor = 33;

    public static string SharedDll => Path.Combine(SharedPluginDir, PluginName + ".dll");
    public static string BundledDll => Path.Combine(BundledPluginDir, PluginName + ".dll");

    static int? Major(string? version) =>
        version != null && int.TryParse(version.Split('.')[0], out var major) ? major : null;

    public static bool IsTested(string? obsVersion)
    {
        if (Major(obsVersion) is not int major) return true;
        return major >= TestedObsMajorMin && major <= TestedObsMajorMax;
    }

    // --- shared folder (elevated) ---

    public enum Outcome { Done = 0, Failed = 1, InUse = 3, Declined = 4 }

    /// <summary>Runs the elevated helper (Declined: the user said no to the UAC prompt).</summary>
    public static async Task<Outcome> RunElevatedAsync(string action)
    {
        var exe = Environment.ProcessPath!;
        var psi = new ProcessStartInfo(exe, $"--obs-plugin {action}") { UseShellExecute = true, Verb = "runas" };
        try
        {
            using var process = Process.Start(psi);
            if (process == null) return Outcome.Failed;
            await process.WaitForExitAsync();
            return process.ExitCode is 0 or 3 ? (Outcome)process.ExitCode : Outcome.Failed;
        }
        catch (System.ComponentModel.Win32Exception)
        {
            return Outcome.Declined;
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
                    if (AnyInUse(SharedPluginDir)) return (int)Outcome.InUse;   // else half of it would stay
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

    // a DLL that OBS has loaded can't be replaced or deleted, but it can be renamed: OBS keeps the old one until it
    // restarts (the updater does the same)
    static void ReplaceFile(string from, string to)
    {
        foreach (var old in Directory.EnumerateFiles(Path.GetDirectoryName(to)!, PluginName + ".*.old"))
        {
            try { File.Delete(old); } catch { }   // an OBS still has it
        }
        try { File.Copy(from, to, true); }
        catch (Exception e) when (File.Exists(to) && e is IOException or UnauthorizedAccessException && InUse(to))
        {
            var moved = Path.Combine(Path.GetDirectoryName(to)!, $"{PluginName}.{Environment.TickCount64}.old");
            File.Move(to, moved);
            try { File.Copy(from, to); }
            catch { File.Move(moved, to); throw; }
        }
    }

    static bool InUse(string file)
    {
        try { using var f = new FileStream(file, FileMode.Open, FileAccess.ReadWrite, FileShare.None); return false; }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException) { return true; }
    }

    static bool AnyInUse(string dir) => Directory.Exists(dir) &&
        Directory.EnumerateFiles(dir, PluginName + ".*", SearchOption.AllDirectories).Any(InUse);

    static void CopyPlugin(string from, string to)
    {
        if (!Directory.Exists(from)) throw new DirectoryNotFoundException(from);
        Directory.CreateDirectory(to);
        foreach (var file in Directory.EnumerateFiles(from, "*", SearchOption.AllDirectories))
        {
            var target = Path.Combine(to, Path.GetRelativePath(from, file));
            Directory.CreateDirectory(Path.GetDirectoryName(target)!);
            ReplaceFile(file, target);
        }
    }

    // --- portable OBS ---

    public static bool IsObsFolder(string dir) =>
        File.Exists(Path.Combine(dir, "bin", "64bit", "obs64.exe"));

    // OBS 33+ portable: <OBS folder>\plugins\tapline-airplay\{tapline-airplay.dll, data}
    static string PortablePluginDir(string obsDir) => Path.Combine(obsDir, "plugins", PluginName);
    static string PortableNewDll(string obsDir) => Path.Combine(PortablePluginDir(obsDir), PluginName + ".dll");
    // OBS 30-32 portable (legacy): obs-plugins\64bit + data\obs-plugins\tapline-airplay
    static string PortableLegacyDll(string obsDir) => Path.Combine(obsDir, "obs-plugins", "64bit", PluginName + ".dll");
    static string PortableLegacyData(string obsDir) => Path.Combine(obsDir, "data", "obs-plugins", PluginName);

    static bool UsesNewLayout(string obsDir) => Major(ObsVersion(obsDir)) is not int major || major >= NewLayoutObsMajor;

    static void RemoveLegacyPortable(string obsDir)
    {
        if (File.Exists(PortableLegacyDll(obsDir))) File.Delete(PortableLegacyDll(obsDir));
        if (Directory.Exists(PortableLegacyData(obsDir))) Directory.Delete(PortableLegacyData(obsDir), true);
    }

    public static void InstallPortable(string obsDir)
    {
        if (!IsObsFolder(obsDir)) throw new InvalidOperationException("That folder doesn't contain bin\\64bit\\obs64.exe.");
        var data = Path.Combine(BundledPluginDir, "data");
        if (UsesNewLayout(obsDir))
        {
            var dir = PortablePluginDir(obsDir);
            Directory.CreateDirectory(dir);
            ReplaceFile(BundledDll, PortableNewDll(obsDir));
            if (Directory.Exists(data)) CopyPlugin(data, Path.Combine(dir, "data"));
            RemoveLegacyPortable(obsDir);   // an older Tapline put it there; OBS 33 would list it as Legacy
        }
        else
        {
            Directory.CreateDirectory(Path.GetDirectoryName(PortableLegacyDll(obsDir))!);
            ReplaceFile(BundledDll, PortableLegacyDll(obsDir));
            if (Directory.Exists(data)) CopyPlugin(data, PortableLegacyData(obsDir));
        }
        var list = PortableFolders();
        if (!list.Contains(obsDir, StringComparer.OrdinalIgnoreCase)) list.Add(obsDir);
        SavePortable(list);
    }

    public static void RemovePortable(string obsDir)
    {
        if (AnyInUse(PortablePluginDir(obsDir)) || (File.Exists(PortableLegacyDll(obsDir)) && InUse(PortableLegacyDll(obsDir))))
            throw new InvalidOperationException("This OBS is using the plugin. Close OBS and try again.");
        if (Directory.Exists(PortablePluginDir(obsDir))) Directory.Delete(PortablePluginDir(obsDir), true);
        RemoveLegacyPortable(obsDir);
        var list = PortableFolders();
        list.RemoveAll(d => string.Equals(d, obsDir, StringComparison.OrdinalIgnoreCase));
        SavePortable(list);
    }

    public static string? PortableVersion(string obsDir) =>
        InstalledVersion(PortableNewDll(obsDir)) ?? InstalledVersion(PortableLegacyDll(obsDir));

    /// <summary>Brings portable copies up to the bundled version (after a Tapline update).</summary>
    public static void UpdatePortableCopies()
    {
        var bundled = InstalledVersion(BundledDll);
        foreach (var dir in PortableFolders())
        {
            try
            {
                // also moves a copy to the new layout after the portable OBS was updated to 33
                var wrongLayout = UsesNewLayout(dir) && File.Exists(PortableLegacyDll(dir));
                if (IsObsFolder(dir) && (PortableVersion(dir) != bundled || wrongLayout)) InstallPortable(dir);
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
