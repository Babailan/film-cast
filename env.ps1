# Dot-source before building or running:  . .\env.ps1
# Points cargo and the built binaries at the GStreamer MSVC install.
$gst = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
if (-not $gst) {
    foreach ($c in @("$env:LOCALAPPDATA\Programs\gstreamer\1.0\msvc_x86_64\",
                     "C:\Program Files\gstreamer\1.0\msvc_x86_64\",
                     "C:\gstreamer\1.0\msvc_x86_64\")) {
        if (Test-Path "$c\bin\gst-inspect-1.0.exe") { $gst = $c; break }
    }
}
if (-not $gst) { throw "GStreamer (MSVC x86_64, with development files) not found. Set GSTREAMER_1_0_ROOT_MSVC_X86_64." }
$gst = $gst.TrimEnd('\') + '\'
$env:GSTREAMER_1_0_ROOT_MSVC_X86_64 = $gst
$env:PKG_CONFIG = "${gst}bin\pkg-config.exe"
$env:PKG_CONFIG_PATH = "${gst}lib\pkgconfig"
$env:PATH = "${gst}bin;$env:USERPROFILE\.cargo\bin;$env:PATH"
Write-Host "GStreamer: $gst"
