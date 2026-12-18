#!/usr/bin/env bash
set -euo pipefail

ISO_FILE="Windows11_Client_x64_ja-jp_26300_9457.iso"
VENTOY_PART=""
VENTOY_MNT=""
ISO_NAME=""

# --- Ventoy USBドライブを自動検出 ---
detect_ventoy_drive() {
    local target="${1:-}"

    # 引数でマウント先が指定された場合
    if [ -n "$target" ]; then
        if [ ! -d "$target" ]; then
            echo "エラー: 指定されたディレクトリが存在しません: $target" >&2
            exit 1
        fi
        VENTOY_MNT="$target"
        return
    fi

    # VTOYEFI パーティション（Ventoy のEFI用パーティション）を持つディスクを特定
    local -A efi_parents=()
    local pk name label mp
    while read -r pk name label mp; do
        [ -n "$name" ] || continue
        [ "$label" = "VTOYEFI" ] || continue
        efi_parents["$pk"]=1
    done < <(lsblk -ln -o PKNAME,NAME,LABEL,MOUNTPOINT 2>/dev/null || true)

    # 同じディスク上の「Ventoy」ラベルのデータパーティションを探す
    while read -r pk name label mp; do
        [ -n "$name" ] || continue
        [ "$label" = "Ventoy" ] || continue
        [ -n "${efi_parents[$pk]:-}" ] || continue
        VENTOY_PART="/dev/$name"
        VENTOY_MNT="$mp"
        return
    done < <(lsblk -ln -o PKNAME,NAME,LABEL,MOUNTPOINT 2>/dev/null || true)
}

# --- 未マウントならマウントを試みる ---
mount_if_needed() {
    [ -n "$VENTOY_MNT" ] && return

    echo "Ventoyパーティションがマウントされていません。マウントを試みます..."
    if command -v udisksctl >/dev/null 2>&1; then
        udisksctl mount -b "$VENTOY_PART" >/dev/null 2>&1 || true
    fi
    read -r VENTOY_MNT < <(lsblk -no MOUNTPOINT "$VENTOY_PART" 2>/dev/null || echo "")
    if [ -z "$VENTOY_MNT" ]; then
        echo "エラー: $VENTOY_PART をマウントできませんでした。" >&2
        exit 1
    fi
}

# --- ventoy/ventoy.json を作成（ISOファイル名を埋め込む） ---
write_json() {
    local mnt="$1"
    local iso="$2"
    cat > "$mnt/ventoy/ventoy.json" << EOF
{
    "control": [
        { "VTOY_WIN11_BYPASS_CHECK": "1" },
        { "VTOY_WIN11_BYPASS_NRO": "1" }
    ],
    "auto_install": [
        {
            "image": "/$iso",
            "template": "/ventoy/autounattend.xml",
            "autosel": 1
        }
    ]
}
EOF
}

# --- ventoy/autounattend.xml を作成 ---
write_xml() {
    local mnt="$1"
    cat > "$mnt/ventoy/autounattend.xml" << 'EOF'
<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend">
<settings pass="windowsPE">
<component name="Microsoft-Windows-International-Core-WinPE" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<SetupUILanguage>
<UILanguage>ja-JP</UILanguage>
</SetupUILanguage>
<InputLocale>0411:00000411</InputLocale>
<SystemLocale>ja-JP</SystemLocale>
<UILanguage>ja-JP</UILanguage>
<UserLocale>ja-JP</UserLocale>
</component>
</settings>
<settings pass="specialize">
<!-- 26H2のOOBE「国または地域を選択してください」をスキップするため、specialize段階で
     デバイスセットアップ地域 (DeviceRegion, GeoID 122=日本) を先に確定させる
     (Schneegans/DSOptimizer生成器がPE適用時に行う事前設定と等価)。ネットワークなしでも
     ローカルアカウントで完了できるようBypassNROも設定する (VentoyのBYPASS_NROと二重)。
     これらのコマンドは失敗してもセットアップが止まらないよう cmd で包んで必ず正常終了させる。
     RunSynchronous内にはコメントを入れない (新しいセットアップが厳格で、specializeの
     コマンド失敗や余分なノードで異常終了した事例があるため)。oobe.xml配置用PowerShell命令は
     コマンドライン中の山括弧が特殊化を失敗させるおそれがあるため使わない -->
<component name="Microsoft-Windows-Deployment" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<!-- BitLocker（デバイス暗号化）の自動有効化を禁止 -->
<RunSynchronous>
<RunSynchronousCommand wcm:action="add">
<Order>1</Order>
<Path>reg add HKLM\SYSTEM\CurrentControlSet\Control\BitLocker /v PreventDeviceEncryption /t REG_DWORD /d 1 /f</Path>
</RunSynchronousCommand>
<RunSynchronousCommand wcm:action="add">
<Order>2</Order>
<Path>cmd.exe /c reg add "HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Control Panel\DeviceRegion" /v DeviceRegion /t REG_DWORD /d 122 /f || exit 0</Path>
</RunSynchronousCommand>
<RunSynchronousCommand wcm:action="add">
<Order>3</Order>
<Path>cmd.exe /c reg add "HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\OOBE" /v BypassNRO /t REG_DWORD /d 1 /f || exit 0</Path>
</RunSynchronousCommand>
</RunSynchronous>
</component>
<!-- specializeにInternational-Coreを置くとOOBEの地域設定画面が表示される (Microsoft Learn:
     言語設定をspecializeで行った場合はRegional Settings pageが表示される) ため置かない。
     言語・ロケール4項目はoobeSystem側でのみ指定する (Schneegans生成器と同じ構成) -->
<component name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<ComputerName>*</ComputerName>
<TimeZone>Tokyo Standard Time</TimeZone>
</component>
</settings>
<settings pass="oobeSystem">
<!-- OOBEの「国・キーボード・第2キーボードを追加しますか?」画面をスキップするには
     windowsPEではなくoobeSystem側のInternational-Coreでロケールを指定する必要がある。
     項目は生成器 (Schneegans/DSOptimizer) の実績構成と同じ4項目のみとし、
     UILanguageFallback (自己参照のja-JP) は入れない -->
<component name="Microsoft-Windows-International-Core" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<InputLocale>0411:00000411</InputLocale>
<SystemLocale>ja-JP</SystemLocale>
<UILanguage>ja-JP</UILanguage>
<UserLocale>ja-JP</UserLocale>
</component>
<component name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<!-- ローカルアカウント「user」（パスワードなし）を作成 -->
<UserAccounts>
<LocalAccounts>
<LocalAccount wcm:action="add">
<Password>
<Value></Value>
<PlainText>true</PlainText>
</Password>
<Description>Local Administrator</Description>
<DisplayName>user</DisplayName>
<Group>Administrators</Group>
<Name>user</Name>
</LocalAccount>
</LocalAccounts>
</UserAccounts>
<!-- 作成したuserアカウントで自動ログイン -->
<AutoLogon>
<Password>
<Value></Value>
<PlainText>true</PlainText>
</Password>
<Enabled>true</Enabled>
<LogonCount>1</LogonCount>
<Username>user</Username>
</AutoLogon>
<!-- 初期設定画面（OOBE）のプライバシー質問等をすべてスキップ -->
<OOBE>
<HideEULAPage>true</HideEULAPage>
<HideLocalAccountScreen>true</HideLocalAccountScreen>
<HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>
<HideOnlineAccountScreens>true</HideOnlineAccountScreens>
<HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
<NetworkLocation>Work</NetworkLocation>
<ProtectYourPC>3</ProtectYourPC>
</OOBE>
<!-- 高速スタートアップを無効化するコマンドを実行 -->
<FirstLogonCommands>
<SynchronousCommand wcm:action="add">
<Order>1</Order>
<CommandLine>reg add "HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Power" /v HiberbootEnabled /t REG_DWORD /d 0 /f</CommandLine>
<Description>Disable Fast Startup</Description>
</SynchronousCommand>
<SynchronousCommand wcm:action="add">
<Order>2</Order>
<CommandLine>powershell -Command "Get-LocalUser | ForEach-Object { Set-LocalUser -Name $_.Name -PasswordNeverExpires $true }"</CommandLine>
<Description>すべてのローカルユーザーをパスワード無期限にする</Description>
</SynchronousCommand>
</FirstLogonCommands>
</component>
</settings>
</unattend>
EOF
}

# --- ドライブのルートにある ISO ファイルを検出して選択 ---
select_iso() {
    local mnt="$1"
    local -a isos=()
    local f
    while IFS= read -r f; do
        [ -n "$f" ] || continue
        isos+=("$f")
    done < <(find "$mnt" -maxdepth 1 -type f -iname '*.iso' 2>/dev/null | sort)

    case "${#isos[@]}" in
        0)
            ISO_NAME="$ISO_FILE"
            echo "警告: $mnt のルートに ISO ファイルが見つかりません。"
            echo "       既定のファイル名 ($ISO_NAME) を ventoy.json に設定します。"
            ;;
        1)
            ISO_NAME="$(basename "${isos[0]}")"
            echo "検出: ISO ファイル名 $ISO_NAME を使用します。"
            ;;
        *)
            local i sel
            echo "複数の ISO ファイルが見つかりました。使用するものを選択してください:"
            for i in "${!isos[@]}"; do
                printf '  [%d] %s\n' "$((i + 1))" "$(basename "${isos[$i]}")"
            done
            while :; do
                read -r -p "番号を入力してください [1-${#isos[@]}]: " sel
                if [[ "$sel" =~ ^[0-9]+$ ]] && (( sel >= 1 && sel <= ${#isos[@]} )); then
                    ISO_NAME="$(basename "${isos[$((sel - 1))]}")"
                    break
                fi
                echo "無効な入力です。"
            done
            ;;
    esac
}

main() {
    detect_ventoy_drive "${1:-}"

    if [ -z "$VENTOY_MNT" ]; then
        echo "エラー: Ventoy USBドライブが見つかりません。" >&2
        echo "Ventoy で作成した USB メモリを接続してください。" >&2
        echo "またはインストール先を引数で指定: $0 /path/to/mountpoint" >&2
        exit 1
    fi

    mount_if_needed

    echo "Ventoy USBドライブを検出しました:"
    echo "  デバイス  : ${VENTOY_PART:-（引数で指定）}"
    echo "  マウント先: $VENTOY_MNT"
    echo ""
    echo "以下のファイルを作成します:"
    echo "  $VENTOY_MNT/ventoy/ventoy.json"
    echo "  $VENTOY_MNT/ventoy/autounattend.xml"
    echo "  ※ 既存の同名ファイルは上書きされます。"
    echo ""
    read -r -p "このドライブに作成してよいですか? [y/N]: " ans
    case "$ans" in
        [yY] | [yY][eE][sS]) ;;
        *)
            echo "中止しました。"
            exit 1
            ;;
    esac

    mkdir -p "$VENTOY_MNT/ventoy"
    select_iso "$VENTOY_MNT"
    write_json "$VENTOY_MNT" "$ISO_NAME"
    write_xml "$VENTOY_MNT"

    echo ""
    echo "作成完了: $VENTOY_MNT/ventoy/ventoy.json"
    echo "作成完了: $VENTOY_MNT/ventoy/autounattend.xml"
    echo ""
    echo "※ ventoy.json の image は「/$ISO_NAME」に設定しました。"
    echo "※ 起動時にこのドライブを選択すると Windows 11 が自動インストールされます。"
    echo "※ 26H2ではOOBEの国・キーボード選択をスキップするため、specializeでDeviceRegion (日本=122) を先行設定し、ロケール4項目はoobeSystemでのみ指定します (specializeコマンドは失敗してもインストールが止まらない形にしています)。"
}

main "$@"
