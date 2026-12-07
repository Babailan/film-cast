<#
.SYNOPSIS
  Build film-cast and package it with its own copy of GStreamer, so it runs on
  a PC without GStreamer installed.

.DESCRIPTION
  Produces dist\film-cast\, dist\film-cast-win64.zip and, when NSIS is
  installed, the installer dist\film-cast-setup-<version>.exe
  (installer\film-cast.nsi). The folder holds:

    film-cast-gui.exe, film-cast.exe     the programs
    tesseract\                           Tesseract OCR + English data, when
                                         installed here (picture subtitles)
    vcruntime140*.dll, msvcp140*.dll     Visual C++ runtime (app-local)
    gstreamer\bin\                       GStreamer, GLib and FFmpeg DLLs
    gstreamer\lib\gstreamer-1.0\         only the plugins film-cast uses
    gstreamer\bin\gst-plugin-scanner.exe plugin scanner

  Only the plugins listed in $Plugins are copied. DLLs are found by walking
  the import tables of the programs, plugins and scanner (dumpbin), so the
  bundle carries exactly what they load.

  Needs: the GStreamer MSVC x86_64 install (as for building), Visual Studio
  C++ build tools (dumpbin), Rust and Node.js (for the app's web front end,
  app\, which is built into film-cast-gui.exe). The installer needs NSIS 3
  (winget install NSIS.NSIS); without it only the folder and zip are made.

.EXAMPLE
  .\package.ps1
  .\package.ps1 -SkipBuild -NoZip -NoInstaller
#>
param(
    [string]$Output = (Join-Path $PSScriptRoot 'dist\film-cast'),
    [switch]$SkipBuild,
    [switch]$NoZip,
    [switch]$NoInstaller
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Plugins film-cast needs. Element -> plugin, for reference:
#   filesrc queue capsfilter fakesink typefind  coreelements
#   parsebin decodebin uridecodebin (probing)   playback, typefindfunctions
#   h264/h265parse + video stream parsers       videoparsersbad
#   aacparse ac3parse dcaparse mpegaudioparse   audioparsers
#   h264/h265timestamper                        codectimestamper
#   hlscmafsink / cmafmux                       hlssink3, isobmff
#   deinterlace videoconvert videoscale         deinterlace, videoconvertscale
#   audioconvert audioresample                  audioconvert, audioresample
#   nvh264enc nvh265enc + NVDEC                 nvcodec
#   amfh264enc                                  amfcodec
#   qsvh264enc (when the install has it)        qsv
#   x264enc (CPU fallback, GPL)                 x264
#   avdec_* avenc_aac (FFmpeg)                  libav
#   voaacenc fdkaacenc (AAC fallbacks)          voaacenc, fdkaac
#   container readers                           matroska isomp4 mpegtsdemux
#                                               mpegpsdemux avi asf flv ogg
#                                               id3demux apetag wavparse
#   ssaparse (ASS track language when probing)  subparse
#   appsrc/appsink (app thumbnails: playbin      app
#   convert-sample)
#   decoders besides FFmpeg                     dav1d vpx opus vorbis flac
#                                               mpg123 d3d11 d3d12
#   dvdspu (PGS/VobSub burn-in)                 dvdspu
#   dvbsuboverlay (DVB burn-in)                 dvbsuboverlay
$Plugins = @(
    'coreelements', 'playback', 'typefindfunctions',
    'videoparsersbad', 'audioparsers', 'codectimestamper',
    'hlssink3', 'isobmff',
    'deinterlace', 'videoconvertscale', 'audioconvert', 'audioresample',
    'nvcodec', 'amfcodec', 'qsv', 'x264', 'libav', 'voaacenc', 'fdkaac',
    'matroska', 'isomp4', 'mpegtsdemux', 'mpegpsdemux', 'avi', 'asf', 'flv',
    'ogg', 'id3demux', 'apetag', 'wavparse', 'subparse', 'app',
    'dav1d', 'vpx', 'opus', 'vorbis', 'flac', 'mpg123', 'd3d11', 'd3d12',
    'dvdspu', 'dvbsuboverlay'
)
# Visual C++ runtime DLLs: copied next to the programs from System32.
$VcRuntime = '^(vcruntime140(_1)?|msvcp140(_\d|_atomic_wait|_codecvt_ids)?|concrt140)\.dll$'

function Find-GStreamer {
    $candidates = @(
        $env:GSTREAMER_1_0_ROOT_MSVC_X86_64,
        (Join-Path $env:LOCALAPPDATA 'Programs\gstreamer\1.0\msvc_x86_64'),
        (Join-Path $env:ProgramFiles 'gstreamer\1.0\msvc_x86_64'),
        (Join-Path $env:SystemDrive 'gstreamer\1.0\msvc_x86_64')
    ) | Where-Object { $_ }
    foreach ($c in $candidates) {
        if (Test-Path (Join-Path $c 'bin\gstreamer-1.0-0.dll')) { return (Resolve-Path $c).Path }
    }
    throw 'GStreamer (MSVC x86_64) not found. Install it with: winget install gstreamerproject.gstreamer'
}

function Find-Dumpbin {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $vs = & $vswhere -latest -products * -property installationPath
        $d = Get-ChildItem "$vs\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe" -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending | Select-Object -First 1
        if ($d) { return $d.FullName }
    }
    $cmd = Get-Command dumpbin.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw 'dumpbin.exe not found (install Visual Studio C++ build tools).'
}

# DLL names a PE file imports, including delay-loaded ones.
function Get-Imports([string]$file) {
    & $script:Dumpbin /nologo /dependents $file |
        Where-Object { $_ -match '^\s{4}(\S+\.dll)\s*$' } |
        ForEach-Object { $Matches[1] }
}

$root = $PSScriptRoot
$gst = Find-GStreamer
$script:Dumpbin = Find-Dumpbin
Write-Host "GStreamer: $gst"

if (-not $SkipBuild) {
    . (Join-Path $root 'env.ps1')
    # npm and cargo print progress on stderr; Windows PowerShell turns that
    # into errors when output is redirected. Exit codes are checked instead.
    $ErrorActionPreference = 'Continue'
    # The desktop app embeds its front end: build app\dist first.
    Push-Location (Join-Path $root 'app')
    try {
        if (-not (Test-Path node_modules)) {
            npm ci --no-fund --no-audit
            if ($LASTEXITCODE -ne 0) { throw 'npm ci failed' }
        }
        npm run build
        if ($LASTEXITCODE -ne 0) { throw 'front-end build failed' }
    } finally { Pop-Location }
    Push-Location $root
    try {
        cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    } finally { Pop-Location }
    $ErrorActionPreference = 'Stop'
}

if (Test-Path $Output) { Remove-Item $Output -Recurse -Force }
$binOut = New-Item -ItemType Directory -Force (Join-Path $Output 'gstreamer\bin')
$pluginOut = New-Item -ItemType Directory -Force (Join-Path $Output 'gstreamer\lib\gstreamer-1.0')

# Programs, plugins and the scanner: the roots of the dependency walk.
$queue = [System.Collections.Generic.Queue[string]]::new()
foreach ($exe in 'film-cast-gui.exe', 'film-cast.exe') {
    $src = Join-Path $root "target\release\$exe"
    if (-not (Test-Path $src)) { throw "$src is missing; build first" }
    Copy-Item $src $Output
    $queue.Enqueue((Join-Path $Output $exe))
}
$missing = @()
foreach ($p in $Plugins) {
    $src = Join-Path $gst "lib\gstreamer-1.0\gst$p.dll"
    if (Test-Path $src) {
        Copy-Item $src $pluginOut
        $queue.Enqueue((Join-Path $pluginOut "gst$p.dll"))
    } else { $missing += $p }
}
$scanner = Join-Path $gst 'libexec\gstreamer-1.0\gst-plugin-scanner.exe'
# In bin, not libexec: Windows searches an exe's own folder first, so the
# scanner always loads the bundled DLLs (see prefer_dll_dir in src\lib.rs).
Copy-Item $scanner $binOut
$queue.Enqueue((Join-Path $binOut 'gst-plugin-scanner.exe'))

# Walk imports: GStreamer's own DLLs go to gstreamer\bin, the VC runtime next
# to the programs; everything else must be a Windows system DLL.
$seen = @{}
$system = @{}
while ($queue.Count -gt 0) {
    foreach ($dll in Get-Imports $queue.Dequeue()) {
        $key = $dll.ToLowerInvariant()
        if ($seen.ContainsKey($key)) { continue }
        $seen[$key] = $true
        if ($key -match $VcRuntime) {
            $src = Join-Path $env:SystemRoot "System32\$dll"
            if (-not (Test-Path $src)) { $src = Join-Path $gst "bin\$dll" }
            Copy-Item $src $Output
            continue
        }
        $src = Join-Path $gst "bin\$dll"
        if (Test-Path $src) {
            Copy-Item $src $binOut
            $queue.Enqueue((Join-Path $binOut $dll))
        } else {
            $system[$key] = $true
        }
    }
}
# Every non-bundled import must exist on a stock Windows install.
$unresolved = $system.Keys | Where-Object {
    $_ -notmatch '^(api|ext)-ms-' -and
    -not (Test-Path (Join-Path $env:SystemRoot "System32\$_"))
}
if ($unresolved) { throw "Imports found neither in GStreamer nor in Windows: $($unresolved -join ', ')" }

Copy-Item (Join-Path $root 'README.md'), (Join-Path $root 'LICENSE') $Output
@"
film-cast bundles third-party software in the gstreamer folder:

- GStreamer, GLib and their plugins: LGPL-2.1-or-later.
  https://gstreamer.freedesktop.org/  (source: https://gitlab.freedesktop.org/gstreamer)
- FFmpeg libraries (avcodec, avformat, avutil, ...): LGPL-2.1-or-later.
  https://ffmpeg.org/
- x264 (gstx264.dll and its x264 library): GPL-2.0-or-later.
  https://www.videolan.org/developers/x264.html
  Delete gstreamer\lib\gstreamer-1.0\gstx264.dll to ship without GPL code;
  film-cast then needs a GPU encoder (NVIDIA, AMD or Intel) to convert video.
- Other libraries shipped by the GStreamer project (dav1d, libvpx, opus,
  vorbis, flac, mpg123, ...) under their own open-source licences.
- Microsoft Visual C++ runtime DLLs, redistributable under the Visual Studio
  licence terms.
- Tauri, Svelte, Tailwind CSS, shadcn-svelte and bits-ui (the desktop app's window and
  front end, built into film-cast-gui.exe): MIT / Apache-2.0.
  The window is drawn by Microsoft Edge WebView2, which is part of Windows.

The GStreamer binaries are the unmodified official MSVC x86_64 build from
$gst
"@ | Set-Content (Join-Path $Output 'THIRD-PARTY.txt') -Encoding utf8

# Tesseract reads picture subtitles (PGS, VobSub) as text. Bundled as its
# own folder: tesseract.exe, the DLLs next to it, English data only.
# Without it the app still runs; picture subtitles are then burned in.
$tess = @(
    $env:FILM_CAST_TESSERACT,
    (Join-Path $env:ProgramFiles 'Tesseract-OCR\tesseract.exe'),
    (Join-Path ${env:ProgramFiles(x86)} 'Tesseract-OCR\tesseract.exe'),
    (Join-Path $env:LOCALAPPDATA 'Programs\Tesseract-OCR\tesseract.exe')
) | Where-Object { $_ -and (Test-Path $_ -PathType Leaf) } | Select-Object -First 1
if ($tess) {
    $tessDir = Split-Path $tess
    $tessOut = New-Item -ItemType Directory -Force (Join-Path $Output 'tesseract\tessdata')
    Copy-Item $tess (Split-Path $tessOut)
    Copy-Item (Join-Path $tessDir '*.dll') (Split-Path $tessOut)
    $eng = Join-Path $tessDir 'tessdata\eng.traineddata'
    if (-not (Test-Path $eng)) { throw "$eng is missing: install Tesseract with English data" }
    Copy-Item $eng $tessOut
    @"

- Tesseract OCR (tesseract folder, reads picture subtitles as text):
  Apache-2.0. https://github.com/tesseract-ocr/tesseract
  With Leptonica (BSD-2-Clause) and the image libraries it ships with.
  Copied from $tessDir
"@ | Add-Content (Join-Path $Output 'THIRD-PARTY.txt') -Encoding utf8
    Write-Host "Tesseract: $tessDir"
} else {
    Write-Host 'Tesseract not found: picture subtitles will be burned in (winget install UB-Mannheim.TesseractOCR).'
}

$size = (Get-ChildItem $Output -Recurse -File | Measure-Object Length -Sum).Sum
$files = (Get-ChildItem $Output -Recurse -File).Count
Write-Host ("Packaged {0} files, {1:N0} MB -> {2}" -f $files, ($size / 1MB), $Output)
if ($missing) { Write-Host "Plugins not in this GStreamer install (skipped): $($missing -join ', ')" }

if (-not $NoZip) {
    $zip = Join-Path (Split-Path $Output) 'film-cast-win64.zip'
    if (Test-Path $zip) { Remove-Item $zip }
    Compress-Archive -Path $Output -DestinationPath $zip -CompressionLevel Optimal
    Write-Host ("Zip: {0} ({1:N0} MB)" -f $zip, ((Get-Item $zip).Length / 1MB))
}

if (-not $NoInstaller) {
    $makensis = @(
        (Join-Path ${env:ProgramFiles(x86)} 'NSIS\makensis.exe'),
        (Join-Path $env:ProgramFiles 'NSIS\makensis.exe')
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $makensis) {
        $cmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
        if ($cmd) { $makensis = $cmd.Source }
    }
    if (-not $makensis) {
        Write-Host 'NSIS not found: installer skipped (winget install NSIS.NSIS).'
    } else {
        $version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' |
            Select-Object -First 1).Matches[0].Groups[1].Value
        $setup = Join-Path (Split-Path $Output) "film-cast-setup-$version.exe"
        & $makensis /V2 "/DVERSION=$version" "/DSOURCE=$Output" "/DOUTFILE=$setup" (Join-Path $root 'installer\film-cast.nsi')
        if ($LASTEXITCODE -ne 0) { throw 'makensis failed' }
        Write-Host ("Installer: {0} ({1:N0} MB)" -f $setup, ((Get-Item $setup).Length / 1MB))
        # Signature the app checks before installing an update by itself.
        node (Join-Path $root 'scripts\update-signing.mjs') sign $setup $version
        if ($LASTEXITCODE -ne 0) { throw 'signing the installer failed' }
    }
}