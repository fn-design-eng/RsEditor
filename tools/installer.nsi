; RsEditor のインストーラ (NSIS 3)。tools\package.ps1 から呼ぶ (単独では使わない)。
;
; package.ps1 が渡す定義:
;   VERSION       版 (Cargo.toml の version。例 2.0.3-dev1)
;   VERSION_NUM   数字だけの 4 組の版 (例 2.0.3.0)
;   STAGE         配布するファイルを集めたフォルダ (ポータブル版の RsEditor\ と同じ中身)
;   UNINST_LIST   アンインストールで消すファイルの一覧 (package.ps1 が STAGE から作る)
;   ICON          アイコン
;   OUTFILE       できあがりの setup.exe
;
; 決めたこと:
; - Program Files に、全ユーザー向けに入れる (管理者の権限が要る)。設定はユーザーごと。
; - 動いている RsEditor を強制終了しない。閉じてもらうまで待つ (保存していない文書を守る)。
; - 設定と自動退避 (%APPDATA%\RsEditor・%LOCALAPPDATA%\RsEditor) には触れない。ポータブル版と共用で、
;   アンインストールでも残す。
; - アンインストールは、入れたファイルだけを消す (フォルダごと消さない)。
; - サイレント (/S) のときは、RsEditor の終了を最長 60 秒待つ。失敗したら終了コード 2。

Unicode true
SetCompressor /SOLID lzma
ManifestDPIAware true

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "WinVer.nsh"

!define APP "RsEditor"
!define EXE "RsEditor.exe"
; テスト用: /DTEST_USER を付けると、管理者の権限が要らないよう、ユーザーごとの場所に入れる。
; /DREG_NAME= で登録の名前を変えて、本物の RsEditor と混ざらないようにする
!ifdef TEST_USER
  RequestExecutionLevel user
  !define ROOT HKCU
  !define CONTEXT current
  !define BASE_DIR "$LOCALAPPDATA\Programs"
!else
  RequestExecutionLevel admin
  !define ROOT HKLM
  !define CONTEXT all
  !define BASE_DIR "$PROGRAMFILES64"
!endif
!ifndef REG_NAME
  !define REG_NAME "RsEditor"
!endif
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${REG_NAME}"

Name "${APP}"
Caption "${APP} ${VERSION} セットアップ"
OutFile "${OUTFILE}"
InstallDir "${BASE_DIR}\${REG_NAME}"
BrandingText "${APP} ${VERSION}"
AllowSkipFiles off
ShowInstDetails nevershow
ShowUninstDetails nevershow

VIProductVersion "${VERSION_NUM}"
VIFileVersion "${VERSION_NUM}"

; 1: すでに入っている所への上書き (インストール先は選び直さない)
Var IsUpdate

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING

!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_PRE DirPre
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirLeave
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION RunApp
!insertmacro MUI_PAGE_FINISH

!define MUI_UNCONFIRMPAGE_TEXT_TOP "${APP} をこのコンピューターから削除します。設定と、自動退避した文書は残します (ポータブル版と共用のため)。"
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "Japanese"

VIAddVersionKey /LANG=${LANG_JAPANESE} "ProductName" "${APP}"
VIAddVersionKey /LANG=${LANG_JAPANESE} "FileDescription" "${APP} セットアップ"
VIAddVersionKey /LANG=${LANG_JAPANESE} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_JAPANESE} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_JAPANESE} "CompanyName" "fn-design-eng"
VIAddVersionKey /LANG=${LANG_JAPANESE} "LegalCopyright" "Copyright (c) 2026 fn-design-eng"

; $INSTDIR の RsEditor.exe が使われていなければ $0 = 1、使われていれば 0。
; 動いている exe は書き込み用に開けないことを使う (場所の違うポータブル版が動いていても妨げない)
!macro ProbeExe
  StrCpy $0 1
  ${If} ${FileExists} "$INSTDIR\${EXE}"
    ClearErrors
    FileOpen $1 "$INSTDIR\${EXE}" a
    ${If} ${Errors}
      StrCpy $0 0
    ${Else}
      FileClose $1
    ${EndIf}
  ${EndIf}
!macroend

; RsEditor が閉じられるまで待つ。閉じられたら $0 = 1、やめるなら 0。
; 画面があるときは、再試行かキャンセルを選んでもらう。サイレントでは 0.5 秒ごとに最長 60 秒
!macro DefineWaitClosed un
Function ${un}WaitClosed
  StrCpy $2 0
  ${Do}
    !insertmacro ProbeExe
    ${If} $0 = 1
      Return
    ${EndIf}
    ${If} ${Silent}
      IntOp $2 $2 + 1
      ${If} $2 > 120
        Return
      ${EndIf}
      Sleep 500
    ${Else}
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "RsEditor が動いています。$\r$\n$\r$\n文書を保存して RsEditor をすべて閉じてから、「再試行」を押してください。" IDRETRY +2
      Return
    ${EndIf}
  ${Loop}
FunctionEnd
!macroend
!insertmacro DefineWaitClosed ""
!insertmacro DefineWaitClosed "un."

; インストール先に使えるか確かめる。使えれば $0 は空、使えなければ理由
Function CheckDir
  StrCpy $0 ""
  ; インストーラで入れたものではない RsEditor (ポータブル版) には重ねない
  ; (重ねると、アンインストールでポータブル版が消える)
  ${If} $IsUpdate <> 1
  ${AndIf} ${FileExists} "$INSTDIR\${EXE}"
    StrCpy $0 "このフォルダには、すでに RsEditor (ポータブル版など) があります。$\r$\n別のフォルダを選んでください。"
    Return
  ${EndIf}
  ; 書き込めること
  StrCpy $2 0
  ${IfNot} ${FileExists} "$INSTDIR\*.*"
    StrCpy $2 1
  ${EndIf}
  ClearErrors
  CreateDirectory "$INSTDIR"
  GetTempFileName $1 "$INSTDIR"
  ${If} ${Errors}
    StrCpy $0 "このフォルダには書き込めません。$\r$\n別のフォルダを選んでください。"
  ${Else}
    Delete $1
  ${EndIf}
  ${If} $2 = 1
    RMDir "$INSTDIR"
  ${EndIf}
FunctionEnd

Function .onInit
  ${IfNot} ${RunningX64}
  ${OrIfNot} ${AtLeastWin10}
    MessageBox MB_OK|MB_ICONSTOP "RsEditor は、64 ビット版の Windows 10 以降で動きます。" /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
  ; インストーラを 2 つ同時に動かさない (ハンドルは終わるまで持つ)
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Local\${REG_NAME}.setup") p .r1 ?e'
  Pop $0
  ${If} $0 = 183
    MessageBox MB_OK|MB_ICONEXCLAMATION "RsEditor のセットアップは、すでに動いています。" /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
  ; 登録は 64 ビット側に置く (インストーラ自体は 32 ビット)
  SetRegView 64
  StrCpy $IsUpdate 0
  ReadRegStr $0 ${ROOT} "${UNINST_KEY}" "InstallLocation"
  ; 前に入れた所があれば、そこへ上書きする (/D= で別の場所を指定されたときは従う)
  ${If} $0 != ""
  ${AndIf} $INSTDIR == "${BASE_DIR}\${REG_NAME}"
  ${AndIf} ${FileExists} "$0\Uninstall.exe"
    StrCpy $INSTDIR $0
  ${EndIf}
  ${If} $0 != ""
  ${AndIf} $0 == $INSTDIR
  ${AndIf} ${FileExists} "$INSTDIR\Uninstall.exe"
    StrCpy $IsUpdate 1
  ${EndIf}
FunctionEnd

; 完了の画面からの起動。インストーラは管理者の権限で動いているので、エクスプローラーに頼んで
; 普通の権限で起動する (管理者のままだと、ドラッグや 2 回目の起動の受け渡しができない)
Function RunApp
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\${EXE}"'
FunctionEnd

Function DirPre
  ${If} $IsUpdate = 1
    Abort
  ${EndIf}
FunctionEnd

Function DirLeave
  Call CheckDir
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "$0"
    Abort
  ${EndIf}
FunctionEnd

; 途中でやめたとき: 書きかけの新しい exe を消す (今までのものはそのまま)
Function .onInstFailed
  Delete "$INSTDIR\${EXE}.new"
  RMDir "$INSTDIR"
FunctionEnd

Section "Install"
  SetShellVarContext ${CONTEXT}
  ${If} ${Silent}
    Call CheckDir
    ${If} $0 != ""
      SetErrorLevel 2
      Abort "$0"
    ${EndIf}
  ${EndIf}

  ; exe は隣に書き終えてから差し替える (途中で失敗しても、今までの exe が残る)
  SetOutPath "$INSTDIR"
  File "/oname=${EXE}.new" "${STAGE}\${EXE}"
  Call WaitClosed
  ${If} $0 <> 1
    SetErrorLevel 2
    Abort "RsEditor が動いているため、中止しました。"
  ${EndIf}
  Delete "$INSTDIR\${EXE}.old"
  ClearErrors
  ${If} ${FileExists} "$INSTDIR\${EXE}"
    Rename "$INSTDIR\${EXE}" "$INSTDIR\${EXE}.old"
  ${EndIf}
  ${IfNot} ${Errors}
    Rename "$INSTDIR\${EXE}.new" "$INSTDIR\${EXE}"
    ${If} ${Errors}
      Rename "$INSTDIR\${EXE}.old" "$INSTDIR\${EXE}"
      SetErrors
    ${EndIf}
  ${EndIf}
  ${If} ${Errors}
    MessageBox MB_OK|MB_ICONSTOP "RsEditor.exe を置き換えられませんでした。$\r$\n今までの RsEditor はそのまま残っています。" /SD IDOK
    SetErrorLevel 2
    Abort "RsEditor.exe を置き換えられませんでした。"
  ${EndIf}
  Delete "$INSTDIR\${EXE}.old"

  File /r /x "${EXE}" "${STAGE}\*.*"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  SetOutPath "$INSTDIR"
  CreateShortcut "$SMPROGRAMS\${REG_NAME}.lnk" "$INSTDIR\${EXE}"

  WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayName" "${REG_NAME}"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "Publisher" "fn-design-eng"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "URLInfoAbout" "https://github.com/fn-design-eng/RsEditor"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${EXE}"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr ${ROOT} "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr ${ROOT} "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "NoRepair" 1
  SectionGetSize 0 $0
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "EstimatedSize" $0
SectionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

Section "Uninstall"
  SetShellVarContext ${CONTEXT}
  Call un.WaitClosed
  ${If} $0 <> 1
    SetErrorLevel 2
    Abort "RsEditor が動いているため、中止しました。"
  ${EndIf}
  SetOutPath "$TEMP"
  !include "${UNINST_LIST}"
  Delete "$INSTDIR\${EXE}.new"
  Delete "$INSTDIR\${EXE}.old"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\${REG_NAME}.lnk"
  DeleteRegKey ${ROOT} "${UNINST_KEY}"
SectionEnd
