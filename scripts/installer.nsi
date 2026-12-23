; RustyRAR Windows Installer (per-user NSIS script — no UAC required)
Unicode True
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

!ifndef APP_VERSION
  !define APP_VERSION "0.3.4"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\target\release\RustyRAR-v${APP_VERSION}-windows-x64-setup.exe"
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
!define MUI_FINISHPAGE_RUN_TEXT "$(TXT_Launch)"

; Remember the chosen language for upgrades and the uninstaller
!define MUI_LANGDLL_REGISTRY_ROOT HKCU
!define MUI_LANGDLL_REGISTRY_KEY "${UNINSTALL_REG}"
!define MUI_LANGDLL_REGISTRY_VALUENAME "InstallerLanguage"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Turkish"
!insertmacro MUI_RESERVEFILE_LANGDLL

LangString TXT_Launch ${LANG_ENGLISH} "Launch ${APP_NAME}"
LangString TXT_Launch ${LANG_TURKISH} "${APP_NAME} uygulamasını başlat"
LangString TXT_LangCode ${LANG_ENGLISH} "en"
LangString TXT_LangCode ${LANG_TURKISH} "tr"
LangString TXT_UninstallLink ${LANG_ENGLISH} "Uninstall ${APP_NAME}"
LangString TXT_UninstallLink ${LANG_TURKISH} "${APP_NAME} Kaldır"
LangString NAME_SecCore ${LANG_ENGLISH} "${APP_NAME} (Core Application)"
LangString NAME_SecCore ${LANG_TURKISH} "${APP_NAME} (Ana Uygulama)"
LangString NAME_SecDesktop ${LANG_ENGLISH} "Desktop Shortcut"
LangString NAME_SecDesktop ${LANG_TURKISH} "Masaüstü Kısayolu"
LangString NAME_SecContext ${LANG_ENGLISH} "Windows Explorer Context Menu"
LangString NAME_SecContext ${LANG_TURKISH} "Dosya Gezgini Sağ Tık Menüsü"

Function .onInit
  !insertmacro MUI_LANGDLL_DISPLAY
FunctionEnd

Function un.onInit
  !insertmacro MUI_UNGETLANGUAGE
FunctionEnd

Section "!$(NAME_SecCore)" SecCore
  SectionIn RO

  ; Ensure any previous running instance is closed cleanly before overwriting binaries
  nsExec::ExecToLog 'taskkill /F /IM "${APP_EXE}"'

  SetOutPath "$INSTDIR"
  File "..\target\release\rustyrar-desktop.exe"
  File "..\target\release\rustyrar.exe"
  File "..\README.md"

  SetOutPath "$INSTDIR\scripts"
  File "install-context-menu.ps1"
  File "uninstall-context-menu.ps1"

  ; Start Menu shortcuts
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME} Kaldır.lnk"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\$(TXT_UninstallLink).lnk" "$INSTDIR\Uninstall.exe"

  ; Notify Windows Shell so taskbar, Start Menu, and Desktop icons refresh immediately
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  nsExec::ExecToLog 'ie4uinit.exe -show'

  ; Start the app in the language picked in the installer (silent updates keep the user's choice)
  ${IfNot} ${Silent}
    CreateDirectory "$APPDATA\RustyRAR"
    FileOpen $0 "$APPDATA\RustyRAR\language.txt" w
    FileWrite $0 "$(TXT_LangCode)"
    FileClose $0
  ${EndIf}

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

Section "$(NAME_SecDesktop)" SecDesktop
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

Section "$(NAME_SecContext)" SecContext
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\scripts\install-context-menu.ps1" -ExecutablePath "$INSTDIR\${APP_EXE}" -Language $(TXT_LangCode)'
SectionEnd

LangString DESC_SecCore ${LANG_ENGLISH} "Installs RustyRAR Desktop and CLI to your user Programs folder and adds RustyRAR to the Start Menu."
LangString DESC_SecDesktop ${LANG_ENGLISH} "Creates a Desktop shortcut for quick access."
LangString DESC_SecContext ${LANG_ENGLISH} "Adds 'Compress with RustyRAR', 'Extract Here', and 'Extract to Folder' to Windows Explorer right-click menus."
LangString DESC_SecCore ${LANG_TURKISH} "RustyRAR masaüstü uygulamasını ve komut satırı aracını kullanıcı Programlar klasörünüze kurar, Başlat menüsüne ekler."
LangString DESC_SecDesktop ${LANG_TURKISH} "Hızlı erişim için masaüstü kısayolu oluşturur."
LangString DESC_SecContext ${LANG_TURKISH} "Dosya Gezgini sağ tık menüsüne 'RustyRAR ile Sıkıştır', 'Buraya Çıkart' ve 'Klasöre Çıkart' komutlarını ekler."

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} $(DESC_SecCore)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} $(DESC_SecDesktop)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecContext} $(DESC_SecContext)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /F /IM "${APP_EXE}"'
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\scripts\uninstall-context-menu.ps1"'

  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME} Kaldır.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"

  Delete "$INSTDIR\rustyrar-desktop.exe"
  Delete "$INSTDIR\rustyrar.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\Uninstall.exe"
  Delete "$INSTDIR\scripts\install-context-menu.ps1"
  Delete "$INSTDIR\scripts\uninstall-context-menu.ps1"
  RMDir "$INSTDIR\scripts"
  RMDir "$INSTDIR"

  Delete "$APPDATA\RustyRAR\language.txt"
  RMDir "$APPDATA\RustyRAR"

  DeleteRegKey HKCU "${UNINSTALL_REG}"
SectionEnd
