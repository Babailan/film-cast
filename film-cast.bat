@echo off
rem Double-click launcher for the film-cast desktop app.
rem Puts GStreamer's bin folder on PATH, then starts the release build.
setlocal
set "GST=%GSTREAMER_1_0_ROOT_MSVC_X86_64%"
if "%GST%"=="" set "GST=%LOCALAPPDATA%\Programs\gstreamer\1.0\msvc_x86_64\"
if not exist "%GST%bin\gstreamer-1.0-0.dll" set "GST=%ProgramFiles%\gstreamer\1.0\msvc_x86_64\"
if not exist "%GST%bin\gstreamer-1.0-0.dll" (
  echo GStreamer not found. Install it with: winget install gstreamerproject.gstreamer
  pause
  exit /b 1
)
set "PATH=%GST%bin;%PATH%"
set "EXE=%~dp0target\release\film-cast-gui.exe"
if not exist "%EXE%" (
  echo %EXE% is missing. Build it first: cd app ; npm install ; npm run build ; cd .. ; . .\env.ps1 ; cargo build --release --workspace
  pause
  exit /b 1
)
start "" "%EXE%" %*
