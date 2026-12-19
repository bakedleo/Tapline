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

    // song popup: "tapline" | "windows" | "off"; position: "tray" | "topright" | "player"
    public static string Popup { get => Str("popup", "tapline"); set => Set("popup", value); }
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
    static int Int(string key, int def) => _root[key] is JsonValue v && v.TryGetValue<int>(out var i) ? i : def;
    static string Str(string key, string def) => _root[key] is JsonValue v && v.TryGetValue<string>(out var s) ? s : def;

    static void Set(string key, JsonNode? value, bool notify = true)
    {
        _root[key] = value;
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(FilePath)!);
            File.WriteAllText(FilePath, _root.ToJsonString(new JsonSerializerOptions { WriteIndented = true }));
        }
        catch { }
        if (notify) Changed?.Invoke();
    }
}
