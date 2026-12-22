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
; - 入れたファイルの一覧を ${LIST} に残し、次の版で無くなったものは、上書きのときに消す。
; - アンインストールは、入れたファイルだけを消す (フォルダごと消さない)。
; - 追加の設定 (ショートカット・関連付けなど) は画面で選ぶ。選んだものは登録に残し、次の上書き・自動更新で
;   引き継ぐ。普段使うアプリの指定は変えない。消すのは、自分で登録したものだけ。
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
!include "nsDialogs.nsh"

!define APP "RsEditor"
!define EXE "RsEditor.exe"
!define MARK "RsEditor.setup"
!define LIST "Uninstall.lst"
; 前の状態へ戻し終わるときに、印を一時的に移す所
!define MOVED_MARK ".update\.restored"
; テスト用: /DTEST_USER を付けると、管理者の権限が要らないよう、ユーザーごとの場所に入れる。
; /DREG_NAME= で登録の名前を、/DEXT_HEAD= で拡張子の頭を変えて、本物の RsEditor や関連付けと混ざらないようにする
!ifdef TEST_USER
  RequestExecutionLevel user
  !define ROOT HKCU
  !define ROOT_HANDLE 0x80000001
  !define CONTEXT current
  !define BASE_DIR "$LOCALAPPDATA\Programs"
!else
  RequestExecutionLevel admin
  !define ROOT HKLM
  !define ROOT_HANDLE 0x80000002
  !define CONTEXT all
  !define BASE_DIR "$PROGRAMFILES64"
!endif
!ifndef REG_NAME
  !define REG_NAME "RsEditor"
!endif
!ifndef EXT_HEAD
  !define EXT_HEAD ""
!endif
!define CLS "Software\Classes"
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

; ---- 追加の設定 ----
; 名前と、最初の状態 (1: 入)。登録の Options に、上から順に 1 ビットずつ残す (順番を変えず、下に足す。
; 足したものは、前の版からの上書きでは切になる)
!macro EachOpt step
  !insertmacro ${step} desktop 0
  !insertmacro ${step} txt 1
  !insertmacro ${step} md 1
  !insertmacro ${step} markdown 1
  !insertmacro ${step} json 1
  !insertmacro ${step} jsonc 1
  !insertmacro ${step} geojson 1
  !insertmacro ${step} newmd 1
  !insertmacro ${step} context 0
!macroend
; 拡張子と、種類の名前
!macro EachExt step
  !insertmacro ${step} txt "テキスト ファイル"
  !insertmacro ${step} md "Markdown ファイル"
  !insertmacro ${step} markdown "Markdown ファイル"
  !insertmacro ${step} json "JSON ファイル"
  !insertmacro ${step} jsonc "JSONC ファイル"
  !insertmacro ${step} geojson "GeoJSON ファイル"
!macroend
!macro OptVar name init
  Var Opt_${name}
  Var Chk_${name}
!macroend
!insertmacro EachOpt OptVar

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!define MUI_ABORTWARNING

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfAuto
!insertmacro MUI_PAGE_WELCOME
Page custom OptPage OptLeave
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfAuto
!define MUI_PAGE_CUSTOMFUNCTION_SHOW FinishShow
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

; ---- 追加の設定の登録と削除 ----

!macro OptLoad name init
  StrCpy $Opt_${name} ${init}
  ${If} $3 != ""
    IntOp $Opt_${name} $3 & 1
    IntOp $3 $3 >> 1
  ${EndIf}
  !ifdef TEST_USER
    ClearErrors
    ${GetParameters} $1
    ${GetOptions} $1 "/OPT_${name}=" $2
    ${IfNot} ${Errors}
      StrCpy $Opt_${name} $2
    ${EndIf}
  !endif
!macroend

; $3 に、$4 (1, 2, 4, …) の位のビットとして足す
!macro OptSave name init
  IntOp $1 $Opt_${name} * $4
  IntOp $3 $3 + $1
  IntOp $4 $4 * 2
!macroend

!macro OptRead name init
  ${NSD_GetState} $Chk_${name} $Opt_${name}
!macroend

; 直前の処理が失敗していたら $R0 = 1 にする
!macro Note
  ${If} ${Errors}
    StrCpy $R0 1
  ${EndIf}
!macroend

; 空になったキーだけを消す (ほかのアプリの値やキーがあれば残る。残っても失敗ではない)
!macro DropEmpty key
  DeleteRegKey /ifempty ${ROOT} "${key}"
  ClearErrors
!macroend

; 値があれば消す
!macro DropValue key value
  ClearErrors
  ReadRegStr $1 ${ROOT} "${key}" "${value}"
  ${IfNot} ${Errors}
    DeleteRegValue ${ROOT} "${key}" "${value}"
    !insertmacro Note
  ${EndIf}
!macroend

; 自分だけが使うキー (既定の値がある) があれば消す
!macro DropKey key
  ClearErrors
  ReadRegStr $1 ${ROOT} "${key}" ""
  ${IfNot} ${Errors}
    DeleteRegKey ${ROOT} "${key}"
    !insertmacro Note
  ${EndIf}
!macroend

; ほかのアプリと共用の場所に自分で書いたものの印 (Own_<名前>)。書く前に付け、消すときに確かめる
!macro Own name
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "Own_${name}" 1
!macroend
!macro ReadOwn name
  ReadRegDWORD $2 ${ROOT} "${UNINST_KEY}" "Own_${name}"
!macroend
!macro Disown name
  DeleteRegValue ${ROOT} "${UNINST_KEY}" "Own_${name}"
!macroend

; 共用の場所に、印を付けてから書く。印を付けられなければ書かない。書けなければ、今付けた印は外す
!macro WriteOwned name key value data
  !insertmacro ReadOwn ${name}
  ClearErrors
  !insertmacro Own ${name}
  ${If} ${Errors}
    StrCpy $R0 1
  ${Else}
    WriteRegStr ${ROOT} "${key}" "${value}" "${data}"
    ${If} ${Errors}
      StrCpy $R0 1
      ${If} $2 != 1
        !insertmacro Disown ${name}
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

; 共用の既定の値を、空のときだけ自分のものにする
!macro TakeValue name key data
  ReadRegStr $1 ${ROOT} "${key}" ""
  ${If} $1 == ""
    !insertmacro WriteOwned ${name} "${key}" "" "${data}"
  ${EndIf}
!macroend

; 自分で書いて、そのまま変わっていない値だけを消す。消せなければ、次に試せるように印を残す
!macro GiveBack name key value data
  !insertmacro ReadOwn ${name}
  ${If} $2 = 1
    ClearErrors
    ReadRegStr $1 ${ROOT} "${key}" "${value}"
    ${If} ${Errors}
      ; 無い (2) のか、読めないのかを分ける (0x1FFFF: どの型でも、64 ビット側)
      System::Call 'advapi32::RegGetValueW(p ${ROOT_HANDLE}, w "${key}", w "${value}", i 0x1FFFF, p 0, p 0, p 0) i .r1'
      ${If} $1 <> 0
      ${AndIf} $1 <> 2
        StrCpy $R0 1
        StrCpy $2 0
      ${EndIf}
    ${ElseIf} $1 == "${data}"
      ClearErrors
      DeleteRegValue ${ROOT} "${key}" "${value}"
      ${If} ${Errors}
        StrCpy $R0 1
        StrCpy $2 0
      ${EndIf}
    ${EndIf}
    ${If} $2 = 1
      !insertmacro DropEmpty "${key}"
      !insertmacro Disown ${name}
    ${EndIf}
  ${EndIf}
!macroend

; ファイルの種類。どれを使うかは OpenWithProgids などが決めるので、これだけでは何も変わらない
!macro ExtType ext name
  ClearErrors
  WriteRegStr ${ROOT} "${CLS}\${REG_NAME}.${ext}" "" "${name}"
  WriteRegStr ${ROOT} "${CLS}\${REG_NAME}.${ext}\DefaultIcon" "" "$INSTDIR\${EXE},0"
  WriteRegStr ${ROOT} "${CLS}\${REG_NAME}.${ext}\shell\open\command" "" '"$INSTDIR\${EXE}" "%1"'
  !insertmacro Note
!macroend

!macro ExtTypeDrop ext name
  !insertmacro DropKey "${CLS}\${REG_NAME}.${ext}"
!macroend

; 「プログラムから開く」の候補
!macro ExtOpen ext name
  ${If} $Opt_${ext} = 1
    ClearErrors
    WriteRegStr ${ROOT} "${CLS}\.${EXT_HEAD}${ext}\OpenWithProgids" "${REG_NAME}.${ext}" ""
    !insertmacro Note
  ${Else}
    !insertmacro ExtOpenDrop ${ext} "${name}"
  ${EndIf}
!macroend

!macro ExtOpenDrop ext name
  !insertmacro DropValue "${CLS}\.${EXT_HEAD}${ext}\OpenWithProgids" "${REG_NAME}.${ext}"
  !insertmacro DropEmpty "${CLS}\.${EXT_HEAD}${ext}\OpenWithProgids"
  !insertmacro DropEmpty "${CLS}\.${EXT_HEAD}${ext}"
!macroend

; エクスプローラーの「新規作成」の Markdown。出るのは、.md の既定の種類に名前があるときだけ。
; - 既定の種類が無ければ、RsEditor の種類にする。
; - 利用者が「プログラムから開く」で選ぶと、Windows は名前の無い種類 md_auto_file を作って既定にする。
;   それに名前を付ける (開くアプリは変わらない)。
; - ほかのアプリの登録がすでにあれば触れない。消すのは、自分で書いて変わっていない値だけ
!define NEW_KEY "${CLS}\.${EXT_HEAD}md\ShellNew"
!define AUTO_KEY "${CLS}\${EXT_HEAD}md_auto_file"
!define MD_NAME "Markdown ファイル"

!macro NewMdAdd
  ClearErrors
  EnumRegValue $1 ${ROOT} "${NEW_KEY}" 0
  ${If} ${Errors}
    ; 値が無い。サブキーも無ければ、だれも使っていない
    EnumRegKey $1 ${ROOT} "${NEW_KEY}" 0
    ${If} $1 == ""
      !insertmacro WriteOwned shellnew "${NEW_KEY}" "NullFile" ""
    ${EndIf}
  ${EndIf}
  !insertmacro TakeValue mdtype "${CLS}\.${EXT_HEAD}md" "${REG_NAME}.md"
  !insertmacro TakeValue mdname "${AUTO_KEY}" "${MD_NAME}"
!macroend

!macro NewMdDrop
  !insertmacro GiveBack shellnew "${NEW_KEY}" "NullFile" ""
  !insertmacro GiveBack mdtype "${CLS}\.${EXT_HEAD}md" "" "${REG_NAME}.md"
  !insertmacro GiveBack mdname "${AUTO_KEY}" "" "${MD_NAME}"
  !insertmacro DropEmpty "${CLS}\.${EXT_HEAD}md"
!macroend

; すべてのファイルの右クリックの「RsEditor で開く」
!define CONTEXT_KEY "${CLS}\*\shell\${REG_NAME}"

!macro ContextAdd
  ClearErrors
  WriteRegStr ${ROOT} "${CONTEXT_KEY}" "" "RsEditor で開く"
  WriteRegStr ${ROOT} "${CONTEXT_KEY}" "Icon" "$INSTDIR\${EXE},0"
  WriteRegStr ${ROOT} "${CONTEXT_KEY}\command" "" '"$INSTDIR\${EXE}" "%1"'
  !insertmacro Note
!macroend

; デスクトップのショートカット。同じ名前のものが先にあれば触れない。
; 前に作ったものを利用者が消していたら、自動更新では作り直さない
!define DESK_LINK "$DESKTOP\${REG_NAME}.lnk"

!macro DesktopAdd
  !insertmacro ReadOwn desktop
  ${IfNot} ${FileExists} "${DESK_LINK}"
    ${If} $IsAuto = 0
    ${OrIf} $2 != 1
      ClearErrors
      !insertmacro Own desktop
      ${If} ${Errors}
        StrCpy $R0 1
      ${Else}
        CreateShortcut "${DESK_LINK}" "$INSTDIR\${EXE}"
        ${If} ${Errors}
          StrCpy $R0 1
          !insertmacro Disown desktop
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

; ショートカット ${link} のリンク先を $4 に読む (読めなければ空)
!macro ReadLink link
  StrCpy $4 ""
  ; IShellLinkW を作り、IPersistFile::Load で開いて、GetPath (4: 書かれたまま) で読む
  System::Call 'ole32::CoCreateInstance(g "{00021401-0000-0000-C000-000000000046}", p 0, i 1, g "{000214F9-0000-0000-C000-000000000046}", *p .r1) i .r2'
  ${If} $2 = 0
    System::Call '$1->0(g "{0000010b-0000-0000-C000-000000000046}", *p .r3) i .r2'
    ${If} $2 = 0
      System::Call '$3->5(w "${link}", i 0) i .r2'
      ${If} $2 = 0
        System::Call '$1->3(w .r4, i 1024, p 0, i 4) i .r2'
      ${ElseIf} $2 = 0x80004005
        StrCpy $2 0 ; 中身がショートカットでない (差し替えられた): 読めたが、リンク先は無い
      ${EndIf}
      System::Call '$3->2()'
    ${EndIf}
    System::Call '$1->2()'
  ${EndIf}
!macroend

; 自分で作って、今も RsEditor を指しているときだけ消す。消せなければ、次に試せるように印を残す
!macro DesktopDrop
  !insertmacro ReadOwn desktop
  ${If} $2 = 1
    !insertmacro ReadLink "${DESK_LINK}"
    StrCpy $R2 $2
    ; 32 ビットのプログラムには、Program Files が「Program Files (x86)」と返ることがある
    ${If} $4 == "$PROGRAMFILES32\${REG_NAME}\${EXE}"
    ${AndIfNot} ${FileExists} "$4"
      StrCpy $4 "$INSTDIR\${EXE}"
    ${EndIf}
    ClearErrors
    ${If} $4 == "$INSTDIR\${EXE}"
      Delete "${DESK_LINK}"
    ${ElseIf} $R2 <> 0
    ${AndIf} ${FileExists} "${DESK_LINK}"
      SetErrors ; 使用中などで読めない
    ${EndIf}
    ${If} ${Errors}
      StrCpy $R0 1
    ${Else}
      !insertmacro Disown desktop
    ${EndIf}
  ${EndIf}
!macroend

; 関連付けが変わったことをエクスプローラーに知らせる
!macro NotifyShell
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0x1000, p 0, p 0)'
!macroend

; 追加の設定を反映する。できないものがあれば $R0 = 1
Function ApplyOpts
  ; 選択を先に残す (途中で切れても、次の実行で同じものを反映する)
  StrCpy $3 0
  StrCpy $4 1
  !insertmacro EachOpt OptSave
  ClearErrors
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "Options" $3
  ${If} ${Errors}
    StrCpy $R0 1
    Return
  ${EndIf}
  !insertmacro EachExt ExtType
  !insertmacro EachExt ExtOpen
  ${If} $Opt_newmd = 1
    !insertmacro NewMdAdd
  ${Else}
    !insertmacro NewMdDrop
  ${EndIf}
  ${If} $Opt_context = 1
    !insertmacro ContextAdd
  ${Else}
    !insertmacro DropKey "${CONTEXT_KEY}"
  ${EndIf}
  ${If} $Opt_desktop = 1
    !insertmacro DesktopAdd
  ${Else}
    !insertmacro DesktopDrop
  ${EndIf}
  !insertmacro NotifyShell
FunctionEnd

; 追加の設定を選ぶ画面
!macro OptCheck name x y w text
  ${NSD_CreateCheckbox} ${x} ${y} ${w} 11u "${text}"
  Pop $Chk_${name}
  ${NSD_SetState} $Chk_${name} $Opt_${name}
!macroend

Function OptPage
  Call SkipIfAuto
  !insertmacro MUI_HEADER_TEXT "追加の設定" "必要なものを選んでください。後で変えるときは、このセットアップをもう一度実行します。"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  !insertmacro OptCheck desktop 0 0 100% "デスクトップにショートカットを作る"
  ${NSD_CreateLabel} 0 19u 100% 10u "「プログラムから開く」の候補に RsEditor を加えるファイル:"
  Pop $0
  !insertmacro OptCheck txt 10u 31u 88u "テキスト (.txt)"
  !insertmacro OptCheck md 100u 31u 98u "Markdown (.md)"
  !insertmacro OptCheck markdown 200u 31u 100u "Markdown (.markdown)"
  !insertmacro OptCheck json 10u 44u 88u "JSON (.json)"
  !insertmacro OptCheck jsonc 100u 44u 98u "JSONC (.jsonc)"
  !insertmacro OptCheck geojson 200u 44u 100u "GeoJSON (.geojson)"
  ${NSD_CreateLabel} 10u 58u 290u 28u "普段使うアプリの指定は変わりませんが、次に開くときに、Windows がアプリの選択画面を出すことがあります。開くアプリが決まっていない種類は、RsEditor で開くようになることがあります。"
  Pop $0
  !insertmacro OptCheck newmd 0 92u 100% "エクスプローラーの「新規作成」に「Markdown ファイル」を加える"
  !insertmacro OptCheck context 0 107u 100% "ファイルの右クリックに「RsEditor で開く」を加える"
  nsDialogs::Show
FunctionEnd

Function OptLeave
  !insertmacro EachOpt OptRead
FunctionEnd

; サインインしている人と、インストーラを動かしている人が同じだと分かったら $0 = 1 (分からなければ 0)。
; 管理者でない人が、別の管理者のパスワードで許可したときは違う (起動すると、その管理者の RsEditor になる)
Function SameUser
  StrCpy $0 0
  StrCpy $4 ""
  StrCpy $5 ""
  StrCpy $6 ""
  System::Call 'wtsapi32::WTSQuerySessionInformationW(p 0, i -1, i 5, *p .r1, *i .r2) i .r3'
  ${If} $3 <> 0
    System::Call 'kernel32::lstrcpynW(w .r4, p r1, i 512) p .r2'
    System::Call 'wtsapi32::WTSFreeMemory(p r1)'
  ${EndIf}
  System::Call 'wtsapi32::WTSQuerySessionInformationW(p 0, i -1, i 7, *p .r1, *i .r2) i .r3'
  ${If} $3 <> 0
    System::Call 'kernel32::lstrcpynW(w .r5, p r1, i 512) p .r2'
    System::Call 'wtsapi32::WTSFreeMemory(p r1)'
  ${EndIf}
  ; 2: NameSamCompatible (ドメイン\名前)
  System::Call 'secur32::GetUserNameExW(i 2, w .r6, *i 512) i .r3'
  ${If} $3 <> 0
  ${AndIf} $4 != ""
  ${AndIf} $5 != ""
  ${AndIf} "$5\$4" == $6
    StrCpy $0 1
  ${EndIf}
FunctionEnd

; 完了の画面: 別の人として動いているときは「RsEditor を実行」を出さない
Function FinishShow
  Call SameUser
  ${If} $0 = 0
    ${NSD_Uncheck} $mui.FinishPage.Run
    ShowWindow $mui.FinishPage.Run ${SW_HIDE}
  ${EndIf}
FunctionEnd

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
  !insertmacro ${onfile} "${LIST}"
  !insertmacro ${onfile} "Uninstall.exe"
  !undef FSTEP
  !undef DSTEP
!macroend

!macro ListStep rel
  FileWriteUTF16LE $1 "${rel}$\r$\n"
!macroend

; $R1 までの途中のフォルダに、リンク (接合点など) が無ければ $R2 = 1 (先は、ほかのフォルダなので触れない)。
; まだ無いフォルダはよい。インストール先そのものは調べない (置き場所を移した人がいるかもしれず、
; 触れるのは自分のファイルだけなので)
!macro DefineNoLink un
Function ${un}NoLink
  StrCpy $R2 0
  StrCpy $3 "$INSTDIR\$R1"
  ${Do}
    ${GetParent} $3 $3
    ${If} $3 == $INSTDIR
      StrCpy $R2 1
      Return
    ${EndIf}
    ${If} $3 == ""
      Return
    ${EndIf}
    System::Call 'kernel32::GetFileAttributesW(w r3) i .r1'
    ${If} $1 <> -1
      IntOp $1 $1 & 0x400
      ${If} $1 <> 0
        Return
      ${EndIf}
    ${EndIf}
  ${Loop}
FunctionEnd
!macroend
!insertmacro DefineNoLink ""
!insertmacro DefineNoLink "un."

; 一覧の 1 行 $R1 が、インストール先の中の普通のファイルなら $R2 = 1 にし、行末を外す。
; 一覧が壊れていても、ほかのフォルダや利用者のファイルに触れないように確かめる
!macro DefineCheckLine un
Function ${un}CheckLine
  StrCpy $R2 0
  StrCpy $1 $R1 2 -2
  ${If} $1 != "$\r$\n"
    Return
  ${EndIf}
  StrCpy $R1 $R1 -2
  StrCpy $1 $R1 1
  ${If} $1 == ""
  ${OrIf} $1 == "."
    Return
  ${EndIf}
  ; 「..」・ワイルドカードなどがあれば、本当のパスと一致しない
  GetFullPathName $1 "$INSTDIR\$R1"
  ${If} $1 != "$INSTDIR\$R1"
    Return
  ${EndIf}
  ; フォルダ (0x10) とリンク (0x400) は除く。無ければ -1 で、これも除かれる
  System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\$R1") i .r1'
  IntOp $1 $1 & 0x410
  ${If} $1 = 0
    Call ${un}NoLink
  ${EndIf}
FunctionEnd
!macroend
!insertmacro DefineCheckLine ""
!insertmacro DefineCheckLine "un."

; 前の版にあって今の版に無いファイルを .backup へ移す (確定したら消える。戻すときは元の場所へ戻る)。
; 使用中で動かせないものは、今の一覧に書き足し、次の上書き・アンインストールで消す。一覧を読めない・書き足せないときは $R0 = 1
Function DropGone
  ClearErrors
  ${IfNot} ${FileExists} "$INSTDIR\.backup\${LIST}"
    Return ; 一覧を作らなかった版から
  ${EndIf}
  FileOpen $R4 "$INSTDIR\.backup\${LIST}" r
  ${If} ${Errors}
    StrCpy $R0 1
    Return
  ${EndIf}
  ${Do}
    ClearErrors
    FileReadUTF16LE $R4 $R1
    ${If} ${Errors}
      ${ExitDo}
    ${EndIf}
    Call CheckLine
    ${If} $R2 = 1
    ${AndIfNot} ${FileExists} "$INSTDIR\.backup\$R1"
    ${AndIfNot} ${FileExists} "$INSTDIR\.backup\.added\$R1"
      ${GetParent} "$INSTDIR\.backup\$R1" $R2
      CreateDirectory "$R2"
      ClearErrors
      Rename "$INSTDIR\$R1" "$INSTDIR\.backup\$R1"
      ${If} ${Errors}
        ClearErrors
        FileOpen $1 "$INSTDIR\${LIST}" a
        ${If} ${Errors}
          StrCpy $R0 1
        ${Else}
          FileSeek $1 0 END
          FileWriteUTF16LE $1 "$R1$\r$\n"
          FileClose $1
          ${If} ${Errors}
            StrCpy $R0 1
          ${EndIf}
        ${EndIf}
      ${EndIf}
      ${GetParent} "$INSTDIR\$R1" $R2
      ${If} $R2 != $INSTDIR
        RMDir "$R2"
      ${EndIf}
    ${EndIf}
  ${Loop}
  ; 最後まで読めたか (壊れて 1 バイト余っているのはよい)
  FileSeek $R4 0 CUR $1
  FileSeek $R4 0 END $2
  IntOp $2 $2 - 1
  ${If} $1 < $2
    StrCpy $R0 1
  ${EndIf}
  FileClose $R4
FunctionEnd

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
  ; 印を外へ移すと、戻し残しが無ければ .backup は空になって消せる。残っていれば、印を戻して失敗とする。
  ; (途中で切れたときは、次の実行の初めに印を戻して、やり直す)
  ${If} $R3 = 0
    CreateDirectory "$INSTDIR\.update"
    ClearErrors
    Rename "$INSTDIR\.backup\${MARK}" "$INSTDIR\${MOVED_MARK}"
    ${If} ${Errors}
      StrCpy $R3 1
    ${Else}
      RMDir "$INSTDIR\.backup"
      ${If} ${Errors}
      ${OrIf} ${FileExists} "$INSTDIR\.backup\*.*"
        Rename "$INSTDIR\${MOVED_MARK}" "$INSTDIR\.backup\${MARK}"
        StrCpy $R3 1
      ${Else}
        Delete "$INSTDIR\${MOVED_MARK}"
      ${EndIf}
    ${EndIf}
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
      ; ここに自分でリンクを作ることは無い。あれば、たどらずに失敗とする
      System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\.backup\$R1") i .r1'
      IntOp $1 $1 & 0x400
      ${If} $1 <> 0
        StrCpy $R3 1
        Pop $R1
        ${ExitDo}
      ${EndIf}
      Call RestoreDir
      StrCpy $R2 $R1 7
      ${If} $R2 == ".added\"
        ; 新しく作ったフォルダ (空のときだけ消える)
        ; (リンクなら触れない)
        StrCpy $R2 $R1 "" 7
        ${If} $R2 != ""
          Push $R1
          StrCpy $R1 "$R2x"
          Call NoLink
          Pop $R1
          ${If} $R2 = 1
            StrCpy $R2 $R1 "" 7
            RMDir "$INSTDIR\$R2"
          ${Else}
            StrCpy $R3 1
          ${EndIf}
        ${EndIf}
      ${EndIf}
      ; 空になったものだけ消える。残れば、戻し残しがある
      RMDir "$INSTDIR\.backup\$R1"
      Pop $R1
    ${Else}
      ; 戻す先 (.added の中なら、消す先) の途中にリンクがあれば触れない
      Push $R1
      StrCpy $R2 $R1 7
      StrCpy $R1 "$R1$R5"
      ${If} $R2 == ".added\"
        StrCpy $R1 $R1 "" 7
      ${EndIf}
      Call NoLink
      Pop $R1
      ${If} $R2 = 0
        StrCpy $R3 1
        ${ExitDo}
      ${EndIf}
      StrCpy $R2 $R1 7
      ${If} $R2 == ".added\"
        StrCpy $R2 "$R1$R5" "" 7
        ClearErrors
        Delete "$INSTDIR\$R2"
        ${If} ${Errors}
          SetErrors
        ${Else}
          Delete "$INSTDIR\.backup\$R1$R5"
        ${EndIf}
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
  ReadRegDWORD $3 ${ROOT} "${UNINST_KEY}" "Options"
  !insertmacro EachOpt OptLoad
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
  ${AndIfNot} ${FileExists} "$INSTDIR\${MOVED_MARK}"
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

Function LinkFound
  MessageBox MB_OK|MB_ICONSTOP "次のフォルダの中に、ほかの場所へのリンクになっているフォルダがあるため、中止しました。$\r$\n$INSTDIR$\r$\n$\r$\nリンクを外してから、もう一度実行してください。" /SD IDOK
  SetErrorLevel 2
  Abort "リンクになっているフォルダがあります。"
FunctionEnd

; 配布するファイルを置くフォルダにリンクがあれば $R0 = 1
!macro LinkStep rel
  ${If} $R0 = 0
    StrCpy $R1 "${rel}"
    Call NoLink
    ${If} $R2 = 0
      StrCpy $R0 1
    ${EndIf}
  ${EndIf}
!macroend

Section "Install"
  SetShellVarContext ${CONTEXT}
  ; 前の実行が途中で切れていたら、先に前の状態へ戻す。.update の印は、初めてのインストールの途中で
  ; 切れた (まだ登録が無い) ときに、自分のフォルダだと分かるため
  ${If} $IsUpdate = 1
  ${OrIf} ${FileExists} "$INSTDIR\.update\${MARK}"
    ; 作業のフォルダがリンクなら、先はほかのフォルダなので触れない
    StrCpy $R1 ".backup\x"
    Call NoLink
    ${If} $R2 = 1
      StrCpy $R1 ".update\x"
      Call NoLink
    ${EndIf}
    ${If} $R2 = 0
      Call LinkFound
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\${MOVED_MARK}"
    ${AndIf} ${FileExists} "$INSTDIR\.backup\*.*"
      ClearErrors
      Rename "$INSTDIR\${MOVED_MARK}" "$INSTDIR\.backup\${MARK}"
      ${If} ${Errors}
        Call RestoreFailed
        SetErrorLevel 2
        Abort "前の状態に戻せませんでした。"
      ${EndIf}
    ${EndIf}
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

  StrCpy $R0 0
  !insertmacro EachFile LinkStep SkipStep
  ${If} $R0 <> 0
    Call LinkFound
  ${EndIf}

  ; 1. 全部を .update に書く (容量不足などの失敗は、ここで分かる。今までのものには触れない)
  SetOutPath "$INSTDIR\.update"
  StrCpy $OwnWork 1
  StrCpy $2 ""
  Call PutMark
  File /r "${STAGE}\*.*"
  ClearErrors
  WriteUninstaller "$INSTDIR\.update\Uninstall.exe"
  FileOpen $1 "$INSTDIR\.update\${LIST}" w
  !insertmacro EachFile ListStep SkipStep
  FileClose $1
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
  ${If} $R0 = 0
    Call DropGone
  ${EndIf}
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

  ; 4. 追加の設定。できなくても本体は使えるので、知らせて続ける
  SectionGetSize 0 $0
  WriteRegDWORD ${ROOT} "${UNINST_KEY}" "EstimatedSize" $0
  StrCpy $R0 0
  Call ApplyOpts
  ${If} $R0 <> 0
    MessageBox MB_OK|MB_ICONEXCLAMATION "RsEditor は入りましたが、ショートカットや関連付けの一部を登録できませんでした。" /SD IDOK
  ${EndIf}

  ${If} $IsAuto = 1
    Call SameUser
    ${If} $0 = 1
      Call RunApp
    ${Else}
      MessageBox MB_OK|MB_ICONINFORMATION "RsEditor の更新が終わりました。スタートメニューから起動してください。" /SD IDOK
    ${EndIf}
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
  Call un.NoLink
  ${If} $R2 = 0
    Return
  ${EndIf}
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

; 「プログラムから開く」で選ばれたときに Windows が作る登録 (Applications\${EXE} と <拡張子>_auto_file) のうち、
; 消したこの RsEditor を指すものを消す (残すと、開けないものが一覧に出続ける)。
; ユーザーごとの登録なので、削除を実行した人の分だけ。消せなくても害は無いので、知らせない
!macro DropCommand key
  ReadRegStr $1 HKCU "${key}\shell\open\command" ""
  ${If} $1 == '"$INSTDIR\${EXE}" "%1"'
    DeleteRegValue HKCU "${key}\shell\open\command" ""
    DeleteRegKey /ifempty HKCU "${key}\shell\open\command"
    DeleteRegKey /ifempty HKCU "${key}\shell\open"
    DeleteRegKey /ifempty HKCU "${key}\shell"
    DeleteRegKey /ifempty HKCU "${key}"
  ${EndIf}
!macroend

Function un.DropChosen
  !insertmacro DropCommand "${CLS}\Applications\${EXE}"
  ; 消すと後ろの番号がずれるので、後ろから見る
  StrCpy $2 0
  ${Do}
    EnumRegKey $3 HKCU "${CLS}" $2
    ${If} $3 == ""
      ${ExitDo}
    ${EndIf}
    IntOp $2 $2 + 1
  ${Loop}
  ${DoWhile} $2 > 0
    IntOp $2 $2 - 1
    EnumRegKey $3 HKCU "${CLS}" $2
    StrCpy $4 $3 "" -10
    ${If} $4 == "_auto_file"
      !insertmacro DropCommand "${CLS}\$3"
    ${EndIf}
  ${Loop}
  ClearErrors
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
  ; 前の上書きで消せなかったものも含めて、一覧のファイルを消す (一覧と自分自身は最後)
  ClearErrors
  FileOpen $R4 "$INSTDIR\${LIST}" r
  ${IfNot} ${Errors}
    ${Do}
      ClearErrors
      FileReadUTF16LE $R4 $R1
      ${If} ${Errors}
      ${OrIf} $R0 <> 0
        ${ExitDo}
      ${EndIf}
      Call un.CheckLine
      ${If} $R2 = 1
      ${AndIf} $R1 != "${LIST}"
      ${AndIf} $R1 != "Uninstall.exe"
        Call un.DeleteOne
      ${EndIf}
    ${Loop}
    FileClose $R4
  ${EndIf}
  !insertmacro EachFile UnDeleteStep SkipStep
  ${If} $R0 <> 0
    ; 削除プログラムと登録は残す (後でもう一度削除できるように)
    MessageBox MB_OK|MB_ICONEXCLAMATION "削除を完了できませんでした。$\r$\nアプリを閉じてから、もう一度アンインストールしてください。" /SD IDOK
    SetErrorLevel 2
    Abort "削除できないファイルがあります。"
  ${EndIf}
  !insertmacro EachFile SkipStep RemoveDirStep
  StrCpy $R1 ".update\x"
  Call un.NoLink
  ${If} $R2 = 1
    RMDir /r "$INSTDIR\.update"
  ${EndIf}
  StrCpy $R1 ".backup\x"
  Call un.NoLink
  ${If} $R2 = 1
    RMDir /r "$INSTDIR\.backup"
  ${EndIf}
  RMDir "$INSTDIR"
  ; 登録が、この場所のものであるときだけ消す
  ReadRegStr $0 ${ROOT} "${UNINST_KEY}" "InstallLocation"
  ${If} $0 == $INSTDIR
    Call un.DropChosen
    ${Do}
      StrCpy $R0 0
      !insertmacro EachExt ExtOpenDrop
      !insertmacro NewMdDrop
      !insertmacro EachExt ExtTypeDrop
      !insertmacro DropKey "${CONTEXT_KEY}"
      !insertmacro DesktopDrop
      !insertmacro NotifyShell
      ${If} $R0 = 0
        ${ExitDo}
      ${EndIf}
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "RsEditor は削除しましたが、関連付けやショートカットの一部を消せませんでした。$\r$\n$\r$\nもう一度試すときは「再試行」を、残したまま終わるときは「キャンセル」を押してください。" /SD IDCANCEL IDRETRY +2
      ${ExitDo}
    ${Loop}
    Delete "$SMPROGRAMS\${REG_NAME}.lnk"
    DeleteRegKey ${ROOT} "${UNINST_KEY}"
    ReadRegStr $0 ${ROOT} "${UNINST_KEY}" "InstallLocation"
    ${If} $0 != ""
      MessageBox MB_OK|MB_ICONEXCLAMATION "RsEditor は削除しましたが、Windows の「アプリ」の一覧から外せませんでした。" /SD IDOK
      SetErrorLevel 2
    ${EndIf}
  ${EndIf}
SectionEnd
