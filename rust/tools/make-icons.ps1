# Renders the Heartbeat icon (assets/brand/tapline.svg) into the PNG and ICO files of the app and the OBS plugin.
# Windows PowerShell 5.1:  powershell -File tools/make-icons.ps1
# The shapes are the SVG's own: a 64x64 tile (rx 14, gradient #22c55e -> #0d9488) and the pulse line
# M4 34h14l7-22 12 40 7-18h16 (stroke 6.5, round caps and joins), drawn at 44/64 scale inside the tile.
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing
$repo = Resolve-Path (Join-Path $PSScriptRoot "..\..")
$assets = Join-Path $repo "rust\app\ui\assets"

$pulse = @(@(4,34), @(18,34), @(25,12), @(37,52), @(44,34), @(60,34))

function New-Bitmap([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap $size, $size, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)
    $s = $size / 64.0

    $r = 14 * $s; $d = 2 * $r; $w = $size - 0.01
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $path.AddArc(0, 0, $d, $d, 180, 90); $path.AddArc($w - $d, 0, $d, $d, 270, 90)
    $path.AddArc($w - $d, $w - $d, $d, $d, 0, 90); $path.AddArc(0, $w - $d, $d, $d, 90, 90); $path.CloseFigure()
    $brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.PointF 0, 0), (New-Object System.Drawing.PointF $size, $size), ([System.Drawing.Color]::FromArgb(0x22,0xc5,0x5e)), ([System.Drawing.Color]::FromArgb(0x0d,0x94,0x88))
    $g.FillPath($brush, $path)
    $scale = $s * 0.6875; $offset = 10 * $s; $color = [System.Drawing.Color]::White
    # small sizes: a slightly heavier line stays readable
    $width = 6.5 * $scale
    if ($size -le 20) { $width = [Math]::Max($width, 1.6) }
    $pen = New-Object System.Drawing.Pen $color, $width
    $pen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $pen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $pen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
    $points = $pulse | ForEach-Object { New-Object System.Drawing.PointF ($offset + $_[0] * $scale), ($offset + $_[1] * $scale) }
    $g.DrawLines($pen, [System.Drawing.PointF[]]$points)
    $g.Dispose()
    return $bmp
}

function Save-Ico([string]$file, [int[]]$sizes) {
    $pngs = foreach ($size in $sizes) {
        $bmp = New-Bitmap $size
        $ms = New-Object System.IO.MemoryStream
        $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose()
        ,@($size, $ms.ToArray())
    }
    $fs = [System.IO.File]::Create($file)
    $bw = New-Object System.IO.BinaryWriter $fs
    $bw.Write([UInt16]0); $bw.Write([UInt16]1); $bw.Write([UInt16]$pngs.Count)
    $offset = 6 + 16 * $pngs.Count
    foreach ($p in $pngs) {
        $dim = if ($p[0] -ge 256) { 0 } else { $p[0] }
        $bw.Write([byte]$dim); $bw.Write([byte]$dim); $bw.Write([byte]0); $bw.Write([byte]0)
        $bw.Write([UInt16]1); $bw.Write([UInt16]32); $bw.Write([UInt32]$p[1].Length); $bw.Write([UInt32]$offset)
        $offset += $p[1].Length
    }
    foreach ($p in $pngs) { $bw.Write([byte[]]$p[1]) }
    $bw.Close()
}

Save-Ico (Join-Path $assets "Tapline.ico") @(16, 20, 24, 32, 40, 48, 64, 128, 256)
Copy-Item (Join-Path $assets "Tapline.ico") (Join-Path $repo "obs-plugin\src") -Force
$bmp = New-Bitmap 256
$bmp.Save((Join-Path $assets "Tapline.png"), [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose()
Write-Host "icons written to $assets and obs-plugin\src"
