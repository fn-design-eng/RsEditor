# 自動更新のための情報 (RsEditor-update.txt) を作り、更新用の秘密鍵で署名する。
#
# 使い方 (package.ps1 の後、リポジトリのルートで):  pwsh tools\sign_update.ps1 -SecretKey <秘密鍵のファイル>
#
# - 署名の道具は minisign (winget install jedisct1.minisign)。秘密鍵のパスワードは minisign が聞く
#   (このスクリプトは、パスワードも秘密鍵の中身も読まない)。
# - できた dist\RsEditor-update.txt と .minisig を、setup.exe と一緒に GitHub Release に添付する。
#   RsEditor は「最新」のリリースからこの 2 つを読む。v1 系統のリリースは「最新」に指定しないこと。
# - 秘密鍵は、リポジトリの外に置く。なくすと、配った版へ自動更新を届けられなくなる。

param(
    [Parameter(Mandatory)][string]$SecretKey,
    [string]$DistDir = ''
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $DistDir) { $DistDir = Join-Path $root 'dist' }
$minisign = (Get-Command minisign -ErrorAction SilentlyContinue)?.Source
if (-not $minisign) {
    $minisign = Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Links\minisign.exe'
    if (-not (Test-Path $minisign)) { throw 'minisign が見つかりません。winget install jedisct1.minisign で入れてください' }
}
$SecretKey = (Resolve-Path -LiteralPath $SecretKey).Path
if ($SecretKey.StartsWith($root + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
    throw '秘密鍵がリポジトリの中にあります。外に移してください'
}
$pub = Join-Path $root 'assets\update_key.pub'

$version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
$setup = Join-Path $DistDir "RsEditor-v$version-windows-x64-setup.exe"
if (-not (Test-Path $setup)) { throw "$setup がありません。先に tools\package.ps1 を実行してください" }
# 中身の版と大きさを確かめる (古いもの・別のものに署名しない。上限は src\update.rs の MAX_SETUP と同じ)
$setupVersion = (Get-Item $setup).VersionInfo.ProductVersion
if ($setupVersion -ne $version) { throw "$setup の版 ($setupVersion) が $version と一致しません" }
if ($version -cnotmatch '^[0-9]{1,6}\.[0-9]{1,6}\.[0-9]{1,6}(-dev[0-9]{1,6})?\z') { throw "version の形が不正です: $version" }
if ((Get-Item $setup).Length -gt 200MB) { throw "$setup が大きすぎます" }

$info = Join-Path $DistDir 'RsEditor-update.txt'
$sig = "$info.minisig"
$hash = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash.ToLowerInvariant()
$text = "RsEditorUpdate 1`nversion=$version`nsize=$((Get-Item $setup).Length)`nsha256=$hash`n"
if (Test-Path $sig) { Remove-Item $sig -Force }
[System.IO.File]::WriteAllText($info, $text, [System.Text.UTF8Encoding]::new($false))

& $minisign -S -s $SecretKey -m $info -x $sig -t "RsEditor v$version"
if ($LASTEXITCODE -ne 0) { throw '署名に失敗しました' }
# アプリに組み込んだ公開鍵で確かめる (別の鍵で署名したものを配らない)
& $minisign -V -p $pub -m $info -x $sig
if ($LASTEXITCODE -ne 0) {
    Remove-Item $sig -Force -ErrorAction SilentlyContinue
    throw 'assets\update_key.pub の公開鍵と合いません。秘密鍵が違います'
}
Write-Host "created: $info"
Write-Host "created: $sig"
