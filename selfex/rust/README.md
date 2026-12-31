# selfEx (Rust版)

selfEx サーバーの Rust 実装です。Node.js 版 (`../server/server.js.template`) の
全ルート・WebSocket ターミナルを互換移植しています。

- フロント (`../public/`) は埋め込まずディスクから配信します。フロント修正は再ビルド不要です。
- 設定値は環境変数 (`PORT` / `ONLYOFFICE_PORT` / `ROOT_DIR` / `ONLYOFFICE_SECRET` /
  `ONLYOFFICE_URL` / `PUBLIC_URL` / `WEB_SERVER_PORT`) を優先し、無ければ既存の
  `server/server.js`（生成物）から読み取ります。シークレットの書き戻し先は
  `server/selfex-rust.json`（0600）です。
- ビルド: `cargo build --release`（バイナリは `target/release/selfex`）。
  配置はリポジトリ直下の `sync-selfex.sh` が行います。
