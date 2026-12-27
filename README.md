<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo/lockup-reverse.svg">
    <img src="assets/brand/logo/lockup-classic.svg" alt="chibitempo" width="420">
  </picture>
</h1>

[Webサイト](https://upamune.github.io/chibitempo/ja/) · [English](https://upamune.github.io/chibitempo/) · [再開デモ](https://upamune.github.io/chibitempo/ja/#workflow) · [ブランドガイド](https://upamune.github.io/chibitempo/brand/) · [ロゴ・マスコット素材](assets/brand/)

**1 台のマシンで動く、小さな Temporal 風 durable execution エンジン。**

ジョブ(ワークフロー)を TypeScript の普通の async 関数として書くと、各ステップの結果が SQLite にチェックポイントされます。
ワーカーのクラッシュ、デプロイ、マシンの再起動のあとでも、ジョブは**最後に完了したステップから再開**します。

```ts
export const nightlyBackup = defineWorkflow({
  name: 'nightly-backup',
  schedules: [{ id: 'nightly-backup', cron: '0 3 * * *', timezone: 'Asia/Tokyo' }],
  async run(ctx) {
    const archive = await ctx.step('archive', () => tar('/srv/data'));          // 失敗したら自動リトライ(durable)
    await ctx.step('upload', { retry: { maxAttempts: 10 } }, () => upload(archive));
    await ctx.sleep('settle', '10m');                                          // プロセスが落ちても OK
    await ctx.step('verify', () => verify(archive));
  },
});
```

## 特徴

- **シングルバイナリ + SQLite ファイル 1 つ。** 外部依存なし。アイドル時の RSS は約 12 MB
- **本物の durable execution。** メモ化リプレイ、リース + フェンシングトークン、durable なリトライ / sleep / シグナル / 子ワークフロー、タイムアウト、キャンセル、失敗した run の途中からの再開([仕組みと概念](docs/concepts.md))
- **cron スケジュール**(タイムゾーン、重複実行ポリシー、停止中に逃した発火のキャッチアップ)
- **TypeScript SDK。** 入力・出力の型が通るワークフロー定義、ランタイム依存ゼロ([SDK](sdk/typescript/README.md))
- **シェルジョブ。** シェルスクリプトのジョブを JSON で定義するだけで durable に(`chibitempo-shell`、TypeScript 不要。[シェルジョブ](docs/shell-jobs.md))
- **CLI と MCP サーバー。** Temporal CLI 風のクライアントと MCP サーバーを同じバイナリで。JSON 出力、安定した終了コード、非対話。Claude Code 用のスキル付き([CLI と MCP](docs/cli.md))
- **HTTP API + OpenAPI 3.1。** SDK の低レベルの HTTP クライアントはそこから自動生成([HTTP API](docs/http-api.md))
- **Web UI 組み込み。** run の一覧・詳細・履歴、キャンセル / リトライ / シグナル送信、スケジュール管理、マスコット「Chibi」([Web UI](docs/web-ui.md))
- **運用しやすい。** Prometheus メトリクス、ヘルスチェック、オンラインバックアップ、保持期間での自動削除、systemd ユニット、Docker イメージ([運用ガイド](docs/operations.md))
- **軽い。** [Blood](https://github.com/anomalyco/blood) で書いた単一バイナリ(静的リンク版で約 5.5 MB)。SQLite WAL とグループコミットで、SDK のワーカー 1 つでも毎秒 1,000 本前後の run を処理([パフォーマンス](docs/performance.md))

> 複数ノードのクラスタリングはしません(意図的に 1 台用です)。1 台の中なら、ワーカーはいくつ動かしても構いません。

![ダッシュボード](docs/images/dashboard-runs.png)

## クイックスタート

必要なもの: サーバーのビルドに [Blood](https://github.com/anomalyco/blood) と clang(16 以上)・lld、TypeScript SDK と `chibitempo-shell` に Node.js 22 以上(このクイックスタートの `.ts` をそのまま `node` で実行するには 22.18 以上)。

[Nix](https://nixos.org/) があれば、`nix develop` でこれらが全部入ったシェルが開きます(`flake.nix`)。この場合、下の `make blood` は要りません。

Nix を使わない場合: Blood のバージョンは `package.blood` の `toolchain` で固定しています。`make blood` は、そのリリースを `~/.blood` に入れます
(配布物は `scripts/blood.sha256` のチェックサムと照合します)。clang と lld は OS のパッケージで入れてください(Debian / Ubuntu なら `sudo apt install clang lld`)。

### 1. サーバーを起動する

```sh
# Blood を入れてビルド
make blood
make build    # => build/chibitempo
# あるいは完全静的リンク版(どの x86_64 Linux でも動く単一バイナリ)
make static   # => build/static/chibitempo

./build/chibitempo serve --db ./chibitempo.db
# => ... chibitempo listening listen=127.0.0.1:7777 ...
```

ブラウザで <http://127.0.0.1:7777/> を開くと Web UI が表示されます。API リファレンスは <http://127.0.0.1:7777/docs> にあります。

以降の手順は別の端末で `chibitempo` コマンドを使うので、PATH の通った場所に置いておきます
(例: `sudo install -m 0755 build/static/chibitempo /usr/local/bin/`)。

試すだけなら `chibitempo server start-dev` が便利です(ループバックで待ち受け、一時的な DB を使い、終了時に削除。`--db` で残せます)。

常駐させる場合は [運用ガイド](docs/operations.md) の [systemd](docs/operations.md#systemd) / [Docker](docs/operations.md#docker) を参照してください。
Docker Compose で立てる作業を AI エージェントに任せるなら、[エージェント向けセットアップ (コピペ用)](docs/agent-setup.md) の手順をそのまま貼ってください。

### 2. ワークフローとワーカーを書く

[TypeScript SDK](https://www.npmjs.com/package/chibitempo) をインストールします。

```sh
mkdir ../my-jobs
cd ../my-jobs
npm init -y && npm pkg set type=module && npm install chibitempo
```

```ts
// workflows.ts
import { defineWorkflow } from 'chibitempo';

export const sendReport = defineWorkflow({
  name: 'send-report',
  async run(ctx, input: { userId: string }) {
    const report = await ctx.step('build', () => buildReport(input.userId));
    await ctx.step('send', ({ idempotencyKey }) => sendMail(report, { idempotencyKey }));
    return { rows: report.rows.length };
  },
});

// 仮の実装(実際の処理に置き換える)
async function buildReport(userId: string) { return { rows: [userId] }; }
async function sendMail(report: { rows: string[] }, options: { idempotencyKey: string }) { console.log('send', report, options); }
```

```ts
// worker.ts(常駐プロセス。SIGINT / SIGTERM / SIGHUP で graceful shutdown)
import { Client, Worker } from 'chibitempo';
import { sendReport } from './workflows.ts';

await new Worker({ client: new Client(), workflows: [sendReport], concurrency: 4 }).run();
```

```sh
node worker.ts   # Node.js 22.18 以降は TypeScript をそのまま実行できる
```

### 3. ジョブを投入する

```ts
// client.ts(node client.ts で実行)
import { Client } from 'chibitempo';
import { sendReport } from './workflows.ts';

const client = new Client(); // CHIBITEMPO_URL / CHIBITEMPO_AUTH_TOKEN を参照
const handle = await client.start(sendReport, { userId: 'u-1' }, { idempotencyKey: 'report:u-1:2026-09' });
console.log(await handle.result()); // { rows: number } 型
```

CLI や HTTP から直接投入することもできます。

```sh
chibitempo run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1
chibitempo run execute -w send-report -i '{"userId":"u-1"}'   # 完了まで履歴を表示し、結果を終了コードで返す

curl -sS -X POST http://127.0.0.1:7777/v1/runs \
  -H 'content-type: application/json' \
  -d '{"workflow":"send-report","input":{"userId":"u-1"}}'
```

進行は Web UI(<http://127.0.0.1:7777/>)で確認できます。

SDK の詳細(ステップ、リトライ、シグナル、スケジュール、子ワークフロー、キャンセル、決定性のルール、エラー型など)は
[sdk/typescript/README.md](sdk/typescript/README.md) を参照してください。動かせるサンプルは
[sdk/typescript/examples/](sdk/typescript/examples/) にあります(ステップ + sleep、`tar` を使うバックアップ、シグナルによる承認フロー)。

### シェルスクリプトをそのまま durable に(chibitempo-shell)

TypeScript を書かなくても、SDK に同梱の `chibitempo-shell` コマンド(SDK を入れたディレクトリでは `npx chibitempo-shell`)で
既存のシェルスクリプトを durable なジョブにできます。各コマンドが 1 つのステップになり、失敗したコマンドはリトライされ、
ワーカーが落ちても中断したステップから再開します。

次の `jobs.json` は、カレントディレクトリの `jobs.json` を `/tmp/chibitempo-backups` にアーカイブして中身を確かめるだけの例です(手順 2 のディレクトリで試せます)。

```json
{
  "jobs": [
    {
      "name": "nightly-backup",
      "retry": { "maxAttempts": 4, "initialInterval": "10s" },
      "env": { "BACKUP_DIR": "/tmp/chibitempo-backups" },
      "schedules": [{ "cron": "30 3 * * *", "timezone": "Asia/Tokyo" }],
      "steps": [
        { "name": "archive", "run": "mkdir -p \"$BACKUP_DIR\" && tar -czf \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" jobs.json" },
        { "name": "verify", "run": "tar -tzf \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\"" }
      ]
    }
  ]
}
```

```sh
npx chibitempo-shell validate --config jobs.json                      # 定義ファイルを検証するだけ
npx chibitempo-shell --config jobs.json                               # ワーカーとして常駐(スケジュールも登録される)
npx chibitempo-shell start nightly-backup --config jobs.json --wait   # 別の端末で: 今すぐ実行して完了を待つ(終了コードが結果を表す)
```

実際のバックアップ(`rclone` でのアップロード、古いアーカイブの削除)の定義例、コマンドの動き、systemd での常駐、
定義ファイルのリファレンスは [シェルジョブ](docs/shell-jobs.md) を参照してください。

## ドキュメント

| ドキュメント | 内容 |
|---|---|
| [仕組みと概念](docs/concepts.md) | アーキテクチャ、用語と run の状態、保証とセマンティクス、制限事項 |
| [TypeScript SDK](sdk/typescript/README.md) | ワークフローの書き方、リトライ、シグナル、スケジュール、子ワークフロー、Client API、エラー型 |
| [シェルジョブ](docs/shell-jobs.md) | `chibitempo-shell` のジョブ定義、動きの要点、systemd での常駐 |
| [Web UI](docs/web-ui.md) | ダッシュボードの画面と認証トークン |
| [CLI と MCP](docs/cli.md) | AI エージェントやスクリプトからの操作、終了コード、接続先とトークン、Temporal CLI との対応、MCP サーバー、Claude Code(MCP とスキル) |
| [HTTP API](docs/http-api.md) | エンドポイント、エラー形式、認証、他の言語の SDK |
| [運用ガイド](docs/operations.md) | 設定、セキュリティ、systemd、Docker、バックアップとリストア、メトリクス |
| [エージェント向けセットアップ](docs/agent-setup.md) | Docker Compose で立てる手順を AI エージェントに渡すためのコピペ用の文面 |
| [パフォーマンス](docs/performance.md) | 計測結果と再現方法 |
| [開発](docs/development.md) | make のタスク、リポジトリ構成、CI、フォーマッタとリンタ |
| [設計仕様](docs/DESIGN.md)(英語) | データモデル、実行モデル、ワーカープロトコル、エラーの対応表などの規範となる仕様 |
| エージェント向け CLI ガイド(英語) | `chibitempo guide` で表示([src/cli/guide.md](src/cli/guide.md))。全コマンドの例、JSON の形、落とし穴 |
| [GitHub Actions](.github/workflows/) | CI(`ci.yml`)、リリース(`release.yml`)、Docker イメージ(`docker.yml`)のワークフロー |

## ライセンス

[MIT License](LICENSE) です。TypeScript SDK(`sdk/typescript/`)も同じライセンスです。

ただし SDK の `sdk/typescript/src/gen/client/` と `sdk/typescript/src/gen/core/` は、`npm run generate` が
[@hey-api/openapi-ts](https://github.com/hey-api/openapi-ts) からコピーする HTTP クライアントのランタイムで、
© Hey API(MIT License)です。ライセンス全文は [sdk/typescript/THIRD_PARTY_NOTICES.md](sdk/typescript/THIRD_PARTY_NOTICES.md) にあり、npm パッケージにも含まれます。

バイナリには Blood のランタイムとパッケージ(MIT)、SQLite とタイムゾーンデータベース(パブリックドメイン)が含まれ、リリースのバイナリと Docker イメージには
GNU C Library(glibc、LGPL-2.1-or-later)も静的リンクしています。それらのライセンス表示は、リリースのアーカイブには `THIRD_PARTY_LICENSES` として、
Docker イメージには `/usr/share/doc/chibitempo/THIRD_PARTY_LICENSES` として、LGPL の全文と glibc の著作権ファイルと一緒に同梱しています(詳しくは [開発](docs/development.md#サードパーティのライセンス表示))。
