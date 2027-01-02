# Checks that Setup and the uninstaller close a running Shadowless, without touching a real installation:
# the real script is compiled with another AppId and Run value, without elevation, around stand-in programs.
# Nothing is shown on screen. Needs PowerShell 7, rustc and Inno Setup 7.1 or newer.
[CmdletBinding()]
param([string]$InnoSetupCompiler = "$env:LOCALAPPDATA/Programs/Inno Setup 7/ISCC.exe")

$ErrorActionPreference = 'Stop'
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
$work = Join-Path ([IO.Path]::GetTempPath()) "shadowless-setup-test-$([guid]::NewGuid().ToString('N'))"
$appId = [guid]::NewGuid().ToString().ToUpperInvariant()
$runName = 'ShadowlessSetupTest'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$approvedKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
$install = Join-Path $work 'installed app'
$other = Join-Path $work 'portable'
$programs = 'Shadowless.exe', 'runtime\shadowless-core.exe', 'runtime\shadowless-app.exe', 'runtime\shadowless-overlay.exe'

function Assert([bool]$Condition, [string]$What) {
    if (-not $Condition) { throw "FAILED: $What" }
    Write-Host "ok: $What"
}
function Get-Running([string]$Dir) {
    @(Get-Process -Name Shadowless, 'shadowless-*' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith("$Dir\", [StringComparison]::OrdinalIgnoreCase) })
}
function Start-Companions([string]$Dir, [string[]]$Hang = @()) {
    Remove-Item -LiteralPath "$Dir\quit.flag" -ErrorAction SilentlyContinue
    foreach ($program in $programs[1..3]) {
        $arguments = if ((Split-Path -Leaf $program) -in $Hang) { '--hang' } else { '--run' }
        Start-Process -FilePath "$Dir\$program" -ArgumentList $arguments
    }
    Start-Sleep -Milliseconds 500
    if ((Get-Running $Dir).Count -ne 3) { throw 'The stand-in programs did not start.' }
}
function Invoke-Silent([string]$File, [string[]]$More) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $process = Start-Process -FilePath $File -ArgumentList (@('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART') + $More) -PassThru
    if (-not $process.WaitForExit(60000)) { $process.Kill(); throw "$File did not finish." }
    Write-Host ("   exit {0} after {1:n1} s" -f $process.ExitCode, $clock.Elapsed.TotalSeconds)
    $process.ExitCode
}
function Invoke-Setup([string]$Log) {
    Invoke-Silent "$work\out\Shadowless-9.9.9-Setup-win-x64.exe" @('/CURRENTUSER', '/TASKS=""', "/DIR=`"$install`"", "/LOG=`"$work\$Log`"")
}
function Invoke-Uninstall([string]$Log) {
    $code = Invoke-Silent "$install\unins000.exe" @("/LOG=`"$work\$Log`"")
    # The uninstaller continues in a temporary copy of itself.
    for ($i = 0; $i -lt 100; $i++) {
        if ((Get-Content -LiteralPath "$work\$Log" -Raw -ErrorAction SilentlyContinue) -match 'Log closed\.') { break }
        Start-Sleep -Milliseconds 200
    }
    $code
}

try {
    New-Item -ItemType Directory -Path "$work\stage\runtime", "$work\stage\licenses\a\b", "$work\installer", "$other\runtime" -Force | Out-Null
    @'
#![windows_subsystem = "windows"]
use std::{env, fs, path::Path, thread::sleep, time::Duration};
fn main() {
    let exe = env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    let root = if dir.ends_with("runtime") { dir.parent().unwrap() } else { dir };
    let flag = |d: &Path| d.join("quit.flag");
    match env::args().nth(1).as_deref() {
        Some("--quit") => { sleep(Duration::from_millis(700)); fs::write(flag(root), "").unwrap(); }
        Some("--hang") => sleep(Duration::from_secs(120)),
        _ => for _ in 0..1200 { if flag(root).exists() { return } sleep(Duration::from_millis(100)) },
    }
}
'@ | Set-Content -LiteralPath "$work\stand-in.rs" -Encoding utf8
    & rustc -O -o "$work\stand-in.exe" "$work\stand-in.rs"
    if ($LASTEXITCODE) { throw 'rustc failed.' }
    foreach ($program in $programs) {
        Copy-Item -LiteralPath "$work\stand-in.exe" "$work\stage\$program"
        Copy-Item -LiteralPath "$work\stand-in.exe" "$other\$program"
    }

    Set-Content -LiteralPath "$work\stage\licenses\a\b\LICENSE" -Value 'text'

    $script = Get-Content -LiteralPath "$root/installer/Shadowless.iss" -Raw
    foreach ($change in @(
            @('#define LegacyAppId "2D73D6F3-6F70-4825-9287-5FEB3AF9172D"', "#define LegacyAppId `"$appId`""),
            @("RunName = 'Shadowless';", "RunName = '$runName';"),
            @('PrivilegesRequired=admin', 'PrivilegesRequired=lowest'),
            @('SetupIconFile=..\', "SetupIconFile=$root\"),
            @('=images\', "=$root\installer\images\"))) {
        if (-not $script.Contains($change[0])) { throw "installer/Shadowless.iss no longer contains: $($change[0])" }
        $script = $script.Replace($change[0], $change[1])
    }
    Set-Content -LiteralPath "$work\installer\test.iss" -Value $script -Encoding utf8
    & $InnoSetupCompiler /Qp /DAppVersion=9.9.9 "/DSourceDir=$work\stage" "/DOutputDir=$work\out" "$work\installer\test.iss"
    if ($LASTEXITCODE) { throw 'ISCC failed.' }

    Assert ((Invoke-Setup 'install.log') -eq 0) 'a first install works with nothing running'
    Start-Companions $other

    Start-Companions $install
    Assert ((Invoke-Setup 'upgrade.log') -eq 0) 'installing over an open version works'
    Assert ((Get-Running $install).Count -eq 0) 'the open version was closed'
    Assert ((Get-Content "$work\upgrade.log" -Raw) -match 'Shadowless closed by itself') 'it closed through --quit, without terminating anything'

    Start-Companions $install -Hang 'shadowless-core.exe', 'shadowless-overlay.exe'
    Assert ((Invoke-Setup 'upgrade-hung.log') -eq 0) 'installing over a hung version works'
    Assert ((Get-Running $install).Count -eq 0) 'the hung processes were terminated'
    Assert ((Get-Content "$work\upgrade-hung.log" -Raw) -notmatch 'Terminating .*shadowless-app') 'the process that closed by itself was not terminated'

    if (-not (Test-Path $approvedKey)) { New-Item -Path $approvedKey -Force | Out-Null }
    Set-ItemProperty -LiteralPath $approvedKey -Name $runName -Value ([byte[]](2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)) -Type Binary
    Set-ItemProperty -LiteralPath $runKey -Name $runName -Value "`"$other\Shadowless.exe`" --background"
    New-Item -ItemType Directory -Path "$install\notes" | Out-Null
    Set-Content -LiteralPath "$install\notes\mine.txt" -Value 'a file of the user'
    Start-Companions $install -Hang 'shadowless-app.exe'
    Assert ((Invoke-Uninstall 'uninstall.log') -eq 0) 'uninstalling an open version works'
    Assert ((Get-Running $install).Count -eq 0) 'the uninstaller left no process behind'
    Assert (((Get-ChildItem -LiteralPath $install -Recurse -Force).Name | Sort-Object) -join ',' -eq 'mine.txt,notes,quit.flag') 'only files that Setup did not install are left'
    Assert ((Get-ItemProperty $runKey).$runName -eq "`"$other\Shadowless.exe`" --background") "another copy's launch at login was kept"

    Assert ((Invoke-Setup 'reinstall.log') -eq 0) 'installing again works'
    Set-ItemProperty -LiteralPath $runKey -Name $runName -Value "`"$install\Shadowless.exe`" --background"
    Assert ((Invoke-Uninstall 'uninstall-2.log') -eq 0) 'uninstalling with nothing running works'
    Assert ($null -eq (Get-ItemProperty $runKey).$runName) 'launch at login was removed'
    Assert ($null -eq (Get-ItemProperty $approvedKey).$runName) "Task Manager's record of it was removed"
    Assert ((Get-Running $other).Count -eq 3) 'a copy in another folder was never closed'
    Write-Host 'PASS'
}
catch {
    Get-ChildItem -LiteralPath $work -Filter *.log -ErrorAction SilentlyContinue | Sort-Object LastWriteTime | Select-Object -Last 1 |
        ForEach-Object { Write-Host "--- $($_.Name)"; Get-Content -LiteralPath $_.FullName -Tail 40 | Write-Host }
    throw
}
finally {
    Get-Running $work | Stop-Process -Force
    foreach ($key in $runKey, $approvedKey) { Remove-ItemProperty -LiteralPath $key -Name $runName -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath "$install\unins000.exe") { Invoke-Uninstall 'cleanup.log' | Out-Null }
    Start-Sleep -Milliseconds 500
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
