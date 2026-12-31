# Easy Incus Rust版

Node版 `server.js` の Rust 移植。API・環境変数・`apps.json` / `dtv.json` の形式は互換で、
フロント (`../public/`) は外置き配信のため、フロント修正は再ビルド不要で即反映される。

## ビルドと起動

```sh
cargo build --release
install -m 0755 target/release/easy-incus ../easy-incus
../easy-incus   # 既定 127.0.0.1:3329
```

環境変数: `PORT` / `HOST`（既定 3329 / 127.0.0.1）、`EASYINCUS_DIR`（public・apps.json の置き場。
既定は実行ファイル周辺）、`CACHY_WORKSPACE` / `INCUS_POOL_DIR` / `LXD_DATA_DIR` /
`LXD_CONTAINER_DATA_DIR` / `CTN_DATA_DIR` / `CTN_CONTAINER_DATA_DIR`（Node版と同じ）。

通常の反映はリポジトリ直下の `sync-easyincus.sh` を使う。
