<# Facts about what a hosted Windows runner can do graphically (informational; never fails). Output goes to the job log/summary. #>
$ErrorActionPreference = "Continue"
$o = @()
$o += "OS: " + (Get-CimInstance Win32_OperatingSystem | ForEach-Object { "$($_.Caption) $($_.BuildNumber)" })
$o += "GPU: " + ((Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name) [$($_.DriverVersion)]" }) -join "; ")
$o += "SessionId: $([Diagnostics.Process]::GetCurrentProcess().SessionId); UserInteractive: $([Environment]::UserInteractive)"
Add-Type -AssemblyName System.Windows.Forms
$o += "Screens: " + (([Windows.Forms.Screen]::AllScreens | ForEach-Object { "$($_.DeviceName) $($_.Bounds.Width)x$($_.Bounds.Height)" }) -join "; ")
$o += "opengl32.dll: " + (Get-Item "$env:WINDIR\System32\opengl32.dll").VersionInfo.FileVersion
$o += "d3d11.dll present: $(Test-Path "$env:WINDIR\System32\d3d11.dll")"
$o += "NVENC dll (nvEncodeAPI64): $(Test-Path "$env:WINDIR\System32\nvEncodeAPI64.dll")"
$o -join "`n" | Tee-Object -Variable text
"### Runner graphics probe`n``````n$text`n``````" | Out-File -Append -Encoding utf8 $env:GITHUB_STEP_SUMMARY
