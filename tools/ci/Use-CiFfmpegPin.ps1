<#
 CI-only workaround, applied inside the runner's checkout (never committed): the pinned FFmpeg autobuild tag in tools/AcquireFfmpegRuntime.ps1
 is pruned upstream after a few weeks (BtbN autobuild-* releases), which makes every Windows build fail with 404.
 If (and only if) the pinned URL is gone, patch the runner copy to a SUBSTITUTE build whose SHA-256 was computed by us (the acquire script still
 verifies it). The product pin, its THIRD_PARTY notices and the licence review are NOT changed: replacing the pin for real is an owner decision.
#>
$ErrorActionPreference = "Stop"
$f = "tools/AcquireFfmpegRuntime.ps1"; $t = Get-Content $f -Raw
$tag = [regex]::Match($t, '\$releaseTag\s*=\s*"([^"]+)"').Groups[1].Value
$ver = [regex]::Match($t, '\$version\s*=\s*"([^"]+)"').Groups[1].Value
$probe = "https://github.com/BtbN/FFmpeg-Builds/releases/download/$tag/ffmpeg-$ver-win64-lgpl-shared-9.0.zip"
try { Invoke-WebRequest -UseBasicParsing -Method Head -Uri $probe | Out-Null; Write-Host "Pinned FFmpeg archive still available: no substitution."; return } catch { Write-Host "Pinned FFmpeg archive unavailable ($($_.Exception.Message)): using CI substitute." }
$sub = @{
  version = "n9.1-12-g79619c55e3"; tag = "autobuild-2026-12-07-13-42"; branch = "9.1"
  static = "4804a168093f1b10f9cd63317a2be51a4ea93cf38bea17b6ce5df3e2901b4522"; shared = "0a815b30835695c08bdcc280ae288378d636f3d42f1421521ce74df3ce9e0a4c"
}
$t = $t -replace '\$version = "[^"]+"', "`$version = `"$($sub.version)`"" -replace '\$releaseTag = "[^"]+"', "`$releaseTag = `"$($sub.tag)`""
$t = $t -replace 'win64-lgpl-9\.0\.zip', "win64-lgpl-$($sub.branch).zip" -replace 'win64-lgpl-shared-9\.0\.zip', "win64-lgpl-shared-$($sub.branch).zip"
$t = $t -replace '9ccd65428fb0e60a0d574b76145df41f402b754edd2d06c2e24fa506fc1c2b02', $sub.static -replace '4ac2a4a732ee66707ab2a4d7fc135d085e1da691f365cdb2f1b48f8f3816d4d8', $sub.shared
Set-Content $f $t -NoNewline
"::warning::CI uses substitute FFmpeg $($sub.version) because the pinned autobuild was pruned upstream (product pin unchanged)."
