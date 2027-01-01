# debian-UI

Webベースのサーバー管理ツール (現在のバージョン: **v.7.4.0**)。Tailscale内のHTTPS経由でアクセス可能です。 [ubuntu-UI](https://github.com/hirogura/ubuntuui) (v6.7.0) を Debian 向けに移植したもので、連携アプリのソースをすべてこのリポジトリに同梱しています。

## v.7.4.0 の主な変更点

- VMmanager のサーバーを Flask (Python) から Rust に書き換えました (vmmanager/rust/)。フロント (templates / static / novnc) は外置きでディスクから配信するため、フロント修正は再ビルド不要です。libvirt 操作は virsh 経由で、API・環境変数は Python 版互換です。Python 版 (vmmanager/app.py) は残置しています。Debian 固有の挙動 (OVMF 記述子に acpi-s4 が無いため suspend-to-disk は無効、既定マシンタイプは QEMU の版に依存しない q35、SR-IOV ドライバ導入の apt / .deb / GRUB 経路) は Python 版に合わせています。
- Rust バイナリは musl 静的リンクにしました。install-vmmanager.sh / sync-vmmanager.sh は GitHub Releases の musl バイナリを優先取得し (現在のバージョンに対応するタグを先に試し、無ければ latest。sha256 ファイルも取得して検証し、不一致の場合はそのバイナリを使いません)、取得できない場合のみ cargo build にフォールバックします。取得先は DEBIANUI_RELEASE_REPO / DEBIANUI_RELEASE_TAG で上書きでき、上書き時はそのタグのみ試します。Python venv / Flask の構築は不要になりました (websockify のみ外部コマンド)。既存インストールの systemd unit が Python 版 (ExecStart が venv/bin/python .../app.py) のままの場合、sync 時に Rust バイナリ起動へ自動で書き換えます (旧 unit は .bak-python にバックアップ)。
- 本体アップデート (selfupdate) 後の同梱アプリ自動更新に VMmanager を追加し、同梱4アプリ (selfcode / Easy Incus / selfEx / VMmanager) になりました。setup.sh 単体実行時の同梱同期でも VMmanager の未インストール判定と結果マーカーが付きます。selfupdate 経由では二重実行を避けるため setup.sh 側では4アプリを除き、本体更新後に実行します。
- GitHub Actions ワークフロー (release-binaries) のビルド対象に VMmanager を追加しました。

## v.7.3.1 の主な変更点

- 本体アップデート (selfupdate) の完了後に、インストール済みの同梱3アプリ (selfcode / Easy Incus / selfEx) も自動で sync 更新するようになりました。未インストールのアプリはスキップし、sync に失敗しても本体アップデートは失敗扱いにせず、結果 (更新済み / スキップ / 失敗) をアップデートログとステータス (`/api/system/selfupdate/status` の `apps`) と完了表示で確認できます。同梱アプリの更新は本体再起動の前に完了します。
- setup.sh 単体実行時の同梱アプリ同期でも Easy Incus が対象に入るようになりました (従来は旧名 easylxd のままだったため対象外でした)。selfupdate 経由では二重実行を避けるため setup.sh 側では3アプリを除き、本体更新後に実行します。

## v.7.3.0 の主な変更点

- selfcode / Easy Incus / selfEx のサーバーを Node.js から Rust に書き換えました (selfcode/rust/、easyincus/rust/、selfex/rust/)。フロント (public/ 等) は外置きでディスクから配信するため、フロント修正は再ビルド不要です。API・環境変数・apps.json / dtv.json の形式、selfEx の設定値 (server.js 生成物からの引き継ぎ) は互換で、Node / npm / node-pty が不要になりました。
- Rust バイナリは musl 静的リンクにしました。glibc のバージョンに依存しない単一バイナリです。
- install スクリプト3本 (selfcode / Easy Incus / selfEx) を Rust 版対応にしました。GitHub Releases の musl バイナリを優先取得し (現在のバージョンに対応するタグを先に試し、無ければ latest。sha256 ファイルも取得して検証し、不一致の場合はそのバイナリを使いません)、取得できない場合のみ cargo build にフォールバックします。取得先は DEBIANUI_RELEASE_REPO / DEBIANUI_RELEASE_TAG で上書きでき、上書き時はそのタグのみ試します。selfcode の monaco/xterm は npm レジストリの tarball を直接取得します。
- sync スクリプト3本 (sync-selfcode.sh / sync-easyincus.sh / sync-selfex.sh) も同じ Release 優先取得 (sha256 検証付き) になりました。cargo / musl-gcc が無いPCでも各アプリの更新だけで Rust 版へ移行できます。既存インストールの systemd unit が Node 版 (ExecStart が node .../server.js) のままの場合、再起動前に Rust バイナリ起動へ自動で書き換えます (旧 unit は .bak-node にバックアップ。既に Rust 版の unit はそのままです)。
- GitHub Actions ワークフロー (release-binaries) を追加しました。タグ push (v*) または手動実行で3アプリの musl バイナリをビルドして Release に添付します。

## v.7.2.5 の主な変更点

- Easy Incus のアプリ一覧から selfEx 項目を削除しました。

## v.7.2.4 の主な変更点

- selfcode のコンテナボタンを LXD（lxc）から Incus（incus）対応に変更しました。稼働中コンテナの一覧・選択・ターミナル接続が Incus コンテナに対して動きます（旧クライアントの runtime=lxd も互換で受け付けます）。

## v.7.2.3 の主な変更点

- Easy Incus のアプリインストールで、コンテナ内に git / curl が無い場合に前提パッケージとして自動で入れるようにしました（selfrss / selfphoto 等の git clone 前提アプリが素のイメージでも入るようになります）。

## v.7.2.2 の主な変更点

- Easy Incus タブの埋め込み表示で、CSSセレクタが旧名（easylxd）のまま残っていたため高さが正しく伝播せず、モーダル下部が切れて見える問題を修正しました。

## v.7.2.1 の主な変更点

- Easy Incus のモーダル（インスタンス作成など）で下部が切れて見える問題を修正しました。ヘッダーとフッター（作成ボタン等）を固定し、本文だけがスクロールします。

## v.7.2.0 の主な変更点

- 同梱の EasyLXD を EasyIncus に置き換えました。コンテナ基盤を LXD から Incus に変更し、Debian では apt 版 Incus を導入します (snap 不使用)。イメージは Incus 標準リモート `images:` から取得します。
- コンテナ作成時の共有フォルダマウントは、過去資産のため `~/workspace/lxd-data` と `~/workspace/ctndata` の両方をマウントするようになりました (旧 `/opt/lxd-data`・`/opt/ctndata` がある環境ではそちらを優先)。
- タブ・API・プロキシは `/easyincus/`、サービス名は `easy-incus` になりました。既存の LXD インスタンスは移行されないため、必要なデータは共有フォルダ経由で引き継いでください。

## v.7.1.3 の主な変更点

- selfcode の初回起動時 (表示状態の保存がまだ無い場合) は、エクスプローラ / エディタ / ターミナル / GitHub / メモ の全パネルを開いた状態で表示するようになりました。エディタ (130px) とメモ (280px) はドラッグで狭くできる最小幅です。2回目以降は保持した設定通りに復元し、メモ幅も保存・復元します。

## v.7.1.2 の主な変更点

- 「AIブラウザ」タブで「デスクトップ環境」の見出しが2つ並んでいたのを1つに修正しました。

## v.7.1.1 の主な変更点

- AIブラウザ操作用の仮想デスクトップ環境で、Chromium が英語表示になっていた問題を修正しました。導入パッケージに chromium-l10n を追加し、ランチャーが LANG=ja_JP.UTF-8 / --lang=ja で起動します。既に導入済みの環境では「インストール」を再実行すると日本語化されます。

## v.7.1.0 の主な変更点

- cachy-UI から「AIブラウザ」の「デスクトップ環境」カード (AIブラウザ操作用の仮想デスクトップ環境) を移植しました。Xvfb (DISPLAY=:99) + openbox + Chromium (CDP 127.0.0.1:9222) + x11vnc (127.0.0.1:5999) の最小構成を apt で導入し、user systemd サービス (debianui-ai-browser.service、linger 有効化) で自動起動します。「画面を開く」で同一オリジン配信の noVNC (/ai-novnc) から同じ画面を操作でき、開始・停止・無効化・再起動・VNCパスワード再生成もカードから行えます。同梱ランチャーは scripts/ai-browser-env.sh です。

## v.7.0.1 の主な変更点

- 「GRUB編集」の「現在のGRUB設定」で、GRUB_TIMEOUT の右側にプルダウン (0〜10 秒) と「変更」ボタンを追加しました。選択して変更すると /etc/default/grub を書き換えて update-grub を実行します (失敗時は元の設定に戻します)。

## v.7.0.0 の主な変更点

- 「GRUB編集」の「/iso 状態」で、「末尾のswapパーティションを残したまま、ルートとswapの間にISOパーティションを作る」を既定でチェック済みにしました。Debian 既定インストールの「ルート + 末尾swap」構成では、そのまま「ISOパーティションを作成予約」を押せます。swapファイル方式や作り直し方式を使いたい場合はチェックを外してください。

## v.6.10.6 の主な変更点

- 「GRUB編集」の「ISOループブートエントリー追加」に「取り出し方式にする」チェックボックスを追加しました (既定 Off)。チェックすると、カーネルと initrd を ISO と同じパーティションの `.debianui-boot/<ISO名>/` へ取り出し、loopback なしで直接読ませるエントリーを作ります。loopback 経由の読み込みで GRUB が「メモリ不足」になる PC 向けです。Debian インストーラ ISO は従来どおり hd-media 方式になります。

## v.6.10.5 の主な変更点

- 「アプリ/設定」の「設定」カードに「スタンバイ復帰時にロックしない」を追加しました。light-locker の自動起動に `--no-lock-on-suspend` を付けます (反映は次回ログインから)。
- 同じく「画面を閉じたらサスペンド」を追加しました。Xfce 電源管理の lid-action を AC 接続時・バッテリー時の両方でサスペンドにし、systemd-logind 側にも drop-in で明示します。「画面を閉じてもスリープしない」とは排他で、有効化するとそちらは無効になります。
- 「デスクトップショートカット」に「アップデート」を追加しました。押すとターミナルで `sudo apt update && sudo apt upgrade -y` を実行し、完了後は Enter で閉じます。

## v.6.10.4 の主な変更点

- 「アプリ/設定」の「設定」カードに「起動ログを表示する」を追加しました。GRUB のカーネルパラメータから quiet / splash を外して update-grub まで行い、起動時にカーネルと systemd のログをそのまま表示します (Esc 不要)。resume=UUID=... など他のパラメータは保持し、無効に戻すと quiet splash が付きます。

## v.6.10.3 の主な変更点

- VM Manager で UEFI VM を新規作成すると「Unable to find 'efi' firmware that is compatible with the current configuration」で失敗する問題を修正しました。スタンバイ用 `<pm>` の suspend-to-disk (S4) 有効化が原因で、Debian の OVMF 記述子に acpi-s4 が無いためファームウェア選択に失敗していました。S3 (suspend-to-mem) のみ有効にします。あわせて、Debian に無い virt-firmware のインストール警告を出さないようにし、マシンタイプの既定値を存在しない pc-q35-10.2 から q35 に直しました。

## v.6.10.2 の主な変更点

- 同梱アプリ (EasyLXD・Disk Manager など) の変更系操作が「クロスサイトからの操作は許可されていません」で拒否される問題を修正しました。中継時に Origin ヘッダをそのまま渡していたため、中継先が Host との不一致で誤判定していました。同一オリジン確認は debian-UI 側で済んでいるため、中継では Origin / Sec-Fetch-Site を渡さないようにしました。

## v.6.10.1 の主な変更点

- EasyLXD の「新規インスタンス」で「確認」を押したとき `imageList.map is not a function` になる問題を修正しました。イメージ一覧更新が中継の30秒タイムアウトを超えるとエラー応答を一覧として扱っていたため、タイムアウトを180秒に延ばし、フロント側でもエラー応答を正しくエラー表示するようになりました (EasyLXD v3.0.3)。

## v.6.10.0 の主な変更点

- debian-UI 無しで使える単体スクリプト `iso-tools/clonezilla-auto/clonezilla-auto.sh` を追加しました。`install-shortcuts` でデスクトップに「Clonezilla バックアップ」「Clonezilla リストア」のショートカットを作成し、ダブルクリックで確認 → GRUB 予約 → 再起動 → 無人処理まで進みます。

## v.6.9.9 の主な変更点

- ISO ループブートエントリーの live 用パラメータを修正しました。live-boot が ISO を見つけるのは `iso-scan/filename=` ではなく `findiso=` のため、`boot=live components quiet splash findiso=$isofile` に変更しています (ISO 同梱 grub.cfg と同じ指定)。

## v.6.9.8 の主な変更点

- ISO ループブートエントリー追加で、Debian live ISO を Clonezilla と誤判定する問題を修正しました。判定を `live/filesystem.squashfs` の有無 (Debian live にもある) から、Clonezilla 固有の `Clonezilla-Live-Version` ファイルの有無に変更しています。

## v.6.9.7 の主な変更点

- ISO パーティション作成予約で、initramfs 内の BusyBox 版 mkswap (-U 非対応) が使われて swap 初期化に失敗する問題を修正しました。本物の mkswap を `debian-mkswap` として同梱し、premount 側で優先して使います (--keep-swap-partition / --recreate-swap-partition 両方に影響)。

## v.6.9.6 の主な変更点

- ISO パーティション作成予約に `--keep-swap-partition` を追加しました。Debian 既定インストールの「ルート + 末尾 swap」構成で、swap パーティションを残したままルートを縮小し、ルートと swap の間に ISO パーティションを作成できます。GRUB編集タブにもチェックボックスを追加しています。

## v.6.9.5 の主な変更点

- 「Debian ISOダウンロード」のファイル検索で、live イメージ (`debian-live-*-amd64-xfce.iso` 等) も検出するようにしました。cdimage.debian.org の `current-live` / `<バージョン>-live` の iso-hybrid ディレクトリも検索対象に加えています。

## v.6.9.4 の主な変更点

- ISO パーティション作成予約に「swapパーティションを作り直す」選択肢 (`reserve.sh --recreate-swap-partition`、GRUB編集タブのチェックボックス) を追加しました。末尾の swap パーティションを削除し、再起動時に ISO パーティションの後ろへ同じ容量・同じ UUID で作り直します。swap ファイル方式と違いルート容量・バックアップ容量が増えず、GRUB の `resume=` もそのまま使えるため休止状態も維持できます。

## v.6.9.3 の主な変更点

- ISO パーティション作成予約 (`reserve.sh --replace-swap-partition`) が、Debian インストーラーの書いた GRUB の `resume=UUID=...` (削除する swap パーティションが休止状態の復帰先) があるだけでエラー停止する問題を修正しました。削除する swap が復帰先の場合は、予約時に `/etc/default/grub` 等から `resume=` を除去して `update-grub` し、initramfs の resume 設定も再構築前に無効化します。削除対象ではないデバイスが復帰先の場合は、従来どおり安全に停止して対処方法を表示します。

## v.6.9.2 の主な変更点

- 「アプリ/設定」の「デスクトップ環境」カードに「Debian-Xfceでインストールした場合」項目を追加しました。Debian インストーラーで Xfce を選んで導入した環境向けに、日本語入力 (fcitx5 / Mozc・日本語キーボード・インライン入力)、フォント描画調整、GRUB 待機時間 1 秒、gnome-keyring / seahorse、音量プラグインのパネル1への追加 (時計の左)、ターミナルの貼り付け確認無効化をターミナルでまとめて実行します。完了後は手動で再起動してください。
- 「設定」カードに「空のパスワードキーリング作成」項目を追加しました。空パスワードの Default keyring を作成してデフォルトに指定します (既存キーリングは上書きせず、既存のデフォルト指定は退避)。作成後は再起動してください。
- 「デスクトップショートカット」カードにシャットダウン・再起動・サスペンドのショートカットを追加しました (`.desktop` を生成し、Xfce の信頼確認チェックサムも設定します)。パネル2へも追加できます。

## v.6.9.1 の主な変更点

- cachy-UI のスクリーンショットボタンを移植しました。「リモート操作」タブの「VNCで接続」カードで「半角/全角」ボタンの右に「スクリーンショット」ボタンを追加し、押すと VNC 画面をこのPCの実画面の解像度のまま PNG 画像としてダウンロード保存します (ファイル名は `screenshot-YYYYMMDD-HHMMSS.png`、接続中のみ有効)。
- VM Manager 詳細画面の VNC コンソールにある「クリップボード」ボタンを「スクリーンショット」ボタンに置き換えました。押すと VNC 画面をゲスト画面の実解像度のまま PNG 画像としてダウンロード保存します (ファイル名は `<VM名>-YYYYMMDD-HHMMSS.png`)。クリップボード送信は standalone コンソール画面 (`/vm/<name>/console`) 側に残しています。

## v.6.9.0 の主な変更点

- cachy-UI v.6.8.0〜v.6.9.0 の変更（主にセキュリティ対策）を移植しました。
- debian-UI 本体: 外部サイトからの操作（CSRF）を防ぐため、変更系HTTPリクエストとWebSocket接続（ターミナル・各アプリ中継）でOrigin／Sec-Fetch-Siteを確認し、クロスサイト接続を拒否するミドルウェアを追加しました。同梱アプリ（selfEx・selfcode・EasyLXD・VM Manager）への中継も同一オリジン経由のためまとめて守られます。
- Disk Manager: CORS全許可を廃止し、クロスサイトPOSTを拒否するようにしました。
- EasyLXD (v3.0.2): 変更系リクエストとWebSocketでOrigin／Sec-Fetch-Siteを確認し、クロスサイト操作を拒否するようにしました。
- selfEx (v2.6.7): Dockerブリッジ待ち受けをOnlyOffice用2経路だけに制限しました。あわせて2分割表示の下ペインにもフォルダツリーを表示し、ペイン間ドラッグの引っかかりを軽減しました。
- selfcode (v4.7.1): GitHubトークンの保存ファイル (`selfcode-github.json`) を所有者のみ読み書き可能な権限 (0600) で保存するようにしました。
- VM Manager: サイドバー用VM一覧取得を2秒キャッシュし、VNC / SPICE の待ち受けアドレスのデフォルトを `0.0.0.0` から `127.0.0.1` に変更しました（新規作成・編集の定義XML生成と詳細画面の初期値）。新規作成画面に「SPICE Agent (VNCクリップボード含む)」チェックボックスと「キーマップ」プルダウンを追加し、詳細画面に「スタンバイ」「スタンバイ復帰」ボタンを追加しました。定義XMLには `<pm>` 要素とQEMUゲストエージェント用チャネルを常に追加します（既存VMは設定を保存し直すと次回起動から有効）。

## v.6.8.0 の主な変更点

- バージョン表記を他の UI バリアント (ubuntu-UI / cachy-UI / antix-UI の v.6.7.x) に揃え、v1.1.22 から v.6.8.0 へ移行しました。以後は v.6.8.x で更新します。
- セキュリティ設定の状態表示で、UFW が導入されていない環境を「無効」ではなく「未導入」と表示するようになりました。「SSHをTailnet内限定に変更」の説明にも、Debian では ufw の導入が必要なことを明記しました。

## v1.1.22 の主な変更点

- セキュリティ設定の「SSHを無効化する」を Debian 向けに調整しました。ssh.socket だけでなく ssh.service もマスクし、UFW が導入されていない環境では許可ルール削除をスキップしてその旨を表示します。「SSHをTailnet内限定に変更」は UFW 未導入時にインストール案内付きで失敗するようになりました。元に戻す場合は「アプリのインストール」の SSH 実行でアンマスクと再有効化が行われます。確認ダイアログの Ubuntu 前提の文言も修正しました。

## v1.1.21 の主な変更点

- 「パネル2へ追加」で複数項目を同時にチェックして追加すると、xfconf の書き込みが XML ファイルへ即時反映されないために同じプラグイン番号を再利用し、先に追加した項目が表示されない問題を修正しました。追加処理の間はパネル構成をメモリ上で引き継ぐようにしています。

## v1.1.20 の主な変更点

- 「アプリ/設定」の「デスクトップショートカット」カードの下に「パネル2へ追加」カードを追加しました。デスクトップショートカットと同じ項目 (Chrome / Edge / Thunderbird / LibreOffice 各アプリ / VLC) を、Xfce のパネル2にランチャーとして追加できます。追加済みかどうかはパネル2の既存ランチャーから判定し、登録は xfconf 経由で行うため稼働中のパネルに即時反映されます。

## v1.1.19 の主な変更点

- 「Xfce デスクトップ環境 (最小構成)」導入時に、フォント描画を Ubuntu 並みに調整する fontconfig (`~/.config/fontconfig/fonts.conf`) を入れるようにしました。Debian 既定の hintslight だと字形がピクセル格子に寄せられて細く長体っぽく見えるため、Ubuntu と同じ hintnone + サブピクセル rgb にし、欧文は Noto Sans・日本語は Noto Sans CJK JP を優先します (欧文フォント `fonts-noto-core` も導入対象に追加)。既に `fonts.conf` がある環境では上書きしません。

## v1.1.18 の主な変更点

- 「アプリ/設定」の「アプリのインストール」で、SSH の下に「spice-vdagent」項目を追加しました。VM ゲストとして使うときに必要なエージェントで、VNC/SPICE のクリップボード同期や解像度追従に使います。導入状態の表示と、ターミナル／バックエンド両方のインストール経路に対応しています。
- VM Manager の VNC コンソールでクリップボードのコピペが効かない問題に対応しました。VNC のみの VM では SPICE Agent チャンネルを `spicevmc` ではなく QEMU 自身が vdagent プロトコルを処理する `qemu-vdagent` チャネル (clipboard 有効) で生成するようにし、コンソール画面ではゲストでコピーしたテキストをホストのクリップボードへ入れ、「クリップボード」ボタンでホストのクリップボードをゲストへ送れるようにしました (読めない環境では従来の手入力に落とします)。ゲスト側で `spice-vdagent` が動いていることと、VM 設定で SPICE Agent チャンネルが有効なことが前提です。既存 VM は設定を保存し直して再起動すると反映されます。

## v1.1.17 の主な変更点

- 分割ウィンドウ (`static/novnc-screen.html` / `static/selfrdp-screen.html`) の中央の区切り線がスムーズに動かせない問題を修正しました。ドラッグ中に左右の iframe がマウスイベントを奪って `mousemove` が途切れていたため、pointer capture で区切り線にイベントを固定し、ドラッグ中は iframe の `pointer-events` を止めるようにしました。あわせて区切り線に `touch-action:none` を付け、タッチでもドラッグできるようにしました。

## v1.1.16 の主な変更点

- 「AIブラウザ」の OpenCode Desktop「noVNC同時表示」で開く分割ウィンドウ (`static/novnc-screen.html`) の「両方再読み込み」ボタンの左に「切断」ボタンを追加しました。右ペイン (noVNC) だけを切断し、切断中は自動再接続も止めます。ボタンは「再接続」に切り替わり、押すと右ペインだけ再接続します。「両方再読み込み」でも切断状態は解除されます。

## v1.1.15 の主な変更点

- 「リモート操作」の VNC カードで、「全画面」ボタンの左に「半角/全角」ボタンを追加しました。押すと noVNC (同一オリジン iframe) へ postMessage で `XK_Zenkaku_Hankaku` (0xff2a) の keysym を渡し、接続先の IME を切り替えます。受け側の処理は同梱 noVNC (`vmmanager/novnc/app/ui.js`) に移植元から入っていたもので、親画面側のボタンだけが欠けていました。接続中のみ有効になります。

## v1.1.14 の主な変更点

- ubuntu-ui 移植時のパッケージ名の取りこぼし2件を修正しました。「アプリ/設定」の Thunderbird 導入で日本語化パッケージが Ubuntu 名の `thunderbird-locale-ja` だったため Debian では静かに失敗していたのを、Debian 名の `thunderbird-l10n-ja` を先に試すようにしました。あわせて selfcode のブラウザ依存導入 (Hermes / ヘッドレスブラウザ用) で `chromium-browser`・`libatk1.0-0`・`libcups2` という Ubuntu 名しか試しておらず Debian 13 で全部失敗していたため、Debian 名 (`chromium`・`libatk1.0-0t64`・`libcups2t64`) のフォールバックを追加しました。

## v1.1.13 の主な変更点

- EasyLXD で Debian 上にインスタンスを作成すると起動に失敗する問題を修正しました。Debian apt 版 LXD は `_lxd` ユーザーの subuid/subgid 範囲をコンテナの idmap に使いますが、LXD デーモンは root で動くため `newuidmap` が「uid range ... not allowed」で拒否していました。`easylxd/lxd-setup.sh` の Debian 分岐で、root にも `_lxd` と同じ範囲と `root:1000:1` を委譲するようにしました。あわせて、apt 版 LXD 5.0 の AppArmor プロファイルでは systemd 256 以降のコンテナ (Ubuntu 26.04 等) で networkd/journald が `243/CREDENTIALS` で失敗し IPv4 が付かないため、Debian ホストでのインスタンス作成時は起動前に `raw.apparmor` で `userns,` と `mount,` を許可するようにしました。

## v1.1.12 の主な変更点

- メニューの「EasyLXD」インストールが Debian で失敗する問題を修正しました。同梱の `easylxd/install-easylxd1.sh` が OS 判別で Debian を区別しておらず、LXD セットアップ前に「snap が見つかりません」で終了していました (Debian では LXD は apt 版で snap は不要)。Debian (`ID=debian`) を判別して snap チェックを外し、easy-lxd サービスの `After=` に `lxd.socket` を含めるようにしました。あわせて `easylxd/lxd-setup.sh` の Debian 分岐で `systemctl` / `apt-get` に sudo が付いていなかった箇所を修正し、一般ユーザー実行でも通るようにしました。あわせて、インストール直後の起動確認が早すぎて正常起動でも WARNING になる問題を、最大15秒の再試行に変更して修正しました。

## v1.1.11 の主な変更点

- 「アプリ/設定」の「Xfce デスクトップ環境 (最小構成)」導入時に、fcitx5 の XIM フロントエンドで On The Spot スタイル (`~/.config/fcitx5/conf/xim.conf` に `UseOnTheSpot=True`) を有効化するようにしました。従来は Chrome 等の XIM アプリで変換中の文字が入力欄の外に表示され、インライン入力になりませんでした。既存の `xim.conf` がある場合はその行だけを書き換え、他の設定は保持します。

## v1.1.10 の主な変更点

- Debian ISO のループブートで「インストールメディアをマウントできませんでした」となり進めない問題を修正しました。ISO 同梱のインストーラ用 initrd はハードディスクからのループバック起動に対応していない (途中でメディアを再マウントできない) ため、Debian 公式の hd-media 方式に切り替えました。エントリー追加時に hd-media (gtk) カーネル/initrd をダウンロードして ISO と同じパーティションの `.debianui-hdmedia/` へ配置し、エントリーからはそちらを読み込むようにしています。既存エントリーは削除して再追加してください。

## v1.1.9 の主な変更点

- Debian ISO のループブートがクラシカル (テキスト) 画面になり途中で CD を見失う問題を修正しました。原因は、検出候補がテキスト版 `install.amd/initrd.gz` を使っていたためです (ISO 同梱の Graphical install は `install.amd/gtk/initrd.gz` を使用)。検出で gtk 版を優先し、カーネルパラメータも ISO 同梱エントリーと同じ `vga=788 --- quiet` に、後工程で ISO を再検索する `iso-scan/ask_second_pass=true` を追加しました。既に登録済みのエントリーは、削除して再追加するか新しい指定へ書き換えてください。

## v1.1.8 の主な変更点

- swap パーティションがルートの後ろにある環境でも「ISOパーティションを作成予約」ができるようにしました。「/iso 状態」カードのチェックで、予約時に末尾の swap パーティションを削除 (swapoff・fstab 除去) し、再起動後に同じ容量の `/swapfile` を作成して fstab に登録します (`reserve.sh --replace-swap-partition`)。従来は「縮小対象の後ろにパーティションがあります」で失敗していました。

## v1.1.7 の主な変更点

- 「アプリ/設定」の「設定」カードに「画面をブランクにしない」項目を追加しました (「ノートPCで画面を閉じてもスリープしない」の上)。「有効」で `~/no-blank.sh` を配置して実行し、xfce4-power-manager の消灯設定を無効化 (dpms-enabled / blank-on-* / dpms-on-*-sleep/off) するとともに X11 の DPMS・スクリーンセーバーをオフにします。ログイン時に自動適用されるよう autostart (`no-blank.desktop`) も登録します。「無効」で autostart・スクリプト・xfconf プロパティを削除して元に戻します。

## v1.1.6 の主な変更点

- 「リモート操作」タブの SelfRDP カードと、OpenCode Desktop の「SelfRDP同時表示」ボタンを削除しました (この環境では SelfRDP が動作しないため)。「リモート操作」には VNC (noVNC) カードだけが表示されます。SelfRDP のバックエンド API とクライアント実装自体は残置しています。

## v1.1.5 の主な変更点

- 「アプリ/設定」の LibreOffice 導入に `libreoffice-gtk3` と `fonts-noto-cjk` を追加しました (メタパッケージ `libreoffice` 本体は維持)。従来の指定では GTK3 VCL プラグインが入らず gen プラグインで起動するためファイルダイアログ等の見た目が素のものになり、日本語フォントも CJK 専用パッケージが入りませんでした。

## v1.1.4 の主な変更点

- 「Bing壁紙 (cron + スクリプト)」が Xfce 環境で壁紙に反映されない問題を修正しました。従来は GNOME の `gsettings` で設定していたため、Xfce では何も変わりませんでした。壁紙の適用を `xfconf-query` (接続中モニターと既存のモニター定義の両形式に `last-image` / `image-style` を設定し、`xfdesktop --reload`) に切り替え (GNOME はフォールバックとして維持)、画像の保存先を `~/Pictures/bing-wallpaper.jpg` に変更し、ログイン時の自動実行 (autostart) を追加しました。取得・ダウンロードに失敗した場合は既存の画像を再適用します。あわせて、画像検証を `file` コマンド依存から JPEG マジックバイトによる判定に変更しました (`file` が入っていない Debian 最小環境では検証で必ず失敗していたため)。

## v1.1.3 の主な変更点

- OpenCode Desktop 導入後、selfcode で opencode CLI を導入・使用すると「Pairing linkを表示」が `rune: no GPU: ... failed to connect to Wayland` で失敗する問題を修正しました。selfcode が root で CLI を起動すると 49374 の待ち受け所有者が root になり、ペアリング時のバイナリ解決が所有者ホーム (`/root`) に CLI が無くて Desktop (.deb) の GUI バイナリ (`/usr/bin/opencode`、Rune 製、`service --help` でも rc=0) を採用していました。`_opencode_bin` で `--version` に "rune" を含む GUI バイナリを除外し、プライマリユーザーと root の CLI 導入先 (`~/.opencode/bin/opencode` 等) も探すようにしました (pair / サービス再起動は所有者として実行)。

## v1.1.2 の主な変更点

- ユーザーサービスで稼働している場合に、VNC サーバー (x0vncserver 等) の起動が `sudo: パスワードが必要です` で失敗する問題を修正しました。`_as_user_cmd` が、実行中ユーザー自身を対象とする場合にも `sudo -u` を付けていたためです。対象ユーザーが現在のユーザーと一致する場合は sudo なしで直接実行します (root での稼働時は従来どおり `sudo -u` を使います)。
- あわせて、x0vncserver (Perl ラッパー) の起動時に `-fg` を付けるようにしました。既定ではデーモン化して親プロセスが終了するため、`systemd-run --collect` のクリーンアップで VNC サーバー自体も消えてしまっていました。

## v1.1.1 の主な変更点

- VNC サーバーの自動導入が、パスワードなし sudo の使えない環境 (ユーザーサービスで稼働中など) で「sudo: パスワードが必要です」と失敗する問題を修正しました。その場合は VNC 接続時に確認ダイアログを表示し、Web ターミナルで sudo パスワードを入力して導入できるようにしました (導入後に再度「VNCで接続」を押せばそのまま接続できます)。

## v1.1.0 の主な変更点

- 「アプリ/設定」の一番上に「デスクトップ環境」カードを追加しました (参考: https://hirogura.com/post/79878)。「インストール」ボタンで、軽量な Xfce + LightDM、日本語フォントと日本語入力 (fcitx5 / Mozc、`im-config` で既定化)、電源管理 (polkitd / pkexec)、xfce4-terminal (既定ターミナルに設定)、GRUB 待機時間 1 秒、ごみ箱 (gvfs / thunar-volman)、主ユーザーでの LightDM 自動ログインまでをターミナルでまとめて導入し、成功後に再起動します。カードには各項目の導入状態 (`GET /api/apps/desktop/status`) を表示します。

## v1.0.0 の主な変更点 (ubuntu-UI v6.7.0 からの移植)

- 名称・サービス名・インストール先を `debian-UI` / `debianui.service` / `~/workspace/debianui/debianui-main` に変更しました。データは `~/workspace/debianui/debianui-data` に保存します (旧 `/opt/debianui`、移植元の `/opt/ubuntuui` の fleet pins は引き継ぎます)。
- 「BingWall」の snap 導入を廃止し、同梱の `bing-wallpaper.sh` + cron 方式に統一しました (Debian には snap が無いため)。アプリ導入状態の判定も cron スクリプト有無で行います。
- Thunderbird の導入は `thunderbird` のみ必須とし、`thunderbird-locale-ja` はベストエフォートにしました (Debian には同パッケージが無く、本体にロケールが同梱されています)。
- ISOダウンロードは Ubuntu ISO (releases.ubuntu.com) から Debian ISO (cdimage.debian.org の netinst / DVD、`current` と各ポイントリリース) に変更しました。GRUB ループブートの検出候補に Debian インストーラ (`install.amd/vmlinuz` + `install.amd/initrd.gz`、パラメータ `iso-scan/filename=`) を追加しています (Ubuntu `casper` / Clonezilla の検出もそのまま利用できます)。
- 同梱 `iso-tools/debian-resize` の内部名を `debian-isopart` / `debian-mke2fs` に変更しました (initramfs-tools / dracut の自動判定はそのままです)。
- Easy LXD: ホストが Debian の場合は snap ではなく apt 版 LXD (`lxd` パッケージ) で導入し、`lxd.socket` / `lxd.service` / `lxcfs` を有効化します。subuid/subgid の保証も Arch に加えて Debian でも行います。ゲストイメージは Ubuntu に加えて Debian (`debian:trixie` / `debian:bookworm` / `debian:bullseye` のフォールバック一覧とリモート取得) に対応し、`debian:` ゲストにもアップデート・Tailscale・Docker・マウント等の初期設定オプションを適用します。
- `setup.sh` の依存パッケージに `curl` / `ca-certificates` / `gnupg` / `wget` / `ufw` / `cron` を追加しました (Debian 最小構成には curl や ufw が無い場合があるため)。Tailscale インストーラ実行前に curl を確保します。
- SSH セキュリティ設定は Debian の `ssh.service` / `ssh.socket` の両方に対応しています (Debian 12 以降は socket activation が使われる場合があります)。
- SelfRDP の導入スクリプトを `install-selfrdp-debian.sh` に改名しました。
- ワンショットインストーラを `dbsv.sh` に改名しました (旧 `ubsv.sh` 相当)。
- ubuntu-UI との混在運用向けに、ISO バージョン/ファイル API の旧パス (`/api/grub/ubuntu-versions` 等) と Fleet 検出 (`/api/system/info` を 3355 番で探す方式) はそのまま互換にしています。ただし公開ポート 3355 は共通のため、同一ホストではどちらか一方しか起動できません。

## 機能

| 機能 | 説明 |
| --- | --- |
| ダッシュボード | CPU使用率・温度・メモリ・ディスク使用率・ネットワーク通信量・システム情報（ホスト名/OS/カーネル/稼働時間など）・トッププロセスを表示 |
| サービス管理 | systemdサービスの名前検索、起動・停止・再起動・有効/無効化・ステータス確認（サービス詳細出力も表示） |
| パッケージ管理 | aptアップデート確認・一括更新・個別更新・依存関係の修復・apt/dpkgロック解除・強制一括更新・不要パッケージ削除。更新を「アップデート ターミナル」で実行して進捗を確認することも可能 |
| 公開ポート | TCP/UDPでリッスン中のサービス（ポート番号・プロセス・アドレス）を検出して一覧表示。UFW の許可元と Tailscale の例外を反映した LAN 到達性を表示 |
| ターミナル | ブラウザ上のWebターミナル（ユーザーアカウントで `~` に接続）。サーバー側でセッションを保持するため、ブラウザを閉じても実行中の処理は継続し、再接続時に出力を復元 |
| Wi-Fi管理 | 周囲のWi-Fiスキャン・接続（パスワード入力）・切断・設定削除（forget）・Wi-Fi機能の有効/無効切替 |
| ディスク情報 | パーティション・マウント・ファイルシステム・使用率の情報表示専用ページ（操作は Disk Manager で実施） |
| Disk Manager | 同梱ソースからオンデマンド導入。パーティションのマウント（一時/永続）・作成・拡張・削除、LVM (VG/LV) の作成・リサイズ・削除。右ペインの専用ページに `/diskmanager/` プロキシ経由で埋め込み表示 |
| GRUB編集 | GRUBエントリーの一覧・削除、ISOループブートエントリーの追加、GRUB設定バックアップのクリーンアップ、次回起動時のみGRUBメニューを表示。ISOは `/iso` 内のものを検索するほか、WebからDebian ISO（cdimage.debian.org）や任意URLのISOをダウンロード（進捗表示・キャンセル対応）可能。「/iso 状態」カードでは /iso パーティションと ISO ファイル、Clonezilla 登録状態を表示し、/iso 未マウント時は同梱スクリプト (debian-resize) でディスク後半への /iso パーティション作成を計画確認・予約・取消できます (再起動時に initramfs が ext4 ルートを縮小して作成) |
| 連携アプリ (selfEx / selfcode / Easy LXD / VM Manager) | 各アプリを同梱ソースからオンデマンド導入。右ペインの専用ページに各アプリのプロキシ経由で埋め込み表示 (別ポート不要) |
| リモート操作 | VNCで接続 (noVNC) と、同梱の SelfRDP の IronRDP WASM クライアントによる RDP 接続を内蔵。RDP はこの PC (127.0.0.1:3389) 専用。未導入時はターミナルでインストール |
| バックアップ/復元 | `/iso` 内の Clonezilla Live ISO をループバックブートして無人実行するパーティション単位のバックアップ・復元 |
| Timeshift | rsync/btrfs モードでのスナップショット作成・一覧・削除・復元、除外フォルダ設定、cronによるスケジュール設定。インストールもWebから実施可能 |
| デスクトップ環境 | 「アプリ/設定」の先頭カード。Xfce + LightDM、日本語入力 (fcitx5/Mozc)、電源管理、xfce4-terminal、GRUB 待機時間 1 秒、ごみ箱、自動ログインをターミナルでまとめて導入し、成功後に再起動。導入状態を表示 |
| アプリ/設定 | Google Chrome / Microsoft Edge / Thunderbird / LibreOffice / VLC / SSH のインストール、Bing壁紙の自動取得・設定 (同梱スクリプト + cron)、デスクトップショートカットの作成、Ventoy-UI の導入・起動、ノートPCの蓋閉じスリープ抑止の設定、セキュリティ（SSHをTailnet内限定に変更 / SSHを無効化） |
| AIブラウザ | OpenCode Desktop の導入 (公式 CLI + Desktop `.deb`、Tailscale Serve の HTTPS:3379 でテールネット内のみ公開)、「noVNC同時表示」・「SelfRDP同時表示」・「最小化で起動する」に対応 |
| スピードテスト | Ookla 公式 Speedtest CLI のインストールと、日本のサーバーでの回線速度計測 |
| debian-UI一括管理 | Tailnet内で稼働中の debian-UI (および互換検出で ubuntu-UI) を自動検出して一覧表示。ピン留めしたサーバーをページ上部に固定表示 |
| システム操作 | debian-UIのリフレッシュ・再起動・アップデート（セルフアップデート）、PC本体の再起動・シャットダウン |

左上の debian-UI ロゴをクリックすると、サイドバーをアイコン only 表示に切り替えられます。

### バックアップ/復元について

`/iso` に保存した Clonezilla Live ISO を GRUB ループバックブートで起動する無人バックアップ/復元機能です。

- **パーティションのみ対応**（LVMは非対応）
- 事前に**保存用パーティション**を用意し、**`/iso` にマウント**しておく必要があります
- `clonezilla-live-*.iso` を `/iso` 直下に配置しておきます（Web画面からダウンロードすることも可能）
- 実行すると `/etc/grub.d/40_custom` に無人実行用エントリを生成し、`grub-reboot` で次回起動のみ Clonezilla Live を起動して処理を行います
- 初回実行時に `GRUB_DEFAULT=saved` へ自動変更されます
- 復元では保存先パーティション内のバックアップイメージを選択できます
- **Secure Boot非対応**のため、無効化しておく必要があります

### Timeshiftについて

システムのスナップショット管理を行います（[Timeshift](https://github.com/linuxmint/timeshift) のWebフロントエンド）。

- **rsync モード**と **btrfs モード**の両方に対応
- スケジュールを設定すると cron により自動作成されます（既定は手動作成のみ）
- 復元を実行したあとは、手動で再起動してください（自動再起動はしません）
- 初回は「セットアップ」から Timeshift 本体をインストールします（Debian の `timeshift` パッケージ）

### リモート操作 (SelfRDP 内蔵) について

- 同梱の [SelfRDP](selfrdp/) ソースの IronRDP (Rust → WebAssembly) クライアントと Devolutions Gateway を `~/workspace/selfrdp/selfrdp-main` に導入します。インストールは [install-selfrdp-debian.sh](install-selfrdp-debian.sh) が同梱ソースから行います。
- 接続先は **この PC の 127.0.0.1:3389 固定**です。ユーザー名とパスワードはこの PC のログイン情報 (KRDP の認証) です。
- **Tailscale Serve の公開ポートは増やしません**。ブラウザは debian-UI と同じ 3355 番だけを見ます。
- **VNCで接続**: VNC サーバー (127.0.0.1:5910) はセッションと導入状況から自動選択します (Wayland: TigerVNC `w0vncserver` / GNOME リモートデスクトップの VNC / 同梱のポータルブリッジ (`portalvnc.py`) / KRfb、X11: TigerVNC `x0vncserver`・`x0tigervncserver`)。無い場合は初回接続時に apt で導入します。VNC パスワードは自動生成してサーバー側 (`~/.config/debianui-novnc/`、0600) に保存します。

### 同梱アプリ

| アプリ | 同梱ソース | インストール先 | 内蔵ポート | 表示 |
| --- | --- | --- | --- | --- |
| selfcode | `selfcode/` | `~/workspace/selfcode/selfcode-main` | 3339 | 右ペイン (`/selfcode/` プロキシ) |
| Disk Manager | `diskmanager/` | `~/workspace/diskmanager/diskmanager-main` | 3361 | 右ペイン (`/diskmanager/` プロキシ) |
| selfEx | `selfex/` | `~/workspace/selfex/selfex-main` | 3362 | 右ペイン (`/selfex/` プロキシ) |
| VM Manager | `vmmanager/` | `~/workspace/vmmanager/vmmanager-main` | 8090 | 右ペイン (`/vmmanager/` プロキシ、noVNC 同梱) |
| Easy Incus | `easyincus/` | `~/workspace/easyincus/easyincus-main` | 3329 | 右ペイン (`/easyincus/` プロキシ) |
| SelfRDP | `selfrdp/` | `~/workspace/selfrdp/selfrdp-main` | 7171 / 7172 (ループバックのみ) | 「リモート操作」タブに内蔵 |
| Ventoy-UI | `ventoyui/` | `~/workspace/ventoyui/ventoyui-main` | 3363 | 別タブ (Tailscale Serve) |

データ置き場もすべて `~/workspace` 配下に統一しています。

| 用途 | 置き場 |
| --- | --- |
| debian-UI の個人情報データ (fleet pins など) | `~/workspace/debianui/debianui-data/` |
| selfcode の設定・メモ・beacon データ | `~/workspace/selfcode/data/` |
| LXD 共有データ (コンテナへマウント) | `~/workspace/lxd-data/` |
| Incus ストレージプール | `~/workspace/easyincus/incus-pool/` |
| libvirt の default プール | `~/workspace/vmmanager/vm/` |
| SelfRDP の接続先プロファイル | `~/workspace/selfrdp/selfrdp-data/` |
| Ventoy ダウンロード先 | `~/workspace/ventoyui/ventoy/` |

旧インストール先 (`/opt/lxd-data/selfcode` / `/opt/diskmanager` / `/opt/selfex` / `/opt/vm-manage` / `/opt/easy-lxd` / `/opt/selfrdp` / `/opt/ventoy-ui`) もインストール済みとして扱い、旧データがある環境では自動的に新置き場へ移行します。

**更新の流れ**: このリポジトリのソースを修正してコミット → 各環境で `git pull` → `sudo bash setup.sh` (または UI のセルフアップデート) を実行すると、同梱ソースがインストール先へ自動同期され、各サービスが再起動します。

同梱スクリプト置き場 (`iso-tools/`):

| スクリプト | 内容 |
| --- | --- |
| `iso-tools/debian-resize/` | ディスク後半に /iso パーティションを作成する予約スクリプト一式 (initramfs フック込み)。GRUB編集の「/iso 状態」カードから実行 |

## インストール

### 前提条件

- Debian 13 (trixie) / Debian 12 (bookworm) (amd64)
- Tailscale がインストール・接続済み

```
# Tailscale インストール (未インストールの場合)
curl -fsSL https://tailscale.com/install.sh | sh

# Tailscale 接続
tailscale up
```

`setup.sh` が Python 3 / venv / git / curl / ufw / cron / NetworkManager / iw / wpasupplicant などの依存パッケージも自動でインストールします。

### Debian Server インストール直後なら下記で一気に（推奨）

`dbsv.sh` を一時ファイルにダウンロードして実行します。実行後に一時ファイルを削除するので、作業ディレクトリに古いスクリプトは残りません。

```
curl -fsSL -o /tmp/debianui-install.sh https://raw.githubusercontent.com/hirogura/debianui/main/dbsv.sh
bash /tmp/debianui-install.sh
rm -f /tmp/debianui-install.sh
```

`dbsv.sh` は以下を自動で実行します:

1. タイムゾーンを JST (`Asia/Tokyo`) に設定
2. `apt update` / `apt upgrade` でパッケージを最新化（keyboard-configuration等のdebconf質問は自動回答でスキップ）
3. Tailscale のインストール
4. Tailscale 接続（authkey があれば入力して自動接続、なければブラウザ認証。authkey失敗時は再試行/ブラウザ認証を選択可）
5. git インストールと、debian-UIリポジトリのクローン (`~/workspace/debianui/debianui-main`)
6. `setup.sh` による debian-UI のインストール

### 自動インストール (通常)

```
git clone https://github.com/hirogura/debianui.git
cd debianui
sudo bash setup.sh
```

オプション:

```
sudo bash setup.sh --branch test    # 指定ブランチからインストール (デフォルト: main)
sudo bash setup.sh --no-restart     # デプロイのみ行い、再起動は手動で実施
```

スクリプトは以下を自動で実行します:

1. 依存パッケージ（Python 3 / venv / git / curl / ufw / cron / NetworkManager / iw / wpasupplicant）のインストール
2. sudoers の設定 (systemctl / apt / dpkg / reboot / poweroff / nmcli / iw 等のコマンドを主ユーザーがパスワードなしで実行可能にする。専用ユーザーは作成しない)
3. GitHub からリポジトリを取得して `~/workspace/debianui/debianui-main` にデプロイ（既存環境は `git reset --hard` で更新）
4. Python 仮想環境の作成と依存パッケージのインストール
5. systemd サービス (`debianui.service`) の作成・起動
6. 同梱アプリのソースをインストール先へ同期 (インストール済みのものだけ)
7. `tailscale serve` の設定 (HTTPS:3355)

### アクセス

Tailscale ネットワーク内のブラウザから:

```
https://YOUR-TAILSCALE-HOSTNAME:3355
```

※LANからはアクセス不可。Tailscale内からのみアクセス可能。

## アンインストール

```
git clone https://github.com/hirogura/debianui.git
cd debianui
sudo bash uninstall.sh
```

以下のものが削除されます:

- systemd サービス (debianui.service)
- sudoers 設定 (プライマリユーザー用の `/etc/sudoers.d/<user>-nopasswd`)
- アプリケーション (`~/workspace/debianui/debianui-main` と旧 `/opt/debianui`)
- `/etc/debianui/timeshift-excludes.json`
- Tailscale serve 設定 (HTTPS:3355)

専用の `debianui` ユーザーは作成しないため、アンインストール時に削除されるユーザーはありません。

## サービス管理

```
# ステータス
systemctl status debianui

# 再起動
sudo systemctl restart debianui

# ログ
journalctl -u debianui -f

# 停止
sudo systemctl stop debianui
```

## セキュリティ

- ポート3355は**Tailscale内のみ**で公開
- LANからはアクセス不可 (`tailscale serve` が外部リクエストを拒否)
- 専用ユーザーは作成せず、プライマリユーザーの sudoers 設定でコマンドを制御
- ターミナルは `setpriv` で主ユーザーに切り替えて実行（Webサービス自体は Tailscale serve 経由でのみ公開）
- なお、セットアップ時に対象サーバーの管理を容易にするため、UID 1000 の主ユーザーにはパスワードなし sudo が設定されます（不要な場合は `/etc/sudoers.d/<ユーザー>-nopasswd` を削除してください）

## アーキテクチャ

```
[ブラウザ (Tailscale内)]
    │
    ▼ HTTPS:3355
[Tailscale Serve] ← TLS終端
    │
    ▼ HTTP:127.0.0.1:3355
[FastAPI (debian-UI)]
    │
    ├── psutil (システム情報)
    ├── systemctl (サービス管理)
    ├── apt / dpkg (パッケージ管理・ロック解除)
    ├── ss / lsof (リッスンポート検出)
    ├── NetworkManager / iw / wpa_cli (Wi-Fi管理)
    ├── lsblk / mount / LVM (ディスク情報。操作は Disk Manager 連携)
    ├── grub関連ファイル / wget (GRUB編集・Debian/Clonezilla ISOダウンロード)
    ├── Clonezilla Live ISO ループバックブート (バックアップ/復元)
    ├── Timeshift (スナップショット / cronスケジュール)
    ├── apt / gio / cron / systemd-logind (アプリ・壁紙・蓋閉じ設定)
    ├── Tailscale API (debian-UI一括管理)
    ├── WebSocket + PTY (永続ターミナルセッション)
    ├── /selfcode/       → selfcode (同梱、HTTP/WebSocket 中継)
    ├── /diskmanager/    → Disk Manager (同梱、HTTP/SSE 中継)
    ├── /selfex/         → selfEx (同梱、HTTP/WebSocket 中継)
    ├── /vmmanager/      → VM Manager + noVNC (同梱、SSH WS/websockify 中継)
    ├── /easyincus/      → Easy Incus (同梱、HTTP/SSE/WebSocket 中継)
    ├── リモート操作     → SelfRDP (同梱、WASM 配信 / Gateway WebSocket 中継)
    └── VNCで接続        → VNC サーバー (127.0.0.1:5910、方式自動選択) / noVNC + WebSocket 中継
                          ※ どれも追加の公開ポートは不要

[別サービス・Tailscale Serve 経由]
    └── Ventoy-UI :3363  (同梱ソースから導入、別タブで開く)
```

## 開発

```
git clone https://github.com/hirogura/debianui.git
cd debianui
python3 -m venv venv
source venv/bin/activate
pip install -r requirements.txt
uvicorn main:app --host 127.0.0.1 --port 3355 --reload
```

ブラウザで `http://127.0.0.1:3355` を開きます（開発時は root または sudoers 設定済みユーザーで起動してください）。

## License

[MIT](LICENSE)
