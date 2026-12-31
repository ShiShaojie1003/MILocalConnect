; MILocalConnect installer (per-user, no elevation).
;
; Build with: makensis /DVERSION=1.2.5 installer/MILocalConnect.nsi
; Requires dist\MILocalConnect-<VERSION>-windows-x86_64.exe to exist.

Unicode True

!ifndef VERSION
  !define VERSION "1.2.5"
!endif

!define APP_NAME "MILocalConnect"
!define APP_EXE "MILocalConnect.exe"
!define APP_AUMID "ShiShaojie1003.MILocalConnect"
!define SOURCE_EXE "..\dist\${APP_NAME}-${VERSION}-windows-x86_64.exe"
!define OUT_FILE "..\dist\${APP_NAME}-${VERSION}-windows-x86_64-setup.exe"

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "Software\${APP_NAME}" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

Icon "..\apps\desktop-gpui\assets\icon.ico"
UninstallIcon "..\apps\desktop-gpui\assets\icon.ico"

!include "MUI2.nsh"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "运行 ${APP_NAME}"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "MILocalConnect" SecMain
  SectionIn RO
  SetOutPath "$INSTDIR"
  File "/oname=${APP_EXE}" "${SOURCE_EXE}"
  File "/oname=icon.png" "..\apps\desktop-gpui\assets\logo.png"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  SetShellVarContext current
  CreateDirectory "$SMPROGRAMS"
  CreateShortCut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0

  ; Publish the unpackaged AUMID with a real PNG icon so Windows Settings,
  ; toast banners and notification shells such as Smooth can resolve it before
  ; the first launch (the app refreshes the same values on every start).
  WriteRegStr HKCU "Software\Classes\AppUserModelId\${APP_AUMID}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "Software\Classes\AppUserModelId\${APP_AUMID}" "IconUri" "$INSTDIR\icon.png"
  WriteRegStr HKCU "Software\Classes\AppUserModelId\${APP_AUMID}" "IconBackgroundColor" "FF0078D4"

  WriteRegStr HKCU "Software\${APP_NAME}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "Publisher" "ShiShaojie1003"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayIcon" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "NoRepair" 1
SectionEnd

Section /o "桌面快捷方式" SecDesktop
  SetShellVarContext current
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
SectionEnd

LangString DESC_SecMain ${LANG_SIMPCHINESE} "安装 ${APP_NAME} 主程序与开始菜单快捷方式（仅当前用户，无需管理员权限）。"
LangString DESC_SecMain ${LANG_ENGLISH} "Install ${APP_NAME} and a Start menu shortcut for the current user (no administrator rights required)."
LangString DESC_SecDesktop ${LANG_SIMPCHINESE} "同时创建桌面快捷方式。"
LangString DESC_SecDesktop ${LANG_ENGLISH} "Also create a desktop shortcut."

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} $(DESC_SecMain)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} $(DESC_SecDesktop)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  SetShellVarContext current
  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
  DeleteRegKey HKCU "Software\${APP_NAME}"
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\${APP_AUMID}"
  ; User settings under %APPDATA%\MILocalConnect are intentionally kept.

  Delete "$INSTDIR\icon.png"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
