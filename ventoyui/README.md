# ventoy-ui v0.7.1

CachyOS (デスクトップ環境なし) で Webブラウザから Ventoy USB を作成するための Web-UI。
GUI相当の設定をブラウザから行える。

- バインド: `127.0.0.1:3363` (LAN内には公開せず、Tailscale Serve経由でhttps公開)
- ファビコン: USBメモリをイメージした `favicon.svg` を配信 (`/` と `/favicon.svg`・`/favicon.ico` に対応)
- Ventoy ダウンロード先: `~/workspace/ventoyui/ventoy` (ボタンで作成・展開)
- 対象: USBドライブ (プルダウン) / イメージファイル (`ventoy.qcow2` 等の任意パス)。
  イメージへの書き込みは qcow2→nbd・raw→loop でブロックデバイス接続してから
  `Ventoy2Disk.sh` を実行。nbd/loop が無い環境では `VentoyWorker.sh` と等価の
  ユーザーランド書き込み (sfdisk/parted・事前ビルド済みイメージのdd・UUID埋め込み、
  ファイルコピー不要のためカーネルマウント不要) に自動フォールバック。
  非破壊インストールのみイメージでは未対応
- オプション: GPT/MBR (既定 GPT)、インストール (`-i`) / 強制インストール (`-I`) / アップデート (`-u`)、
  Secure Boot (`-s`/`-S`)、予約領域 (`-r`)、ラベル (`-L`)、非破壊インストール (`-n`)
- 管理: GitHubからアップデート (`git pull`)、Ventoy-UIの再起動

## 7. Windowsドライババックアップ・復元スクリプト作成

- ボタン一つでUSBメモリ (Ventoyデータパーティション) 内に `driver-backup` フォルダを作成し、
  `driver_backup.bat` / `driver_backup.ps1` / `driver_restore.bat` の3ファイルを書き込む
  (リポジトリ内の `driver-scripts/` がテンプレート。USBへの書き込み時にCRLFへ変換)
- バックアップはWindows側で `driver_backup.bat` を右クリック→「管理者として実行」
  (`Export-WindowsDriver` で同じ場所の `drivers\` へエクスポート)、
  復元は `driver_restore.bat` をダブルクリック (自動UAC昇格し `pnputil` で一括復元)
- 対象はカード5でマウント中のVentoyパーティション (未マウント時はUSBドライブ /
  イメージファイルを自動でマウント→書き込み→アンマウント)。guestfish接続中 (qcow2等) の場合は
  イメージ内に直接書き込む。既存の同名ファイルは上書きされる

## 6. Windows11用設定ファイル作成

- ボタン一つで下記と等価の処理を実行
  (`cp scripts/ventoy-win.sh win11/ventoy-win.sh` → `chmod +x` → `./win11/ventoy-win.sh`、
  スクリプトは同梱ソースを使用し外部から取得しない)
- `ventoy/ventoy.json` (Win11チェック回避+自動インストール) と
  `ventoy/autounattend.xml` を作成。対象はカード5でマウント中のVentoyパーティション
  (未マウント時はUSB自動検出)。スクリプトの確認プロンプトには自動で `y` と回答し、
  複数ISOがある場合は対象ファイル名の指定が必要 (空欄時は `Windows11_Client_x64〜` を自動優先)。
  作成状態 (`ventoy/ventoy.json` / `ventoy/autounattend.xml` の有無) はカード5でマウント中にカード内で確認できる
- 26H2 (26300) のOOBEで「国または地域」「キーボードレイアウト」「2つ目のキーボードレイアウト」で
  止まらないようにする: ロケール4項目 (Input/System/UI/UserLocale = ja-JP系) はoobeSystemでのみ指定し
  (specializeに置くと地域設定画面が表示されるため置かない)、specializeのRunSynchronousで
  デバイスセットアップ地域 `DeviceRegion=122` (日本)・`BypassNRO=1` をOOBE開始前に先行設定する。
  これらのコマンドは `cmd.exe /c ... || exit 0` で包み、失敗しても特殊化が異常終了して
  「コンピューターが予期せず再起動されたか...」で止まらないようにしている
  (v0.7.0の `oobe.xml` 配置用PowerShell命令やRunSynchronous内のコメントが特殊化失敗の
  原因になったため撤去)。`ventoy.json` には `VTOY_WIN11_BYPASS_NRO` と
  テンプレート自動選択 `autosel: 1` も入れる

## 5. ISOイメージダウンロード

- USBメモリ / qcow2・img イメージ内の Ventoyデータパーティション (第1パーティション) を
  `/mnt/ventoy-iso` にマウントし、保存済みISOの一覧表示とアンマウントが可能
- URL入力欄に `.iso` の直接リンクを入力してダウンロード (debian-UI の Limine編集
  「または直接URLを入力」と同じ流儀: URL検証・進捗バー・キャンセル付き)
- ダウンロード前に空き容量を事前チェックし、不足時は開始前にエラーを表示。
  guestfish経由の保存時はディスク backed な `/var/tmp` を一時領域に使う
  (tmpfs の `/tmp` だと大容量ISOで容量不足になるため)
- qcow2 のマウントには `qemu-img` が必要 (`sudo pacman -S qemu-img`)。raw (.img) は `losetup` で対応
- qcow2 マウント時は nbdモジュールのロード・空き `/dev/nbdN` の自動確保を行う
- nbd/loop が使えない環境では guestfish (libguestfs) にフォールバック。
  不足パッケージ (`libguestfs` / `qemu-img`) は「〜をインストールしますか?」の確認後に
  自動導入 (pacman) し、マウントを再試行する。
  同一qcow2へのguestfish同時アクセスは直列化し、書き込み失敗時は部分ファイルを削除する

## 使い方

```bash
# 直接起動
sudo python3 ~/workspace/ventoyui/ventoyui-main/app.py
# http://127.0.0.1:3363 にアクセス (または Tailscale Serve経由で https アクセス)

# Tailscale Serveでhttps公開 (既存のServe設定は残したまま3363のみ追加)
tailscale serve --bg --https=3363 http://127.0.0.1:3363
tailscale serve status  # 既存の3339/3355/3362/8090等が残っていることを確認

# systemd で常駐 (推奨)
sudo cp ~/workspace/ventoyui/ventoyui-main/ventoy-ui.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now ventoy-ui
```

## 依存関係

- Python3 (標準ライブラリのみ)
- `lsblk`, `git`, `curl` 相当機能 (ダウンロードは Python 内蔵)
- qcow2 新規作成時のみ `qemu-img` があれば使用 (`sudo pacman -S qemu-img`)、無ければ raw で作成

## 注意

- 書き込みには root 権限が必要。USB 書き込み時は対象デバイスを必ず確認すること。
- Ventoy 本体の CLI 仕様: `Ventoy2Disk.sh {-i|-I|-u} [-g] [-s/-S] [-r MB] [-L label] [-n] /dev/sdX`
