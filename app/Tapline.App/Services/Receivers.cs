using System.Text.Json.Nodes;

namespace Tapline.App.Services;

/// <summary>
/// The service's AirPlay receivers (1 to 10) and the one the settings window shows. Pages read and change the
/// selected receiver through Get/Set; calls about one receiver (airplay.*, obs.testChime) take Param().
/// </summary>
public static class Receivers
{
    public const int Max = 10;

    public record Item(string Id, string Name, bool Receiving);

    static string? _selectedId;

    /// <summary>The list changed (added, removed, renamed) or another receiver was picked.</summary>
    public static event Action? Changed;

    public static IReadOnlyList<Item> List { get; private set; } = Array.Empty<Item>();

    public static string? SelectedId
    {
        get => _selectedId ?? List.FirstOrDefault()?.Id;
        set
        {
            if (value == _selectedId) return;
            _selectedId = value;
            Changed?.Invoke();
        }
    }

    static Receivers()
    {
        ServiceClient.Instance.Notification += (method, p) =>
        {
            if (method == "receivers.changed" && p?["receivers"] is JsonArray list) Update(list);
        };
    }

    static void Update(JsonArray list)
    {
        var before = List;
        var selected = SelectedId;
        List = list.Select(r => new Item(r!["id"]!.GetValue<string>(), r["name"]!.GetValue<string>(),
            r["receiving"]?.GetValue<bool>() ?? false)).ToList();
        if (_selectedId != null && List.All(r => r.Id != _selectedId)) _selectedId = null;
        // called every 2 s while a player is open: only a real change is one
        if (selected != SelectedId || !before.Select(r => (r.Id, r.Name)).SequenceEqual(List.Select(r => (r.Id, r.Name)))) Changed?.Invoke();
    }

    public static async Task<IReadOnlyList<Item>> RefreshAsync()
    {
        if (await ServiceClient.Instance.CallAsync("receivers.list") is JsonArray list) Update(list);
        return List;
    }

    /// <summary>For calls about the selected receiver: { "receiver": id }.</summary>
    public static JsonObject Param(JsonObject? more = null)
    {
        var p = more ?? new JsonObject();
        if (SelectedId is string id) p["receiver"] = id;
        return p;
    }

    /// <summary>True for a notification ("meters", "airplay.status") about the selected receiver.</summary>
    public static bool IsSelected(JsonNode? p) =>
        p?["receiver"]?.GetValue<string>() is not string id || id == SelectedId;

    public static Task<JsonNode?> GetAsync() => ServiceClient.Instance.CallAsync("receivers.get", Param());

    public static Task<JsonNode?> SetAsync(JsonObject values) =>
        ServiceClient.Instance.CallAsync("receivers.set", Param(new JsonObject { ["values"] = values }));

    public static async Task<string?> AddAsync(string name)
    {
        var added = await ServiceClient.Instance.CallAsync("receivers.add", new JsonObject { ["name"] = name });
        await RefreshAsync();
        var id = added?["id"]?.GetValue<string>();
        SelectedId = id;
        return id;
    }

    public static async Task RemoveAsync(string id)
    {
        await ServiceClient.Instance.CallAsync("receivers.remove", new JsonObject { ["receiver"] = id });
        if (_selectedId == id) _selectedId = null;
        await RefreshAsync();
    }
}
