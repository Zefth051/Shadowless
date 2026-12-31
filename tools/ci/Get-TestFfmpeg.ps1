[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Destination,
    [string]$Archive
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# Test-only recovery of the exact FFmpeg build from our immutable public package.
# The original builder's short-lived release URL has been pruned. Never execute or
# extract the packaged application, installer, launcher or engine here.
$url = 'https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-Portable-win-x64.zip'
$expected = '5282a49651cbe132ba79baf6c2e82b3188ae2823b9ae9ab997c26ac2f091b753'
$files = @('ffmpeg.exe', 'ffprobe.exe', 'avcodec-63.dll', 'avdevice-63.dll', 'avfilter-12.dll',
    'avformat-63.dll', 'avutil-61.dll', 'swresample-7.dll', 'swscale-10.dll')
$download = $null
try {
    if (-not $Archive) {
        $download = Join-Path ([IO.Path]::GetTempPath()) "shadowless-test-ffmpeg-$([guid]::NewGuid().ToString('N')).zip"
        Invoke-WebRequest -Uri $url -OutFile $download
        $Archive = $download
    }
    if ((Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant() -ne $expected) {
        throw 'The public package SHA-256 did not match the pinned test fixture.'
    }
    if (Test-Path -LiteralPath $Destination) { throw 'Choose a fresh test FFmpeg directory.' }
    New-Item -ItemType Directory -Path $Destination | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead([IO.Path]::GetFullPath($Archive))
    try {
        foreach ($name in $files) {
            $entries = @($zip.Entries | Where-Object FullName -CEQ "Shadowless-0.1.0/runtime/$name")
            if ($entries.Count -ne 1) { throw "Missing or duplicate FFmpeg fixture: $name" }
            # Only fixed leaf names can become filesystem paths.
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], (Join-Path $Destination $name), $false)
        }
    }
    finally { $zip.Dispose() }
    $version = & (Join-Path $Destination 'ffmpeg.exe') -version
    if ($LASTEXITCODE -ne 0 -or $version[0] -notmatch '^ffmpeg version n9\.1-12-g79619c55e3') {
        throw 'Unexpected test FFmpeg version.'
    }
    Write-Output $version[0]
}
finally {
    if ($download) { Remove-Item -LiteralPath $download -ErrorAction SilentlyContinue }
}
