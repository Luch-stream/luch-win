; Luch for Windows, installed for every user of this PC: Program Files, a Start menu shortcut for all, a firewall
; rule so nobody is asked to let Luch hear the TVs' answers, optionally starting with Windows for everyone, and an
; entry in Apps & features to remove it. Each user's own settings and pairings stay in their %APPDATA%\Luch.
;
;   makensis -DVERSION=0.5.0 -DEXE=path\to\luch-win.exe -DOUT=luch-win-setup.exe installer/luch-win.nsi

Unicode true
!include "MUI2.nsh"
!include "x64.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef EXE
  !define EXE "..\target\release\luch-win.exe"
!endif
!ifndef OUT
  !define OUT "luch-win-setup.exe"
!endif

!define APP "Luch"
!define UNINST "Software\Microsoft\Windows\CurrentVersion\Uninstall\Luch"
!define RUN "Software\Microsoft\Windows\CurrentVersion\Run"

Name "${APP}"
OutFile "${OUT}"
InstallDir "$PROGRAMFILES64\Luch"
InstallDirRegKey HKLM "${UNINST}" "InstallLocation"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Luch"
VIAddVersionKey "FileDescription" "Luch for Windows setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "GPL-3.0-or-later"

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION StartForThisUser
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Russian"

LangString SecApp ${LANG_ENGLISH} "Luch"
LangString SecApp ${LANG_RUSSIAN} "Luch"
LangString SecAuto ${LANG_ENGLISH} "Start with Windows for every user"
LangString SecAuto ${LANG_RUSSIAN} "Запускать вместе с Windows у всех пользователей"
LangString SecAppDesc ${LANG_ENGLISH} "The program, its Start menu shortcut and the firewall rule for finding TVs."
LangString SecAppDesc ${LANG_RUSSIAN} "Программа, ярлык в меню «Пуск» и правило брандмауэра для поиска ТВ."
LangString SecAutoDesc ${LANG_ENGLISH} "Luch goes into the notification area of everyone who signs in."
LangString SecAutoDesc ${LANG_RUSSIAN} "Luch появляется в области уведомлений у каждого, кто входит в Windows."

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Luch needs 64-bit Windows."
    Abort
  ${EndIf}
  SetRegView 64
FunctionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

; The tray runs as the person, not elevated like this installer: started through Explorer.
Function StartForThisUser
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\luch-win.exe"'
FunctionEnd

Section "!$(SecApp)" SecMain
  SectionIn RO
  ; A running Luch (this user's or another's) holds the file.
  nsExec::Exec 'taskkill /im luch-win.exe /f'
  Sleep 500
  SetOutPath "$INSTDIR"
  File "/oname=luch-win.exe" "${EXE}"
  File "/oname=README.md" "..\README.md"
  File "/oname=LICENSE.txt" "..\LICENSE"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  SetShellVarContext all
  CreateShortcut "$SMPROGRAMS\Luch.lnk" "$INSTDIR\luch-win.exe"

  ; Finding TVs listens for mDNS answers: allowed here once, for private and domain networks.
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Luch"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="Luch" dir=in action=allow program="$INSTDIR\luch-win.exe" profile=private,domain enable=yes'

  WriteRegStr HKLM "${UNINST}" "DisplayName" "Luch"
  WriteRegStr HKLM "${UNINST}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINST}" "Publisher" "Luch"
  WriteRegStr HKLM "${UNINST}" "URLInfoAbout" "https://github.com/Luch-stream/luch-win"
  WriteRegStr HKLM "${UNINST}" "DisplayIcon" "$INSTDIR\luch-win.exe"
  WriteRegStr HKLM "${UNINST}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINST}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINST}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINST}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINST}" "NoRepair" 1
  WriteRegDWORD HKLM "${UNINST}" "EstimatedSize" 8000
SectionEnd

Section "$(SecAuto)" SecAutostart
  WriteRegStr HKLM "${RUN}" "Luch" '"$INSTDIR\luch-win.exe" --autostart'
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} $(SecAppDesc)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecAutostart} $(SecAutoDesc)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  nsExec::Exec 'taskkill /im luch-win.exe /f'
  Sleep 500
  ; Explorer's menu of the user removing it, as `luch-win uninstall-shell` writes it; other users' stay until they
  ; run it themselves (their keys are in their own registry).
  nsExec::Exec '"$INSTDIR\luch-win.exe" uninstall-shell'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Luch"'
  DeleteRegValue HKLM "${RUN}" "Luch"
  DeleteRegKey HKLM "${UNINST}"
  SetShellVarContext all
  Delete "$SMPROGRAMS\Luch.lnk"
  Delete "$INSTDIR\luch-win.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
