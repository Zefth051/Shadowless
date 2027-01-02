# Draws Setup's pictures at every size Inno Setup 7 asks for (100% to 250% DPI), so none is stretched.
# The logo has the geometry of apps/shadowless-app/src/tray_icons.rs. Run it again after changing the logo.
param([string]$OutputDirectory = (Join-Path $PSScriptRoot '../../../installer/images'))
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$OutputDirectory = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null

function Get-Color([string]$Hex, [int]$Alpha = 255) {
    [Drawing.Color]::FromArgb($Alpha, [Drawing.ColorTranslator]::FromHtml($Hex))
}

function Add-Circle($Graphics, $Color, [single]$X, [single]$Y, [single]$Radius) {
    $brush = [Drawing.SolidBrush]::new($Color)
    $Graphics.FillEllipse($brush, $X - $Radius, $Y - $Radius, 2 * $Radius, 2 * $Radius)
    $brush.Dispose()
}

# $Radius is the logo's half size; every other length is a fraction of it, as in tray_icons.rs.
function Add-Logo($Graphics, [single]$X, [single]$Y, [single]$Radius) {
    Add-Circle $Graphics (Get-Color '#344047') $X $Y ($Radius * 0.95)
    Add-Circle $Graphics (Get-Color '#11171a') $X $Y ($Radius * 0.865)
    $ring = $Radius * 0.59
    $box = [Drawing.RectangleF]::new($X - $ring, $Y - $ring, 2 * $ring, 2 * $ring)
    $track = [Drawing.Pen]::new((Get-Color '#58666e' 97), $Radius * 0.136)
    $Graphics.DrawEllipse($track, $box)
    $arc = [Drawing.Pen]::new((Get-Color '#b69af7'), $Radius * 0.176)
    $arc.StartCap = $arc.EndCap = 'Round'
    # The logo counts degrees from 12 o'clock, GDI+ from 3 o'clock.
    $Graphics.DrawArc($arc, $box, 302.7 - 90, 163.2)
    $Graphics.DrawArc($arc, $box, 151.4 - 90, 105.9)
    Add-Circle $Graphics (Get-Color '#b69af7') $X $Y ($Radius * 0.2)
    $track.Dispose(); $arc.Dispose()
}

function New-Picture([int]$Width, [int]$Height, [string]$Name, [scriptblock]$Draw) {
    $bitmap = [Drawing.Bitmap]::new($Width, $Height, [Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    $graphics.SmoothingMode = 'AntiAlias'
    $graphics.PixelOffsetMode = 'HighQuality'
    $graphics.TextRenderingHint = 'AntiAliasGridFit'
    & $Draw $graphics $Width $Height
    $graphics.Dispose()
    $bitmap.Save((Join-Path $OutputDirectory $Name), [Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()
}

$panel = {
    param($g, $w, $h)
    $area = [Drawing.Rectangle]::new(0, 0, $w, $h)
    $back = [Drawing.Drawing2D.LinearGradientBrush]::new($area, (Get-Color '#1a2227'), (Get-Color '#0b0f11'), 90)
    $g.FillRectangle($back, $area)
    $x = $w / 2; $y = $h * 0.4; $radius = $w * 0.29
    $glowPath = [Drawing.Drawing2D.GraphicsPath]::new()
    $reach = $w * 0.72
    $glowPath.AddEllipse([single]($x - $reach), [single]($y - $reach), [single](2 * $reach), [single](2 * $reach))
    $glow = [Drawing.Drawing2D.PathGradientBrush]::new($glowPath)
    $glow.CenterColor = Get-Color '#b69af7' 54
    $glow.SurroundColors = @((Get-Color '#b69af7' 0))
    $g.FillPath($glow, $glowPath)
    Add-Logo $g $x $y $radius
    $font = [Drawing.Font]::new('Segoe UI Semibold', [single]($w * 0.118), [Drawing.FontStyle]::Regular, [Drawing.GraphicsUnit]::Pixel)
    $format = [Drawing.StringFormat]::new()
    $format.Alignment = 'Center'
    $white = [Drawing.SolidBrush]::new((Get-Color '#f2f5f7'))
    $g.DrawString('Shadowless', $font, $white, [single]$x, [single]($y + $radius * 1.28), $format)
    foreach ($item in $back, $glow, $glowPath, $font, $format, $white) { $item.Dispose() }
}
$logo = { param($g, $w, $h) Add-Logo $g ($w / 2) ($h / 2) ($w / 2) }

foreach ($size in @((202, 386), (269, 515), (336, 643), (403, 772), (430, 824), (498, 953), (534, 1022))) {
    New-Picture $size[0] $size[1] "wizard-$($size[0]).png" $panel
}
foreach ($size in 58, 77, 97, 116, 124, 143, 159) { New-Picture $size $size "wizard-small-$size.png" $logo }
