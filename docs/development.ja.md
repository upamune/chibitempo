# 開発

[English](development.md) · **日本語** · [ドキュメント](README.ja.md)

> Blood 製の SQLite 実装 [bsqlite](https://github.com/anomalyco/blood/tree/v0.0.26/pkg/bsqlite) を使います。**新規 DB（スキーマ 1002）が必要です。** [旧版からの切り替え](operations.ja.md#データの保持とアップグレード) · [性能測定](bsqlite-performance.ja.md)

Pulse 自体を開発するためのタスク、リポジトリの構成、CI、フォーマッタとリンタをまとめます。

通常の開発に必要なツールは [Nix](https://nixos.org/) の flake(`flake.nix`)で揃います。`nix develop` で、Blood、clang、lld、Node.js、Python 3 と、下記のリンタが
PATH に入ったシェルが開きます([direnv](https://direnv.net/) を使うなら `.envrc` に `use flake` と書いてください)。バージョンは `flake.lock` で固定していて、`nix flake update` で上がります。
Blood のバージョンは `package.blood` で、SDK の npm の依存は `sdk/typescript/package-lock.json` で決まります。
Nix を使わないときは、`make blood` で Blood を入れ、clang、lld、Node.js は OS のパッケージで入れてください。

```sh
make help           # タスク一覧(それぞれが実行する内容)
make blood          # package.blood に書いた Blood を ~/.blood に入れる(nix develop の中では不要)
make build          # build/pulse をビルド
make test           # サーバー、CLI、MCP サーバーのテスト(先に make build の対象をビルドする)
make verify         # 復旧モデルの証明、エンジンとの照合、SDK のプロパティテスト(Linux、Lean 4 が必要)
make fmt            # フォーマット: SDK と JSON(Biome)。Blood にはまだフォーマッタがありません
make lint           # lint-blood(型と所有権の検査、lint)、embed-check、lint-biome(Biome)
make embed          # ui/、openapi.json、CLI ガイド、スキルを src/embedded/ に書き込む
make sdk            # SDK のビルド、型チェック、lint
make sdk-test       # SDK の単体テスト
make e2e            # 実サーバーに対する SDK の E2E テスト
make test-scripts   # scripts/ のシェルスクリプトと、deploy/ の設定のテスト(sh だけで動く)
make openapi        # openapi.json を編集した後に、埋め込みと TypeScript クライアント(src/gen)を更新
make openapi-check  # 埋め込みの openapi.json と src/gen が最新か(build/ に生成して比較)
make check          # Blood、Python 3、npm だけで動く一式: lint、test、test-scripts、openapi-check、sdk、sdk-test、e2e
make check-all      # check に加えて lint-all、static、licenses(nix develop に入っているツールを使う。下記)
```

1 つのテストだけを動かすには `PULSE_BIN=$PWD/build/pulse blood test tests/api_runs_tests.blood -k 名前の一部` を使います。
`make test` は、待ち時間の長いテストを同時に多く動かすために、テストを分けて `blood test` を並べて実行します(`scripts/test.sh`)。
`TEST_SHARD=1/2 make test` は前半だけを実行します。CI はこれで 2 台に分けています。
CI は、サーバーのソースが変わっていなければ、前回ビルドしたバイナリもそのまま使います(`.github/actions/blood`)。
サーバーを起動するテストはビルド済みのバイナリを使うので、`src/` を変えたら先に `make build` を実行してください。
言語とコマンドの説明は `blood guide` で読めます。

CI では `make check-all` の検査に加え、[復旧時の検証](../verification/README.ja.md)を `make verify` で実行します。
SDK は Node.js 22 と 24 で動かし、zizmor のオンライン監査も行います。
SDK の npm の依存(Biome を含む)は、`package.json` か `package-lock.json` が前回の `npm ci` より新しいときに入れ直します。
SDK の E2E テストは並列に動きます。テストを足すときは、`test/e2e/suite.ts` の `isolated()` を使うと、テストごとに専用のサーバーが付きます。
E2E テストが失敗すると、そのテストファイルのサーバーのログを `build/e2e-logs/` に残します(CI では artifact になります)。

## リポジトリ構成

| パス | 内容 |
|---|---|
| `flake.nix`、`flake.lock` | 開発に使うツールと、そのバージョンの固定(Nix) |
| `package.blood`、`package.lock` | パッケージの定義(コンパイラのバージョン、依存、C の関数)と、依存の固定 |
| `src/engine/` | エンジン本体(run / ステップ / ワーカープロトコル / スケジュール / タイマー、グループコミットと読み取りプール) |
| `src/db.blood`、`src/migrations.blood`、`src/sqlite.blood` | bsqlite の接続、初期スキーマ、プリペアドステートメント |
| `src/http/` | HTTP サーバーとハンドラ |
| `src/model.blood` | API の型 |
| `src/cli/` | クライアントのコマンド(引数の定義、HTTP クライアント、CLI と MCP で共有する操作、出力と終了コード、エージェント向けガイド `guide.md`) |
| `src/mcp/` | MCP サーバー(`pulse mcp`) |
| `src/embedded/` | バイナリに埋め込むファイルの写し(`make embed` が生成する。編集しない) |
| `openapi.json` | API の定義(手で編集し、`make openapi` で埋め込みと SDK に反映する) |
| `skills/pulse/` | Claude Code のスキル(バイナリにも埋め込まれる) |
| `tests/` | HTTP 経由の適合テスト、CLI と MCP の E2E テスト、クラッシュ耐性テスト、ストレステスト、ベンチマーク |
| `verification/` | リース失効と再開の Lean モデル、Quint 仕様、照合スクリプト |
| `sdk/typescript/` | TypeScript SDK(生成クライアント + ワーカーランタイム) |
| `ui/index.html` | Web UI(サーバーに埋め込まれる単一ファイル) |
| `scripts/embed.py` | `src/embedded/` を生成する(Web UI は gzip 圧縮した写しと、内容のハッシュから作る ETag も) |
| `deploy/` | サーバーとワーカーの systemd ユニット |
| `.github/workflows/` | CI、リリース、Docker イメージの GitHub Actions ワークフロー |
| `docs/DESIGN.md` | 設計とセマンティクスの仕様 |

## CI

CI、リリース、Docker イメージの GitHub Actions ワークフローは [.github/workflows/](../.github/workflows/) にあります。
`ci.yml` のジョブは互いを待たず、Blood のコンパイル結果を `.github/actions/blood` のキャッシュから戻して、それぞれがサーバーをビルドします。

[Native packages](../.github/workflows/native.yml) は通常 Linux ARM64 でビルドと検証を行います。
Apple Silicon で検証したいときだけ `gh workflow run native.yml --ref main -f target=macos-arm64` を実行してください。
成功した実行から対応するファイルをダウンロードできます。手元でビルドする場合は `make blood`、`export PATH="$HOME/.blood/bin:$PATH"`、`make build` を順に実行します。
Linux と macOS では複数のサーバーが同じ DB を同時に使わないように、データベースと同じ場所に `.pulse-lock` ファイルを作ります。このファイルは削除せずに残してください。
`python3 scripts/test-install.py --binary build/pulse` で公開済みの npm SDK と日英の README のサンプルを使って、停止したワーカーが処理を再開できるか確認します。
[毎日のインストールテスト](../.github/workflows/install.yml) では、mise で署名済みの Linux 版を検証・インストールし、同じテストを実行します。

ドキュメントをプレビューするには `npm ci --prefix website --ignore-scripts` の後に、空の出力先を指定して `python3 scripts/build-site.py build/preview` を実行します。
`python3 -m http.server --bind 127.0.0.1 --directory build/preview` で表示を確認できます。ビルド時にリンクを検査し、日英のガイドから検索データと `llms.txt`、`llms-full.txt` を生成します。

## サーバーのリリース

`main` への push で [tagpr](../.github/workflows/tagpr.yml) がリリース PR を作成・更新します。
`package.blood` のバージョンと `CHANGELOG.md` を確認し、merge commit または squash でマージすると、`vX.Y.Z` タグが付きます。
このタグで [Release](../.github/workflows/release.yml) が Linux x86_64 と ARM64 の静的バイナリをビルドし、各アーカイブの動作と SHA-256 を検証します。
両方が成功するとビルド証明を作成し、アーカイブとチェックサムを [GitHub Releases](https://github.com/upamune/pulse/releases) に公開します。
署名ジョブは両アーカイブのビルド証明を [Packslip](https://packslip.dev/) のマニフェストから参照します。
公開ジョブは署名済みの `packslip.sigstore.json` をアーカイブと一緒に公開します。
このファイルを含むリリースでは、Packslip 対応の mise で `mise use -g packslip:github.com/upamune/pulse` を実行すると、
Linux の CPU に合うバイナリが入ります。`mise skills sync --dir .agents/skills` で同梱の Pulse スキルにリンクを張れます。
[Docker image](../.github/workflows/docker.yml) は別途イメージを GHCR に公開します。

未公開のタグを現在のワークフローで再試行するには `gh workflow run release.yml --ref main -f tag=vX.Y.Z` を実行します。
`main` の履歴にあるタグのコミットから両方をビルドし、公開直前にもタグの参照先を確認します。
手動実行時のビルド証明はワークフローを実行した `main` に紐づきます。ビルドに使ったコミットは実行概要で確認できます。

初回設定では GitHub App をこのリポジトリにインストールします。Contents と Pull requests は読み書き、Issues は読み取りを許可します。
`main` のみに制限した Environment `release-automation` に Secret `TAGPR_APP_PRIVATE_KEY` を登録し、最後にリポジトリ変数 `TAGPR_APP_CLIENT_ID` を設定します。
変数が未設定の間はジョブをスキップします。設定後は `main` から手動でも起動できます。

## フォーマッタとリンタ

`make fmt` と `make lint` は Blood、Python 3、npm だけで動きます(Biome は SDK の devDependencies に入っています)。

- Blood: `blood check`(型、所有権、使う外部機能の検査)と `blood lint`。指摘が 1 つでもあると失敗します。既定から外した規則は `blood-lint.json` にあります(失敗を意図して既定値に置き換えている箇所が多いので `silent_catch` などを許しています)。
- コンパイラは `package.blood` の `toolchain` で固定しています。上げるときは、そのリリースの `SHA256SUMS.txt` のチェックサムを `scripts/blood.sha256` に写し、`blood pkg update` で `package.lock` を更新してください(揃っていることを `make lint-versions` が確かめます)。
- TypeScript SDK、Web UI、JSON: [Biome](https://biomejs.dev/)(設定はルートの `biome.jsonc`)。`ui/index.html` は埋め込みの `<script>` / `<style>` も lint しますが、整形はしません(`tests/dashboard_tests.blood`がソースの文字列を照合するため)。`openapi.json` と生成物の `sdk/typescript/src/gen/` は対象外です(CI が `src/gen/` を再生成して差分がないことを確かめます)。
- 文字コード、改行、末尾の空白、インデントの種類は [.editorconfig](../.editorconfig) に従います。

次の検査は `nix develop` に入っているツールを使います(`lint-versions` は sh だけ)。`make check-all` でまとめて実行できます(`lint-` で始まるものは `make lint-all` でも)。
CI の lint ジョブも同じ flake のツール(`nix develop .#lint`)を使うので、手元と CI でバージョンが揃います。

| make | ツール | 対象 |
|---|---|---|
| `lint-actions` | [actionlint](https://github.com/rhysd/actionlint)([shellcheck](https://www.shellcheck.net/) を使用)、[zizmor](https://docs.zizmor.sh/) | ワークフローとその `run:` のスクリプト、ワークフローと Dependabot 設定のセキュリティ監査 |
| `lint-docker` | [hadolint](https://github.com/hadolint/hadolint) | Dockerfile |
| `lint-nix` | [nixfmt](https://github.com/NixOS/nixfmt) | `flake.nix` の整形 |
| `lint-text` | [typos](https://github.com/crate-ci/typos)、[editorconfig-checker](https://github.com/editorconfig-checker/editorconfig-checker) | スペルミス(意図した綴りは `.typos.toml`)、`.editorconfig` の規則、`sdk/typescript/LICENSE` がルートの `LICENSE` と同じこと |
| `lint-versions` | POSIX sh | `package.blood`、`package.lock`、`scripts/blood.sha256` の Blood のバージョンが一致すること(`scripts/check-tool-versions.sh`) |
| `licenses` | POSIX sh | 静的バイナリのライセンス表示を `build/licenses/` に生成(下記。Debian か Ubuntu で実行する) |

## サードパーティのライセンス表示

バイナリには Blood のランタイム、標準ライブラリ、パッケージ(`bsqlite`、`http`、`html`、`schedule`、`time`、`tls`)と、IANA のタイムゾーンデータベースが含まれます。
リリースのバイナリと Docker イメージのバイナリには、GNU C Library(glibc、LGPL-2.1-or-later)も静的リンクされています。それらのライセンス表示は
`scripts/third-party-licenses.sh` がビルドした環境から集めて(Blood のライセンスファイルはコンパイラの隣、glibc の著作権ファイルと LGPL は Debian / Ubuntu のパッケージ)、
リリースのアーカイブには `THIRD_PARTY_LICENSES` として、Docker イメージには `/usr/share/doc/pulse/THIRD_PARTY_LICENSES` として同梱しています。
その隣に LGPL-2.1 の全文(`LGPL-2.1`)と glibc の著作権ファイル(`glibc-copyright`)も置きます。glibc の節には、ソースの入手先と、変更した glibc で再リンクする方法もあります。
どれかが見つからなければ、不完全な表示を作らずに失敗します。手元では `make licenses` で `build/licenses/` に生成できます。

SDK の `src/gen/client/` と `src/gen/core/` は @hey-api/openapi-ts からコピーされるコード(© Hey API、MIT License)で、
ライセンス全文は [sdk/typescript/THIRD_PARTY_NOTICES.md](../sdk/typescript/THIRD_PARTY_NOTICES.md) にあります。

## OpenAPI と生成クライアント

API の定義は `openapi.json` です。サーバーの API を変えるときは、このファイルも手で更新します(エンドポイントとの対応はテストが確かめます)。
`make openapi` は、それをサーバーに埋め込み、TypeScript SDK の生成クライアント(`sdk/typescript/src/gen/`)を作り直します。
SDK 側の手順とテストは [生成クライアントの再生成](../sdk/typescript/README.ja.md#生成クライアントの再生成) と [開発とテスト](../sdk/typescript/README.ja.md#開発とテスト) を参照してください。

## ベンチマーク

計測結果と再現方法は [パフォーマンス](performance.ja.md#再現方法) にあります。

## TypeScript SDK の npm 公開

`sdk/typescript` で `npm version patch --no-git-tag-version` などを実行し、`package.json` と `package-lock.json` を一緒にコミットします。
`package.json` の変更が `main` に入ると、[Publish SDK to npm](../.github/workflows/npm.yml) がテストとパッケージ作成を実行します。
安定版のバージョンが npm の `latest` より新しい場合だけ、その配布物を公開します。サーバーのリリースタグとは独立しています。
再試行するときは Actions から同じワークフローを `main` で実行します。未公開の新しいバージョンがあれば実際に公開されます。

npm の Trusted Publisher は `upamune/pulse` の `npm.yml` と GitHub 環境 `npm` に限定します。
公開ジョブだけが OIDC トークンを取得し、来歴証明を付けて公開します。npm トークンを GitHub Secrets に保存する必要はありません。
