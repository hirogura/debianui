# debian-isopart バンドル (/iso パーティション作成予約)

Debian (ext4ルート) のパーティションを縮小し、ディスク後半に ISO 保存用
(ext4、ラベル `iso`、マウント先 `/iso`) パーティションを作成する一式です。
起動中のターミナルで容量を予約し、**次回起動時 (initramfs、ルート未マウント時)** に
ext4 の縮小とパーティション作成を自動実行します。

debian-UI の「GRUB編集」タブにある「/iso 状態」カードからも利用できます
(計画の確認→作成の予約→(必要なら)予約の取消)。実際の縮小・作成は再起動時に
initramfs が行うため、再起動の実行タイミングはユーザー自身が選んでください。

## ファイル

| ファイル | 役割 |
|---|---|
| `reserve.sh` | 起動中に実行。容量計算、hook/premount の設置、initramfs 再構築、作業指示 `job` の記録 |
| `initramfs-hook` | initramfs に `resize2fs` / `sfdisk` / 本物 `mke2fs` 等を同梱する (initramfs-tools用) |
| `initramfs-local-premount` | 次回起動時に実際に縮小・作成・フォーマットを行う (initramfs-tools用) |
| `dracut-module-setup.sh` / `dracut-premount-wrapper.sh` / `dracut-premount.sh` | dracut用モジュール一式 (pre-mountフックと本体。initramfs-tools版と同処理) |
| `README.md` | この手順書 |

この一式は debian-UI リポジトリに同梱されています。インストール先では
`~/workspace/debianui/debianui-main/iso-tools/debian-resize/` から利用できます
(ターミナルから直接実行する場合も同ディレクトリで行います)。

## 前提条件 (対象環境)

次をすべて満たす環境でのみ実行できます (満たさない場合は `reserve.sh` が安全に停止します)。

- Debian 系で **initramfs-tools** または **dracut** を使用している
  (`reserve.sh` が生成方式を自動判定します。Debian 13 の既定である initramfs-tools に加え、dracut 環境にも対応)
- ルートファイルシステムが **ext4**
- ディスクが **GPT** で、ルートパーティションが**ディスク最後尾のパーティション**
  (ルートの後ろが swap パーティションのみの場合は、swap の扱いをオプションで選んでください。
   `--keep-swap-partition`: swap を残したままルートと swap の間に ISO を作る。
   `--recreate-swap-partition`: swap を削除し ISO の後ろに作り直す。
   `--replace-swap-partition`: swap を削除し再起動後に同じ容量の `/swapfile` を作成する)
- LUKS / Btrfs / XFS ルートではない
- LVM の場合: VG の PV が1つで、その PV が GPT パーティションであること。
  スナップショット / シンプールのある VG は対象外。他の LV がある場合は、
  縮小後の PV に全 LV が収まること (PV末尾に他 LV のエクステントがあると
  `pvresize` が失敗します。その場合は起動後にオンラインで `pvmove` してから
  再起動してください。job が残っているので次回起動で再開されます)
- 十分な空き容量 (縮小後も FS最小サイズ + 2GiB以上の余裕が必要)

確認コマンド:

```sh
lsblk -o NAME,SIZE,TYPE,PTTYPE,FSTYPE,MOUNTPOINTS
findmnt -n -o SOURCE,FSTYPE /
```

## 手順 (ターミナルから直接行う場合)

### 0. 準備

- 対象ディスクのバックアップを取得する (必須)
- ノートPC等は電源に接続する

### 1. 計画を確認する (何も変更しない)

```sh
cd ~/workspace/debianui/debianui-main/iso-tools/debian-resize
sudo ./reserve.sh --dry-run 10G
```

表示される「縮小後」サイズと ISO パーティション位置を確認します。
(`10G` の部分を希望サイズに変えます。例: `20G`、`512M`。2GiB以上)

### 2. 予約する

```sh
sudo ./reserve.sh 10G
```

対話プロンプトで `yes` と入力します (スクリプト実行時は `--yes` を付けて省略可能)。
この時点ではまだパーティションは縮小されません。行われるのは以下です。

- `sfdisk -d` の出力を `/root/debian-isopart/partition-table.<日時>.txt` に保存
- フックを設置する (initramfs-tools 環境では
  `/etc/initramfs-tools/hooks/debian-isopart` と
  `/etc/initramfs-tools/scripts/local-premount/debian-isopart`、
  dracut 環境では `/usr/lib/dracut/modules.d/99debian-isopart/` にモジュールを設置)
- `update-initramfs -u -k all` (dracut ラッパーを含む) で全カーネル分の initramfs を再構築し、
  `lsinitrd` (dracut 環境) / `lsinitramfs` (initramfs-tools 環境) で
  同梱ツール (`resize2fs` / `sfdisk` / `debian-mke2fs`) を検証
- `/etc/debian-isopart/job` に作業指示を記録

swapファイル (例: `/swapfile`) がある場合は原則そのまま。
大きく縮めたい場合のみ `--drop-swapfile` を付けてください (fstabを修正します)。

ルートの後ろに swap パーティションがある場合は、そのままでは予約できません。
Debian 既定インストールの「ルート + 末尾 swap」構成では
`--keep-swap-partition` がおすすめです。swap パーティションは位置・容量・UUID・
fstab・GRUB の `resume=` すべてそのまま残し、ルートを縮小して空いた場所
(ルートと swap の間) に ext4 の ISO パーティションを作成して `/iso` に
マウントします。ISO パーティション番号は空き番号 (例: swap が 3 番なら 4 番)
になります。休止イメージから古い FS 状態へ復帰しないよう、resume 先 swap は
予約時と再起動時 (initramfs) に同じ UUID で初期化されます。そのため予約後は
再起動完了まで休止状態を使わないでください (使った場合、そのセッションは
破棄されて通常起動になります)。休止状態自体は完了後もそのまま使えます。

`--replace-swap-partition` を付けると、initramfs 検証後に swap パーティションを
削除 (swapoff し、fstab の該当行も除去。バックアップは予約手順で取得済み) し、
再起動後に `debian-isopart-swapfile.service` が同じ容量の `/swapfile` を作成して
fstab に登録します (縮小後のルートに swap ファイル分の空きが必要です)。
`/swapfile` は fallocate で最初から全容量を確保するため、その分ルートの使用量と
バックアップ (Clonezilla saveparts は EFI + ルートのみ対象) の容量が増えます。

`--recreate-swap-partition` を付けると、代わりに再起動時の initramfs が
ISO パーティションの後ろ (ディスク末尾側) に同じ容量・同じ UUID で
swap パーティションを作り直します。ルート容量は増えず、fstab の UUID 指定も
GRUB の `resume=` もそのまま使えるため休止状態も維持できます。バックアップ対象
(EFI + ルート) にも保存先候補 (swap は除外) にも影響しません。容量は元の
swap サイズが基本で、ディスク末尾に収まらない分だけ切り詰めます。
なお休止状態 (スワップへの suspend) はこの方式では使えません。
Debian インストーラーが書く GRUB の `resume=UUID=...` (削除する swap
パーティションが復帰先) は、`reserve.sh` が予約時に `/etc/default/grub` 等から
除去して `update-grub` まで行います (バックアップは `/root/debian-isopart/` に
保存)。あわせて initramfs の resume 設定 (`/etc/initramfs-tools/conf.d/resume`) も
initramfs 再構築の前に `RESUME=none` へ上書きします。旧 UUID が残っていると
local-premount が約30秒待って起動を遅らせる (カーソル点滅の原因) ためです。
削除対象ではないデバイスが `resume=` の復帰先になっている場合は、休止イメージ
から古い FS 状態へ復帰して縮小結果を壊す恐れがあるため、`reserve.sh` は
安全に停止します。その場合は GRUB から `resume=...` を外して再起動してから
再実行してください。

### 3. 再起動する

```sh
sudo reboot
```

再起動中、initramfs が次を自動実行します。

1. ルートを一時マウントして `job` と UUID を検証
2. アンマウント → `e2fsck` → `resize2fs` で FS を縮小 → `e2fsck`
   (LVM の場合は続けて `lvresize` でルート LV を、`pvresize` で PV を縮小)
3. `sfdisk -N` でパーティションを縮小 (開始位置・UUIDは不変)
4. `sfdisk --append` で後半にパーティションを作成
5. 本物の `mke2fs` で ext4 (ラベル `iso`) にフォーマット
6. `/etc/fstab` へ `/iso` を登録し、`job` を削除して通常起動

**途中で電源を切らないでください。** 途中で中断しても現在の状態から
次回起動時に続きが再開されます。

### 4. 結果を確認する

```sh
lsblk -f                 # ルートが縮小され、後半に ext4 ラベル iso ができている
df -h / /iso             # /iso がマウントされている
findmnt /iso
grep iso /etc/fstab
cat /var/log/debian-isopart.log
ls /etc/debian-isopart/   # job が消えていること
```

`/iso` は root 所有のため、ISOファイルの配置は `sudo cp` 等で行います
(debian-UI の ISOダウンロード機能は root で書き込みます)。

## 中止・失敗時

- 「FS を縮められません (最小 … + 余裕 … が必要)」で止まった場合: ISO サイズが大きすぎます。
  エラーに現在の使用状況で可能な最大サイズを表示しますので、その範囲で指定してください。
  使用量に対して余裕が不足している場合は、大きなファイルの移動・削除か、
  `--drop-swapfile` (swapファイル削除)、`sudo e4defrag /` (断片化解消で最小サイズを下げる) も検討してください。

- 再起動前に中止: `sudo ./reserve.sh --cancel`
  (`--replace-swap-partition` 使用時は swap パーティション削除済みの場合があるため、
   中止しても次回起動時に `/swapfile` が作成されます)
- 縮小前の検証に失敗した場合はパーティションを一切変更せず、
  `/etc/debian-isopart/job.failed` に退避され、通常起動します。
  理由は `/var/log/debian-isopart.log` に記録されます。
- 縮小開始後に失敗した場合は `job` が残り、次回起動時に続きから再開されます。

## 戻し方 (完了後)

1. `/iso` をアンマウントし、`/etc/fstab` の該当行を削除
2. initramfs 上 (または Live USB から) `resize2fs` で FS を元のサイズに戻してから、
   `sfdisk` でパーティションを元に戻す (FS より先にパーティションを小さくしないこと)。
   バックアップした `partition-table.<日時>.txt` を使えます
3. swapファイルを削除していた場合は再作成してください

## 制限事項

- 対応するのは「初回の作成のみ」です。作成後はルート (LVM の場合は PV) の後ろに
  iso パーティションがあるため、追加の縮小には未対応です
  (iso パーティションの移動・再作成が必要)。
- LVM で複数 PV の VG、スナップショット/シンプールのある VG には未対応です。
- カーネルを複数併用する環境では全 initrd が再構築されます。
- initramfs 内の `mke2fs` は BusyBox アプレットの場合があるため、本物のバイナリを
  `debian-mke2fs` として同梱する方式にしています (hook 側で BusyBox リンクを除去)。
