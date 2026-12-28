; VioletTerm Windows 安装包脚本（NSIS 3 Unicode，免管理员权限、装在当前用户目录）。
Unicode true
!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "1.3.0"
!endif
!ifndef EXE_PATH
  !define EXE_PATH "..\..\target\release\violetterm.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "VioletTerm-${VERSION}-x64-setup.exe"
!endif

!define APP_NAME "VioletTerm"
!define EXE_NAME "violetterm.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\VioletTerm"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\VioletTerm"
InstallDirRegKey HKCU "${UNINST_KEY}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "..\..\assets\icon.ico"
!define MUI_UNICON "..\..\assets\icon.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${EXE_NAME}"
!define MUI_FINISHPAGE_RUN_TEXT "$(FinishRunText)"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString FinishRunText ${LANG_ENGLISH} "Launch ${APP_NAME}"
LangString FinishRunText ${LANG_SIMPCHINESE} "启动 ${APP_NAME}"

LangString SecCoreName ${LANG_ENGLISH} "${APP_NAME} (Required)"
LangString SecCoreName ${LANG_SIMPCHINESE} "${APP_NAME}（必选）"

LangString SecDesktopName ${LANG_ENGLISH} "Desktop Shortcut"
LangString SecDesktopName ${LANG_SIMPCHINESE} "桌面快捷方式"

LangString UninstallShortcutName ${LANG_ENGLISH} "Uninstall ${APP_NAME}"
LangString UninstallShortcutName ${LANG_SIMPCHINESE} "卸载 ${APP_NAME}"

LangString UninstallRunningMsg ${LANG_ENGLISH} "Please quit ${APP_NAME} before uninstalling."
LangString UninstallRunningMsg ${LANG_SIMPCHINESE} "请先退出 ${APP_NAME} 后再卸载。"

Section "$(SecCoreName)" SecCore
  SectionIn RO
  SetOutPath "$INSTDIR"
  File "/oname=${EXE_NAME}" "${EXE_PATH}"
  File "..\..\LICENSE"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\${EXE_NAME}" "" "$INSTDIR\${EXE_NAME}" 0
  ; Clean up any opposite-language uninstall shortcut left from a previous install.
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\卸载 ${APP_NAME}.lnk"
  CreateShortcut "$SMPROGRAMS\${APP_NAME}\$(UninstallShortcutName).lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE_NAME},0"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section "$(SecDesktopName)" SecDesktop
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${EXE_NAME}" "" "$INSTDIR\${EXE_NAME}" 0
SectionEnd

Section "Uninstall"
  ClearErrors
  Delete "$INSTDIR\${EXE_NAME}"
  IfErrors 0 +3
    MessageBox MB_OK|MB_ICONEXCLAMATION "$(UninstallRunningMsg)" /SD IDOK
    Abort
  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\$(UninstallShortcutName).lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\卸载 ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNINST_KEY}"
SectionEnd
