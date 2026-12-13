namespace Tapline.App.Services;

public static class Meter
{
    // peak (0..1) to a meter percentage over 60 dB
    public static double ToPercent(double peak)
    {
        if (peak <= 0.001) return 0;
        var db = 20 * Math.Log10(peak);
        return Math.Clamp(100 * (1 + db / 60), 0, 100);
    }

    public static string FormatDb(double db)
    {
        var r = Math.Round(db);
        return r == 0 ? "0 dB" : (r > 0 ? "+" : "−") + Math.Abs(r) + " dB";
    }
}

public static class Ui
{
    public static async Task Try(Func<Task> action)
    {
        try { await action(); }
        catch (ServiceException) { }
    }
}
