<#
 Shadowless 0.4.0 Windows validation kit runner. DRAFT: written on Linux, NEVER executed (no Windows host, no pwsh here).
 Expect to debug it on first run. Run from a clean clone of dev/0.4.0-unified, in a normal (non-admin) PowerShell.
 It builds and measures only; it changes no system settings, installs nothing, publishes nothing.
 Output: artifacts\windows-kit\report.md (+ raw logs). Send that folder back.
 Prereqs (check, do not auto-install): Rust stable (MSVC), a libmpv dev package providing mpv.lib + mpv-2.dll
 (tools\AcquireMpvRuntime.ps1 pins the DLL; set $env:MPV_LIB_DIR to the folder holding mpv.lib).
#>
param([string]$Out = "artifacts\windows-kit", [int]$ScrollSeconds = 8, [switch]$SkipUi,
      # -Ci: hosted GitHub runner mode. Non-interactive, no GPU: builds, runs only checks that make sense there (overlay --selftest), never the GL benchmark, never claims visual results.
      [switch]$Ci)
$ErrorActionPreference = "Continue"
New-Item -ItemType Directory -Force $Out | Out-Null
$rows = New-Object System.Collections.Generic.List[object]
function Step($name, [scriptblock]$body) {
    $log = Join-Path $Out (($name -replace '[^A-Za-z0-9]+','-') + ".log")
    $sw = [Diagnostics.Stopwatch]::StartNew(); $ok = $false; $note = ""
    try { $o = & $body 2>&1 | Tee-Object -FilePath $log; $ok = ($LASTEXITCODE -eq 0 -or $null -eq $LASTEXITCODE); $global:lastOut = $o } catch { $note = $_.Exception.Message }
    $rows.Add([pscustomobject]@{ step = $name; pass = $ok; seconds = [math]::Round($sw.Elapsed.TotalSeconds,1); log = $log; note = $note })
    Write-Host ("[{0}] {1}" -f ($(if ($ok) {"PASS"} else {"FAIL"}), $name))
    return $ok
}

# 0. environment (informational)
$gpu = Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) driver $($_.DriverVersion)" }
$os = (Get-CimInstance Win32_OperatingSystem); $scale = (Get-ItemProperty "HKCU:\Control Panel\Desktop\WindowMetrics" -ErrorAction SilentlyContinue).AppliedDPI
"OS: $($os.Caption) build $($os.BuildNumber)`nGPU: $($gpu -join '; ')`nAppliedDPI: $scale`nRust: $(rustc --version)`nHead: $(git rev-parse --short HEAD)" | Tee-Object (Join-Path $Out "env.txt")

# 1. Core crates (std-only)
if (-not $Ci) { Step "core-crates-tests" { cargo test --manifest-path Cargo.toml } | Out-Null }

# 2. Slint prototype: build, then library scroll benchmark at 1000 synthetic clips (frame-time percentiles are the result; BENCH rss/cpu are zeros on Windows)
if ($Ci) { Write-Host "-Ci: UI scroll benchmark skipped (needs a real OpenGL 3.3 GPU/driver); build only." }
if (-not $SkipUi) {
    $built = Step "ui-slint-build" { cargo build --release --manifest-path prototypes\ui-slint\Cargo.toml }
    if ($built) {
        $exe = "prototypes\ui-slint\target\release\ui-slint.exe"
        if ($env:MPV_LIB_DIR) { Copy-Item (Join-Path $env:MPV_LIB_DIR "*.dll") (Split-Path $exe) -ErrorAction SilentlyContinue }
        foreach ($n in $(if ($Ci) { @() } else { 100,1000,3000 })) {
            Step "ui-slint-scroll-$n" {
                $env:SHADOWLESS_NO_OVERLAY = "1"; $env:SHADOWLESS_SYNTH = "$n"; $env:SHADOWLESS_SCROLL = "$ScrollSeconds"
                & $exe . --bench 1 2>&1 | Select-String "SCROLLBENCH|GL error|panicked"
            } | Out-Null
        }
    }
}

# 3. Win32 overlay skeleton: builds, runs 6 s (HUMAN must watch: a translucent dark rectangle at (40,40), click-through, over a borderless-fullscreen game or video)
Step "overlay-win-build" { cargo build --manifest-path apps\overlay-win\Cargo.toml } | Out-Null
if ($Ci) { Step "overlay-win-selftest" { & "apps\overlay-win\target\debug\overlay-win.exe" --selftest } | Out-Null } else {
Write-Host "overlay-win: starting for 6 s - confirm by eye (rectangle visible? clicks pass through? over fullscreen?) and write it in the report."
$p = Start-Process "apps\overlay-win\target\debug\overlay-win.exe" -PassThru -ErrorAction SilentlyContinue
if ($p) { Start-Sleep 6; if (-not $p.HasExited) { $p | Stop-Process } }
}

# 4. Not automated here (need the full app/game): see WINDOWS_KIT.md steps 4-5
$rows | ConvertTo-Json | Set-Content (Join-Path $Out "results.json")
$md = "# Windows kit report`n`n" + (Get-Content (Join-Path $Out "env.txt") -Raw) + "`n| step | pass | s | note |`n|---|---|---|---|`n" +
      (($rows | ForEach-Object { "| $($_.step) | $($_.pass) | $($_.seconds) | $($_.note) |" }) -join "`n") +
      "`n`nHuman observations (overlay, GL errors, hwdec):`n- `n"
Set-Content (Join-Path $Out "report.md") $md
Write-Host "Done. Send back $Out"
