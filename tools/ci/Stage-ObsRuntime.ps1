<# CI helper: acquires the pinned OBS runtime (tools/AcquireObsRuntime.ps1, SHA-256 verified there), stages bin + 64-bit plugins with the app-local VC++ runtime
   into $RUNNER_TEMP/obs-stage and exports SHADOWLESS_OBS_RUNTIME for later steps. Nothing from it is uploaded. #>
$ErrorActionPreference = "Stop"
$root = (Get-Location).Path
& (Join-Path $root "tools/AcquireObsRuntime.ps1")
Set-Location $root
$stage = Join-Path $env:RUNNER_TEMP "obs-stage"; New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item (Join-Path $root 'runtime/obs/bin/*') $stage -Recurse -Force
Copy-Item (Join-Path $root 'runtime/obs/obs-plugins/64bit/*') $stage -Recurse -Force -ErrorAction SilentlyContinue
& (Join-Path $root "tools/AddVcRuntime.ps1") -RuntimeDirectory $stage
if (-not (Test-Path (Join-Path $stage "obs.dll"))) { throw "obs.dll missing from staged runtime $stage" }
"SHADOWLESS_OBS_RUNTIME=$stage" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
Write-Host "OBS runtime staged at $stage"
