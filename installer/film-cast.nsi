; film-cast Windows installer (NSIS 3).
;
; Built by package.ps1, which passes:
;   /DVERSION=x.y.z      version from Cargo.toml
;   /DSOURCE=<dir>       the packaged folder (dist\film-cast)
;   /DOUTFILE=<file>     installer path
;
; Installs the self-contained package (programs + bundled GStreamer) to
; Program Files, adds Start Menu / desktop shortcuts, a Windows Firewall rule
; for film-cast (the TV fetches the stream from this PC), and an entry
; in Settings > Apps for uninstalling.

Unicode true
SetCompressor /SOLID lzma

!ifndef VERSION
  !error "Pass /DVERSION=x.y.z"
!endif
!ifndef SOURCE
  !error "Pass /DSOURCE=<packaged folder>"
!endif
!ifndef OUTFILE
  !define OUTFILE "film-cast-setup-${VERSION}.exe"
!endif

!define APP "film-cast"
; What people see: Start menu, Installed apps, the installer.
!define NAME "Film Cast"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP}"
!define FW_RULE "film-cast"
; The app's icon on the installer and uninstaller too.
!define MUI_ICON "${__FILEDIR__}\..\app\src-tauri\icons\icon.ico"
!define MUI_UNICON "${__FILEDIR__}\..\app\src-tauri\icons\icon.ico"

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

Name "${NAME}"
OutFile "${OUTFILE}"
InstallDir "$PROGRAMFILES64\${APP}"
InstallDirRegKey HKLM "${UNINST_KEY}" "InstallLocation"
RequestExecutionLevel admin
BrandingText "${NAME} ${VERSION}"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${NAME}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${NAME} installer"
VIAddVersionKey "LegalCopyright" "MIT licence"

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\film-cast-gui.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Start ${NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${SOURCE}\LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "${NAME} needs 64-bit Windows."
    Abort
  ${EndIf}
  SetRegView 64
  ; The app's window is drawn by Microsoft Edge WebView2 (part of Windows 11
  ; and current Windows 10). Warn when it is missing instead of failing later.
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${If} $0 == ""
    ReadRegStr $0 HKCU "Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${EndIf}
  ${If} $0 == ""
  ${OrIf} $0 == "0.0.0.0"
    MessageBox MB_ICONEXCLAMATION|MB_OKCANCEL "${NAME} needs the Microsoft Edge WebView2 Runtime, which is not installed on this PC.$\r$\n$\r$\nInstall it from https://go.microsoft.com/fwlink/p/?LinkId=2124703 and run ${NAME} afterwards. Continue installing?" IDOK webview_ok
    Abort
    webview_ok:
  ${EndIf}
FunctionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

Section "${NAME} (required)" SecMain
  SectionIn RO
  SetShellVarContext all

  ; Upgrade: drop the old files first so removed plugins/DLLs don't linger.
  RMDir /r "$INSTDIR\gstreamer"
  RMDir /r "$INSTDIR\tesseract"

  SetOutPath "$INSTDIR"
  File /r "${SOURCE}\*.*"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Shortcuts of versions named film-cast.
  RMDir /r "$SMPROGRAMS\${APP}"
  Delete "$DESKTOP\film-cast.lnk"
  CreateDirectory "$SMPROGRAMS\${NAME}"
  CreateShortcut "$SMPROGRAMS\${NAME}\${NAME}.lnk" "$INSTDIR\film-cast-gui.exe" "" "$INSTDIR\film-cast-gui.exe" 0
  CreateShortcut "$SMPROGRAMS\${NAME}\Uninstall ${NAME}.lnk" "$INSTDIR\uninstall.exe"

  ; Apps & features entry.
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayName" "${NAME}"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINST_KEY}" "Publisher" "${NAME}"
  WriteRegStr HKLM "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\film-cast-gui.exe"
  WriteRegStr HKLM "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKLM "${UNINST_KEY}" "URLInfoAbout" "https://github.com/Babailan/film-cast"
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKLM "${UNINST_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Allow through Windows Firewall" SecFirewall
  ; The TV connects to this PC to fetch the stream; without a rule Windows
  ; asks on first use. Private and Public profiles: Windows often marks a home
  ; Wi-Fi as Public, and the rule is limited to film-cast's own programs.
  nsExec::Exec 'netsh advfirewall firewall delete rule name="${FW_RULE}"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="${FW_RULE}" dir=in action=allow profile=private,public enable=yes program="$INSTDIR\film-cast-gui.exe"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="${FW_RULE}" dir=in action=allow profile=private,public enable=yes program="$INSTDIR\film-cast.exe"'
SectionEnd

Section "Desktop shortcut" SecDesktop
  SetShellVarContext all
  CreateShortcut "$DESKTOP\${NAME}.lnk" "$INSTDIR\film-cast-gui.exe" "" "$INSTDIR\film-cast-gui.exe" 0
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} "The ${NAME} app, command-line tool and its bundled GStreamer."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecFirewall} "Let TVs on your network fetch the stream from this PC (${NAME} programs only)."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Put a ${NAME} shortcut on the desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  SetShellVarContext all
  nsExec::Exec 'netsh advfirewall firewall delete rule name="${FW_RULE}"'

  Delete "$DESKTOP\${NAME}.lnk"
  Delete "$DESKTOP\film-cast.lnk"
  RMDir /r "$SMPROGRAMS\${NAME}"
  RMDir /r "$SMPROGRAMS\${APP}"

  RMDir /r "$INSTDIR\gstreamer"
  RMDir /r "$INSTDIR\tesseract"
  Delete "$INSTDIR\film-cast-gui.exe"
  Delete "$INSTDIR\film-cast.exe"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD-PARTY.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  ; GStreamer plugin cache and the app window's data (library, settings) of
  ; the user running the uninstaller.
  SetShellVarContext current
  RMDir /r "$LOCALAPPDATA\film-cast"
  RMDir /r "$LOCALAPPDATA\io.github.babailan.filmcast"

  DeleteRegKey HKLM "${UNINST_KEY}"
SectionEnd
