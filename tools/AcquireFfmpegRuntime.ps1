[CmdletBinding()]
param(
    [string]$Destination = "",

    [ValidateSet("Shared", "Static")]
    [string]$Flavor = "Shared"
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
# Single source of truth: tools/deps/ffmpeg.lock.json (exact version, builder tag, SHA-256, licence notes).
$lock = Get-Content -LiteralPath (Join-Path $PSScriptRoot "deps/ffmpeg.lock.json") -Raw | ConvertFrom-Json
$version = $lock.version
$releaseTag = $lock.builder.release_tag
$isStatic = $Flavor -eq "Static"
$entry = if ($isStatic) { $lock.archives.static } else { $lock.archives.shared }
$archiveName = $entry.name
$expectedArchiveSha256 = $entry.sha256
# Download location: the pinned builder release, unless overridden (internal mirror, local pre-seeded file server). Any source must match the SHA-256.
$url = if ($env:SHADOWLESS_FFMPEG_URL) { $env:SHADOWLESS_FFMPEG_URL }
else { "$($lock.builder.repository)/releases/download/$releaseTag/$archiveName" }
# Cache: a pre-seeded copy of the archive in SHADOWLESS_DEP_CACHE (default: %TEMP%) is used if its SHA-256 matches; nothing is downloaded then.
$cacheDir = if ($env:SHADOWLESS_DEP_CACHE) { $env:SHADOWLESS_DEP_CACHE } else { $env:TEMP }
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))
$allowedRuntimeRoot = [IO.Path]::GetFullPath((Join-Path $repoRoot "runtime"))

function Get-Sha256Hex([string]$Path) {
    $algorithm = [Security.Cryptography.SHA256]::Create()
    $stream = $null
    try {
        $stream = [IO.File]::OpenRead($Path)
        return ([BitConverter]::ToString(
            $algorithm.ComputeHash($stream))).Replace("-", "")
    }
    finally {
        if ($null -ne $stream) {
            $stream.Dispose()
        }
        $algorithm.Dispose()
    }
}

if (-not $Destination) {
    $runtimeName = if ($isStatic) { "ffmpeg-static" } else { "ffmpeg" }
    $Destination = Join-Path $allowedRuntimeRoot $runtimeName
}

$Destination = [IO.Path]::GetFullPath($Destination)
$allowedPrefix = $allowedRuntimeRoot.TrimEnd(
    [IO.Path]::DirectorySeparatorChar,
    [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
if (-not $Destination.StartsWith(
        $allowedPrefix,
        [StringComparison]::OrdinalIgnoreCase)) {
    throw "FFmpeg runtime destination must stay under $allowedRuntimeRoot"
}

$null = New-Item -ItemType Directory -Force -Path $cacheDir
$archive = Join-Path $cacheDir $archiveName
$extract = Join-Path $env:TEMP "Shadowless-FFmpeg-$PID-$([Guid]::NewGuid().ToString('N'))"
try {
    if (Test-Path -LiteralPath $archive) {
        $existingHash = Get-Sha256Hex $archive
        if (-not $existingHash.Equals(
                $expectedArchiveSha256,
                [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $archive -Force
        }
    }
    if (-not (Test-Path -LiteralPath $archive)) {
        Write-Host "Downloading FFmpeg $version runtime..."
        try { Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive }
        catch {
            if (Test-Path -LiteralPath $archive) { Remove-Item -LiteralPath $archive -Force }
            throw ("FFmpeg $version ($archiveName) is not available at $url ($($_.Exception.Message)). " +
                "The builder prunes old release tags. Fix: place the exact file (SHA-256 $expectedArchiveSha256) in '$cacheDir' " +
                "or point SHADOWLESS_FFMPEG_URL at a copy you control. Do not substitute another build without updating tools/deps/ffmpeg.lock.json.")
        }
    }
    $actualHash = Get-Sha256Hex $archive
    if (-not $actualHash.Equals(
            $expectedArchiveSha256,
            [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $archive -Force
        throw "FFmpeg archive SHA-256 mismatch. Expected $expectedArchiveSha256; found $actualHash."
    }

    # Expand-Archive fails on some Windows PowerShell 5.1 runners (missing
    # ZipFile.ExtractToDirectory overload); extract with .NET directly and
    # reject entries that would escape the destination.
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $null = New-Item -ItemType Directory -Force -Path $extract
    $extractRoot = [IO.Path]::GetFullPath($extract).TrimEnd('\') + '\'
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        if ($zip.Entries.Count -eq 0) { throw "FFmpeg archive is empty." }
        foreach ($entry in $zip.Entries) {
            $target = [IO.Path]::GetFullPath((Join-Path $extract $entry.FullName))
            if (-not $target.StartsWith($extractRoot, [StringComparison]::OrdinalIgnoreCase)) {
                throw "FFmpeg archive entry escapes destination: $($entry.FullName)"
            }
            if ($entry.FullName.EndsWith('/')) {
                $null = New-Item -ItemType Directory -Force -Path $target
                continue
            }
            $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target)
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $target, $true)
        }
    } finally { $zip.Dispose() }
    $ffmpeg = Get-ChildItem -LiteralPath $extract -Filter ffmpeg.exe -Recurse |
        Select-Object -First 1
    if (-not $ffmpeg) {
        throw "ffmpeg.exe not found in FFmpeg archive."
    }
    $binRoot = $ffmpeg.Directory.FullName
    if (-not (Test-Path -LiteralPath (Join-Path $binRoot "ffprobe.exe"))) {
        throw "ffprobe.exe not found in FFmpeg archive."
    }
    if (Test-Path -LiteralPath $Destination) {
        Remove-Item -LiteralPath $Destination -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    Copy-Item -LiteralPath (Join-Path $binRoot "ffmpeg.exe") -Destination $Destination
    Copy-Item -LiteralPath (Join-Path $binRoot "ffprobe.exe") -Destination $Destination
    Copy-Item -LiteralPath (Join-Path $ffmpeg.Directory.Parent.FullName "LICENSE.txt") `
        -Destination (Join-Path $Destination "LICENSE.FFmpeg.txt")
    Get-ChildItem -LiteralPath $binRoot -File -Filter *.dll |
        Copy-Item -Destination $Destination

    Set-Content -LiteralPath (Join-Path $Destination "VERSION") `
        -Value $version -Encoding UTF8
    Set-Content -LiteralPath (Join-Path $Destination "FLAVOR") `
        -Value $Flavor.ToLowerInvariant() -Encoding ascii
    Set-Content -LiteralPath (Join-Path $Destination "SOURCE_URL") `
        -Value $url -Encoding UTF8
    Set-Content -LiteralPath (Join-Path $Destination "SOURCE_SHA256") `
        -Value $expectedArchiveSha256 -Encoding ascii
}
finally {
    if (Test-Path -LiteralPath $extract) {
        $tempRoot = [IO.Path]::GetFullPath($env:TEMP).TrimEnd(
            [IO.Path]::DirectorySeparatorChar,
            [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
        $resolvedExtract = [IO.Path]::GetFullPath($extract)
        if ($resolvedExtract.StartsWith(
                $tempRoot,
                [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $resolvedExtract -Recurse -Force
        }
    }
}

Write-Host "FFmpeg runtime $version ($Flavor) ready: $Destination"
