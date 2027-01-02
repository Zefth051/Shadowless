$ErrorActionPreference = 'Stop'
$install = "$((Get-ChildItem -LiteralPath $PSScriptRoot -Directory -Filter 'Shadowless-*' | Select-Object -First 1).FullName)"
$manifest = "$install\SHA256SUMS.txt"
$kitPrefix = $PSScriptRoot.TrimEnd('\') + '\'

function ConvertTo-SettingsToken([string]$value) {
    $encoded = [Text.StringBuilder]::new()
    foreach ($byte in [Text.Encoding]::UTF8.GetBytes($value)) {
        if ([char]$byte -cmatch '^[A-Za-z0-9._:@-]$') {
            [void]$encoded.Append([char]$byte)
        } else {
            [void]$encoded.Append('%' + $byte.ToString('X2'))
        }
    }
    return $encoded.ToString()
}

try {
    if ((Get-Item -LiteralPath $install -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw 'La carpeta de Shadowless es un enlace.'
    }
    $entries = @(Get-ChildItem -LiteralPath $install -Force -Recurse)
    foreach ($entry in $entries) {
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Se encontró un enlace en el paquete: $($entry.Name)"
        }
    }
    $expected = @{}
    foreach ($line in Get-Content -LiteralPath $manifest -Encoding UTF8) {
        if ($line -notmatch '^([0-9a-fA-F]{64}) [ *](.+)$') {
            throw 'La lista de sumas SHA-256 tiene un formato incorrecto.'
        }
        $name = $Matches[2].Replace('/', '\')
        if ($expected.ContainsKey($name)) { throw "Archivo duplicado en la lista: $name" }
        $expected[$name] = $Matches[1]
    }
    if (-not $expected.ContainsKey('Shadowless.exe')) { throw 'Falta Shadowless.exe en la lista.' }
    foreach ($entry in $entries) {
        if ($entry.PSIsContainer -or $entry.FullName -eq $manifest) { continue }
        $name = $entry.FullName.Substring($install.Length + 1)
        if (-not $expected.ContainsKey($name)) { throw "Archivo fuera de la lista: $name" }
        $hash = (Get-FileHash -LiteralPath $entry.FullName -Algorithm SHA256).Hash
        if ($hash -ne $expected[$name]) { throw "La suma SHA-256 no coincide: $name" }
        $expected.Remove($name)
    }
    if ($expected.Count) { throw "Faltan archivos: $($expected.Keys -join ', ')" }
} catch {
    Write-Host "No se pudo verificar el paquete. Extrae el ZIP completo en una carpeta nueva."
    Write-Host $_.Exception.Message
    exit 1
}

try {
    $roaming = Join-Path $PSScriptRoot 'perfil\Roaming'
    $local = Join-Path $PSScriptRoot 'perfil\Local'
    $clips = Join-Path $PSScriptRoot 'Clips'
    $settingsDir = Join-Path $roaming 'Shadowless'
    foreach ($folder in @((Join-Path $PSScriptRoot 'perfil'), $roaming, $local, $clips, $settingsDir)) {
        $directory = [IO.Directory]::CreateDirectory($folder)
        if ($directory.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'Extrae el ZIP en una carpeta nueva sin enlaces.'
        }
    }

    foreach ($process in Get-Process -Name 'Shadowless', 'shadowless-core*', 'shadowless-app' -ErrorAction SilentlyContinue) {
        $path = $process.Path
        if (-not $path -or -not $path.StartsWith($kitPrefix, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Hay otra instancia de Shadowless abierta ($($process.ProcessName)). Ciérrala desde el icono de la bandeja y vuelve a intentarlo."
        }
    }

    $settings = Join-Path $settingsDir 'core-settings'
    if (-not (Test-Path -LiteralPath $settings)) {
        $bytes = [Text.Encoding]::ASCII.GetBytes("output_root=$(ConvertTo-SettingsToken $clips)" + [Environment]::NewLine)
        try {
            $stream = [IO.File]::Open($settings, [IO.FileMode]::CreateNew)
            try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Dispose() }
        } catch [IO.IOException] {
            # A concurrent launcher may have created the file after Test-Path.
            if (-not [IO.File]::Exists($settings)) { throw }
        }
    }

    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = Join-Path $install 'Shadowless.exe'
    $start.WorkingDirectory = $install
    $start.UseShellExecute = $false
    $start.EnvironmentVariables['APPDATA'] = $roaming
    $start.EnvironmentVariables['LOCALAPPDATA'] = $local
    [void][Diagnostics.Process]::Start($start)
} catch {
    Write-Host "No se pudo iniciar Shadowless. $($_.Exception.Message)"
    exit 1
}
