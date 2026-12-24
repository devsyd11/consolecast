; ConsoleCast-Setup.exe. Built by scripts\package-windows.ps1, which passes
; VERSION, STAGE (the folder with the files to install) and OUT.
; Installs for the current user only, so Windows doesn't ask for an admin.

Unicode true
SetCompressor /SOLID lzma
!include MUI2.nsh
!include LogicLib.nsh
!include FileFunc.nsh
!include x64.nsh

!define APP "ConsoleCast"
!define UNINST "Software\Microsoft\Windows\CurrentVersion\Uninstall\ConsoleCast"

Name "${APP}"
OutFile "${OUT}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\ConsoleCast"
InstallDirRegKey HKCU "${UNINST}" "InstallLocation"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP}"
VIAddVersionKey "FileDescription" "${APP} Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "AGPL-3.0"

!define MUI_ICON "${ROOT}\assets\consolecast.ico"
!define MUI_UNICON "${ROOT}\assets\consolecast.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\consolecast.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Open ConsoleCast"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Windows won't replace or delete a program that's running. Ask the user to
; close it (it may be live) rather than closing it for them.
!macro WaitUntilClosed
  ${DoWhile} ${FileExists} "$INSTDIR\consolecast.exe"
    ClearErrors
    FileOpen $0 "$INSTDIR\consolecast.exe" a
    ${IfNot} ${Errors}
      FileClose $0
      ${ExitDo}
    ${EndIf}
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "ConsoleCast is open. Close it, then click Retry." /SD IDCANCEL IDRETRY +3
      SetErrorLevel 2
      Quit
  ${Loop}
!macroend

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "ConsoleCast needs 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
FunctionEnd

Section "ConsoleCast" SecApp
  SectionIn RO
  !insertmacro WaitUntilClosed
  SetOutPath "$INSTDIR"
  File "${STAGE}\consolecast.exe"
  File "${STAGE}\ffmpeg.exe"
  File "${STAGE}\vcruntime140.dll"
  File "${STAGE}\vcruntime140_1.dll"
  File "${STAGE}\LICENSE.txt"
  File "${STAGE}\THIRD-PARTY.txt"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\ConsoleCast.lnk" "$INSTDIR\consolecast.exe"

  WriteRegStr HKCU "${UNINST}" "DisplayName" "${APP}"
  WriteRegStr HKCU "${UNINST}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST}" "DisplayIcon" "$INSTDIR\consolecast.exe"
  WriteRegStr HKCU "${UNINST}" "Publisher" "Sydney Ricafort"
  WriteRegStr HKCU "${UNINST}" "URLInfoAbout" "https://github.com/devsyd11/consolecast"
  WriteRegStr HKCU "${UNINST}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINST}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "${UNINST}" "EstimatedSize" $0
SectionEnd

Section "Desktop shortcut" SecDesktop
  CreateShortcut "$DESKTOP\ConsoleCast.lnk" "$INSTDIR\consolecast.exe"
SectionEnd

; Settings (%APPDATA%\ConsoleCast) stay, so installing again picks up where
; the user left off. Only files this installer made are removed.
Section "Uninstall"
  !insertmacro WaitUntilClosed
  Delete "$INSTDIR\consolecast.exe"
  Delete "$INSTDIR\ffmpeg.exe"
  Delete "$INSTDIR\vcruntime140.dll"
  Delete "$INSTDIR\vcruntime140_1.dll"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD-PARTY.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\ConsoleCast.lnk"
  Delete "$DESKTOP\ConsoleCast.lnk"
  DeleteRegKey HKCU "${UNINST}"
SectionEnd
