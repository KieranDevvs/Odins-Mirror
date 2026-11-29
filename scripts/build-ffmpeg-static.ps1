<#
Builds the static FFmpeg that Odin's Mirror links into its exe, into
third_party\ffmpeg-static. Run once; afterwards cargo only links the cached
libraries. Re-run only to change FFmpeg's configuration or version.

Prerequisites already in third_party (see README): msys64 (portable MSYS2 with
make, diffutils, nasm, pkgconf), src\ffmpeg-9.1, and deps (nv-codec-headers,
AMF headers, static oneVPL). Needs Visual Studio with the C++ tools.
#>
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$tp = cmd /c "for %I in (""$root\third_party"") do @echo %~sI"   # 8.3 path: FFmpeg's build can't handle spaces
$msys = "$root\third_party\msys64"
$toUnix = { param($p) ($p -replace '\\', '/') -replace '^([A-Za-z]):', { '/' + $_.Groups[1].Value.ToLower() } }

# Load the Visual Studio x64 build environment into this process.
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
cmd /c "`"$vs\VC\Auxiliary\Build\vcvars64.bat`" >nul && set" | ForEach-Object {
    if ($_ -match '^([^=]+)=(.*)$') { Set-Item -Path "env:$($matches[1])" -Value $matches[2] }
}

# oneVPL dispatcher (Quick Sync), static and with the static C runtime (/MT).
# libvpl's CMake predates CMP0091, so CMAKE_MSVC_RUNTIME_LIBRARY alone is
# ignored: force the policy and pass the flags explicitly as well.
if (-not (Test-Path "$tp\deps\lib\vpl.lib") -or $env:REBUILD_VPL) {
    $flags = '/MT /O2 /DNDEBUG'
    cmake -S "$tp\src\libvpl" -B "$tp\build\libvpl" -A x64 `
        -DCMAKE_POLICY_DEFAULT_CMP0091=NEW -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded `
        "-DCMAKE_C_FLAGS_RELEASE=$flags" "-DCMAKE_CXX_FLAGS_RELEASE=$flags" `
        -DBUILD_SHARED_LIBS=OFF -DBUILD_TOOLS=OFF -DBUILD_EXAMPLES=OFF -DBUILD_TESTS=OFF `
        -DINSTALL_EXAMPLES=OFF -DINSTALL_DEV=ON "-DCMAKE_INSTALL_PREFIX=$tp\deps" | Out-Null
    cmake --build "$tp\build\libvpl" --config Release --target install -- /m /v:minimal
    if ($LASTEXITCODE -ne 0) { throw "oneVPL build failed" }
}

$env:MSYSTEM = 'MSYS'
$env:MSYS2_PATH_TYPE = 'inherit'   # keep cl.exe / link.exe on PATH
$env:CHERE_INVOKING = '1'
$script = & $toUnix "$root\scripts\ffmpeg-static.sh"
$args = @(
    (& $toUnix "$tp\src\ffmpeg-9.1"),
    (& $toUnix "$tp\deps"),
    (& $toUnix "$tp\ffmpeg-static"),
    (& $toUnix "$tp\build\ffmpeg")
)
& "$msys\usr\bin\bash.exe" -lc "sh '$script' $($args -join ' ')"
if ($LASTEXITCODE -ne 0) { throw "FFmpeg build failed ($LASTEXITCODE)" }

# FFmpeg's MSVC build names static libraries lib*.a; give the MSVC linker the
# names it looks for (avcodec.lib, ...), and add oneVPL alongside.
$lib = "$root\third_party\ffmpeg-static\lib"
Get-ChildItem $lib -Filter 'lib*.a' | ForEach-Object {
    Copy-Item $_.FullName (Join-Path $lib (($_.BaseName -replace '^lib', '') + '.lib')) -Force
}
Copy-Item "$root\third_party\deps\lib\vpl.lib" $lib -Force
Write-Host "static FFmpeg ready in third_party\ffmpeg-static"
