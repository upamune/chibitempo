# 開発

← [README](../README.md)

chibitempo 自体を開発するためのタスク、リポジトリの構成、CI、フォーマッタとリンタをまとめます。

```sh
make help      # タスク一覧
make test      # Rust のテスト
make fmt       # フォーマット(Rust は rustfmt、SDK と JSON は Biome)
make lint      # rustfmt、clippy、rustdoc(全 feature)と Biome のチェック
make lint-all  # lint と、別途インストールするツールでの検査(下記)
make sdk       # SDK の依存インストール、型チェック、lint、ビルド
make e2e       # 実サーバーに対する SDK の E2E テスト
make openapi   # openapi.json と TypeScript クライアントの再生成
make check     # CI と同じ一式
```

## リポジトリ構成

| パス | 内容 |
|---|---|
| `src/engine/` | エンジン本体(run / ステップ / ワーカープロトコル / スケジュール / タイマー) |
| `src/db/` | SQLite 接続、マイグレーション、グループコミットのライタースレッド、読み取りプール |
| `src/http/` | HTTP ハンドラと OpenAPI 定義 |
| `src/model.rs` | API の型(OpenAPI の元) |
| `src/cli/` | クライアントのコマンド(clap の定義、HTTP クライアント、CLI と MCP で共有する操作、出力と終了コード、エージェント向けガイド `guide.md`) |
| `src/mcp.rs` | MCP サーバー(`chibitempo mcp`) |
| `skills/chibitempo/` | Claude Code のスキル(バイナリにも埋め込まれる) |
| `tests/` | HTTP 経由の適合テスト、CLI と MCP の E2E テスト、クラッシュ耐性テスト、ストレステスト、ベンチマーク |
| `sdk/typescript/` | TypeScript SDK(生成クライアント + ワーカーランタイム) |
| `ui/index.html` | Web UI(サーバーに埋め込まれる単一ファイル。`build.rs` がビルド時に gzip 圧縮) |
| `build.rs` | Web UI をビルド時に gzip 圧縮し、内容のハッシュから ETag を作る |
| `deploy/` | systemd ユニット、Docker Compose の設定、GitHub Actions のワークフロー |
| `docs/DESIGN.md` | 設計とセマンティクスの仕様 |

## CI

CI、リリース、Docker イメージの GitHub Actions ワークフローは `deploy/github-workflows/` にあります。有効にするには `.github/workflows/` に移動してください。
手順は [deploy/github-workflows/README.md](../deploy/github-workflows/README.md) にあります。

## フォーマッタとリンタ

`make fmt` と `make lint` は cargo と npm だけで動きます(Biome は SDK の devDependencies に入っています)。

- Rust: rustfmt、clippy(CI と `make lint` では警告もエラー)、rustdoc のリンク切れ検査。lint の設定は `Cargo.toml` の `[lints]` です(`unsafe` は `#[expect(unsafe_code, reason = "...")]` と `// SAFETY:` コメントで個別に許可します)。
- ツールチェーンは `rust-toolchain.toml` で固定しています(Dockerfile のビルダーと同じリリース。rustup が自動で入れます)。`make msrv` は `Cargo.toml` の `rust-version`(対応する最も古い Rust)でビルドできることを確かめます。
- TypeScript SDK、Web UI、JSON: [Biome](https://biomejs.dev/)(設定はルートの `biome.jsonc`)。`ui/index.html` は埋め込みの `<script>` / `<style>` も lint しますが、整形はしません(`src/http/ui.rs` のテストがソースの文字列を照合するため)。生成物の `openapi.json` と `sdk/typescript/src/gen/` は対象外で、CI が再生成して差分がないことを確かめます。
- 文字コード、改行、末尾の空白、インデントの種類は [.editorconfig](../.editorconfig) に従います。

次の検査は別途インストールするツールを使います。`make lint-all` でまとめて実行でき、ツールが無ければインストール方法を表示します。CI は Makefile の先頭にあるバージョンで実行します。

| make | ツール | 対象 |
|---|---|---|
| `lint-deny` | [cargo-deny](https://embarkstudios.github.io/cargo-deny/) | 依存クレートのライセンス、脆弱性勧告(RustSec)、重複、取得元(方針は `deny.toml`) |
| `lint-actions` | [actionlint](https://github.com/rhysd/actionlint)([shellcheck](https://www.shellcheck.net/) を使用)、[zizmor](https://docs.zizmor.sh/) | ワークフローとその `run:` のスクリプト、ワークフローと Dependabot 設定のセキュリティ監査 |
| `lint-docker` | [hadolint](https://github.com/hadolint/hadolint) | Dockerfile |
| `lint-text` | [typos](https://github.com/crate-ci/typos)、[editorconfig-checker](https://github.com/editorconfig-checker/editorconfig-checker) | スペルミス(意図した綴りは `.typos.toml`)、`.editorconfig` の規則、`sdk/typescript/LICENSE` がルートの `LICENSE` と同じこと |

## OpenAPI と生成クライアント

`make openapi` は `openapi.json` を書き出し、TypeScript SDK の生成クライアント(`sdk/typescript/src/gen/`)を作り直します。
SDK 側の手順とテストは [生成クライアントの再生成](../sdk/typescript/README.md#生成クライアントの再生成) と [開発とテスト](../sdk/typescript/README.md#開発とテスト) を参照してください。

## ベンチマーク

計測結果と再現方法は [パフォーマンス](performance.md#再現方法) にあります。
