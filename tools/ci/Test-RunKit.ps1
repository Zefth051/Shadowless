<# CI: syntax-check every kit/CI PowerShell script (parser only, nothing executed), then PSScriptAnalyzer errors if the module is present. #>
$ErrorActionPreference = "Stop"; $bad = 0
foreach ($f in (Get-ChildItem tools/windows-kit, tools/ci -Filter *.ps1 -Recurse)) {
    $t = $null; $e = $null; [Management.Automation.Language.Parser]::ParseFile($f.FullName, [ref]$t, [ref]$e) | Out-Null
    if ($e.Count) { $bad++; $e | ForEach-Object { Write-Host "::error file=$($f.FullName),line=$($_.Extent.StartLineNumber)::$($_.Message)" } } else { Write-Host "syntax ok: $($f.Name)" }
}
if (Get-Module -ListAvailable PSScriptAnalyzer) {
    $r = @('tools/windows-kit', 'tools/ci') | ForEach-Object { Invoke-ScriptAnalyzer -Path $_ -Recurse -Severity Error }; if ($r) { $r | Format-Table | Out-String | Write-Host; $bad++ }
} else { Write-Host "PSScriptAnalyzer not installed on this runner: parser check only" }
if ($bad) { throw "$bad script problem(s)" }
