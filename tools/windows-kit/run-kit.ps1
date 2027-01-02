<#
 Shadowless Windows validation kit runner. Run it from a clean clone, in a normal (non-admin) PowerShell.
 It builds and measures only; it changes no system settings, installs nothing, publishes nothing.
 Output: artifacts\windows-kit\report.md (+ raw logs). Send that folder back.
 Prereqs: Rust stable (MSVC) and, for the app, mpv.lib in LIB (tools\ci\Get-MpvImportLib.ps1 -OutDir DIR creates it).
#>
param([string]$Out = "artifacts\windows-kit", [switch]$SkipUi,
      [string]$ReplayClip,
      # -Ci: hosted GitHub runner mode. Non-interactive, no GPU: builds, runs only checks that make sense there (overlay --selftest), never claims visual results.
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

# 2. The app with the libmpv player: build only
if (-not $SkipUi) { Step "app-build" { cargo build --release --manifest-path apps\shadowless-app\Cargo.toml --features mpv } | Out-Null }

# 3. Win32 overlay skeleton: builds, runs 6 s (HUMAN must watch: a translucent dark rectangle at (40,40), click-through, over a borderless-fullscreen game or video)
Step "overlay-win-build" { cargo build --manifest-path apps\overlay-win\Cargo.toml } | Out-Null
if ($Ci) { Step "overlay-win-selftest" { & "apps\overlay-win\target\debug\shadowless-overlay.exe" --selftest } | Out-Null } else {
Write-Host "overlay-win: starting for 6 s - confirm by eye (rectangle visible? clicks pass through? over fullscreen?) and write it in the report."
$p = Start-Process "apps\overlay-win\target\debug\shadowless-overlay.exe" -PassThru -ErrorAction SilentlyContinue
if ($p) { Start-Sleep 6; if (-not $p.HasExited) { $p | Stop-Process } }
}

# 4. In the full app, run Instant Clip for 10 s while moving a window on the
# selected display. Save a replay, then pass the resulting file as -ReplayClip.
if (-not $Ci -and $ReplayClip) {
    Step "replay-clip-verification" { python (Join-Path $PSScriptRoot "verify-clip.py") $ReplayClip } | Out-Null
}

$rows | ConvertTo-Json | Set-Content (Join-Path $Out "results.json")
$md = "# Windows kit report`n`n" + (Get-Content (Join-Path $Out "env.txt") -Raw) + "`n| step | pass | s | note |`n|---|---|---|---|`n" +
      (($rows | ForEach-Object { "| $($_.step) | $($_.pass) | $($_.seconds) | $($_.note) |" }) -join "`n") +
      "`n`nHuman observations (overlay, GL errors, hwdec):`n- `n"
Set-Content (Join-Path $Out "report.md") $md
Write-Host "Done. Send back $Out"
