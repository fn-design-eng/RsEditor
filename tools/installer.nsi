; RsEditor のインストーラ (NSIS 3)。tools\package.ps1 から呼ぶ (単独では使わない)。
;
; package.ps1 が渡す定義:
;   VERSION       版 (Cargo.toml の version。例 2.0.3-dev1)
;   VERSION_NUM   数字だけの 4 組の版 (例 2.0.3.0)
;   STAGE         配布するファイルを集めたフォルダ (ポータブル版の RsEditor\ と同じ中身)
;   FILE_LIST     STAGE の中身の一覧 (package.ps1 が作る)。ファイルごとに `!insertmacro ${FSTEP} "相対パス"`、
;                 フォルダごとに (深い順) `!insertmacro ${DSTEP} "相対パス"` の行
;   ICON          アイコン
;   OUTFILE       できあがりの setup.exe
;
; 決めたこと:
; - Program Files に、全ユーザー向けに入れる (管理者の権限が要る)。設定はユーザーごと。
;   場所は変えられない (/D= も無視する)。一般のユーザーが書き換えられる場所に入れると、ほかのユーザーの
;   起動や、次の更新・削除 (管理者の権限で動く) に、差し替えられたものが使われうるため。
; - 新しく入れるのは、無いか空のフォルダだけ (ほかのファイルを上書きしない)。
; - 上書きは、全部のファイルを .update に書き終えてから 1 つずつ入れ替え、前のものは .backup に残す。
;   途中で失敗したら、全部を元に戻す。電源断などで途中で切れたら、次の実行の始めに戻す。
;   .update\${MARK}: 自分の作業フォルダの印。.backup\${MARK}: まだ済んでいない入れ替えの印 (消した時点で確定)。
;   中身は、前の版の番号 (初めてのインストールなら new)。.backup\.added\: 前には無く、新しく置くファイルの目印。
; - 動いている RsEditor を強制終了しない。閉じてもらうまで待つ (保存していない文書を守る)。
; - 設定と自動退避 (%APPDATA%\RsEditor・%LOCALAPPDATA%\RsEditor) には触れない。ポータブル版と共用で、
;   アンインストールでも残す。
; - アンインストールは、入れたファイルだけを消す (フォルダごと消さない)。
; - /UPDATE (RsEditor の自動更新から): 質問の画面を飛ばして進み、終わったら RsEditor を起動して閉じる。
;   RsEditor の終了を最長 60 秒待ち、それでも動いていれば、閉じてもらう案内を出す。
; - サイレント (/S) のときは、RsEditor の終了を最長 60 秒待つ。失敗したら終了コード 2。

Unicode true
SetCompressor /SOLID lzma
ManifestDPIAware true

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "WinVer.nsh"
!include "FileFunc.nsh"

!define APP "RsEditor"
!define EXE "RsEditor.exe"
!define MARK "RsEditor.setup"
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

; 1: すでに入っている所への上書き
Var IsUpdate
; 1: 自動更新から呼ばれた (/UPDATE)
Var IsAuto
; 1: .update を今回作った (失敗したら消してよい)
Var OwnWork
; 前の版の番号 (登録を戻すため)
Var OldVersion

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfAuto
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfAuto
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
    IntOp $2 $2 + 1
    ${If} ${Silent}
    ${AndIf} $2 > 120
      Return
    ${ElseIf} ${Silent}
      Sleep 500
    ${ElseIf} $IsAuto = 1
    ${AndIf} $2 <= 120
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

; インストール・更新・削除を、PC 全体で同時に 1 つだけにする (ハンドルは終わるまで持つ)
!macro DefineLockSetup un
Function ${un}LockSetup
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Global\${REG_NAME}.setup") p .r1 ?e'
  Pop $0
  ${If} $0 <> 0
  ${OrIf} $1 = 0
    MessageBox MB_OK|MB_ICONEXCLAMATION "RsEditor のセットアップか削除が、すでに動いています。" /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
FunctionEnd
!macroend
!insertmacro DefineLockSetup ""
!insertmacro DefineLockSetup "un."

; ---- ファイルの入れ替え (FILE_LIST の 1 行ごとの処理) ----

!macro SkipStep rel
!macroend

; 前のものを .backup へ、新しいものを正式な場所へ。失敗したら $R0 = 1 (残りは行わない)
!macro SwapStep rel
  ${If} $R0 = 0
    StrCpy $R1 "${rel}"
    Call SwapOne
  ${EndIf}
!macroend

Function SwapOne
  ${GetParent} "$INSTDIR\.backup\$R1" $R2
  CreateDirectory "$R2"
  ${Do}
    ClearErrors
    ${If} ${FileExists} "$INSTDIR\$R1"
      Rename "$INSTDIR\$R1" "$INSTDIR\.backup\$R1"
    ${Else}
      ; 前には無いもの: 置く前に目印を作る (途中で切れても、戻すときに消せるように)
      ${GetParent} "$INSTDIR\.backup\.added\$R1" $R2
      CreateDirectory "$R2"
      ${GetParent} "$INSTDIR\$R1" $R2
      CreateDirectory "$R2"
      ClearErrors
      FileOpen $R2 "$INSTDIR\.backup\.added\$R1" w
      ${If} ${Errors}
        SetErrors ; 調べると消えるので、下の判定のために立て直す
      ${Else}
        FileClose $R2
      ${EndIf}
    ${EndIf}
    ${IfNot} ${Errors}
      Rename "$INSTDIR\.update\$R1" "$INSTDIR\$R1"
      ${IfNot} ${Errors}
        Return
      ${EndIf}
      StrCpy $R0 1
      Return
    ${EndIf}
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "次のファイルが使われているため、置き換えられません。$\r$\n$INSTDIR\$R1$\r$\n$\r$\n開いているアプリを閉じてから、「再試行」を押してください。" /SD IDCANCEL IDRETRY +3
    StrCpy $R0 1
    Return
  ${Loop}
FunctionEnd

!macro RemoveDirStep rel
  RMDir "$INSTDIR\${rel}"
!macroend

!macro EachFile onfile ondir
  !define FSTEP ${onfile}
  !define DSTEP ${ondir}
  !include "${FILE_LIST}"
  !insertmacro ${onfile} "Uninstall.exe"
  !undef FSTEP
  !undef DSTEP
!macroend

; .backup の中を全部、元の場所へ戻す。戻せなければ $R3 = 1 (.backup は残す)。
; 新しく置いたもの (.added に目印がある) は消し、登録も前の状態に合わせる。
; 今のインストーラの一覧ではなく、実際に退避してあるものを使う (前の版と中身が違っても戻せるように)
Function Restore
  StrCpy $R3 0
  StrCpy $R1 ""
  Call RestoreDir
  ${If} $R3 = 0
    StrCpy $OldVersion ""
    ClearErrors
    FileOpen $1 "$INSTDIR\.backup\${MARK}" r
    ${If} ${Errors}
      StrCpy $R3 1
    ${Else}
      FileRead $1 $OldVersion
      FileClose $1
    ${EndIf}
    ${If} $OldVersion == "new"
      Delete "$SMPROGRAMS\${REG_NAME}.lnk"
      DeleteRegKey ${ROOT} "${UNINST_KEY}"
      ReadRegStr $1 ${ROOT} "${UNINST_KEY}" "InstallLocation"
      ${If} $1 != ""
        StrCpy $R3 1
      ${EndIf}
      StrCpy $IsUpdate 0
    ${ElseIf} $OldVersion != ""
      ClearErrors
      WriteRegStr ${ROOT} "${UNINST_KEY}" "DisplayVersion" "$OldVersion"
      ${If} ${Errors}
        StrCpy $R3 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ${If} $R3 = 0
    RMDir /r "$INSTDIR\.backup"
  ${EndIf}
FunctionEnd

; .backup\$R1 の中を戻す ($R1 は空か、\ で終わる相対パス)
Function RestoreDir
  Push $R4
  Push $R5
  FindFirst $R4 $R5 "$INSTDIR\.backup\$R1*.*"
  ${DoWhile} $R5 != ""
    ${If} $R5 == "."
    ${OrIf} $R5 == ".."
    ${OrIf} "$R1$R5" == "${MARK}"
      Nop
    ${ElseIf} ${FileExists} "$INSTDIR\.backup\$R1$R5\*.*"
      Push $R1
      StrCpy $R1 "$R1$R5\"
      Call RestoreDir
      StrCpy $R2 $R1 7
      ${If} $R2 == ".added\"
        ; 新しく作ったフォルダ (空のときだけ消える)
        StrCpy $R2 $R1 "" 7
        ${If} $R2 != ""
          RMDir "$INSTDIR\$R2"
        ${EndIf}
      ${EndIf}
      Pop $R1
    ${Else}
      StrCpy $R2 $R1 7
      ${If} $R2 == ".added\"
        StrCpy $R2 "$R1$R5" "" 7
        ClearErrors
        Delete "$INSTDIR\$R2"
      ${Else}
        CreateDirectory "$INSTDIR\$R1"
        Delete "$INSTDIR\$R1$R5"
        ClearErrors
        Rename "$INSTDIR\.backup\$R1$R5" "$INSTDIR\$R1$R5"
      ${EndIf}
      ${If} ${Errors}
        StrCpy $R3 1
      ${EndIf}
    ${EndIf}
    FindNext $R4 $R5
  ${Loop}
  FindClose $R4
  Pop $R5
  Pop $R4
FunctionEnd

; 入れ替えをやめて、前の状態へ戻す (初めてのインストールなら、入れたものを全部消す)
Function Rollback
  Call Restore
  ${If} $R3 = 0
    MessageBox MB_OK|MB_ICONSTOP "インストールを完了できなかったため、中止しました。$\r$\n前の状態に戻しました。" /SD IDOK
  ${Else}
    Call RestoreFailed
  ${EndIf}
FunctionEnd

Function RestoreFailed
  MessageBox MB_OK|MB_ICONSTOP "前の状態に戻しきれませんでした。$\r$\n前のファイルは次の場所にあります。$\r$\n$INSTDIR\.backup$\r$\n$\r$\nPC を再起動してから、もう一度セットアップを実行してください。" /SD IDOK
FunctionEnd

Function .onInit
  ${IfNot} ${RunningX64}
  ${OrIfNot} ${AtLeastWin10}
    MessageBox MB_OK|MB_ICONSTOP "RsEditor は、64 ビット版の Windows 10 以降で動きます。" /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
  Call LockSetup
  StrCpy $INSTDIR "${BASE_DIR}\${REG_NAME}"
  ; 登録は 64 ビット側に置く (インストーラ自体は 32 ビット)
  SetRegView 64
  StrCpy $IsUpdate 0
  StrCpy $OwnWork 0
  ReadRegStr $0 ${ROOT} "${UNINST_KEY}" "InstallLocation"
  ReadRegStr $OldVersion ${ROOT} "${UNINST_KEY}" "DisplayVersion"
  ${If} $0 == $INSTDIR
    ; 入れ替えの途中で切れていると、Uninstall.exe は .backup にある
    ${If} ${FileExists} "$INSTDIR\Uninstall.exe"
    ${OrIf} ${FileExists} "$INSTDIR\.backup\Uninstall.exe"
      StrCpy $IsUpdate 1
    ${EndIf}
  ${EndIf}
  ; 上書きできる所に入っているときだけ、自動更新として進む (無ければ普通の画面)
  StrCpy $IsAuto 0
  ${GetParameters} $1
  ClearErrors
  ${GetOptions} $1 "/UPDATE" $2
  ${IfNot} ${Errors}
  ${AndIf} $IsUpdate = 1
    StrCpy $IsAuto 1
    SetAutoClose true
  ${EndIf}
FunctionEnd

; 完了の画面からの起動。インストーラは管理者の権限で動いているので、エクスプローラーに頼んで
; 普通の権限で起動する (管理者のままだと、ドラッグや 2 回目の起動の受け渡しができない)
Function RunApp
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\${EXE}"'
FunctionEnd

Function SkipIfAuto
  ${If} $IsAuto = 1
    Abort
  ${EndIf}
FunctionEnd

; 途中でやめたとき: 書きかけの新しいものを消す (今までのものはそのまま)
Function .onInstFailed
  ; 戻しきれていないときは、次の実行で続きができるように、印ごと残す
  ${If} $OwnWork = 1
  ${AndIfNot} ${FileExists} "$INSTDIR\.backup\${MARK}"
    RMDir /r "$INSTDIR\.update"
    RMDir "$INSTDIR"
  ${EndIf}
FunctionEnd

; 今の出力先に、印のファイルを作る (中身は $2)。作れなければ中止
Function PutMark
  ClearErrors
  FileOpen $1 "$OUTDIR\${MARK}" w
  ${If} ${Errors}
    SetErrors ; 調べると消えるので、下の判定のために立て直す
  ${Else}
    FileWrite $1 $2
    FileClose $1
  ${EndIf}
  ${If} ${Errors}
    SetErrorLevel 2
    Abort "ファイルを書き込めませんでした。"
  ${EndIf}
FunctionEnd

Section "Install"
  SetShellVarContext ${CONTEXT}
  ; 前の実行が途中で切れていたら、先に前の状態へ戻す。.update の印は、初めてのインストールの途中で
  ; 切れた (まだ登録が無い) ときに、自分のフォルダだと分かるため
  ${If} $IsUpdate = 1
  ${OrIf} ${FileExists} "$INSTDIR\.update\${MARK}"
    ${If} ${FileExists} "$INSTDIR\.backup\${MARK}"
      Call WaitClosed
      ${If} $0 <> 1
        SetErrorLevel 2
        Abort "RsEditor が動いているため、中止しました。"
      ${EndIf}
      Call Restore
      ${If} $R3 <> 0
        Call RestoreFailed
        SetErrorLevel 2
        Abort "前の状態に戻せませんでした。"
      ${EndIf}
    ${EndIf}
    ; 印の無い .backup は、済んだ入れ替えの消し残り
    RMDir /r "$INSTDIR\.backup"
    RMDir /r "$INSTDIR\.update"
    ${If} ${FileExists} "$INSTDIR\.backup\*.*"
    ${OrIf} ${FileExists} "$INSTDIR\.update\*.*"
      MessageBox MB_OK|MB_ICONSTOP "前の作業のファイルを消せませんでした。$\r$\nPC を再起動してから、もう一度実行してください。" /SD IDOK
      SetErrorLevel 2
      Abort "前の作業のファイルを消せませんでした。"
    ${EndIf}
  ${ElseIf} ${FileExists} "$INSTDIR\*.*"
    ; 空のフォルダなら消せる。消せなければ、中に何かある
    ClearErrors
    RMDir "$INSTDIR"
    ${If} ${Errors}
      MessageBox MB_OK|MB_ICONSTOP "次のフォルダに、すでに別のファイルがあります。$\r$\n$INSTDIR$\r$\n$\r$\n中身を確かめ、別の場所へ移してから、もう一度実行してください。" /SD IDOK
      SetErrorLevel 2
      Abort "インストール先に、すでに別のファイルがあります。"
    ${EndIf}
  ${EndIf}

  ; 1. 全部を .update に書く (容量不足などの失敗は、ここで分かる。今までのものには触れない)
  SetOutPath "$INSTDIR\.update"
  StrCpy $OwnWork 1
  StrCpy $2 ""
  Call PutMark
  File /r "${STAGE}\*.*"
  ClearErrors
  WriteUninstaller "$INSTDIR\.update\Uninstall.exe"
  ${If} ${Errors}
    SetErrorLevel 2
    Abort "ファイルを書き込めませんでした。"
  ${EndIf}
  SetOutPath "$INSTDIR"

  ; 2. 閉じてもらってから入れ替える
  Call WaitClosed
  ${If} $0 <> 1
    SetErrorLevel 2
    Abort "RsEditor が動いているため、中止しました。"
  ${EndIf}
  SetOutPath "$INSTDIR\.backup"
  StrCpy $2 "new"
  ${If} $IsUpdate = 1
    StrCpy $2 $OldVersion
  ${EndIf}
  Call PutMark
  SetOutPath "$INSTDIR"
  StrCpy $R0 0
  !insertmacro EachFile SwapStep SkipStep
  ${If} $R0 <> 0
    Call Rollback
    SetErrorLevel 2
    Abort "ファイルを置き換えられませんでした。"
  ${EndIf}

  ClearErrors
  CreateShortcut "$SMPROGRAMS\${REG_NAME}.lnk" "$INSTDIR\${EXE}"
  ${If} ${Errors}
    ; 本体は使えるので、続ける
    MessageBox MB_OK|MB_ICONEXCLAMATION "スタートメニューに登録できませんでした。RsEditor は次の場所にあります。$\r$\n$INSTDIR\${EXE}" /SD IDOK
  ${EndIf}

  SectionGetSize 0 $0
  ClearErrors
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
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "EstimatedSize" $0

  ; 3. 登録まで済んだら確定する (印を消す)。確定の後は、前のものが消し残っても、次の実行で消す
  ${If} ${Errors}
    SetErrors ; 調べると消えるので、下の判定のために立て直す
  ${Else}
    Delete "$INSTDIR\.backup\${MARK}"
  ${EndIf}
  ${If} ${Errors}
    Call Rollback
    SetErrorLevel 2
    Abort "登録を書き込めませんでした。"
  ${EndIf}
  RMDir /r "$INSTDIR\.backup"
  RMDir /r "$INSTDIR\.update"

  ${If} $IsAuto = 1
    Call RunApp
  ${EndIf}
SectionEnd

Function un.onInit
  ; 決まった場所以外 (コピーして別のフォルダに置いたなど) では、何も消さない
  GetFullPathName $0 $INSTDIR
  ${If} $0 != "${BASE_DIR}\${REG_NAME}"
    MessageBox MB_OK|MB_ICONSTOP "この削除プログラムは、インストール先のフォルダでだけ使えます。$\r$\n${BASE_DIR}\${REG_NAME}" /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
  StrCpy $INSTDIR $0
  Call un.LockSetup
  StrCpy $IsAuto 0
  SetRegView 64
FunctionEnd

; 配布したファイルを 1 つ消す。使われていて消せなければ $R0 = 1 (残りは行わない)
!macro UnDeleteStep rel
  ${If} $R0 = 0
    StrCpy $R1 "${rel}"
    Call un.DeleteOne
  ${EndIf}
!macroend

Function un.DeleteOne
  ${Do}
    ; 少しの間だけ使われていることがある (起動元の Uninstall.exe の終了待ちなど) ので、数回試す
    ${For} $R2 1 10
      ClearErrors
      Delete "$INSTDIR\$R1"
      ${IfNot} ${Errors}
        Return
      ${EndIf}
      Sleep 300
    ${Next}
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "次のファイルが使われているため、削除できません。$\r$\n$INSTDIR\$R1$\r$\n$\r$\n開いているアプリを閉じてから、「再試行」を押してください。" /SD IDCANCEL IDRETRY +3
    StrCpy $R0 1
    Return
  ${Loop}
FunctionEnd

Section "Uninstall"
  SetShellVarContext ${CONTEXT}
  Call un.WaitClosed
  ${If} $0 <> 1
    SetErrorLevel 2
    Abort "RsEditor が動いているため、中止しました。"
  ${EndIf}
  SetOutPath "$TEMP"
  StrCpy $R0 0
  !insertmacro EachFile UnDeleteStep SkipStep
  ${If} $R0 <> 0
    ; 削除プログラムと登録は残す (後でもう一度削除できるように)
    MessageBox MB_OK|MB_ICONEXCLAMATION "削除を完了できませんでした。$\r$\nアプリを閉じてから、もう一度アンインストールしてください。" /SD IDOK
    SetErrorLevel 2
    Abort "削除できないファイルがあります。"
  ${EndIf}
  !insertmacro EachFile SkipStep RemoveDirStep
  RMDir /r "$INSTDIR\.update"
  RMDir /r "$INSTDIR\.backup"
  RMDir "$INSTDIR"
  ; 登録が、この場所のものであるときだけ消す
  ReadRegStr $0 ${ROOT} "${UNINST_KEY}" "InstallLocation"
  ${If} $0 == $INSTDIR
    Delete "$SMPROGRAMS\${REG_NAME}.lnk"
    DeleteRegKey ${ROOT} "${UNINST_KEY}"
    ReadRegStr $0 ${ROOT} "${UNINST_KEY}" "InstallLocation"
    ${If} $0 != ""
      MessageBox MB_OK|MB_ICONEXCLAMATION "RsEditor は削除しましたが、Windows の「アプリ」の一覧から外せませんでした。" /SD IDOK
      SetErrorLevel 2
    ${EndIf}
  ${EndIf}
SectionEnd
