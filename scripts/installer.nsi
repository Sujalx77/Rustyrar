; RustyRAR Windows Installer (per-user NSIS script — no UAC required)
Unicode True
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "FileFunc.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.3.13"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\target\release\RustyRAR-v${APP_VERSION}-windows-x64-setup.exe"
!endif

; GNU-toolchain builds can import libwinpthread-1.dll, which Windows does not ship.
; When either binary needs it, bundle it; makensis then fails if the DLL is missing.
!ifndef WINPTHREAD_DLL
  !define WINPTHREAD_DLL "..\target\release\libwinpthread-1.dll"
!endif
!system 'findstr /M /L /C:"libwinpthread-1.dll" "..\target\release\rustyrar-desktop.exe" "..\target\release\rustyrar.exe"' WINPTHREAD_CHECK
!if ${WINPTHREAD_CHECK} == 0
  !define BUNDLE_WINPTHREAD
!endif

!define APP_NAME "RustyRAR"
!define APP_PUBLISHER "Sujalx7"
!define APP_URL "https://github.com/Sujalx77/Rustyrar"
!define APP_EXE "rustyrar-desktop.exe"
!define UNINSTALL_REG "Software\Microsoft\Windows\CurrentVersion\Uninstall\RustyRAR"

Name "${APP_NAME} ${APP_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\RustyRAR"
InstallDirRegKey HKCU "${UNINSTALL_REG}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "..\desktop\src-tauri\icons\icon.ico"
!define MUI_UNICON "..\desktop\src-tauri\icons\icon.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Launch ${APP_NAME}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Section "!${APP_NAME} (Core Application)" SecCore
  SectionIn RO

  ; Ensure any previous running instance is closed cleanly before overwriting binaries
  nsExec::ExecToLog 'taskkill /F /IM "${APP_EXE}"'

  SetOutPath "$INSTDIR"
  File "..\target\release\rustyrar-desktop.exe"
  File "..\target\release\rustyrar.exe"
  ; Explorer may still have the previous command DLL loaded.
  IfFileExists "$INSTDIR\rustyrar_shell.dll" 0 +3
    Delete "$INSTDIR\rustyrar_shell.dll.old"
    Rename "$INSTDIR\rustyrar_shell.dll" "$INSTDIR\rustyrar_shell.dll.old"
  File "..\target\release\rustyrar_shell.dll"
  !ifdef BUNDLE_WINPTHREAD
    File "/oname=libwinpthread-1.dll" "${WINPTHREAD_DLL}"
  !endif
  File "..\README.md"
  File "..\THIRD-PARTY-NOTICES.md"

  SetOutPath "$INSTDIR\scripts"
  File "install-context-menu.ps1"
  File "uninstall-context-menu.ps1"

  ; Start Menu shortcuts
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe"

  ; Notify Windows Shell so taskbar, Start Menu, and Desktop icons refresh immediately
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  nsExec::ExecToLog 'ie4uinit.exe -show'

  ; Uninstaller + Add/Remove Programs (HKCU)
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "${UNINSTALL_REG}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_REG}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_REG}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_REG}" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKCU "${UNINSTALL_REG}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${UNINSTALL_REG}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_REG}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_REG}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTALL_REG}" "EstimatedSize" "$0"
SectionEnd

Section "Desktop Shortcut" SecDesktop
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

Section "Windows Explorer Context Menu" SecContext
  !ifdef LOCAL_SHELL
    SetOutPath "$INSTDIR"
    File "..\target\release\RustyRAR.ShellExtension.msix"
    File "/oname=RustyRAR.png" "..\desktop\src-tauri\icons\128x128.png"
    SetOutPath "$INSTDIR\scripts"
    File "register-local-shell.ps1"
    ${DisableX64FSRedirection}
    nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\scripts\register-local-shell.ps1"'
    Pop $0
    ${If} $0 != 0
      MessageBox MB_OK|MB_ICONEXCLAMATION "Windows 11 extension registration failed or was cancelled. Continuing with the classic menu." /SD IDOK
    ${EndIf}
  !endif
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\scripts\install-context-menu.ps1" -ExecutablePath "$INSTDIR\${APP_EXE}"'
  !ifdef LOCAL_SHELL
    ${EnableX64FSRedirection}
  !endif
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

LangString DESC_SecCore ${LANG_ENGLISH} "Installs RustyRAR Desktop and CLI to your user Programs folder and adds RustyRAR to the Start Menu."
LangString DESC_SecDesktop ${LANG_ENGLISH} "Creates a Desktop shortcut for quick access."
  LangString DESC_SecContext ${LANG_ENGLISH} "Adds a 'RustyRAR' submenu to Windows Explorer right-click menus."

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} $(DESC_SecCore)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} $(DESC_SecDesktop)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecContext} $(DESC_SecContext)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  !ifdef LOCAL_SHELL
    IfFileExists "$INSTDIR\RustyRAR.ShellExtension.msix" 0 skipModern
    ${DisableX64FSRedirection}
    nsExec::ExecToLog 'powershell.exe -NoProfile -Command "Get-AppxPackage -Name RustyRAR.ShellExtension | Remove-AppxPackage"'
    ${EnableX64FSRedirection}
    Delete "$INSTDIR\RustyRAR.ShellExtension.msix"
    Delete "$INSTDIR\RustyRAR.png"
    Delete "$INSTDIR\scripts\register-local-shell.ps1"
    skipModern:
  !endif
  nsExec::ExecToLog 'taskkill /F /IM "${APP_EXE}"'
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\scripts\uninstall-context-menu.ps1"'
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'

  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\rustyrar-desktop.exe"
  Delete "$INSTDIR\rustyrar.exe"
  Delete /REBOOTOK "$INSTDIR\rustyrar_shell.dll"
  Delete /REBOOTOK "$INSTDIR\rustyrar_shell.dll.old"
  Delete "$INSTDIR\libwinpthread-1.dll"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.md"
  Delete "$INSTDIR\Uninstall.exe"
  Delete "$INSTDIR\scripts\install-context-menu.ps1"
  Delete "$INSTDIR\scripts\uninstall-context-menu.ps1"
  RMDir "$INSTDIR\scripts"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_REG}"
SectionEnd
