<#
 CI helper (DRAFT, never run before the first GitHub run): fetch the mpv dev archive pinned in tools/AcquireMpvRuntime.ps1 (single source of
 truth: URL + SHA-256 are parsed from that file), verify it, and create an MSVC import library `mpv.lib` for libmpv-2.dll so
 `libmpv2-sys` (links `mpv`) can link. Output dir is added to LIB via GITHUB_ENV. The DLL/lib stay inside the runner: never uploaded as artifacts.
#>
[CmdletBinding()] param([string]$OutDir = (Join-Path $env:RUNNER_TEMP "mpv-dev"))
$ErrorActionPreference = "Stop"; $ProgressPreference = "SilentlyContinue"
$pin = Get-Content (Join-Path $PSScriptRoot "..\AcquireMpvRuntime.ps1") -Raw
$name = [regex]::Match($pin, '\$archiveName\s*=\s*"([^"]+)"').Groups[1].Value
$tag = [regex]::Match($pin, '\$releaseTag\s*=\s*"([^"]+)"').Groups[1].Value
$sha = [regex]::Match($pin, '\$expectedArchiveSha256\s*=\s*"([0-9a-fA-F]{64})"').Groups[1].Value
if (-not ($name -and $tag -and $sha)) { throw "Could not read the mpv pin from tools/AcquireMpvRuntime.ps1" }
$archive = Join-Path $env:RUNNER_TEMP $name
Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/$tag/$name" -OutFile $archive
if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $sha.ToUpper()) { throw "mpv archive SHA-256 mismatch" }
New-Item -ItemType Directory -Force $OutDir | Out-Null
& 7z x -y "-o$OutDir" $archive | Out-Null
$dll = Get-ChildItem $OutDir -Filter libmpv-2.dll -Recurse | Select-Object -First 1
if (-not $dll) { throw "libmpv-2.dll not found in archive" }
# VC tools without activating a dev prompt: dumpbin/lib run standalone from the MSVC bin dir.
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$bin = Get-ChildItem (Join-Path $vs "VC\Tools\MSVC") | Sort-Object Name -Descending | Select-Object -First 1 | ForEach-Object { Join-Path $_.FullName "bin\Hostx64\x64" }
$exports = & (Join-Path $bin "dumpbin.exe") /nologo /exports $dll.FullName
$names = $exports | ForEach-Object { if ($_ -match '^\s+\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]{8}\s+(\S+)') { $Matches[1] } } | Where-Object { $_ }
if (($names | Where-Object { $_ -eq 'mpv_render_context_create' }).Count -ne 1) { throw "mpv render API not exported by $($dll.Name)" }
$def = Join-Path $OutDir "mpv.def"; @("LIBRARY libmpv-2.dll", "EXPORTS") + $names | Set-Content $def -Encoding ASCII
& (Join-Path $bin "lib.exe") /nologo "/def:$def" /machine:x64 "/out:$(Join-Path $OutDir 'mpv.lib')"
if ($LASTEXITCODE -ne 0) { throw "lib.exe failed" }
"LIB=$OutDir;$env:LIB" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
"MPV_DLL_DIR=$($dll.DirectoryName)" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
Write-Host "mpv.lib created with $($names.Count) exports from $($dll.Name) (archive $name, SHA-256 verified)."
