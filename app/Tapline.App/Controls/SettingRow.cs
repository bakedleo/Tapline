using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;

namespace Tapline.App.Controls;

/// <summary>One row of a settings card: an icon, a title, a grey description, and the control on the right.</summary>
public sealed class SettingRow : Grid
{
    private readonly TextBlock _header = new() { FontWeight = Microsoft.UI.Text.FontWeights.Medium, TextWrapping = TextWrapping.Wrap };
    private readonly TextBlock _description = new() { FontSize = 12.5, TextWrapping = TextWrapping.Wrap, Opacity = 0.75, Visibility = Visibility.Collapsed };
    private readonly FontIcon _icon = new() { FontSize = 18, Width = 20, VerticalAlignment = VerticalAlignment.Center, Visibility = Visibility.Collapsed };
    private readonly ContentPresenter _action = new() { VerticalAlignment = VerticalAlignment.Center, HorizontalAlignment = HorizontalAlignment.Right };

    public SettingRow()
    {
        Padding = new Thickness(16, 12, 16, 12);
        ColumnSpacing = 14;
        ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        var labels = new StackPanel { VerticalAlignment = VerticalAlignment.Center };
        labels.Children.Add(_header);
        labels.Children.Add(_description);
        Children.Add(_icon);
        SetColumn(labels, 1);
        Children.Add(labels);
        SetColumn(_action, 2);
        Children.Add(_action);
    }

    /// <summary>A Segoe Fluent Icons character in front of the title.</summary>
    public string Glyph
    {
        get => _icon.Glyph;
        set { _icon.Glyph = value; _icon.Visibility = string.IsNullOrEmpty(value) ? Visibility.Collapsed : Visibility.Visible; }
    }

    public string Header { get => _header.Text; set => _header.Text = value; }

    public string Description
    {
        get => _description.Text;
        set { _description.Text = value; _description.Visibility = string.IsNullOrEmpty(value) ? Visibility.Collapsed : Visibility.Visible; }
    }

    public object? Action
    {
        get => _action.Content;
        set
        {
            _action.Content = value;
            // a toggle switch keeps room for an On/Off text at its right: line it up with the other controls
            _action.Margin = value is ToggleSwitch ? new Thickness(0, 0, -12, 0) : new Thickness(0);
        }
    }

    /// <summary>Draws the separator line above this row (all rows but the first of a card).</summary>
    public bool Separator
    {
        set
        {
            BorderThickness = value ? new Thickness(0, 1, 0, 0) : new Thickness(0);
            BorderBrush = (Brush)Application.Current.Resources["CardStrokeColorDefaultBrush"];
        }
    }
}
