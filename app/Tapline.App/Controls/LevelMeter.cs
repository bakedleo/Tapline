using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;

namespace Tapline.App.Controls;

/// <summary>A level meter: a track and a fill that grows from a fixed left end (0..Maximum), with no animation.
/// (ProgressBar animates its indicator, which made the meter's left end jump around.)</summary>
public sealed class LevelMeter : Grid
{
    readonly Rectangle _fill;
    double _value;

    public double Maximum { get; set; } = 100;

    public double Value
    {
        get => _value;
        set { _value = value; Layout(); }
    }

    public LevelMeter()
    {
        Height = 4;
        VerticalAlignment = VerticalAlignment.Center;
        var track = new Rectangle { RadiusX = 2, RadiusY = 2, Height = 4 };
        track.SetValue(Shape.FillProperty, Application.Current.Resources["ControlStrongStrokeColorDefaultBrush"]);
        track.Opacity = 0.5;
        _fill = new Rectangle { RadiusX = 2, RadiusY = 2, Height = 4, Width = 0, HorizontalAlignment = HorizontalAlignment.Left };
        _fill.SetValue(Shape.FillProperty, Application.Current.Resources["AccentFillColorDefaultBrush"]);
        Children.Add(track);
        Children.Add(_fill);
        SizeChanged += (_, _) => Layout();
    }

    void Layout()
    {
        var w = ActualWidth > 0 ? ActualWidth : Width;
        if (double.IsNaN(w) || w <= 0 || Maximum <= 0) return;
        _fill.Width = Math.Round(Math.Clamp(_value / Maximum, 0, 1) * w);
    }
}
