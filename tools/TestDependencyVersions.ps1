[CmdletBinding()]
param()

$ErrorActionPreference = "Stop"
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))

function Read-RepoText([string]$relativePath) {
    return [IO.File]::ReadAllText((Join-Path $repoRoot $relativePath))
}

function Require([string]$text, [string]$pattern, [string]$message) {
    if ($text -notmatch $pattern) {
        throw $message
    }
}

function Reject([string]$text, [string]$pattern, [string]$message) {
    if ($text -match $pattern) {
        throw $message
    }
}

$globalJson = Read-RepoText "global.json"
$project = Read-RepoText "src\Shadowless\Shadowless.csproj"
$lockFile = Read-RepoText "src\Shadowless\packages.lock.json"
$runtimeAcquisition = Read-RepoText "tools\AcquireObsRuntime.ps1"
$sdkAcquisition = Read-RepoText "tools\AcquireObsPluginSdk.ps1"
$mpvAcquisition = Read-RepoText "tools\AcquireMpvRuntime.ps1"
$ffmpegAcquisition = Read-RepoText "tools\AcquireFfmpegRuntime.ps1"
$engine = Read-RepoText "src\Shadowless\ObsReplayEngine.cs"
$releaseWorkflow = Read-RepoText ".github\workflows\release.yml"
$releaseScript = Read-RepoText "tools\BuildRelease.ps1"

Require $globalJson '"version"\s*:\s*"10\.0\.401"' `
    ".NET SDK must stay on the validated 10.0.401 feature band."
Require $project '<TargetFramework>net10\.0-windows10\.0\.22621\.0</TargetFramework>' `
    "Shadowless must target .NET 10 WPF."
Require $project 'H\.NotifyIcon\.Wpf" Version="2\.4\.1"' `
    "Shadowless must use H.NotifyIcon.Wpf 2.4.1."
Reject $project 'PackageReference Include="System\.Drawing\.Common"' `
    "System.Drawing.Common is supplied by .NET 10 WindowsDesktop; an explicit reference causes NU1510."
Reject $project 'Endpne\.LibMPV\.Windows' `
    "Shadowless must use the pinned mpv runtime instead of the stale NuGet binary."
Require $project '<MpvRuntimeRoot>[\s\S]*?runtime\\mpv</MpvRuntimeRoot>' `
    "Shadowless must copy libmpv from the pinned runtime directory."
Require $lockFile '"net10\.0-windows10\.0\.22621"' `
    "NuGet lock file must target .NET 10."
Require $lockFile '"H\.NotifyIcon\.Wpf"[\s\S]*?"resolved"\s*:\s*"2\.4\.1"' `
    "NuGet lock file must resolve H.NotifyIcon.Wpf 2.4.1."

foreach ($text in @($runtimeAcquisition, $sdkAcquisition)) {
    Require $text '\$version\s*=\s*"32\.2\.2"' `
        "OBS runtime and SDK acquisition must stay aligned on 32.2.2."
}
Require $runtimeAcquisition `
    '4d6e40e3ab155f56b30de517380566a206d74b63cdf5ad49aa596924768f97e1' `
    "OBS 32.2.2 Windows archive hash is not pinned."
Require $engine 'RequiredObsVersion\s*=\s*"32\.2\.2"' `
    "Runtime OBS version guard must require 32.2.2."
Require $mpvAcquisition '\$version\s*=\s*"git-bcde6b93cc"' `
    "mpv runtime must stay on the SHA-256-pinned 2026-11-11 build."
Require $mpvAcquisition `
    '273c079b11ea5575822f972756f4c9a71149a5c10130353abeb8586738938452' `
    "mpv runtime archive hash is not pinned."
$ffmpegLock = Get-Content -LiteralPath (Join-Path $PSScriptRoot "deps/ffmpeg.lock.json") -Raw | ConvertFrom-Json
Require $ffmpegAcquisition 'deps/ffmpeg\.lock\.json' `
    "FFmpeg acquisition must read its pin from tools/deps/ffmpeg.lock.json."
if ($ffmpegLock.version -ne "n9.1-12-g79619c55e3" -or $ffmpegLock.upstream.commit -notmatch '^[0-9a-f]{40}$') {
    throw "FFmpeg lock must pin the approved 9.1 build to a full upstream commit."
}
foreach ($flavor in @($ffmpegLock.archives.shared, $ffmpegLock.archives.static)) {
    if ($flavor.sha256 -notmatch '^[0-9a-f]{64}$' -or $flavor.name -notlike "*$($ffmpegLock.version)*") {
        throw "FFmpeg lock archive entry is not pinned by exact version and SHA-256: $($flavor.name)"
    }
}
if ($ffmpegLock.builder.release_tag -match 'latest') { throw "FFmpeg lock must never use 'latest'." }
if ($ffmpegLock.licence.configure_has_enable_gpl -or $ffmpegLock.licence.configure_has_enable_nonfree) {
    throw "FFmpeg lock must stay an LGPL build."
}
$ffmpegConf = Get-Content -LiteralPath (Join-Path $PSScriptRoot "deps/$([IO.Path]::GetFileName($ffmpegLock.licence.configuration_file))") -Raw
if ($ffmpegConf -match '--enable-(gpl|nonfree)\b') { throw "Recorded FFmpeg configuration contains GPL/nonfree flags." }

Require $releaseWorkflow 'is-7_1_0/innosetup-7\.1\.0-x64\.exe' `
    "Release workflow must install Inno Setup 7.1.0."
Require $releaseWorkflow `
    '0362a383ed217d4c4239b5933866dd96d3eb2102737da92f80f6057a4b40df2f' `
    "Inno Setup 7.1.0 installer hash is not pinned."
Require $releaseScript '\[Version\]"7\.1\.0"' `
    "Local release builds must reject older Inno Setup compilers."

Write-Host "DEPENDENCY_VERSIONS_TEST PASS"
