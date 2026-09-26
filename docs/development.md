# 開発

← [README](../README.md)

chibitempo 自体を開発するためのタスク、リポジトリの構成、CI、フォーマッタとリンタをまとめます。

```sh
make help           # タスク一覧(それぞれが実行する内容)
make test           # Rust のテスト(既定の feature)
make fmt            # フォーマット: Rust(rustfmt)、次に SDK と JSON(Biome)
make lint           # lint-rust(rustfmt、clippy、rustdoc。全 feature)、次に lint-biome(Biome)
make sdk            # SDK のビルド、型チェック、lint
make sdk-test       # SDK の単体テスト
make e2e            # 実サーバーに対する SDK の E2E テスト
make test-scripts   # scripts/ のシェルスクリプトと、deploy/ の設定のテスト(sh だけで動く)
make openapi        # openapi.json と TypeScript クライアント(src/gen)の再生成
make openapi-check  # openapi.json と src/gen が最新か(target/ に生成して比較。CI と同じ検査)
make check          # cargo と npm だけで動く一式: lint、test、test-scripts、openapi-check、sdk、sdk-test、e2e
make check-all      # check に加えて lint-all、msrv、test-tls、licenses(別途インストールするツールを使う。下記)
```

`make check-all` は CI(`ci.yml`)の検査のうち、静的リンクのリリースビルド(`static-build` ジョブ)以外を実行します
(CI はさらに SDK を Node.js 22 と 24 で動かし、zizmor のオンラインの監査も行います)。
SDK の npm の依存(Biome を含む)は、`package.json` か `package-lock.json` が前回の `npm ci` より新しいときに入れ直します。
cargo を実行するレシピの行は `+` で始まるので、`make -j` では cargo が make の jobserver を共有します(その行は `make -n` でも実行されます)。
E2E テストが失敗すると、そのテストファイルのサーバーのログを `target/e2e-logs/` に残します(CI では artifact になります)。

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
| `deploy/` | systemd ユニット、Docker Compose の設定 |
| `.github/workflows/` | CI、リリース、Docker イメージの GitHub Actions ワークフロー |
| `docs/DESIGN.md` | 設計とセマンティクスの仕様 |

## CI

CI、リリース、Docker イメージの GitHub Actions ワークフローは [.github/workflows/](../.github/workflows/) にあります(`ci.yml`、`release.yml`、`docker.yml`)。

## フォーマッタとリンタ

`make fmt` と `make lint` は cargo と npm だけで動きます(Biome は SDK の devDependencies に入っています)。
Rust の手順を先に実行するので、npm が無くても rustfmt と clippy は動きます(Biome の手順で npm が無いことを表示して止まります)。

- Rust: rustfmt、clippy(CI と `make lint` では警告もエラー)、rustdoc のリンク切れ検査。lint の設定は `Cargo.toml` の `[lints]` です(`unsafe` は `#[expect(unsafe_code, reason = "...")]` と `// SAFETY:` コメントで個別に許可します)。
- ツールチェーンは `rust-toolchain.toml` で固定しています(Dockerfile のビルダーと同じリリース。rustup が自動で入れます)。`make msrv` は `Cargo.toml` の `rust-version`(対応する最も古い Rust)でビルドできることを確かめます。
- TypeScript SDK、Web UI、JSON: [Biome](https://biomejs.dev/)(設定はルートの `biome.jsonc`)。`ui/index.html` は埋め込みの `<script>` / `<style>` も lint しますが、整形はしません(`src/http/ui.rs` のテストがソースの文字列を照合するため)。生成物の `openapi.json` と `sdk/typescript/src/gen/` は対象外で、CI が再生成して差分がないことを確かめます。
- 文字コード、改行、末尾の空白、インデントの種類は [.editorconfig](../.editorconfig) に従います。

次の検査は別途インストールするツールを使います(`lint-versions` は sh だけ)。`make check-all` でまとめて実行でき(`lint-` で始まるものは `make lint-all` でも)、
ツールが無ければインストール方法を表示します。
ツールのバージョンは Makefile の先頭の変数にあります。CI は Makefile を読まず、ワークフローに同じバージョンを書いています(Action の入力や、Action を固定したリリース。
例えば `crate-ci/typos` の v1.50.2 は typos 1.50.2 を実行します)。両者が一致していることは `make lint-versions`(CI の lint ジョブでも実行)が確かめ、
Dependabot が Action を更新してツールのバージョンが変わったときは、更新すべき Makefile の変数を表示します。

| make | ツール | 対象 |
|---|---|---|
| `lint-deny` | [cargo-deny](https://embarkstudios.github.io/cargo-deny/) | 依存クレートのライセンス、脆弱性勧告(RustSec)、重複、取得元(方針は `deny.toml`)。CI では、新しい勧告で無関係なプルリクエストが失敗しないよう、勧告は `Cargo.lock` を変えないプルリクエストでは警告(注記)だけにし、`Cargo.lock` を変えるプルリクエストと `main` への push では失敗させます(ライセンス、重複、取得元は常に失敗) |
| `lint-actions` | [actionlint](https://github.com/rhysd/actionlint)([shellcheck](https://www.shellcheck.net/) を使用)、[zizmor](https://docs.zizmor.sh/) | ワークフローとその `run:` のスクリプト、ワークフローと Dependabot 設定のセキュリティ監査 |
| `lint-docker` | [hadolint](https://github.com/hadolint/hadolint) | Dockerfile |
| `lint-text` | [typos](https://github.com/crate-ci/typos)、[editorconfig-checker](https://github.com/editorconfig-checker/editorconfig-checker) | スペルミス(意図した綴りは `.typos.toml`)、`.editorconfig` の規則、`sdk/typescript/LICENSE` がルートの `LICENSE` と同じこと |
| `lint-versions` | POSIX sh | Makefile、ワークフロー、Dockerfile、`rust-toolchain.toml` に書いたツールと Rust のバージョンが一致すること(`scripts/check-tool-versions.sh`) |
| `licenses` | [cargo-about](https://github.com/EmbarkStudios/cargo-about) | リリースのバイナリのライセンス表示を `target/licenses/` に生成(下記。Debian か Ubuntu で実行する) |
| `msrv` | rustup | `Cargo.toml` の `rust-version` のツールチェーンを入れて `cargo check` が通ること(古いコンパイラは警告の出方が違うので、CI と同じく警告はエラーにしない) |

## サードパーティのライセンス表示

バイナリには多数の crate(MIT、Apache-2.0、ISC、BSD-3-Clause などのライセンス)と Rust の標準ライブラリが含まれ、リリースのバイナリと
Docker イメージのバイナリには GNU C Library(glibc、LGPL-2.1-or-later)が静的リンクされています。それらのライセンス表示は
[cargo-about](https://github.com/EmbarkStudios/cargo-about) でビルド時に生成し(設定は `about.toml`、テンプレートは `about.hbs`、スクリプトは `scripts/third-party-licenses.sh`)、
リリースのアーカイブには `THIRD_PARTY_LICENSES` として、Docker イメージには `/usr/share/doc/chibitempo/THIRD_PARTY_LICENSES` として同梱しています。
最後の 2 つの節(Rust の標準ライブラリと glibc)には、ビルドした環境の Rust と glibc のバージョンを書き込みます。glibc の節には、ソースの入手先と、
変更した glibc で再リンクする方法もあります。
その隣に LGPL-2.1 の全文(`LGPL-2.1`)と glibc の著作権ファイル(`glibc-copyright`)をビルド環境(Debian / Ubuntu)からコピーします。
手元では `make licenses` で `target/licenses/`(`--features tls` のリリース構成)に生成できます。依存の更新で古くなるため、生成物はリポジトリに含めません。

スクリプトは、ライセンス表示が不完全になる次の場合に失敗します。

- `about.toml` の clarification が crate のファイルと合わなくなった(crate の更新でライセンスファイルが変わった)
- crate 自身の著作権表示が見つからず、ライセンスのテンプレート(`Copyright (c) <year> <copyright holders>`)になった。crate のライセンスファイルを読んで `about.toml` に clarification を足してください
- ring のバージョンが変わった。ring のソースの ISC ヘッダーにある著作権者の一覧(`about.hbs`)を確かめ直して、一覧とバージョンを更新してください
- glibc、LGPL-2.1 の全文、glibc の著作権ファイルが見つからない(Debian / Ubuntu 以外では `LGPL_2_1_FILE` と `GLIBC_COPYRIGHT_FILE` で指定できます)

SDK の `src/gen/client/` と `src/gen/core/` は @hey-api/openapi-ts からコピーされるコード(© Hey API、MIT License)で、
ライセンス全文は [sdk/typescript/THIRD_PARTY_NOTICES.md](../sdk/typescript/THIRD_PARTY_NOTICES.md) にあります。

## OpenAPI と生成クライアント

`make openapi` は `openapi.json` を書き出し、TypeScript SDK の生成クライアント(`sdk/typescript/src/gen/`)を作り直します。
SDK 側の手順とテストは [生成クライアントの再生成](../sdk/typescript/README.md#生成クライアントの再生成) と [開発とテスト](../sdk/typescript/README.md#開発とテスト) を参照してください。

## ベンチマーク

計測結果と再現方法は [パフォーマンス](performance.md#再現方法) にあります。
