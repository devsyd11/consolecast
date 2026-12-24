# Makes target\release\ConsoleCast-<version>-Setup.exe from the release build.
#
#   cargo build --release
#   powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 -Ffmpeg C:\path\to\ffmpeg.exe
#
# Needs NSIS 3 (https://nsis.sourceforge.io).

param([Parameter(Mandatory)][string]$Ffmpeg, [string]$MakeNsis)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$release = Join-Path $root 'target\release'
$version = [regex]::Match((Get-Content (Join-Path $root 'Cargo.toml') -Raw), '(?m)^version = "(.+?)"').Groups[1].Value

if (-not $MakeNsis) {
    $cmd = Get-Command makensis -ErrorAction SilentlyContinue
    $MakeNsis = if ($cmd) { $cmd.Source } else { 'C:\Program Files (x86)\NSIS\makensis.exe' }
}
if (-not (Test-Path $MakeNsis)) { throw 'NSIS was not found. Install it, or pass -MakeNsis.' }

# The Visual C++ runtime, so people don't have to install it.
$vswhere = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe'
$crt = & $vswhere -all -products * -property installationPath |
    ForEach-Object { Get-ChildItem (Join-Path $_ 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT') -Directory -ErrorAction SilentlyContinue } |
    Where-Object { Test-Path (Join-Path $_.FullName 'vcruntime140_1.dll') } |
    Sort-Object { (Get-Item (Join-Path $_.FullName 'vcruntime140.dll')).VersionInfo.FileVersionRaw } | Select-Object -Last 1
if (-not $crt) { throw 'The Visual C++ redistributable files were not found.' }

$stage = Join-Path $root 'target\installer'
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item (Join-Path $release 'consolecast.exe') $stage -Force
Copy-Item $Ffmpeg (Join-Path $stage 'ffmpeg.exe') -Force
Copy-Item (Join-Path $crt.FullName 'vcruntime140.dll'), (Join-Path $crt.FullName 'vcruntime140_1.dll') $stage -Force
Copy-Item (Join-Path $root 'LICENSE') (Join-Path $stage 'LICENSE.txt') -Force
Copy-Item (Join-Path $root 'installer\THIRD-PARTY.txt') $stage -Force

$out = Join-Path $release "ConsoleCast-$version-Setup.exe"
& $MakeNsis /V2 "/DVERSION=$version" "/DROOT=$root" "/DSTAGE=$stage" "/DOUT=$out" (Join-Path $root 'installer\consolecast.nsi')
if ($LASTEXITCODE -ne 0) { throw 'Making the installer failed' }
Write-Host "Made $out"
