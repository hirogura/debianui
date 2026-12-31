# selfcode (Rust 版)

Node.js 版 `../server.js` の Rust 移植。axum + tokio + portable-pty。
API ルート、WebSocket `/terminal`、環境変数、Basic 認証、データ保存先は Node 版互換。

## フロントは外置き

`public/` と `node_modules/`（monaco / xterm）はバイナリに埋め込まず、
ディスク上のディレクトリからそのまま配信する。フロントを直したら
再ビルドなしで即反映される。

場所の解決順:

1. 環境変数 `SELFCODE_PUBLIC_DIR` / `SELFCODE_NODE_MODULES_DIR`
2. 実行ファイルと同じディレクトリ、その親、cwd、その親にある
   `public/` / `node_modules/`（Node 版と同じ相対配置）

つまり Node 版と同じディレクトリにバイナリを置けばそのまま動く。

## ビルドと起動

```bash
cargo build --release
PORT=3339 HOST=127.0.0.1 ./target/release/selfcode
```

環境変数は Node 版と同じ（`PORT`, `HOST`, `ROOT`, `SELFCODE_PASSWORD`,
`SELFCODE_USERNAME`, `OPENCODE_BIN`, `BEACON_*`, `SELFCODE_*` 等）。

## 構成

- `src/main.rs` — 設定、認証、静的配信、ルーティング
- `src/terminal.rs` — WebSocket ターミナル（pty、再接続時の出力再送、インストール確認フロー）
- `src/files.rs` — ファイル操作、一時 SSH、メモ
- `src/github.rs` — GitHub 連携
- `src/installs.rs` — beacon.sh / Hermes Agent / ヘッドレスブラウザ導入
- `src/container.rs` — Incus / Docker コンテナ連携、再起動、アップデート（runtime 名は `incus`、旧 `lxd` も受け付ける）
