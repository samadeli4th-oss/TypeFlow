# Builds the release app, then the setup wizard that carries it (Inno Setup 6):
#   dist\TypeFlow-Setup-<version>.exe
#
#   powershell -ExecutionPolicy Bypass -File tools\build-installer.ps1        # MSVC toolchain
#   powershell -ExecutionPolicy Bypass -File tools\build-installer.ps1 -Gnu   # GNU toolchain
#
# -Gnu builds with the stable-x86_64-pc-windows-gnu toolchain, which needs no
# Visual Studio (rustup toolchain install stable-x86_64-pc-windows-gnu).
# Needs Inno Setup 6 (https://jrsoftware.org/isinfo.php, or
# `winget install JRSoftware.InnoSetup`); -Iscc points at ISCC.exe if it isn't
# in the usual place.
param([switch]$Gnu, [string]$Iscc)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

if (-not $Iscc) {
    $Iscc = @(
        (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source,
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
    ) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
}
if (-not $Iscc) { throw 'Inno Setup 6 (ISCC.exe) not found. Install it or pass -Iscc <path>.' }

$cargo = @('build', '--release')
$target = Join-Path $root 'target'
if ($Gnu) {
    $cargo = @('+stable-x86_64-pc-windows-gnu') + $cargo
    $target = Join-Path $target 'gnu'
}

Push-Location $root
try {
    & cargo @cargo --target-dir $target
    if ($LASTEXITCODE -ne 0) { throw 'building TypeFlow failed' }

    $version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
    $exe = Join-Path $target 'release\typeflow.exe'
    & $Iscc /Q "/DAppVersion=$version" "/DAppExe=$exe" (Join-Path $root 'installer\TypeFlow.iss')
    if ($LASTEXITCODE -ne 0) { throw 'building the setup failed' }
    Write-Host "Installer: $(Join-Path $root "dist\TypeFlow-Setup-$version.exe")"
} finally {
    Pop-Location
}
