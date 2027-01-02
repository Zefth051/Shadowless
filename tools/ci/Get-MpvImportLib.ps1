<#
 Creates the MSVC import library `mpv.lib` that `libmpv2-sys` links with, from the pinned libmpv-2.dll.
 Without -Dll it first gets the DLL through tools/AcquireMpvRuntime.ps1, which owns the pin.
 On GitHub Actions the output directory is added to LIB for the next steps.
#>
[CmdletBinding()] param([string]$OutDir = (Join-Path $env:RUNNER_TEMP "mpv-dev"), [string]$Dll)
$ErrorActionPreference = "Stop"
if (-not $Dll) {
    $runtime = Join-Path $PSScriptRoot "../../runtime/mpv"
    & (Join-Path $PSScriptRoot "../AcquireMpvRuntime.ps1") -Destination $runtime
    $Dll = Join-Path $runtime "libmpv-2.dll"
}
$Dll = (Resolve-Path -LiteralPath $Dll).Path
New-Item -ItemType Directory -Force $OutDir | Out-Null
# dumpbin and lib run without a developer prompt.
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) { throw "The Visual C++ build tools are required." }
$bin = Get-ChildItem (Join-Path $vs "VC\Tools\MSVC") | Sort-Object Name -Descending | Select-Object -First 1 | ForEach-Object { Join-Path $_.FullName "bin\Hostx64\x64" }
$exports = & (Join-Path $bin "dumpbin.exe") /nologo /exports $Dll
$names = $exports | ForEach-Object { if ($_ -match '^\s+\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]{8}\s+(\S+)') { $Matches[1] } } | Where-Object { $_ }
if (@($names | Where-Object { $_ -eq 'mpv_render_context_create' }).Count -ne 1) { throw "mpv render API not exported by $Dll" }
$def = Join-Path $OutDir "mpv.def"; @("LIBRARY libmpv-2.dll", "EXPORTS") + $names | Set-Content $def -Encoding ASCII
& (Join-Path $bin "lib.exe") /nologo "/def:$def" /machine:x64 "/out:$(Join-Path $OutDir 'mpv.lib')"
if ($LASTEXITCODE -ne 0) { throw "lib.exe failed" }
if ($env:GITHUB_ENV) {
    "LIB=$OutDir;$env:LIB" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
    "MPV_DLL_DIR=$(Split-Path -Parent $Dll)" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
}
Write-Host "mpv.lib created with $($names.Count) exports."
