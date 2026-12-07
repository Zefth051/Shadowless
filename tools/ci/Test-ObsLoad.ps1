<#
 CI helper (DRAFT): fetches the pinned OBS runtime (tools/AcquireObsRuntime.ps1: 32.2.2, SHA-256 verified there) and checks, in increasing order:
   L1 imports resolve (tools/check_runtime_dependencies.py, with the app-local VC++ runtime as in ci.yml)   -> "dependencies present"
   L2 obs.dll loads into a process (LoadLibraryEx with its own directory)                                    -> "library loads"
   L3 obs_get_version_string() == 32.2.2 through P/Invoke                                                    -> "library answers"
   L4 EXPERIMENTAL obs_startup + obs_reset_video (D3D11 on the runner's software adapter): reported, never fails the job.
 None of these is a capture test. The runner has no physical GPU/encoder; L4 may legitimately fail there.
#>
$ErrorActionPreference = "Stop"
$root = (Get-Location).Path   # the acquire script may change the working directory: use absolute paths from here on
& (Join-Path $root "tools/AcquireObsRuntime.ps1")
Set-Location $root
$bin = (Resolve-Path (Join-Path $root 'runtime/obs/bin/64bit') -ErrorAction SilentlyContinue)
if (-not $bin) { $bin = (Resolve-Path (Join-Path $root 'runtime/obs/bin')) }
$obs = Join-Path $bin "obs.dll"; if (-not (Test-Path $obs)) { throw "obs.dll not found under runtime/obs" }
$stage = Join-Path $env:RUNNER_TEMP "obs-stage"; New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item (Join-Path $root 'runtime/obs/bin/*') $stage -Recurse -Force; Copy-Item (Join-Path $root 'runtime/obs/obs-plugins/64bit/*') $stage -Recurse -Force -ErrorAction SilentlyContinue
& (Join-Path $root "tools/AddVcRuntime.ps1") -RuntimeDirectory $stage
python -m pip install --quiet pefile==2024.8.26
python (Join-Path $root "tools/check_runtime_dependencies.py") $stage; if ($LASTEXITCODE -ne 0) { throw "L1 failed: unresolved imports" }
Write-Host "L1 ok: dependencies present"
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class ObsProbe {
  [DllImport("kernel32", SetLastError=true, CharSet=CharSet.Unicode)] public static extern IntPtr LoadLibraryExW(string f, IntPtr h, uint flags);
  [DllImport("kernel32", SetLastError=true)] public static extern IntPtr GetProcAddress(IntPtr m, string n);
  [DllImport("kernel32", SetLastError=true, CharSet=CharSet.Unicode)] public static extern bool SetDllDirectoryW(string d);
  [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate IntPtr VerFn();
  [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate bool StartFn(string locale, string cfg, IntPtr store);
}
"@
[ObsProbe]::SetDllDirectoryW($stage) | Out-Null
$h = [ObsProbe]::LoadLibraryExW((Join-Path $stage "obs.dll"), [IntPtr]::Zero, 0x00001100)   # LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | DEFAULT_DIRS
if ($h -eq [IntPtr]::Zero) { throw "L2 failed: LoadLibrary obs.dll, Win32 error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
Write-Host "L2 ok: obs.dll loads"
$p = [ObsProbe]::GetProcAddress($h, "obs_get_version_string"); if ($p -eq [IntPtr]::Zero) { throw "L3 failed: obs_get_version_string missing" }
$vf = [Runtime.InteropServices.Marshal]::GetDelegateForFunctionPointer($p, [ObsProbe+VerFn])
$ver = [Runtime.InteropServices.Marshal]::PtrToStringAnsi($vf.Invoke())
if ($ver -notlike "32.2.2*") { throw "L3 failed: libobs reports '$ver', expected 32.2.2" }
Write-Host "L3 ok: libobs reports $ver"
try {
    $s = [Runtime.InteropServices.Marshal]::GetDelegateForFunctionPointer([ObsProbe]::GetProcAddress($h, "obs_startup"), [ObsProbe+StartFn])
    $started = $s.Invoke("en-US", $null, [IntPtr]::Zero)
    Write-Host "L4 EXPERIMENTAL: obs_startup returned $started (video reset on a software adapter is not attempted yet)"
} catch { Write-Host "L4 EXPERIMENTAL: $($_.Exception.Message)" }
"### libobs probe`n- L1 dependencies present`n- L2 obs.dll loads`n- L3 libobs reports $ver`n- L4 experimental, see log (not a capture test)" | Out-File -Append -Encoding utf8 $env:GITHUB_STEP_SUMMARY
