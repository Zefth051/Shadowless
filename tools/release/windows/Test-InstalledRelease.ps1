param(
    [Parameter(Mandatory)]
    [string]$Setup,
    [scriptblock]$BeforeUninstall,
    [scriptblock]$AfterQuit
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT' -or $env:GITHUB_ACTIONS -ne 'true' -or -not $env:RUNNER_TEMP) {
    throw 'Run this smoke test on a clean GitHub Actions Windows runner.'
}

function Get-ShadowlessProcess {
    Get-Process -Name Shadowless, 'shadowless-*' -ErrorAction SilentlyContinue
}

function Invoke-CheckedProcess {
    param([string]$File, [string[]]$CommandLine, [switch]$WaitForTree)
    $process = Start-Process -FilePath $File -ArgumentList $CommandLine -NoNewWindow -PassThru -Wait:$WaitForTree
    if (-not $process.WaitForExit(60000)) {
        $process.Kill()
        throw "$File did not exit within 60 seconds."
    }
    if ($process.ExitCode -ne 0) { throw "$File exited with code $($process.ExitCode)." }
}

$setupPath = (Resolve-Path -LiteralPath $Setup).Path
$installDir = Join-Path $env:RUNNER_TEMP ("Shadowless smoke " + [guid]::NewGuid())
$launcher = Join-Path $installDir 'Shadowless.exe'
$data = Join-Path $env:APPDATA 'Shadowless'
$localData = Join-Path $env:LOCALAPPDATA 'Shadowless'
$defaultInstall = Join-Path $env:LOCALAPPDATA 'Programs\Shadowless'
$legacyData = Join-Path $env:APPDATA 'Captail'
$runSubkey = 'Software\Microsoft\Windows\CurrentVersion\Run'
$runKey = "HKCU:\$runSubkey"

# On any failure: show which Shadowless processes run and the tail of every Shadowless log (CI runner only).
trap {
    Write-Host '--- smoke diagnostics: processes ---'
    Get-ShadowlessProcess | Format-Table Id, ProcessName, Path -AutoSize | Out-String -Width 400 | Write-Host
    foreach ($root in @($localData, $data)) {
        if ($root -and (Test-Path -LiteralPath $root)) {
            Get-ChildItem -LiteralPath $root -Recurse -File -Filter '*.log' -ErrorAction SilentlyContinue | ForEach-Object {
                Write-Host "--- $($_.FullName)"
                Get-Content -LiteralPath $_.FullName -Tail 40 -ErrorAction SilentlyContinue | Write-Host
            }
        }
    }
    Write-Host '--- smoke diagnostics: application crash events (last 30 min) ---'
    Get-WinEvent -FilterHashtable @{ LogName = 'Application'; StartTime = (Get-Date).AddMinutes(-30) } -ErrorAction SilentlyContinue |
        Where-Object { $_.ProviderName -in @('Application Error', 'Windows Error Reporting', '.NET Runtime') -or $_.Message -match 'shadowless' } |
        Select-Object -First 8 | ForEach-Object { Write-Host "[$($_.TimeCreated)] $($_.ProviderName) $($_.Id): $(($_.Message -replace '\s+', ' ').Substring(0, [Math]::Min(700, $_.Message.Length)))" }
    if ($appExe -and (Test-Path -LiteralPath $appExe)) {
        Write-Host '--- smoke diagnostics: direct app run (10 s) ---'
        $out = Join-Path $env:TEMP 'shadowless-app-diag.out'; $err = Join-Path $env:TEMP 'shadowless-app-diag.err'
        $probe = Start-Process -FilePath $appExe -NoNewWindow -PassThru -RedirectStandardOutput $out -RedirectStandardError $err
        if ($probe.WaitForExit(10000)) { Write-Host "app exited with code $($probe.ExitCode)" } else { Write-Host 'app still running after 10 s'; $probe.Kill() }
        Get-Content -LiteralPath $out, $err -Tail 40 -ErrorAction SilentlyContinue | Write-Host
    }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = if (Test-Path -LiteralPath $vswhere) { & $vswhere -latest -products * -property installationPath } else { $null }
    $dumpbin = if ($vs) { Get-ChildItem -LiteralPath (Join-Path $vs 'VC\Tools\MSVC') -Recurse -Filter dumpbin.exe -ErrorAction SilentlyContinue | Where-Object FullName -match 'Hostx64\\x64' | Select-Object -First 1 } else { $null }
    foreach ($binary in @($appExe, (Join-Path $installDir 'runtime\libmpv-2.dll'))) {
        if (-not $dumpbin -or -not (Test-Path -LiteralPath $binary)) { continue }
        Write-Host "--- smoke diagnostics: unresolved imports of $(Split-Path -Leaf $binary) ---"
        $imports = & $dumpbin.FullName /nologo /dependents $binary | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '\.dll$' }
        foreach ($dll in $imports) {
            $local = Join-Path $installDir "runtime\$dll"
            $handle = [IntPtr]::Zero
            $ok = (Test-Path -LiteralPath $local) -or [System.Runtime.InteropServices.NativeLibrary]::TryLoad($dll, [ref]$handle)
            if (-not $ok) { Write-Host "MISSING: $dll" }
        }
    }
    break
}
$version = (Get-Content -LiteralPath (Join-Path $PSScriptRoot '../../../version.env')) -match '^SHADOWLESS_VERSION=' -replace '^[^=]+='
$installer = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../../../installer/Shadowless.iss') -Raw
if ($installer -notmatch '(?m)^#define LegacyAppId "([0-9A-Fa-f-]{36})"') {
    throw 'Could not find the Setup AppId.'
}
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{$($Matches[1])}_is1"
if ((Test-Path -LiteralPath $data, $localData, $legacyData, $defaultInstall, $uninstallKey) -contains $true -or
    (Get-ItemProperty -Path $runKey -Name Shadowless -ErrorAction SilentlyContinue) -or
    (Get-ShadowlessProcess)) {
    throw 'Expected a clean runner with no Shadowless installation, data, or processes.'
}

$clips = "$installDir legacy clips"
$clip = Join-Path $clips 'legacy-smoke.mp4'
$primary = Join-Path $data 'config.json'
$backup = Join-Path $data 'config.json.bak'
$sentinel = Join-Path $localData 'legacy-local.txt'
$oldVideos = Join-Path $data 'Videos'
$oldVideo = Join-Path $oldVideos 'kept-replay.mp4'
$userFile = Join-Path $installDir 'personal-notes.txt'
$programs = [Environment]::GetFolderPath('Programs')
$legacyGroup = 'Shadowless 0.3 Smoke'
$legacyMenu = Join-Path $programs "$legacyGroup\Shadowless.lnk"
$desktopLink = Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) 'Shadowless.lnk'
$newMenu = Join-Path $programs 'Shadowless\Shadowless.lnk'
if ((Test-Path -LiteralPath $legacyMenu, $desktopLink, $newMenu) -contains $true) {
    throw 'Expected a clean runner with no Shadowless shortcuts.'
}
New-Item -ItemType Directory -Path $data, $localData, $installDir, $clips, $oldVideos | Out-Null
$config = @{
    OutputDirectory = $clips
    FrameRate = 120
    StartReplayOnLaunch = $false
    DiscordRichPresenceEnabled = $false
} | ConvertTo-Json -Compress
[IO.File]::WriteAllText($primary, $config)
[IO.File]::WriteAllText($backup, '{"FrameRate":60}')
[IO.File]::WriteAllBytes($clip, [byte[]](0, 255, 42, 10))
[IO.File]::WriteAllText($sentinel, 'Legacy machine-local data')
[IO.File]::WriteAllBytes($oldVideo, [byte[]](42, 255, 10, 0))
[IO.File]::WriteAllText($userFile, 'Personal file in the program directory')
$hashes = @{}
foreach ($file in @($primary, $backup, $clip, $sentinel, $oldVideo, $userFile)) {
    $hashes[$file] = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
}

function Assert-LegacyFilesPreserved {
    param([string]$Phase)
    foreach ($file in $hashes.Keys) {
        if (-not (Test-Path -LiteralPath $file -PathType Leaf) -or
            (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $hashes[$file]) {
            throw "$Phase did not preserve the original bytes at $file."
        }
    }
}

# Model the old packaged layout without running a legacy binary.
$legacyPaths = @($legacyMenu, $desktopLink)
$legacyPackageFiles = @(
    'runtime\Shadowless.exe'
    'runtime\obs-plugins\64bit\shadowless-process-audio.dll'
    'ExportDiagnostics.cmd'
    'docs\AI_DEVELOPMENT.md'
    'docs\DEPENDENCY_AUDIT.md'
    'docs\FEATURES.md'
    'docs\LICENSE'
    'docs\LOCAL_DIAGNOSTICS.md'
    'docs\README.md'
    'docs\THIRD_PARTY_NOTICES.md'
    'docs\licenses\GPL-3.0.txt'
)
foreach ($relativePath in $legacyPackageFiles) {
    $file = Join-Path $installDir $relativePath
    New-Item -ItemType Directory -Path (Split-Path -Parent $file) -Force | Out-Null
    [IO.File]::WriteAllText($file, "Legacy package file: $relativePath")
    $legacyPaths += $file
}
# runtime is also part of the current layout, so only its old files must go.
foreach ($relativePath in @('docs\licenses', 'docs')) {
    $legacyPaths += Join-Path $installDir $relativePath
}
New-Item -ItemType Directory -Path (Split-Path -Parent $legacyMenu) -Force | Out-Null
$shell = New-Object -ComObject WScript.Shell
foreach ($path in @($legacyMenu, $desktopLink)) {
    $shortcut = $shell.CreateShortcut($path)
    $shortcut.TargetPath = $launcher
    $shortcut.Save()
}

function Assert-LegacyArtifactsRemoved {
    param([string]$Phase)
    foreach ($path in $legacyPaths) {
        if (Test-Path -LiteralPath $path) { throw "$Phase left the 0.3 artifact at $path." }
    }
}

# Seed the 0.3 installation registration and login entry. A real 0.3 uninstaller is tested on the owner's PC.
New-Item -Path $uninstallKey | Out-Null
Set-ItemProperty -LiteralPath $uninstallKey -Name 'Inno Setup: App Path' -Value $installDir
Set-ItemProperty -LiteralPath $uninstallKey -Name 'Inno Setup: Icon Group' -Value $legacyGroup
Set-ItemProperty -LiteralPath $uninstallKey -Name DisplayVersion -Value '0.3.3'
if (-not (Test-Path -LiteralPath $runKey)) { New-Item -Path $runKey | Out-Null }
$legacyRun = '"{0}" --background' -f $launcher
Set-ItemProperty -LiteralPath $runKey -Name Shadowless -Value $legacyRun
$silent = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
Invoke-CheckedProcess $setupPath ($silent + @('/SP-', '/CURRENTUSER')) -WaitForTree
$registration = Get-ItemProperty -LiteralPath $uninstallKey
if (-not (Test-Path -LiteralPath $launcher -PathType Leaf) -or
    $registration.'Inno Setup: App Path' -ne $installDir -or $registration.DisplayVersion -ne "$version" -or
    (Test-Path -LiteralPath $defaultInstall)) {
    throw 'Setup did not upgrade the seeded per-user registration in place.'
}
Write-Host '[ran: per-user Setup] Reused the seeded 0.3 install directory and registration.'
Assert-LegacyArtifactsRemoved 'Setup'
Assert-LegacyFilesPreserved 'Setup'
if (-not (Test-Path -LiteralPath $newMenu -PathType Leaf) -or
    $shell.CreateShortcut($newMenu).TargetPath -ne $launcher) {
    throw 'Setup did not create the Start menu shortcut.'
}
foreach ($line in Get-Content -LiteralPath (Join-Path $installDir 'SHA256SUMS.txt')) {
    if ($line -notmatch '^([a-fA-F0-9]{64})  (.+)$') { throw "Invalid installed checksum entry: $line" }
    $expectedHash = $Matches[1]
    $file = Join-Path $installDir $Matches[2]
    if (-not (Test-Path -LiteralPath $file -PathType Leaf) -or
        (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $expectedHash) {
        throw "Setup did not install the expected payload file at $file."
    }
}
Write-Host '[ran: upgrade cleanup] Legacy program artifacts and shortcuts were removed. User files and the payload matched their checksums.'

$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$pipe = '\\.\pipe\shadowless-' + $sid
$coreExe = Join-Path $installDir 'runtime\shadowless-core.exe'
$appExe = Join-Path $installDir 'runtime\shadowless-app.exe'
$overlayExe = Join-Path $installDir 'runtime\shadowless-overlay.exe'
Invoke-CheckedProcess $launcher '--background'
$caps = & $coreExe req $pipe caps
if ($LASTEXITCODE -ne 0 -or $caps -notmatch '^caps ') { throw 'Core did not answer caps on its per-user pipe.' }
Write-Host '[ran: native IPC] Core answered caps.'

$migration = & $coreExe req $pipe 'migration status'
if ($LASTEXITCODE -ne 0 -or $migration -notmatch '^migration (\{.*\})$') {
    throw "Could not read migration status: $migration"
}
if (($Matches[1] | ConvertFrom-Json).state -ne 'migrated') {
    throw "Expected first-start migration of the 0.3 config: $migration"
}
$settingsPath = Join-Path $data 'core-settings'
$recordPath = Join-Path $data 'legacy-0.3-migration.json'
# core-settings is one line of space-separated key=value tokens.
$settings = @((Get-Content -LiteralPath $settingsPath -Raw -Encoding UTF8) -split '\s+' | Where-Object { $_ })
$record = Get-Content -LiteralPath $recordPath -Raw -Encoding UTF8 | ConvertFrom-Json
if ($record.version -ne 1 -or $record.source -ne $primary -or
    $record.applied -notcontains 'output_root' -or ($settings -notcontains 'fps=120') -or
    ($settings -notcontains 'replay_on_launch=off') -or ($settings -notcontains 'autostart=on') -or
    (Get-ItemProperty -LiteralPath $runKey -Name Shadowless).Shadowless -cne $legacyRun) {
    $runNow = (Get-ItemProperty -LiteralPath $runKey -Name Shadowless -ErrorAction SilentlyContinue).Shadowless
    throw "The migration record, migrated settings, or preserved Run value did not match the fixture. record=$($record | ConvertTo-Json -Compress) settings=$($settings -join ' ') run=$runNow"
}
$library = & $coreExe req $pipe library
if ($LASTEXITCODE -ne 0 -or $library -notmatch '^library total=1 next=end 4:[0-9]+:legacy-smoke\.mp4$') {
    throw "Core did not list the seeded clip from the migrated output directory: $library"
}
Assert-LegacyFilesPreserved 'First start'
Write-Host '[ran: legacy migration] Adopted settings, Run state and the existing clip folder. Legacy files are byte-identical.'

# Release builds check for updates. This request only reads the state.
$update = & $coreExe req $pipe 'update status'
if ($LASTEXITCODE -ne 0 -or $update -notmatch '^update (\{.*\})$') {
    throw "Could not read the updater status: $update"
}
$state = $Matches[1] | ConvertFrom-Json
if (-not $state.enabled -or $state.current -ne "$version") { throw "Unexpected updater status: $update" }
Write-Host '[ran: updater] The installed Core has updates enabled and reports this version.'

$core = @(Get-ShadowlessProcess | Where-Object ProcessName -eq 'shadowless-core')
$app = @(Get-ShadowlessProcess | Where-Object ProcessName -eq 'shadowless-app')
$overlay = @(Get-ShadowlessProcess | Where-Object ProcessName -eq 'shadowless-overlay')
if ($core.Count -ne 1 -or $core[0].Path -ne $coreExe -or $app.Count -ne 1 -or $app[0].Path -ne $appExe) {
    throw 'Expected one installed Core and one installed resident app.'
}
if ($overlay.Count -ne 1 -or $overlay[0].Path -ne $overlayExe) {
    throw 'Expected one installed overlay process.'
}
# Retain the process handle so its exit code is available after Core has shut down.
$null = $overlay[0].Handle
Invoke-CheckedProcess $launcher '--background'
$again = @(Get-ShadowlessProcess | Where-Object ProcessName -eq 'shadowless-core')
if ($again.Count -ne 1 -or $again[0].Id -ne $core[0].Id) { throw 'Second launch did not retain exactly one Core.' }
if ($overlay[0].HasExited) { throw 'Overlay exited while Core was still running.' }
Write-Host '[ran: single instance] Second background launch retained the original Core.'

$beforeUninstallError = $null
if ($BeforeUninstall) {
    try { & $BeforeUninstall $installDir $clips $pipe }
    catch { $beforeUninstallError = $_ }
}

Invoke-CheckedProcess $launcher '--quit'
$deadline = [DateTime]::UtcNow.AddSeconds(20)
while (($remaining = @(Get-ShadowlessProcess)).Count -and [DateTime]::UtcNow -lt $deadline) {
    Start-Sleep -Milliseconds 250
}
if ($remaining.Count) {
    throw "Processes remain after quit: $(($remaining.ProcessName | Sort-Object -Unique) -join ', ')"
}
if (-not $overlay[0].HasExited -or $overlay[0].ExitCode -ne 0) {
    throw 'The installed overlay did not exit successfully with Core.'
}
Write-Host '[ran: native quit] Launcher, Core, app and overlay exited.'

if ($AfterQuit) { & $AfterQuit $installDir $clips }

# The original Run value belongs to this install and should be removed by uninstall.
$uninstaller = @(Get-ChildItem -LiteralPath $installDir -Filter 'unins*.exe' -File)
if ($uninstaller.Count -ne 1) { throw 'Expected exactly one installed uninstaller.' }
Invoke-CheckedProcess ($uninstaller[0].FullName) $silent -WaitForTree
if ((Test-Path -LiteralPath $launcher) -or (Test-Path -LiteralPath $uninstallKey) -or
    (Test-Path -LiteralPath $newMenu)) {
    throw 'Uninstall left the launcher, its install registration, or its Start menu shortcut.'
}
foreach ($hive in @('HKCU', 'HKLM')) {
    $key = Get-Item -LiteralPath "${hive}:\$runSubkey" -ErrorAction SilentlyContinue
    if ($null -eq $key) { continue }
    foreach ($name in $key.GetValueNames()) {
        if ([string]$key.GetValue($name) -like "*$installDir*") {
            throw "$hive Run value '$name' still points at the smoke install."
        }
    }
}
if (-not (Test-Path -LiteralPath $settingsPath -PathType Leaf) -or
    -not (Test-Path -LiteralPath $recordPath -PathType Leaf)) {
    throw 'Uninstall removed the migrated settings or migration record.'
}
Assert-LegacyArtifactsRemoved 'Uninstall'
Assert-LegacyFilesPreserved 'Uninstall'
Write-Host '[ran: silent uninstall] User files and migration data survived. Legacy program artifacts, shortcuts and the Run entry are absent.'
if ($beforeUninstallError) { throw $beforeUninstallError }
