# Builds the Windows Portable ZIP and Setup of the version in version.env, with no manual steps.
# Needs PowerShell 7, Rust, the Visual C++ build tools, Python 3.11 and Inno Setup 7.1 or newer.
# FFmpeg and libmpv are downloaded at their pinned versions and checked by SHA-256.
[CmdletBinding()]
param(
    [string]$OutputDirectory,
    [string]$InnoSetupCompiler
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if (-not $IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'Build-Release.ps1 requires PowerShell 7 on Windows x64.'
}

function Invoke-Checked([string]$Command, [string[]]$Arguments) {
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Command failed (exit $LASTEXITCODE)." }
}

$target = 'x86_64-pc-windows-msvc'
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
$version = (Get-Content -LiteralPath (Join-Path $root 'version.env')) -match '^SHADOWLESS_VERSION=' -replace '^[^=]+='
if ("$version" -notmatch '^\d+\.\d+\.\d+$') { throw 'version.env has no valid SHADOWLESS_VERSION.' }
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $root "artifacts/release/$version/windows" }
$output = [IO.Path]::GetFullPath($OutputDirectory)
if (-not $output.StartsWith($root + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Release output must stay inside the checkout: $output"
}
if (Test-Path -LiteralPath $output) {
    throw "Output directory already exists: $output. Choose a fresh directory with -OutputDirectory."
}

$iscc = @(
    $InnoSetupCompiler
    (Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
    "$env:ProgramFiles/Inno Setup 7/ISCC.exe"
    "$env:LOCALAPPDATA/Programs/Inno Setup 7/ISCC.exe"
) | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
if (-not $iscc -or ($InnoSetupCompiler -and $iscc -ne $InnoSetupCompiler)) {
    throw 'Inno Setup 7.1 or newer (ISCC.exe) is required. Pass -InnoSetupCompiler if needed.'
}
$iscc = (Get-Item -LiteralPath $iscc).FullName

$scratch = Join-Path $root "runtime/release-$([guid]::NewGuid().ToString('N'))"
$stage = Join-Path $output 'stage'
$saved = @{}
foreach ($name in 'LIB', 'RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS') { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }

Push-Location $root
try {
    New-Item -ItemType Directory -Path $scratch, $stage | Out-Null
    & ./tools/AcquireFfmpegRuntime.ps1 -Destination "$scratch/ffmpeg" -Flavor Shared
    & ./tools/AcquireMpvRuntime.ps1 -Destination "$scratch/mpv"
    & ./tools/ci/Get-MpvImportLib.ps1 -Dll "$scratch/mpv/libmpv-2.dll" -OutDir "$scratch/mpv-import"

    # Source paths end up in panic messages: keep this PC's folders out of the package.
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $sysroot = Invoke-Checked rustc @('--print', 'sysroot')
    $flags = @("--remap-path-prefix=$root=shadowless", "--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$sysroot=rust")
    $env:RUSTFLAGS = $null
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
    $env:LIB = "$scratch/mpv-import;$env:LIB"
    $build = @('build', '--locked', '--release', '--target', $target)
    Invoke-Checked cargo ($build + @('--manifest-path', 'apps/shadowless-app/Cargo.toml', '--target-dir', 'apps/shadowless-app/target',
        '--features', 'mpv,shadowless-core-proto/production'))
    Invoke-Checked cargo ($build + @('--target-dir', 'target', '-p', 'shadowless-core-proto',
        '--features', 'production,public-updates', '--bin', 'shadowless-core'))
    Invoke-Checked cargo ($build + @('--manifest-path', 'apps/overlay-win/Cargo.toml', '--target-dir', 'apps/overlay-win/target',
        '--bin', 'shadowless-overlay'))
    # The launcher must run, and explain itself, even on a PC without the VC++ runtime.
    $env:CARGO_ENCODED_RUSTFLAGS = ($flags + @('-C', 'target-feature=+crt-static')) -join [char]31
    Invoke-Checked cargo ($build + @('--target-dir', 'target/launch-static', '-p', 'shadowless-core-proto',
        '--features', 'production', '--bin', 'shadowless-launch'))

    Invoke-Checked python @('-I', "$PSScriptRoot/stage_package.py", '--src', $root, '--stage', $stage, '--out-dir', $output,
        '--ffmpeg', "$scratch/ffmpeg", '--mpv', "$scratch/mpv",
        '--toolchain', "rust=$(Invoke-Checked rustc @('--version'))",
        '--toolchain', "inno_setup=$(& $iscc --version)")
    $portable = Join-Path $output "Shadowless-$version-Portable-win-x64.zip"
    Invoke-Checked python @('-I', "$PSScriptRoot/check_package.py", $stage)
    Invoke-Checked python @('-I', "$PSScriptRoot/check_package.py", $portable)

    Invoke-Checked $iscc @('/Qp', "/DAppVersion=$version", "/DSourceDir=$stage", "/DOutputDir=$output", 'installer/Shadowless.iss')
    $setup = Join-Path $output "Shadowless-$version-Setup-win-x64.exe"
    $assets = foreach ($asset in Get-Item -LiteralPath $setup, $portable) {
        # The updater refuses larger downloads.
        if ($asset.Length -le 0 -or $asset.Length -gt 512MB) { throw "Unexpected size: $($asset.Name) ($($asset.Length) bytes)." }
        "$((Get-FileHash -LiteralPath $asset.FullName -Algorithm SHA256).Hash.ToLowerInvariant())  $($asset.Name)"
    }
    $assets | Set-Content -LiteralPath "$output/SHA256SUMS.txt" -Encoding ascii
    Write-Host "Windows package ready in $output"
}
finally {
    Pop-Location
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
    if (Test-Path -LiteralPath $scratch -PathType Container) { Remove-Item -LiteralPath $scratch -Recurse -Force }
}
