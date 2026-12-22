# RsEditor の配布物 (ポータブル版の zip / 7z と、インストーラの setup.exe) を作る。
#
# 使い方 (リポジトリのルートで):  pwsh tools\package.ps1
#
# 0. assets\THIRD_PARTY_LICENSES.txt が今の Cargo.lock から作った内容と同じか確かめる (古ければ中止)
# 1. cargo build --release --target x86_64-pc-windows-msvc --locked を行い、
#    cargo が報告した exe (compiler-artifact の executable) を検査する
#    (exe は x64 の PE で、バージョン情報が Cargo.toml の version と一致することを確認する)
# 2. 実行ごとの一時フォルダ (dist\.work-*) に RsEditor\ を作って配布するファイルを集める
#    (フォルダ名・exe 名にはバージョンを付けない。更新時は上書きしてもらう)
# 3. 同じ一時フォルダで zip / 7z を作り、両方を 7z t で検査して中身を確認する。
#    同じ RsEditor\ から、インストーラ (tools\installer.nsi、NSIS 3) も作り、中の exe が同じものか確かめる
# 4. すべての検査に通ってから、dist\RsEditor-v<version>-windows-x64.zip / .7z / -setup.exe を置き換え、
#    最後にルートの RsEditor.exe を更新する (途中で失敗したら以前のものを元に戻す。
#    戻せなかった場合は退避先 dist\.work-* を残して場所を表示する)
#
# -DistDir は出力先 (既定は dist)。テスト用。
# -SetupOnly はインストーラだけを作る (開発版の確認用。zip / 7z は作らない)。

param(
    [string]$DistDir = '',
    [switch]$SetupOnly
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$Target = 'x86_64-pc-windows-msvc'

$sevenZip = Join-Path $env:ProgramFiles '7-Zip\7z.exe'
if (-not (Test-Path $sevenZip)) { throw "7-Zip が見つかりません: $sevenZip" }
$makensis = @(${env:ProgramFiles(x86)}, $env:ProgramFiles) | Where-Object { $_ } |
    ForEach-Object { Join-Path $_ 'NSIS\makensis.exe' } | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $makensis) { throw 'NSIS 3 (makensis.exe) が見つかりません。https://nsis.sourceforge.io/ から入れてください' }

# Cargo.toml の version
$version = (Select-String -Path 'Cargo.toml' -Pattern '^version\s*=\s*"([^"]+)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
Write-Host "version: $version"

# 0. アプリに埋め込む assets\THIRD_PARTY_LICENSES.txt が、今の Cargo.lock から作った内容と同じか確かめる
#    (ヘルプの「ライセンス」に出る文書。古いまま配らないため。改行コードの違いは無視する)
$tpTmp = Join-Path ([System.IO.Path]::GetTempPath()) ("third_party_licenses-" + [Guid]::NewGuid().ToString('N') + '.txt')
try {
    python tools\third_party_licenses.py $tpTmp
    if ($LASTEXITCODE -ne 0) { throw 'THIRD_PARTY_LICENSES.txt の作成に失敗しました' }
    if (-not (Test-Path 'assets\THIRD_PARTY_LICENSES.txt')) {
        throw 'assets/THIRD_PARTY_LICENSES.txt が古くなっています。python tools\third_party_licenses.py assets\THIRD_PARTY_LICENSES.txt で作り直してください'
    }
    $want = [System.IO.File]::ReadAllText($tpTmp) -replace "`r`n", "`n"
    $have = [System.IO.File]::ReadAllText((Join-Path $root 'assets\THIRD_PARTY_LICENSES.txt')) -replace "`r`n", "`n"
    # 文字コードの値で比べる (-cne は文化圏の規則で比べ、違う文字列を同じとみなすことがある)
    if (-not [string]::Equals($want, $have, [System.StringComparison]::Ordinal)) {
        throw 'assets/THIRD_PARTY_LICENSES.txt が古くなっています。python tools\third_party_licenses.py assets\THIRD_PARTY_LICENSES.txt で作り直してください'
    }
}
finally {
    if (Test-Path $tpTmp) { Remove-Item $tpTmp -Force -ErrorAction SilentlyContinue }
}

# ビルド環境に固有の文字列が入っていないかを調べる (UTF-8 と UTF-16)
Add-Type -AssemblyName System.IO.Compression
function Assert-Portable([byte[]]$data, [string]$name) {
    $latin = [Text.Encoding]::Latin1
    $text = $latin.GetString($data)
    $userDir = $env:USERPROFILE
    foreach ($p in @($userDir, $userDir.Replace('\', '/'), $userDir.Replace('\', '\\'), $env:COMPUTERNAME)) {
        foreach ($enc in @([Text.Encoding]::UTF8, [Text.Encoding]::Unicode)) {
            if ($p -and $text.IndexOf($latin.GetString($enc.GetBytes($p)), [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                throw "$name に、ビルド環境に固有の文字列が入っています"
            }
        }
    }
    # pptx などは zip なので、中のファイルも調べる
    if ($data.Length -gt 4 -and $data[0] -eq 0x50 -and $data[1] -eq 0x4B -and $data[2] -eq 3 -and $data[3] -eq 4) {
        $zip = [IO.Compression.ZipArchive]::new([IO.MemoryStream]::new($data))
        try {
            foreach ($entry in $zip.Entries) {
                $copy = [IO.MemoryStream]::new()
                $in = $entry.Open()
                try { $in.CopyTo($copy) } finally { $in.Dispose() }
                Assert-Portable $copy.ToArray() "$name の $($entry.FullName)"
            }
        } finally { $zip.Dispose() }
    }
}

# 1. ビルド (ターゲットと Cargo.lock を固定し、できた exe のパスは cargo の出力から得る)
# ソースの場所は、ビルド環境によらない名前にする
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
# 複数が当てはまるときは後のものが優先されるので、広いものから並べる (区切りは 0x1F)
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "--remap-path-prefix=$($env:USERPROFILE)=home"
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$root=rs_editor"
) -join [char]0x1F
try {
    $cargoOut = & cargo build --release --target $Target --locked --message-format=json-render-diagnostics
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags
}
if ($LASTEXITCODE -ne 0) { throw 'cargo build --release に失敗しました' }
$exePath = $null
foreach ($line in $cargoOut) {
    if (-not ($line -is [string]) -or -not $line.StartsWith('{')) { continue }
    $msg = $line | ConvertFrom-Json
    if ($msg.reason -eq 'compiler-artifact' -and $msg.executable -and
        $msg.target.name -eq 'rs_editor' -and ($msg.target.kind -contains 'bin')) {
        $exePath = $msg.executable
    }
}
if (-not $exePath -or -not (Test-Path $exePath)) {
    throw 'cargo の出力から rs_editor の実行ファイルを特定できませんでした'
}
Write-Host "built: $exePath"

# exe の検査: PE の Machine が x64 (0x8664) であること
$bytes = [System.IO.File]::ReadAllBytes($exePath)
if ($bytes.Length -lt 0x40 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) { throw "PE ファイルではありません: $exePath" }
$peOffset = [BitConverter]::ToInt32($bytes, 0x3C)
if ($peOffset -lt 0 -or $peOffset + 6 -gt $bytes.Length -or
    $bytes[$peOffset] -ne 0x50 -or $bytes[$peOffset + 1] -ne 0x45 -or
    $bytes[$peOffset + 2] -ne 0 -or $bytes[$peOffset + 3] -ne 0) {
    throw "PE ヘッダーが不正です: $exePath"
}
$machine = [BitConverter]::ToUInt16($bytes, $peOffset + 4)
if ($machine -ne 0x8664) { throw ('exe が x64 ではありません (Machine = 0x{0:X4}): {1}' -f $machine, $exePath) }
# バージョン情報 (build.rs の winresource が Cargo.toml の version をそのまま FileVersion / ProductVersion に入れる)
$vi = (Get-Item $exePath).VersionInfo
if ($vi.FileVersion -ne $version -or $vi.ProductVersion -ne $version) {
    throw "exe のバージョン情報 (FileVersion=$($vi.FileVersion), ProductVersion=$($vi.ProductVersion)) が Cargo.toml の version ($version) と一致しません"
}

# 2. 一時フォルダに配布フォルダを作る (以前のアーカイブには触れない)
if (-not $DistDir) { $DistDir = Join-Path $root 'dist' }
New-Item -ItemType Directory -Force $DistDir | Out-Null
$DistDir = (Resolve-Path $DistDir).Path
$work = Join-Path $DistDir (".work-" + [Guid]::NewGuid().ToString('N'))
$base = "RsEditor-v$version-windows-x64"
$archives = if ($SetupOnly) { @() } else { @('zip', '7z') }
$keepWork = $false
try {
    $stage = Join-Path $work 'RsEditor'
    New-Item -ItemType Directory -Force $stage | Out-Null

    Copy-Item $exePath (Join-Path $stage 'RsEditor.exe')
    Copy-Item 'RsEditor_使い方ガイド.pptx' $stage
    Copy-Item 'samples' (Join-Path $stage 'samples') -Recurse
    if (-not (Test-Path 'LICENSE')) { throw 'LICENSE がありません' }
    Copy-Item 'LICENSE' (Join-Path $stage 'LICENSE.txt')
    python tools\third_party_licenses.py (Join-Path $stage 'THIRD_PARTY_LICENSES.txt')
    if ($LASTEXITCODE -ne 0) { throw 'THIRD_PARTY_LICENSES.txt の作成に失敗しました' }

    # 同梱するものを全部調べてから、アーカイブにする
    foreach ($f in Get-ChildItem $stage -Recurse -File -Force) {
        Assert-Portable ([IO.File]::ReadAllBytes($f.FullName)) $f.Name
    }

    # 3. アーカイブ (一時フォルダで実行し、中身が RsEditor\... になるようにする)
    $sampleCount = (Get-ChildItem (Join-Path $stage 'samples') -Recurse -File | Measure-Object).Count
    Push-Location $work
    try {
        foreach ($ext in $archives) {
            $file = "$base.$ext"
            & $sevenZip a "-t$ext" -mx=9 $file 'RsEditor' | Out-Null
            if ($LASTEXITCODE -ne 0) { throw "$file の作成に失敗しました" }

            # 検査: アーカイブ自体の整合性と中身
            & $sevenZip t $file | Out-Null
            if ($LASTEXITCODE -ne 0) { throw "$file の検査 (7z t) に失敗しました" }
            $paths = @(& $sevenZip l -slt -ba $file |
                Where-Object { $_ -like 'Path = *' } |
                ForEach-Object { ($_.Substring(7)) -replace '\\', '/' })
            if ($paths.Count -eq 0) { throw "$file の中身を読み取れません" }
            $tops = @($paths | ForEach-Object { ($_ -split '/')[0] } | Select-Object -Unique)
            if ($tops.Count -ne 1 -or $tops[0] -cne 'RsEditor') {
                throw "$file のトップが RsEditor\ だけになっていません: $($tops -join ', ')"
            }
            foreach ($need in 'RsEditor/RsEditor.exe', 'RsEditor/LICENSE.txt', 'RsEditor/THIRD_PARTY_LICENSES.txt') {
                if ($paths -cnotcontains $need) { throw "$file に $need がありません" }
            }
            if (-not ($paths | Where-Object { $_ -like 'RsEditor/*.pptx' })) { throw "$file に使い方ガイド (pptx) がありません" }
            $samples = @($paths | Where-Object { $_ -like 'RsEditor/samples/*' })
            if (@($samples | Where-Object { $_ -match '\.[^/]+$' }).Count -lt $sampleCount) { throw "$file の samples\ のファイルが足りません" }
            Write-Host "verified: $file"
        }
    }
    finally {
        Pop-Location
    }

    # 3b. インストーラ。入れる・消すファイルの一覧は、配布フォルダの中身から作る
    #     (フォルダごと扱うと、利用者が置いたファイルまで消えるため)
    $setup = "$base-setup.exe"
    $esc = { param($p) '"' + $p.Substring($stage.Length + 1).Replace('$', '$$') + '"' }
    $list = @(
        Get-ChildItem $stage -Recurse -File | ForEach-Object { '!insertmacro ${FSTEP} ' + (& $esc $_.FullName) }
        Get-ChildItem $stage -Recurse -Directory | Sort-Object { $_.FullName.Length } -Descending |
            ForEach-Object { '!insertmacro ${DSTEP} ' + (& $esc $_.FullName) }
    )
    $listFile = Join-Path $work 'file_list.nsh'
    [System.IO.File]::WriteAllLines($listFile, [string[]]$list, [System.Text.UTF8Encoding]::new($true))
    if ($version -notmatch '^(\d+)\.(\d+)\.(\d+)') { throw "version の形が不正です: $version" }
    $versionNum = "$($Matches[1]).$($Matches[2]).$($Matches[3]).0"
    & $makensis /V2 /WX /INPUTCHARSET UTF8 "/DVERSION=$version" "/DVERSION_NUM=$versionNum" "/DSTAGE=$stage" `
        "/DFILE_LIST=$listFile" "/DICON=$(Join-Path $root 'assets\icon.ico')" "/DOUTFILE=$(Join-Path $work $setup)" `
        (Join-Path $PSScriptRoot 'installer.nsi')
    if ($LASTEXITCODE -ne 0) { throw "$setup の作成に失敗しました" }
    # 検査: 版と、中の exe が配布フォルダのものと同じこと (7-Zip は NSIS のインストーラを読める)
    $si = (Get-Item (Join-Path $work $setup)).VersionInfo
    if ($si.ProductVersion -ne $version) { throw "$setup のバージョン情報 ($($si.ProductVersion)) が $version と一致しません" }
    $check = Join-Path $work 'setup-check'
    & $sevenZip x (Join-Path $work $setup) "-o$check" -y | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$setup の検査 (7z x) に失敗しました" }
    foreach ($f in Get-ChildItem $stage -Recurse -File) {
        $rel = $f.FullName.Substring($stage.Length + 1)
        $in = Join-Path $check (Join-Path '.update' $rel)
        if (-not (Test-Path -LiteralPath $in)) { throw "$setup に $rel がありません" }
        if ((Get-FileHash -LiteralPath $in).Hash -ne (Get-FileHash -LiteralPath $f.FullName).Hash) { throw "$setup の $rel が元と違います" }
    }
    Write-Host "verified: $setup"

    # 4. 検査がすべて通ってから公開する: 配布物を dist に移し、最後にルートの RsEditor.exe を更新する。
    #    途中で失敗したら以前のものを戻す。戻せなかった場合は $work (退避した以前のファイル) を残す。
    $backup = Join-Path $work 'backup'
    New-Item -ItemType Directory -Force $backup | Out-Null
    $products = @($archives | ForEach-Object { "$base.$_" }) + $setup
    $items = @(
        foreach ($name in $products) {
            [pscustomobject]@{ Name = $name; Src = (Join-Path $work $name); Dest = (Join-Path $DistDir $name); Had = $false; Done = $false }
        }
        [pscustomobject]@{ Name = 'RsEditor.exe'; Src = $exePath; Dest = (Join-Path $root 'RsEditor.exe'); Had = $false; Done = $false }
    )
    try {
        foreach ($it in $items) {
            $it.Had = Test-Path $it.Dest
            if ($it.Had) { Move-Item $it.Dest (Join-Path $backup $it.Name) -Force }
            if ($it.Name -eq 'RsEditor.exe') {
                # 同じフォルダの一時名へコピーし、コピーが終わってから正式な名前へ改名する。
                # 正式な名前へ直接コピーすると、途中 (ディスクの空きなど) で失敗したときに、
                # 中途半端な exe が正式な名前のまま残る (以前の exe が無い初回は、元に戻す対象にもならない)
                $tmpExe = "$($it.Dest).tmp-$([Guid]::NewGuid().ToString('N'))"
                try {
                    Copy-Item $it.Src $tmpExe -Force
                    Move-Item $tmpExe $it.Dest -Force
                }
                finally {
                    if (Test-Path $tmpExe) { Remove-Item $tmpExe -Force -ErrorAction SilentlyContinue }
                }
            }
            else { Move-Item $it.Src $it.Dest -Force }
            $it.Done = $true
        }
    }
    catch {
        $err = $_
        $restoreFailed = $false
        # 元に戻す: 新しく置いたものを消し、退避しておいた以前のものを戻す (1 つ失敗しても残りは続ける)
        foreach ($it in $items) {
            $old = Join-Path $backup $it.Name
            try {
                if ($it.Done -and (Test-Path $it.Dest)) { Remove-Item $it.Dest -Force }
                if ($it.Had -and (Test-Path $old)) { Move-Item $old $it.Dest -Force }
            }
            catch {
                $restoreFailed = $true
                Write-Host "復元に失敗しました: $($it.Dest) ($($_.Exception.Message))" -ForegroundColor Red
            }
        }
        if ($restoreFailed) {
            $keepWork = $true
            Write-Host "以前のファイルの退避先を残しました: $backup" -ForegroundColor Red
            Write-Host "  手作業でここから dist (と RsEditor.exe) に戻してください。" -ForegroundColor Red
        }
        throw $err
    }
    foreach ($name in $products) { Write-Host "created: $(Join-Path $DistDir $name)" }
    Write-Host "updated: $(Join-Path $root 'RsEditor.exe')"
}
finally {
    if (-not $keepWork -and (Test-Path $work)) { Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue }
}
