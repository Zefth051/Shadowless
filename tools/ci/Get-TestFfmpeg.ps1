# Puts the pinned FFmpeg (tools/deps/ffmpeg.lock.json) in the directory the tests use.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$Destination)
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath $Destination) { throw 'Choose a fresh test FFmpeg directory.' }
$runtime = Join-Path $PSScriptRoot '../../runtime/ffmpeg'
& (Join-Path $PSScriptRoot '../AcquireFfmpegRuntime.ps1') -Destination $runtime -Flavor Shared
New-Item -ItemType Directory -Path $Destination | Out-Null
Get-ChildItem -LiteralPath $runtime -File | Where-Object Extension -in '.exe', '.dll' | Copy-Item -Destination $Destination
$version = (Get-Content -LiteralPath (Join-Path $PSScriptRoot '../deps/ffmpeg.lock.json') -Raw | ConvertFrom-Json).version
$actual = & (Join-Path $Destination 'ffmpeg.exe') -version
if ($LASTEXITCODE -ne 0 -or -not $actual[0].StartsWith("ffmpeg version $version")) { throw 'Unexpected test FFmpeg version.' }
Write-Output $actual[0]
