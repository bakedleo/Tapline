using System.Text.Json;
using System.Text.Json.Nodes;

namespace Tapline.App.Services;

/// <summary>
/// The tray app's own per-user settings (%LOCALAPPDATA%\Tapline\app.json): mini player, song popup, keys.
/// The service's settings (receivers, OBS feed, updates) stay in the service.
/// </summary>
public static class AppSettings
{
    static readonly string FilePath = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Tapline", "app.json");
    static JsonObject _root = Load();

    public static event Action? Changed;

    // mini player
    public static bool MiniPlayer { get => Bool("miniPlayer", false); set => Set("miniPlayer", value); }
    public static bool MiniPlayerOnTop { get => Bool("miniPlayerOnTop", true); set => Set("miniPlayerOnTop", value); }
    public static int MiniPlayerX { get => Int("miniPlayerX", int.MinValue); set => Set("miniPlayerX", value, notify: false); }
    public static int MiniPlayerY { get => Int("miniPlayerY", int.MinValue); set => Set("miniPlayerY", value, notify: false); }

    // mini player look: theme "system" | "light" | "dark"; colours "#RRGGBB" or "" (default); opacities 0-100
    public static string MiniTheme { get => Str("miniTheme", "system"); set => Set("miniTheme", value); }
    public static string MiniBackground { get => Str("miniBackground", ""); set => Set("miniBackground", value); }
    public static int MiniBackgroundOpacity { get => Int("miniBackgroundOpacity", 100); set => Set("miniBackgroundOpacity", value); }
    public static string MiniText { get => Str("miniText", ""); set => Set("miniText", value); }
    public static string MiniAccent { get => Str("miniAccent", ""); set => Set("miniAccent", value); }
    public static int MiniCorners { get => Int("miniCorners", 8); set => Set("miniCorners", value); }
    public static int MiniOpacity { get => Int("miniOpacity", 100); set => Set("miniOpacity", value); }

    // outlines (like subtitles): kind "text" | "icons" | "lines" | "art"; width in px (0 = none), colour "#RRGGBB" ("" = black)
    public static readonly string[] OutlineKinds = { "text", "icons", "lines", "art" };
    public static double OutlineWidth(string kind) => Dbl("outline_" + kind + "_width", 0);
    public static void SetOutlineWidth(string kind, double value) => Set("outline_" + kind + "_width", value);
    public static string OutlineColor(string kind) => Str("outline_" + kind + "_color", "");
    public static void SetOutlineColor(string kind, string value) => Set("outline_" + kind + "_color", value);

    public static void ResetMiniLook()
    {
        foreach (var key in new[] { "miniTheme", "miniBackground", "miniBackgroundOpacity", "miniText", "miniAccent", "miniOpacity", "miniCorners" }) _root.Remove(key);
        foreach (var kind in OutlineKinds) { _root.Remove("outline_" + kind + "_width"); _root.Remove("outline_" + kind + "_color"); }
        Set("miniTheme", "system");
    }

    // song popup: "tapline" | "windows" | "off"; position: "tray" | "topright" | "player"
    public static string Popup { get => Str("popup", "off"); set => Set("popup", value); }
    public static string PopupPosition { get => Str("popupPosition", "tray"); set => Set("popupPosition", value); }
    public static int PopupSeconds { get => Int("popupSeconds", 5); set => Set("popupSeconds", value); }
    public static bool PopupHideFullScreen { get => Bool("popupHideFullScreen", true); set => Set("popupHideFullScreen", value); }
    public static bool PopupHideWithPlayer { get => Bool("popupHideWithPlayer", false); set => Set("popupHideWithPlayer", value); }

    // keys
    public static bool MediaKeys { get => Bool("mediaKeys", true); set => Set("mediaKeys", value); }
    public static bool Hotkeys { get => Bool("hotkeys", true); set => Set("hotkeys", value); }
    public static bool VolumeKeys { get => Bool("volumeKeys", false); set => Set("volumeKeys", value); }

    static JsonObject Load()
    {
        try { return JsonNode.Parse(File.ReadAllText(FilePath)) as JsonObject ?? new JsonObject(); }
        catch { return new JsonObject(); }
    }

    static bool Bool(string key, bool def) => _root[key] is JsonValue v && v.TryGetValue<bool>(out var b) ? b : def;
    static double Dbl(string key, double def) => _root[key] is JsonValue v && v.TryGetValue<double>(out var d) ? d : def;
    static int Int(string key, int def) => _root[key] is JsonValue v && v.TryGetValue<int>(out var i) ? i : def;
    static string Str(string key, string def) => _root[key] is JsonValue v && v.TryGetValue<string>(out var s) ? s : def;

    static void Set(string key, JsonNode? value, bool notify = true)
    {
        _root[key] = value;
        // dragging a slider or the mini player sets a value for every pixel: written once it rests
        lock (SaveGate) _unsaved = _root.ToJsonString(new JsonSerializerOptions { WriteIndented = true });
        SaveTimer.Change(300, System.Threading.Timeout.Infinite);
        if (notify) Changed?.Invoke();
    }

    static readonly object SaveGate = new();
    static readonly System.Threading.Timer SaveTimer = new(_ => Flush());
    static string? _unsaved;

    /// <summary>Writes what is still to be written (also before the app exits).</summary>
    public static void Flush()
    {
        lock (SaveGate)
        {
            if (_unsaved == null) return;
            try
            {
                Directory.CreateDirectory(Path.GetDirectoryName(FilePath)!);
                File.WriteAllText(FilePath + ".new", _unsaved);
                File.Move(FilePath + ".new", FilePath, true);   // never half a file
                _unsaved = null;
            }
            catch { }
        }
    }
}
