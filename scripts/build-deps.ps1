# Builds chiaki-ng's core library (libchiaki) and its C dependencies once.
# cargo build links the results; re-run this only after updating chiaki-ng.
#
#   powershell -ExecutionPolicy Bypass -File scripts\build-deps.ps1

# -OnlyVcpkg stops after the vcpkg libraries, the slow part.

param([switch]$OnlyVcpkg)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$tp = Join-Path $root 'third_party'
$vcpkg = Join-Path $tp 'vcpkg'
$triplet = 'x64-windows-static-md'

function Find-CMake {
    $cmd = Get-Command cmake -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $vswhere = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        foreach ($vs in & $vswhere -all -products * -property installationPath) {
            $c = Join-Path $vs 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
            if (Test-Path $c) { return $c }
        }
    }
    throw 'CMake not found. Install the "C++ CMake tools" Visual Studio component.'
}

function Find-Generator {
    $vswhere = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe'
    $ver = (& $vswhere -latest -products * -property catalog_productLineVersion)
    switch ($ver) {
        '2022' { return 'Visual Studio 17 2022' }
        '2019' { return 'Visual Studio 16 2019' }
        default { return 'Visual Studio 16 2019' }
    }
}

if (-not (Test-Path (Join-Path $vcpkg 'vcpkg.exe'))) {
    & (Join-Path $vcpkg 'bootstrap-vcpkg.bat') -disableMetrics
}

# OpenSSL needs a native Windows Perl. vcpkg would download its own from
# GitHub releases (very slow on some networks), so we use a portable
# Strawberry Perl in third_party\tools\strawberry via an overlay triplet.
$perl = Join-Path $tp 'tools\strawberry\perl\bin\perl.exe'
$overlay = Join-Path $tp 'triplets'
$overlayArgs = @()
if (Test-Path $perl) {
    New-Item -ItemType Directory -Force $overlay | Out-Null
    $base = Get-Content (Join-Path $vcpkg "triplets\$triplet.cmake") -Raw
    $perlCmake = $perl -replace '\\', '/'
    Set-Content -Encoding ascii (Join-Path $overlay "$triplet.cmake") ($base + "`nset(PERL `"$perlCmake`")`n")
    $overlayArgs = @("--overlay-triplets=$overlay")
}

Write-Host '==> vcpkg: openssl json-c libevent miniupnpc opus pkgconf protobuf'
& (Join-Path $vcpkg 'vcpkg.exe') install openssl json-c libevent miniupnpc opus pkgconf protobuf --triplet $triplet @overlayArgs --disable-metrics
if ($LASTEXITCODE -ne 0) { throw 'vcpkg install failed' }
if ($OnlyVcpkg) { return }

python -c "import google.protobuf" 2>$null
if ($LASTEXITCODE -ne 0) { python -m pip install --user protobuf }

$cmake = Find-CMake
$gen = Find-Generator
$build = Join-Path $tp 'build\chiaki'
$installed = Join-Path $vcpkg "installed\$triplet"
$pkgconf = Join-Path $installed 'tools\pkgconf\pkgconf.exe'

Write-Host "==> configuring chiaki-ng ($gen)"
# chiaki-ng uses C99 variable-length arrays, which MSVC's cl.exe rejects:
# build with clang-cl (VS component "C++ Clang tools for Windows").
# gf-complete calls __cpuidex without including intrin.h. Clang 16 and later
# (Visual Studio 2022) refuse that, so include it for every C file (/FI).
& $cmake -S (Join-Path $tp 'chiaki-ng') -B $build -G $gen -A x64 -T ClangCL `
    "-DCMAKE_TOOLCHAIN_FILE=$vcpkg\scripts\buildsystems\vcpkg.cmake" `
    "-DVCPKG_TARGET_TRIPLET=$triplet" `
    '-DVCPKG_MANIFEST_MODE=OFF' `
    "-DPKG_CONFIG_EXECUTABLE=$pkgconf" `
    "-DPROTOC=$(Join-Path $installed 'tools\protobuf\protoc.exe')" `
    '-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL' `
    '-DCMAKE_POLICY_DEFAULT_CMP0091=NEW' `
    '-DCMAKE_C_FLAGS=/DWIN32 /D_WINDOWS /W3 /FIintrin.h' `
    '-DCHIAKI_ENABLE_TESTS=OFF' '-DCHIAKI_ENABLE_CLI=OFF' '-DCHIAKI_ENABLE_GUI=OFF' `
    '-DCHIAKI_ENABLE_SETSU=OFF' '-DCHIAKI_ENABLE_STEAMDECK_NATIVE=OFF' `
    '-DCHIAKI_ENABLE_SPEEX=OFF' '-DCHIAKI_ENABLE_FFMPEG_DECODER=OFF' `
    '-DCHIAKI_ENABLE_PI_DECODER=OFF' '-DCHIAKI_ENABLE_STEAM_SHORTCUT=OFF' `
    '-DCHIAKI_LIB_ENABLE_OPUS=ON' `
    '-DCURL_ZLIB=OFF' '-DCMAKE_DISABLE_FIND_PACKAGE_ZLIB=ON' '-DCURL_USE_LIBPSL=OFF'
if ($LASTEXITCODE -ne 0) { throw 'CMake configure failed' }

Write-Host '==> building libchiaki'
# nanopb's generator looks for protoc on PATH.
$env:Path = (Join-Path $installed 'tools\protobuf') + ';' + $env:Path
& $cmake --build $build --config Release --target chiaki-lib --parallel
if ($LASTEXITCODE -ne 0) { throw 'libchiaki build failed' }

Write-Host 'Done. Now run: cargo build --release'
