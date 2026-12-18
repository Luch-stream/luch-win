; Luch for Windows, installed for every user of this PC: Program Files, a Start menu shortcut for all, a firewall
; rule so nobody is asked to let Luch hear the TVs' answers, the browser extension's link for every user and browser,
; optionally starting with Windows for everyone, and an entry in Apps & features to remove it. Each user's own
; settings and pairings stay in their %APPDATA%\Luch, through updates too.
;
;   makensis -INPUTCHARSET UTF8 -DVERSION=0.7.9 -DEXE=path\to\luch-win.exe -DOUT=luch-win-setup.exe installer/luch-win.nsi
;
; UTF-8 with a BOM, and said so on the command line too: makensis reads a file without either in the build
; machine's own codepage, and the Russian and Ukrainian strings would come out garbled.
;
; Run with /S it asks nothing (the tray's update runs it so: /S /restart, and Luch starts again when it is done).
; Over an installed Luch it keeps its folder and whether it starts with Windows.

Unicode true
!include "MUI2.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"
!include "Sections.nsh"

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
RequestExecutionLevel admin
SetCompressor /SOLID lzma
BrandingText "Luch ${VERSION}"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Luch"
VIAddVersionKey "FileDescription" "Luch for Windows setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "GPL-3.0-or-later"

Var Restart

; As few questions as there can be: what it is, whether it starts with Windows, done.
!define MUI_ABORTWARNING
!define MUI_ICON "..\assets\luch.ico"
!define MUI_UNICON "..\assets\luch.ico"
!define MUI_WELCOMEFINISHPAGE_BITMAP "welcome.bmp"
!define MUI_WELCOMEPAGE_TEXT "$(Welcome)"
!define MUI_COMPONENTSPAGE_NODESC
!define MUI_COMPONENTSPAGE_TEXT_TOP "$(Components)"
!define MUI_FINISHPAGE_TEXT "$(Finish)"
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION StartForThisUser
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Russian"
!insertmacro MUI_LANGUAGE "Ukrainian"

LangString SecApp ${LANG_ENGLISH} "Luch"
LangString SecApp ${LANG_RUSSIAN} "Луч"
LangString SecApp ${LANG_UKRAINIAN} "Luch"
LangString SecAuto ${LANG_ENGLISH} "Start Luch with Windows"
LangString SecAuto ${LANG_RUSSIAN} "Запускать Луч вместе с Windows"
LangString SecAuto ${LANG_UKRAINIAN} "Запускати Luch разом із Windows"
LangString Held ${LANG_ENGLISH} "Luch is still running and could not be closed. Quit Luch (its icon next to the clock) and run the setup again."
LangString Held ${LANG_RUSSIAN} "Луч всё ещё работает, и закрыть его не удалось. Выйдите из Луча (значок у часов) и запустите установку снова."
LangString Held ${LANG_UKRAINIAN} "Luch досі працює, і закрити його не вдалося. Вимкніть Luch (значок біля годинника) і запустіть встановлення знову."
LangString Welcome ${LANG_ENGLISH} "Luch shows this computer's screen on your TV.$\r$\n$\r$\nClick Next, then Install."
LangString Welcome ${LANG_RUSSIAN} "Луч показывает экран этого компьютера на телевизоре.$\r$\n$\r$\nНажмите «Далее», затем «Установить»."
LangString Welcome ${LANG_UKRAINIAN} "Luch показує екран цього комп’ютера на телевізорі.$\r$\n$\r$\nНатисніть «Далі», потім «Встановити»."
LangString Components ${LANG_ENGLISH} "Luch can start by itself when anyone signs in to Windows (it then waits next to the clock)."
LangString Components ${LANG_RUSSIAN} "Луч может запускаться сам, когда кто-то входит в Windows (и ждать у часов)."
LangString Components ${LANG_UKRAINIAN} "Luch може запускатися сам, коли хтось входить у Windows (і чекати біля годинника)."
LangString Finish ${LANG_ENGLISH} "Luch is installed. It waits next to the clock (the ^ arrow may hide it): click it and pick your TV.$\r$\n$\r$\nIt updates itself when a new version comes out."
LangString Finish ${LANG_RUSSIAN} "Луч установлен. Он ждёт у часов (может прятаться под стрелкой ^): нажмите на него и выберите телевизор.$\r$\n$\r$\nКогда выйдет новая версия, он обновится сам."
LangString Finish ${LANG_UKRAINIAN} "Luch встановлено. Він чекає біля годинника (може ховатися під стрілкою ^): клацніть його значок і виберіть телевізор.$\r$\n$\r$\nКоли вийде нова версія, він оновиться сам."
LangString KeepData ${LANG_ENGLISH} "Also remove your Luch settings and TV pairings?$\n$\nNo keeps them for when Luch is installed again."
LangString KeepData ${LANG_RUSSIAN} "Удалить также ваши настройки Луча и сопряжения с ТВ?$\n$\n«Нет» сохранит их на случай, если Луч установят снова."
LangString KeepData ${LANG_UKRAINIAN} "Вилучити також ваші налаштування Luch і сполучення з ТБ?$\n$\n«Ні» збереже їх на випадок, якщо Luch встановлять знову."

; The tray runs as the person, not elevated like this installer: started through Explorer.
Function StartForThisUser
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\luch-win.exe"'
FunctionEnd

; Every Luch running from this folder (any user's) holds the file: closed. A copy elsewhere (portable, a developer's)
; is left alone.
; (By the path WMI gives: this 32-bit installer's PowerShell cannot read a 64-bit process's own.)
!macro CloseInstalled
  nsExec::Exec `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Get-CimInstance Win32_Process | Where-Object { $$_.Name -eq 'luch-win.exe' -and $$_.ExecutablePath -eq '$INSTDIR\luch-win.exe' } | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force }"`
  Sleep 500
!macroend

Section "!$(SecApp)" SecMain
  SectionIn RO
  !insertmacro CloseInstalled
  ; A process just closed may hold its file a moment longer: up to 5 s for it to be writable.
  StrCpy $1 0
  held:
  ${If} ${FileExists} "$INSTDIR\luch-win.exe"
    ClearErrors
    FileOpen $0 "$INSTDIR\luch-win.exe" a
    ${If} ${Errors}
      IntOp $1 $1 + 1
      ${If} $1 < 20
        Sleep 250
        Goto held
      ${EndIf}
      ; Never a silent success with the old program left in place.
      SetErrorLevel 2
      IfSilent +2
      MessageBox MB_ICONSTOP "$(Held)"
      Abort
    ${Else}
      FileClose $0
    ${EndIf}
  ${EndIf}
  SetOutPath "$INSTDIR"
  File "/oname=luch-win.exe" "${EXE}"
  File "/oname=README.md" "..\README.md"
  File "/oname=LICENSE.txt" "..\LICENSE"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  SetShellVarContext all
  ; The icon named, and Explorer told that icons changed: a shortcut made over one of a luch-win.exe without an icon
  ; (0.5.0 and before) keeps the plain one Explorer cached for it otherwise.
  CreateShortcut "$SMPROGRAMS\Luch.lnk" "$INSTDIR\luch-win.exe" "" "$INSTDIR\luch-win.exe" 0
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)' ; SHCNE_ASSOCCHANGED

  ; Finding TVs listens for their mDNS answers, receiving and showing files take connections from them: allowed
  ; here once, so Windows never asks. Every network type: a home network Windows calls Public (Windows 11 names a new
  ; network so) has the TVs on it too.
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Luch"'
  ; Rules Windows made for this program when its own question was answered Cancel (a copy run here before): they
  ; block, and a block wins over the rule below.
  nsExec::Exec 'netsh advfirewall firewall delete rule name=all dir=in program="$INSTDIR\luch-win.exe"'
  nsExec::Exec 'netsh advfirewall firewall add rule name="Luch" dir=in action=allow program="$INSTDIR\luch-win.exe" profile=any enable=yes'

  ; The browser extension finds luch-win for every user and browser (a browser installed later too).
  nsExec::Exec '"$INSTDIR\luch-win.exe" browser install --all-users'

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
  WriteRegDWORD HKLM "${UNINST}" "EstimatedSize" 16000
SectionEnd

Section "$(SecAuto)" SecAutostart
  WriteRegStr HKLM "${RUN}" "Luch" '"$INSTDIR\luch-win.exe" --autostart'
SectionEnd

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Luch needs 64-bit Windows."
    Abort
  ${EndIf}
  SetRegView 64
  ; Over an installed Luch: the same folder, and Windows starts it for everyone only if it did before.
  ReadRegStr $0 HKLM "${UNINST}" "InstallLocation"
  ${If} $0 != ""
    StrCpy $INSTDIR $0
    ReadRegStr $1 HKLM "${RUN}" "Luch"
    ${If} $1 == ""
      !insertmacro UnselectSection ${SecAutostart}
    ${EndIf}
  ${EndIf}
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/restart" $R1
  ${IfNot} ${Errors}
    StrCpy $Restart 1
  ${EndIf}
FunctionEnd

; The update ran it silently: the tray it closed comes back.
Function .onInstSuccess
  ${If} ${Silent}
  ${AndIf} $Restart == 1
    Call StartForThisUser
  ${EndIf}
FunctionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

Section "Uninstall"
  !insertmacro CloseInstalled
  ; Explorer's menu of the user removing it, when it starts this copy (a portable one's stays); the user's list of TVs
  ; stays with their settings. Other users' menus stay until they remove them (their keys are in their registry).
  nsExec::Exec '"$INSTDIR\luch-win.exe" uninstall-shell --if-this-copy'
  nsExec::Exec '"$INSTDIR\luch-win.exe" browser uninstall --all-users'
  nsExec::Exec 'netsh advfirewall firewall delete rule name="Luch"'
  DeleteRegValue HKLM "${RUN}" "Luch"
  ; This user's own Start with Windows (the tray's item), when it starts this copy.
  ReadRegStr $0 HKCU "${RUN}" "Luch"
  ${If} $0 == '"$INSTDIR\luch-win.exe" --autostart'
    DeleteRegValue HKCU "${RUN}" "Luch"
  ${EndIf}
  DeleteRegKey HKLM "${UNINST}"
  SetShellVarContext all
  Delete "$SMPROGRAMS\Luch.lnk"
  Delete "$INSTDIR\luch-win.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\dev.luch.host.json"
  Delete "$INSTDIR\dev.luch.host.firefox.json"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  SetShellVarContext current
  RMDir /r "$TEMP\Luch-update"
  ; The person's settings, pairings and known TVs stay unless they say otherwise (never in a silent uninstall).
  ${IfNot} ${Silent}
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "$(KeepData)" IDNO keep
    RMDir /r "$APPDATA\Luch"
    keep:
  ${EndIf}
SectionEnd
