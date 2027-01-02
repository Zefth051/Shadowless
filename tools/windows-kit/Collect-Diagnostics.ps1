<#
 Shadowless Windows diagnostic collector (read-only).
 It reads the system and Shadowless files and writes one folder plus a zip on your Desktop. It changes no settings,
 starts or stops nothing, installs nothing and uploads nothing.
 The report includes system and installation metadata plus the presence of settings and the log count.
 The default report omits settings and log contents and includes technical clip metadata.
 -Detailed adds selected settings, excluded app names, log tails, track titles and endpoint names.
 Both modes redact the current user/computer names and profile/AppData paths. Media is never copied.
 Review detailed reports before sharing. Logs and track titles can still contain personal data.
 Usage (normal PowerShell):  powershell -ExecutionPolicy Bypass -File Collect-Diagnostics.ps1 [-Detailed] [-Clip C:\path\clip.mp4 ...]
#>
param([string[]]$Clip = @(),
      [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\Shadowless'),
      [string]$Out = (Join-Path ([Environment]::GetFolderPath('Desktop')) ("Shadowless-diagnostics-" + (Get-Date -Format 'yyyyMMdd-HHmmss'))),
      [switch]$Detailed)
$ErrorActionPreference = 'Stop'
if ((Test-Path -LiteralPath $Out) -or (Test-Path -LiteralPath "$Out.zip")) { throw 'Choose a new diagnostics output path.' }
$Out = (New-Item -ItemType Directory -Path $Out).FullName
$reports = [System.Collections.Generic.List[string]]::new()

# Match whole paths before their username component, including paths escaped in JSON or ffprobe output.
$identities = foreach ($value in $env:USERPROFILE, $env:APPDATA, $env:LOCALAPPDATA, $env:USERNAME, $env:COMPUTERNAME) {
    if ($value) {
        $value
        if ($value.Contains('\')) {
            $value.Replace('\', '/')
            $value.Replace('\', '\\')
        }
    }
}
$identityPattern = ($identities | Sort-Object Length -Descending | ForEach-Object { [regex]::Escape($_) }) -join '|'
$logLimit = 2MB
function Save($name, [scriptblock]$body, [switch]$LogTail) {
    $report = Join-Path $Out $name
    $lines = & {
        try { & $body }
        catch { 'Some diagnostics could not be read.' }
    } | ForEach-Object {
        $line = [string]$_
        if ($identityPattern) { $line -replace $identityPattern, '[redacted]' } else { $line }
    }
    if ($LogTail) {
        # Redaction can expand text. Cap the archived tail in bytes and start on a UTF-8 character boundary.
        $bytes = [Text.Encoding]::UTF8.GetBytes($lines -join "`n")
        $start = [Math]::Max(0, $bytes.Length - $logLimit)
        while ($start -lt $bytes.Length -and ($bytes[$start] -band 0xC0) -eq 0x80) { $start++ }
        $output = [IO.File]::Open($report, [IO.FileMode]::CreateNew)
        try { $output.Write($bytes, $start, $bytes.Length - $start) }
        finally { $output.Dispose() }
    } else {
        $lines | Out-File -Encoding utf8 -LiteralPath $report
        $reports.Add($report)
    }
}

Save 'system.txt' {
    $os = Get-CimInstance Win32_OperatingSystem
    "Windows: $($os.Caption) $($os.Version) build $($os.BuildNumber)"
    # Per-application audio capture (exclusions, Individual and Groups tracks) needs build 20348 or newer.
    "Per-application audio capture supported: $([int]$os.BuildNumber -ge 20348)"
    Get-CimInstance Win32_VideoController | ForEach-Object { "GPU: $($_.Name) driver $($_.DriverVersion)" }
    Get-CimInstance Win32_Processor | ForEach-Object { "CPU: $($_.Name)" }
    "RAM GB: " + [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB, 1)
    Get-CimInstance Win32_DesktopMonitor | ForEach-Object { "Monitor: $($_.Name) $($_.ScreenWidth)x$($_.ScreenHeight)" }
}

Save 'vc-runtime.txt' {
    foreach ($view in 'Registry64', 'Registry32') {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', $view)
        try {
            $key = $base.OpenSubKey('SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64')
            if ($key) {
                try { "$view Installed=$($key.GetValue('Installed')) Version=$($key.GetValue('Version'))" }
                finally { $key.Dispose() }
            } else { "${view}: no VC++ x64 runtime key" }
        }
        finally { $base.Dispose() }
    }
    foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll') {
        $path = Join-Path $env:SystemRoot "System32\$dll"
        if (Test-Path -LiteralPath $path) { "$dll $((Get-Item -LiteralPath $path).VersionInfo.FileVersion)" } else { "$dll MISSING" }
    }
}

Save 'install.txt' {
    if (Test-Path -LiteralPath $InstallDir -PathType Container) {
        foreach ($name in 'Shadowless.exe', 'runtime/shadowless-core.exe', 'runtime/shadowless-app.exe',
            'runtime/shadowless-overlay.exe', 'runtime/game-catalog.json', 'runtime/libmpv-2.dll',
            'runtime/ffmpeg.exe', 'runtime/ffprobe.exe') {
            $path = Join-Path $InstallDir $name
            if (Test-Path -LiteralPath $path -PathType Leaf) {
                "{0}  {1,12}  {2}" -f (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash,
                    (Get-Item -LiteralPath $path).Length, $name
            }
        }
    } else { 'Install folder not found. For Portable, pass -InstallDir.' }
    Get-ChildItem -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' -ErrorAction SilentlyContinue |
        ForEach-Object { Get-ItemProperty -LiteralPath $_.PSPath } |
        Where-Object { $_.DisplayName -like 'Shadowless*' -and $_.DisplayVersion -match '^\d+(\.\d+){1,3}$' } |
        ForEach-Object { "Shadowless Setup version: $($_.DisplayVersion)" }
}

Save 'processes.txt' {
    $processes = @(Get-Process -Name 'Shadowless', 'shadowless-core', 'shadowless-app',
        'shadowless-overlay' -ErrorAction SilentlyContinue)
    "Shadowless processes: $($processes.Count)"
    $processes | ForEach-Object { "{0} pid={1} started={2} ws_mb={3}" -f $_.ProcessName, $_.Id, $_.StartTime, [math]::Round($_.WorkingSet64 / 1MB) }
}

Save 'audio-devices.txt' {
    $devices = @(Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue)
    "Audio endpoints: $($devices.Count)"
    "Working endpoints: $(@($devices | Where-Object Status -eq 'OK').Count)"
    if ($Detailed) { $devices | ForEach-Object { "$($_.Status)  $($_.FriendlyName)" } }
}

$roaming = Join-Path $env:APPDATA 'Shadowless'
$logs = Join-Path $env:LOCALAPPDATA 'Shadowless\state\logs'
Save 'profile.txt' {
    foreach ($file in 'core-settings', 'config.json') {
        "$file present: $(Test-Path -LiteralPath (Join-Path $roaming $file) -PathType Leaf)"
    }
    $count = 0
    if (Test-Path -LiteralPath $logs -PathType Container) {
        $count = @(Get-ChildItem -LiteralPath $logs -File -Filter '*.log').Count
    }
    "Log files: $count"
}

if ($Detailed) {
    Save 'settings.txt' {
        $settings = Join-Path $roaming 'core-settings'
        if (-not (Test-Path -LiteralPath $settings -PathType Leaf)) {
            'Core settings unavailable.'
            return
        }
        $fields = (Get-Content -LiteralPath $settings -Raw -Encoding UTF8) -split '[ \t\r\n\x0B\x0C]+'
        $excluded = [System.Collections.Generic.List[string]]::new()
        # Core settings are whitespace-delimited tokens with percent-encoded text values.
        switch -CaseSensitive -Regex ($fields) {
            '^audio_mode=(single|dual|groups|individual)$' { $_ }
            '^audio_separate=(-|(game|chat|music|mic)(,(game|chat|music|mic))*)$' { $_ }
            '^(fps|replay_secs|video_bitrate_kbps|audio_bitrate_kbps)=[0-9]{1,6}$' { $_ }
            '^capture_method=(auto|dxgi|wgc)$' { $_ }
            '^capture_source=(auto|portal|focused|desktop|game)$' { $_ }
            '^capture_source=(monitor|window):[^ ]+$' { "capture_source=$($Matches[1])" }
            '^codec=(h264|hevc|av1)$' { $_ }
            '^audio_codec=(auto|aac|opus)$' { $_ }
            '^(system_audio|mic|mic_mute|autostart|replay_on_launch|indicator|input_sidecar)=(on|off|true|false)$' { $_ }
            '^input_layout=(none|qwerty|qwerty-full|arrows|azerty|dualsense)$' { $_ }
            '^app_audio_disabled=(.+)$' {
                if ($Matches[1] -ne '-') {
                    foreach ($app in ($Matches[1] -split ',')) { $excluded.Add([Uri]::UnescapeDataString($app)) }
                }
            }
            '^audio_app_choices=(.+)$' {
                try { $choices = [Uri]::UnescapeDataString($Matches[1]) | ConvertFrom-Json -ErrorAction Stop }
                catch { continue }
                if ($choices -is [pscustomobject]) {
                    foreach ($app in $choices.PSObject.Properties) {
                        if ($app.Value.included -is [bool] -and -not $app.Value.included) { $excluded.Add($app.Name) }
                    }
                }
            }
        }
        $excluded | ForEach-Object { ($_ -split '[/\\]')[-1] } |
            Where-Object { $_ -and $_ -notmatch '\p{Cc}' } | Sort-Object -Unique |
            ForEach-Object { "Excluded application: $_" }
    }

    if (Test-Path -LiteralPath $logs -PathType Container) {
        $logFiles = @(Get-ChildItem -LiteralPath $logs -File -Filter '*.log' |
            Where-Object { $_.Extension -eq '.log' -and -not ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) } |
            Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 10)
        if ($logFiles.Count) {
            $logOutput = Join-Path $Out 'logs'
            New-Item -ItemType Directory -Path $logOutput | Out-Null
            $logNumber = 0
            foreach ($logFile in $logFiles) {
                $logNumber++
                Save "logs/log-$logNumber.log" {
                    $share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
                    $reader = [IO.BinaryReader]::new([IO.File]::Open($logFile.FullName, 'Open', 'Read', $share))
                    try {
                        $offset = [Math]::Max(0L, $reader.BaseStream.Length - $logLimit)
                        $reader.BaseStream.Position = $offset
                        $tail = [Text.Encoding]::UTF8.GetString($reader.ReadBytes($logLimit)).TrimStart([char]0xFEFF)
                        if ($offset -gt 0) { $tail = $tail -replace '^[^\n]*\n', '' }
                        $tail -split '\r?\n'
                    }
                    finally { $reader.Dispose() }
                } -LogTail
            }
            $reports.Add($logOutput)
        }
    }
}

$ffprobe = Join-Path $InstallDir 'runtime/ffprobe.exe'
$ffmpeg = Join-Path $InstallDir 'runtime/ffmpeg.exe'
$clipNumber = 0
foreach ($c in $Clip) {
    $clipNumber++
    Save "clip-$clipNumber.txt" {
        $file = Get-Item -LiteralPath $c
        "Clip bytes: $($file.Length)"
        if (-not (Test-Path -LiteralPath $ffprobe -PathType Leaf)) {
            'Bundled media tools unavailable.'
            return
        }
        $ErrorActionPreference = 'Continue' # Windows PowerShell can surface native stderr as error records.
        $entries = 'stream=index,codec_type,codec_name,duration'
        if ($Detailed) { $entries += ',start_time:stream_tags=title' }
        $streams = & $ffprobe -v quiet -show_entries $entries -of compact $file.FullName 2>$null
        if ($LASTEXITCODE -ne 0) {
            'Clip streams unavailable.'
            return
        }
        $streams
        if (-not (Test-Path -LiteralPath $ffmpeg -PathType Leaf)) {
            'Track loudness unavailable.'
            return
        }
        $audio = @($streams | Where-Object { $_ -match '\|codec_type=audio(?:\||$)' })
        for ($i = 0; $i -lt $audio.Count; $i++) {
            & $ffmpeg -nostdin -hide_banner -nostats -i $file.FullName -map "0:a:$i" -af volumedetect -f null - 2>&1 |
                ForEach-Object {
                    if ([string]$_ -match '\b(mean_volume|max_volume): (-?\d+(?:\.\d+)?|-inf) dB$') {
                        "Audio track ${i}: $($Matches[1]) $($Matches[2]) dB"
                    }
                }
        }
    }
}

Compress-Archive -LiteralPath ($reports.ToArray()) -DestinationPath "$Out.zip"
Write-Host 'Diagnostics written. Review the report before sharing.'
