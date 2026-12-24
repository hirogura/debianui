# clonezilla-auto (Clonezilla 無人バックアップ/リストア)

debian-UI が無くても使える単体スクリプトです。`/iso` にある Clonezilla Live ISO を
GRUB のループブートで起動し、EFI + ルートを `/iso` パーティションへ
無人バックアップ/リストアします (debian-UI のバックアップ機能と同じ方式)。

## 使い方

```sh
curl -fsSLO https://raw.githubusercontent.com/hirogura/debianui/main/iso-tools/clonezilla-auto/clonezilla-auto.sh
chmod +x clonezilla-auto.sh
./clonezilla-auto.sh install-shortcuts
```

`install-shortcuts` でスクリプトが `~/clonezilla-auto.sh` にコピーされ、
デスクトップに「Clonezilla バックアップ」「Clonezilla リストア」の
ショートカットが作成されます。ダブルクリックするとターミナルが開き、
内容確認 → GRUB エントリー予約 → 再起動、の順に進みます。
再起動後は Clonezilla Live が自動処理し、終わると通常起動に戻ります。

ターミナルから直接実行もできます。

```sh
~/clonezilla-auto.sh backup    # debian-YYYY-MM-DD として /iso へ保存
~/clonezilla-auto.sh restore   # イメージを選んで復元 (対象は上書き)
```

## 前提

- `/iso` パーティションがマウントされ、`clonezilla-live-*.iso` があること
- 対象は EFI + (別 /boot があればそれ) + ルート。swap と /iso 自体は対象外
- 予約時に `/etc/grub.d/40_custom` を `/root/grub-backups/` へバックアップし、
  `GRUB_DEFAULT=saved` に変更します (grub-reboot の1回限り選択に必要)
