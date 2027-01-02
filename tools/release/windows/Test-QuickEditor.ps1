param(
    [Parameter(Mandatory)][string]$InstallDir,
    [Parameter(Mandatory)][string]$Clips,
    [Parameter(Mandatory)][string]$Pipe
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT' -or $env:GITHUB_ACTIONS -ne 'true') {
    throw 'Run the Quick Editor smoke on a clean GitHub Actions Windows runner.'
}

$ffmpeg = Join-Path $InstallDir 'runtime\ffmpeg.exe'
$ffprobe = Join-Path $InstallDir 'runtime\ffprobe.exe'
$core = Join-Path $InstallDir 'runtime\shadowless-core.exe'
$name = 'quick editor smoke.mp4'
$source = Join-Path $Clips $name
$escaped = [Uri]::EscapeDataString($name)
$culture = [Globalization.CultureInfo]::InvariantCulture
$frame = 1.0 / 60
$outputs = @()
try {
    $fixtureArgs = @(
        '-nostdin', '-v', 'error', '-n',
        '-f', 'lavfi', '-i', 'testsrc2=size=1920x1080:rate=60:duration=5',
        '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000:duration=5',
        '-f', 'lavfi', '-i', 'sine=frequency=880:sample_rate=48000:duration=5',
        '-f', 'lavfi', '-i', 'sine=frequency=1320:sample_rate=48000:duration=5',
        '-map', '0:v:0', '-map', '1:a:0', '-map', '2:a:0', '-map', '3:a:0',
        '-metadata:s:a:0', 'handler_name=Game',
        '-metadata:s:a:1', 'handler_name=Mic',
        '-metadata:s:a:2', 'handler_name=Chat',
        '-c:v', 'libopenh264', '-pix_fmt', 'yuv420p', '-b:v', '16M', '-c:a', 'aac', '-c:a:1', 'libopus', $source
    )
    & $ffmpeg @fixtureArgs 2>$null
    if ($LASTEXITCODE -ne 0) { throw 'Could not generate the synthetic Quick Editor clip.' }
    $sourceHash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    foreach ($options in 'precise', 'precise merge') {
        $titles = if ($options -eq 'precise') { @('Game', 'Mic', 'Chat') } else { @('Mix') }
        $titles = @($titles)
        $reply = & $core req $Pipe "trim $escaped 1000 4000 all $options" 2>$null
        if ($LASTEXITCODE -ne 0 -or $reply -cnotmatch '^ok ([A-Za-z0-9_.%\-]+)$') {
            throw "Quick Editor trim failed ($options)."
        }
        $outputName = [Uri]::UnescapeDataString($Matches[1])
        if ($outputName -notmatch '^quick editor smoke_trimmed[^\\/:]*\.mp4$') {
            throw 'Quick Editor returned an unexpected export name.'
        }
        $output = Join-Path $Clips $outputName
        if ($output -in $outputs -or -not (Test-Path -LiteralPath $output -PathType Leaf)) {
            throw 'Quick Editor did not write a distinct export file.'
        }
        $outputs += $output
        $probe = & $ffprobe -v error -show_entries 'format=duration:stream=codec_type,codec_name,start_time,avg_frame_rate:stream_tags=handler_name' -of json $output 2>$null
        if ($LASTEXITCODE -ne 0) { throw "Could not probe the Quick Editor export ($options)." }
        $info = ($probe -join "`n") | ConvertFrom-Json
        $duration = [double]::Parse($info.format.duration, $culture)
        $video = @($info.streams | Where-Object codec_type -eq 'video')
        $audio = @($info.streams | Where-Object codec_type -eq 'audio')
        if ([Math]::Abs($duration - 3.0) -gt $frame -or $video.Count -ne 1 -or $video[0].codec_name -ne 'h264' -or $video[0].avg_frame_rate -ne '60/1' -or $audio.Count -ne $titles.Count) {
            throw "Quick Editor export has an unexpected duration, video stream, or audio track count ($options)."
        }
        $videoStart = [double]::Parse($video[0].start_time, $culture)
        for ($i = 0; $i -lt $titles.Count; $i++) {
            $track = $audio[$i]
            $audioStart = [double]::Parse($track.start_time, $culture)
            $codec = if ($options -eq 'precise' -and $i -eq 1) { 'opus' } else { 'aac' }
            if ($track.codec_name -ne $codec -or $track.tags.handler_name -cne $titles[$i] -or [Math]::Abs($audioStart - $videoStart) -gt $frame) {
                throw "Quick Editor export has an unexpected codec, title, or A/V start delta on audio track $i ($options)."
            }
        }
        $firstPacket = & $ffprobe -v error -select_streams 'v:0' -read_intervals '%+#1' -show_entries 'packet=flags' -of 'csv=p=0' $output 2>$null
        if ($LASTEXITCODE -ne 0 -or $firstPacket -cnotmatch '^K') {
            throw "Quick Editor export did not begin with a video keyframe ($options)."
        }
        if ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash -ne $sourceHash) {
            throw 'Quick Editor changed the original clip.'
        }
    }
    Write-Host 'PASS: Quick Editor exported 60 fps H.264 with synchronized audio, retained three titled tracks or one Mix, and preserved the source.'
}
finally {
    Remove-Item -LiteralPath (@($source) + $outputs) -ErrorAction SilentlyContinue
}
