using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media.Imaging;

namespace Tapline.App.Controls;

/// <summary>An album cover, or the Tapline logo when there is none (the same everywhere).</summary>
public sealed partial class CoverArt : UserControl
{
    int _latest;

    public CoverArt()
    {
        InitializeComponent();
        SizeChanged += (_, e) => Logo.Width = Logo.Height = e.NewSize.Width / 2;
    }

    /// <summary>Shows this picture (null: the logo). Of overlapping calls, the last one counts.</summary>
    public async void Show(byte[]? data)
    {
        var request = ++_latest;
        BitmapImage? image = null;
        if (data != null)
        {
            try
            {
                image = new BitmapImage();
                using var stream = new MemoryStream(data);
                await image.SetSourceAsync(stream.AsRandomAccessStream());
            }
            catch (Exception) { image = null; }
        }
        if (request != _latest) return;
        Cover.Source = image;
        Logo.Visibility = image == null ? Visibility.Visible : Visibility.Collapsed;
    }
}
