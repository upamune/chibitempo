# chibitempo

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

- **シングルバイナリ + SQLite ファイル 1 つ。** 外部依存なし。アイドル時の RSS は約 12 MB
- **速い。** Rust (tokio + axum)、SQLite WAL、グループコミットする単一ライタースレッド
- **本物の durable execution。** メモ化リプレイ、リース + フェンシングトークン、durable なリトライ / sleep / シグナル / 子ワークフロー、タイムアウト、キャンセル、失敗した run の途中からの再開
- **シェルジョブ。** シェルスクリプトのジョブを JSON で定義するだけで durable に(`chibitempo-shell`、TypeScript 不要)。コマンド単位のリトライ・タイムアウト・cron・キャンセル・中断したステップからの再開・ダッシュボード
- **cron スケジュール**(タイムゾーン、重複実行ポリシー、停止中に逃した発火のキャッチアップ)
- **HTTP API + OpenAPI 3.1。** 型付き TypeScript SDK をそこから自動生成(ランタイム依存ゼロ)
- **CLI と MCP サーバー。** 同じバイナリが Temporal CLI 風のクライアント(`chibitempo run start` / `run execute` / `run list` ...)と
  MCP サーバー(`chibitempo mcp`)を兼ねるので、AI エージェントやスクリプトからそのまま操作できる(JSON 出力、安定した終了コード、非対話)
- **Web UI 組み込み。** run の一覧・詳細・履歴、キャンセル / リトライ / シグナル送信、スケジュール管理。ライフサイクルを流れるパーティクル、
  ステップの路線図、状態に反応するマスコット「Chibi」など、見ていて楽しいダッシュボード
- **運用しやすい。** Prometheus メトリクス、ヘルスチェック、オンラインバックアップ、保持期間での自動削除、systemd ユニット、Docker イメージ

> 複数ノードのクラスタリングはしません(意図的に 1 台用です)。1 台の中なら、ワーカーはいくつ動かしても構いません。

![ダッシュボード](docs/images/dashboard-runs.png)

## 目次

- [エージェント向けセットアップ (コピペ用)](#エージェント向けセットアップ-コピペ用)
- [仕組み](#仕組み)
- [クイックスタート](#クイックスタート)
- [概念](#概念)
- [保証とセマンティクス](#保証とセマンティクス)
- [HTTP API](#http-api)
- [AI エージェントから使う (CLI / MCP)](#ai-エージェントから使う-cli--mcp)
- [運用](#運用)
- [パフォーマンス](#パフォーマンス)
- [制限事項](#制限事項)
- [開発](#開発)

## エージェント向けセットアップ (コピペ用)

下をエージェントに貼ると、Docker Compose で立ててくれる。

```text
Linux のホストで、Docker Compose を使って chibitempo を立ててください。タグが見つからないときと、トークンファイルを UID 65532 に chown できないときだけ止まって報告します。それ以外は聞き返さず進め、最後に結果だけ報告してください。

目的
- 127.0.0.1:7777 で待ち受ける
- API の認証トークンが設定されている
- /readyz が成功し、Bearer トークン付きの GET /v1/stats が 200 になる

守ること
- ポートはループバックだけ。deploy/docker/compose.yaml の ports を 0.0.0.0 にしたり、追加の -p で外に出したりしない
- CHIBITEMPO_INSECURE_NO_AUTH は使わない。ユーザーが明示したときだけ
- トークンを表示しない。echo、cat の単独実行、ログ、チャット、set -x に出さない。curl ではコマンド置換の中だけで使う
- イメージタグを発明しない。:edge は存在しない。README と compose.yaml に出てくる 202609261014-164feea は形式の見本であり、pull するタグではない
- auth-token と .env はコミットしない

リポジトリ
- https://github.com/upamune/chibitempo を clone するか、既存のチェックアウトのルートで作業する

イメージ (CHIBITEMPO_IMAGE は必須。未設定だと compose は起動しない)
公開タグは次だけです。
- main の各公開: YYYYMMDDHHmm-<7文字の commit SHA> (Asia/Tokyo)。例: 202609261014-164feea
- リリース (git の v* タグ): semver (1.2.3)、major.minor (1.2)、latest
既定は、実在する時刻タグのうちいちばん新しいもの。latest や semver は、ユーザーがリリースを指定したときだけ使ってください。

タグの決め方 (上から試し、実在するものだけ使う):
1. GHCR の package versions。所有者はユーザー upamune です。404 なら /orgs/upamune/... も試してください。
   gh api --paginate /users/upamune/packages/container/chibitempo/versions --jq '.[] | .metadata.container.tags[]'
   出力のうち ^[0-9]{12}-[0-9a-f]{7}$ に合う行を辞書順で最後 (時刻が新しい) を選ぶ
2. 空、404、403 のときは、main への push で成功した最新の Docker workflow のログから取る。pull request はイメージを公開しません。
   gh run list --repo upamune/chibitempo --workflow docker.yml --branch main --event push --status success --limit 1 --json databaseId --jq '.[0].databaseId'
   gh run view <id> --repo upamune/chibitempo --log | grep -oE 'image tag [0-9]{12}-[0-9a-f]{7}'
3. どちらも無ければ止まる。edge、latest の推測、時刻の捏造、commit SHA からのタグ作成で埋めない。公開がまだ無いか、権限が無いと報告する

プライベートな GHCR
- 公開パッケージを pull できるならログインは不要
- pull が unauthorized / denied / insufficient_scope のとき、または package API が 404 か 403 で private の可能性があるときだけログインする
  user=$(gh api user --jq .login)
  gh auth token | docker login ghcr.io -u "$user" --password-stdin
  gh api user が失敗するときは、GitHub のログイン名を USER にして次でもよい
  echo "$GH_TOKEN" | docker login ghcr.io -u USER --password-stdin
  トークンの値は表示しない。ログインできたら 1 からタグを取り直す

起動 (deploy/docker/compose.yaml。secret の ./auth-token は compose ファイルからの相対なので、このディレクトリで実行する)
  cd deploy/docker
  test -f auth-token || (umask 077; openssl rand -hex 32 > auth-token)
  既存の auth-token は上書きしない
  if [ "$(id -u)" -eq 0 ]; then chown 65532:65532 auth-token; else sudo chown 65532:65532 auth-token; fi
  モードは作成時の umask 077 (600) のまま。644 にしない。コンテナの UID 65532 が読む
  sudo が非対話で使えず chown できないときは、権限を緩めることも認証を外すこともせず、止まって報告する
  export CHIBITEMPO_IMAGE="ghcr.io/upamune/chibitempo:<上で選んだタグ>"
  printf 'CHIBITEMPO_IMAGE=%s\n' "$CHIBITEMPO_IMAGE" > .env
  この .env はリポジトリの deploy/docker/.env。コミットしない
  docker compose up -d
  pull が認証エラーなら、上のログインのあとで同じ up を再実行する

確認
  /readyz は認証不要。トークン付きの確認は /v1/stats。set -x は使わない
  for _ in $(seq 1 30); do curl -fsS -o /dev/null http://127.0.0.1:7777/readyz && break; sleep 1; done
  curl -fsS -o /dev/null -w 'readyz %{http_code}\n' http://127.0.0.1:7777/readyz
  if [ "$(id -u)" -eq 0 ]; then reader=(cat); else reader=(sudo cat); fi
  curl -sS -o /tmp/chibitempo-stats.json -w 'stats %{http_code}\n' \
    -H "Authorization: Bearer $(${reader[@]} auth-token)" http://127.0.0.1:7777/v1/stats
  docker compose port chibitempo 7777
  表示は 127.0.0.1:7777 であること。0.0.0.0 なら ports を戻して上げ直す
成功: readyz が 200、トークン付き stats が 200、待受が 127.0.0.1:7777。stats の JSON は報告してよい。トークンは書かない。

報告
- 使ったイメージ (ghcr.io/upamune/chibitempo:<tag>)
- readyz と /v1/stats の HTTP ステータス
- 待受アドレス
- Web UI は http://127.0.0.1:7777/ 、API ドキュメントは http://127.0.0.1:7777/docs

このあと (操作手順の全文はここに書かない)
- chibitempo guide が概念、コマンド、落とし穴。chibitempo mcp が MCP (読むだけなら --read-only)
- イメージにシェルは無い。コンテナの中なら docker compose exec -T chibitempo /usr/local/bin/chibitempo guide
- 接続は CHIBITEMPO_URL=http://127.0.0.1:7777 と、クライアントのユーザーだけが読める CHIBITEMPO_AUTH_TOKEN_FILE (0600)。トークンは表示しない
- 詳細は README の「AI エージェントから使う」と skills/chibitempo/SKILL.md
```

## 仕組み

```
                    ┌──────────────────────────── chibitempo (Rust, 1 プロセス) ─────────────────────────────┐
 クライアント ────▶ │  axum HTTP /v1/*  ──▶  Engine ──▶ ライタースレッド(接続 1 本、グループコミット) ──▶ │  SQLite
 ワーカー     ────▶ │  Web UI, /metrics            └──▶ 読み取りプール(read-only 接続 N 本)       ──▶ │  (WAL)
 ブラウザ     ────▶ │           ロングポーリング通知 / タイマーループ / ワーカー登録簿(メモリ)              │
                    └──────────────────────────────────────────────────────────────────────────────────────┘
```

1. クライアントが **run**(ワークフローの実行インスタンス)を開始します。
2. **ワーカー**(TypeScript SDK)がサーバーをロングポーリングして run を**リース**し、ワークフロー関数を実行します。
3. `ctx.step()` が終わるたびに結果をサーバーへ記録します。ワーカーは run を受け取るたびに関数を先頭から実行し直しますが、
   記録済みのステップは実行せずに結果を返すので、実際に動くのは新しい仕事だけです(**メモ化リプレイ**)。
4. `sleep` / シグナル待ち / リトライのバックオフ / 子 run 待ちでは run を **suspend** してワーカーを解放します。
   時刻が来るか、イベントが届くとサーバーが run を再びキューに載せます。
5. ワーカーが落ちると heartbeat が止まり、リースが切れた run は別の(あるいは再起動した)ワーカーに渡されて続きから再開します。

書き込みはすべて 1 本のライタースレッドに集約し、その時点で待っている操作(最大 256 件)を 1 トランザクションでまとめてコミットします。
1 回の fsync で多くの操作を確定できるので、`synchronous=FULL`(電源断でも失われない)のままでも高いスループットが出ます。
読み取りは WAL のスナップショット分離を使う read-only 接続で処理するので、書き込みを妨げません。

設計の詳細は [docs/DESIGN.md](docs/DESIGN.md) を参照してください。

## クイックスタート

### 1. サーバーを起動する

```sh
# ビルド(Rust 1.89 以降)
cargo build --release
# あるいは完全静的リンク版(どの x86_64 Linux でも動く単一バイナリ。追加のツールは不要)
make static   # => target/x86_64-unknown-linux-gnu/release/chibitempo

./target/release/chibitempo serve --db ./chibitempo.db
# => listening on 127.0.0.1:7777
```

ブラウザで <http://127.0.0.1:7777/> を開くと Web UI が表示されます。API リファレンスは <http://127.0.0.1:7777/docs> にあります。

試すだけなら `chibitempo server start-dev` が便利です(ループバックで待ち受け、一時的な DB を使い、終了時に削除。`--db` で残せます)。

### Web UI

サーバーに組み込まれた 1 ファイルのダッシュボードです(外部リソース無し、gzip 事前圧縮 + ETag で配信、約 56 KB)。

- **Runs**: run のライフサイクル(pending → running ⇄ suspended → completed / failed / cancelled)を、実際の状態変化に合わせてパーティクルが流れる図で表示。
  1 分あたりの完了数のスパークライン、状態・ワークフロー・キューでの絞り込み、run の開始
- **Run 詳細**: ステップを完了順(`Step.seq`)に並べた路線図。sleep は月、シグナル待ちは電波、リトライは回転矢印、子ワークフローは分岐線で表示し、
  実行中の run では小さな電車が進みます。入力・出力・エラー、子 run、履歴、キャンセル / リトライ / シグナル送信 / 削除
- **Schedules**: 次の発火までを表す時計、一時停止 / 再開 / 即時実行 / 編集
- **Workers**: ワーカーごとの心電図。止まったワーカーはフラットラインに
- マスコットの **Chibi**(メトロノーム)は、実行中の run が多いほど振り子が速く振れ、run が完了すると跳ね、失敗が出ると汗をかき、何も起きていないと眠ります。
- ライト / ダークテーマ、スマートフォン幅に対応。アニメーションは変化があったときだけ動き、タブが非表示の間は止まります。
  OS の「視差効果を減らす」設定ではアニメーションを使いません。

![Run 詳細](docs/images/dashboard-run.png)

![Chibi](docs/images/chibi-moods.png)

### 2. ワークフローとワーカーを書く(TypeScript)

```sh
npm install chibitempo   # またはこのリポジトリの sdk/typescript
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
```

```ts
// worker.ts(常駐プロセス。SIGTERM で graceful shutdown)
import { Client, Worker } from 'chibitempo';
import { sendReport } from './workflows.js';

await new Worker({ client: new Client(), workflows: [sendReport], concurrency: 4 }).run();
```

### 3. ジョブを投入する

```ts
import { Client } from 'chibitempo';
import { sendReport } from './workflows.js';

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

SDK の詳細(ステップ、リトライ、シグナル、スケジュール、子ワークフロー、キャンセル、決定性のルール、エラー型など)は
[sdk/typescript/README.md](sdk/typescript/README.md) を参照してください。動かせるサンプルは
[sdk/typescript/examples/](sdk/typescript/examples/) にあります(ステップ + sleep、`tar` を使うバックアップ、シグナルによる承認フロー)。

### シェルスクリプトをそのまま durable に(chibitempo-shell)

TypeScript を書かなくても、SDK に同梱の `chibitempo-shell` コマンドで既存のシェルスクリプトを durable なジョブにできます。
各コマンドが 1 つのステップになり、完了したコマンドは記録され、失敗したコマンドは指数バックオフでリトライされ、
ワーカーが落ちても中断したステップから再開します(完了済みのコマンドは再実行しません)。cron スケジュール、キャンセル、
ダッシュボードでの確認もそのまま使えます。

```json
{
  "jobs": [
    {
      "name": "nightly-backup",
      "timeout": "4h",
      "retry": { "maxAttempts": 4, "initialInterval": "1m" },
      "env": { "SOURCE": "/srv/app/data", "BACKUP_DIR": "/var/backups/app" },
      "schedules": [{ "cron": "30 3 * * *", "timezone": "Asia/Tokyo" }],
      "steps": [
        { "name": "archive", "timeout": "1h",
          "run": "tar -czf \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" -C \"$SOURCE\" ." },
        { "name": "upload", "retry": { "maxAttempts": 8 },
          "run": "rclone copy \"$BACKUP_DIR/data-$CHIBITEMPO_RUN_ID.tar.gz\" offsite:backups" },
        { "name": "prune", "continueOnError": true,
          "run": ["find", "/var/backups/app", "-name", "data-*.tar.gz", "-mtime", "+14", "-delete"] }
      ]
    }
  ]
}
```

```sh
chibitempo-shell validate --config jobs.json                        # 定義ファイルを検証するだけ
chibitempo-shell --config jobs.json                                 # ワーカーとして常駐(スケジュールも登録される)
chibitempo-shell start nightly-backup --config jobs.json --wait     # 今すぐ実行して完了を待つ(終了コードが結果を表す)
```

- `run` が文字列なら `/bin/sh -c` で、配列ならシェルを通さずに実行します。コマンドは独立したプロセスグループで動き、
  キャンセル・タイムアウト・ワーカーの停止ではグループ全体に SIGTERM(猶予後に SIGKILL)が送られます。停止による中断は失敗として数えられず、
  run は中断したステップから再開します。run がサーバーに返却されるのはコマンドが終了した後なので、同じステップが 2 か所で同時に動くことはありません。
  ワーカーの停止中は新しいステップを始めず、次のステップの手前で run を返却します。
- 出力は 1 行ずつワーカーのログに流れ、各ステップの結果として終了コード・所要時間・stdout / stderr の末尾 4 KiB が記録されます
  (ダッシュボードの Run 詳細で見られます)。失敗は `ShellCommandFailed` エラー(終了コード・シグナル・出力の末尾付き)としてリトライされます。
- コマンドには `CHIBITEMPO_RUN_ID`、`CHIBITEMPO_STEP_KEY`、`CHIBITEMPO_ATTEMPT`、`CHIBITEMPO_IDEMPOTENCY_KEY` が渡されるので、
  2 回実行されても安全な(冪等な)スクリプトにできます(ステップは at-least-once です)。
- run の入力(`start -e KEY=VALUE` など)で上書きできる環境変数は、ジョブの `inputEnv` に列挙したものだけです
  (`PATH` や `LD_PRELOAD` で固定のコマンドに任意の処理を実行させられないようにするため)。`inputEnv` を `{ "KEEP": "[1-9][0-9]{0,2}" }`
  のようなオブジェクトにすると値も正規表現で制限できます。入力の値はそのままコマンドに渡るので、必ず引用符で囲み、`$((...))` や `eval` には使わないでください。
- ステップから `chibitempo-shell start other-job` を呼ぶと、ワーカーと同じサーバー・トークンファイルで、同じ定義ファイルのジョブのキューとタイムアウトで
  run を開始できます(ワーカーが `CHIBITEMPO_URL` / `CHIBITEMPO_AUTH_TOKEN_FILE` / `CHIBITEMPO_SHELL_CONFIG` をコマンドに渡します)。
- TypeScript からは `import { defineShellWorkflow } from 'chibitempo/shell'` で同じことができます。

定義ファイルの全フィールド、終了コード、セキュリティについては [sdk/typescript/README.md のシェルジョブの節](sdk/typescript/README.md#シェルジョブ-chibitempo-shell)、
実践的な例(バックアップ・一時ファイルの掃除・ヘルスチェック)は [sdk/typescript/examples/jobs.json](sdk/typescript/examples/jobs.json) を参照してください。

## 概念

| 用語 | 意味 |
|---|---|
| **workflow** | ジョブの種類。名前で識別し、ワーカーが実装を登録する |
| **run** | workflow の 1 回の実行。入力、出力 / エラー、状態、ステップ、履歴を持つ |
| **step** | run の中の durable なチェックポイント。種類は `run`(ユーザーコード)、`sleep`、`signal`、`invoke`(子 run) |
| **queue** | run を配るキュー(既定 `default`)。ワーカーはキュー単位でポーリングする |
| **lease** | ワーカーが run を実行する権利。期限付きで heartbeat により延長する。`lease_id` がフェンシングトークンになる |
| **signal** | 外部から run に送るイベント。待っていなければバッファされる |
| **schedule** | cron 式で run を開始する定義 |

run の状態:

| status | 意味 |
|---|---|
| `pending` | ワーカー待ち(`wake_at` 以降に実行可能) |
| `running` | ワーカーがリースして実行中 |
| `suspended` | sleep / リトライ待ち / シグナル待ち / 子 run 待ちで待機中 |
| `completed` / `failed` / `cancelled` | 終了。`failed` と `cancelled` は `retry` で途中から再開できる |

run ごとの履歴(`run.created`, `run.started`, `step.completed`, `step.retry_scheduled`, `signal.received`, ...)は
`GET /v1/runs/{id}/events` と Web UI で確認できます。

## 保証とセマンティクス

- **ステップの実行は at-least-once、結果の記録は exactly-once。** ステップの処理が終わってから結果を記録するまでの間にワーカーが落ちると、
  そのステップは再実行されます。記録は最初の 1 回だけが有効で、以降のリプレイでは常に同じ値が返ります。
  外部 API には `StepContext.idempotencyKey`(`<runId>:<stepKey>`)を渡してください。
- **リースとフェンシング。** 同じ run を同時に実行できるワーカーは 1 つだけです。リースを失ったワーカー(停止していた、キャンセルされた、
  タイムアウトした)からの書き込みは `409 lease_lost` で拒否されます。
- **耐久性。** 既定の `--synchronous full` では、API が成功を返した操作は電源断でも失われません。`normal` にすると速くなりますが、
  電源断(プロセスのクラッシュではなく)で直近のコミットが巻き戻ることがあります。巻き戻っても整合性は保たれ、
  巻き戻ったステップは再実行されるだけです。
- **決定性。** ワークフロー関数のステップ以外の部分は、同じ記録に対して同じキー・同じ種類のステップを呼ぶ必要があります。
  キーを別の種類で再利用すると `409 step_conflict`(SDK では `NonDeterminismError`)になります。
- **キャンセル** は即座に効きます(Temporal の terminate に相当)。子 run も連鎖してキャンセルされます。
- **タイムアウト**(`timeout_ms`)を超えた run は `RunTimedOut` で失敗し、子 run はキャンセルされます。
- **冪等性。** `idempotency_key` 付きの run 開始とシグナル送信は重複しません(run のキーはサーバー全体で一意。別のワークフローの run が
  使っているキーで開始しようとすると `409 idempotency_conflict`。シグナルのキーは run ごとで、同じキーで送り直すと、
  そのシグナルで run が終わった後でも最初の送信結果が `duplicate: true` で返ります。キーは 1 つのシグナルを表すので、
  ペイロードが違っても同じ名前なら最初のペイロードのまま、別の名前のシグナルに使うと `409 idempotency_conflict` です)。スケジュールの発火は
  `schedule:<id>:<発火時刻>` をキーにするので、クラッシュしても二重に発火しません。

## HTTP API

すべて `/v1` 以下の JSON API です。完全な仕様は [openapi.json](openapi.json)(OpenAPI 3.1、サーバーからは `/openapi.json`)を参照してください。

| グループ | エンドポイント |
|---|---|
| runs | `POST /v1/runs`, `GET /v1/runs`(`?status=pending,running,suspended` のようにカンマ区切りで複数の状態を指定できます), `GET/DELETE /v1/runs/{id}`, `GET /v1/runs/{id}/summary`(input / output を含まない軽い取得), `GET /v1/runs/{id}/steps`(`?after_seq=N` で seq が N より後に確定したステップだけを seq 順に。`?status=waiting,retrying` のように状態でも絞り込めます), `GET /v1/runs/{id}/events`, `POST /v1/runs/{id}/cancel`, `POST /v1/runs/{id}/retry`, `POST /v1/runs/{id}/signals`, `GET /v1/runs/{id}/wait`, `POST /v1/runs/wait`(複数 run の完了をまとめて待つ) |
| schedules | `GET /v1/schedules`, `PUT/GET/DELETE /v1/schedules/{id}`, `POST /v1/schedules/{id}/pause`(任意の `{"reason": "..."}` は再開まで `paused_reason` に残ります), `/resume`, `/trigger` |
| worker | `POST /v1/worker/poll`, `POST /v1/worker/heartbeat`, `POST /v1/worker/deregister`, `POST /v1/runs/{id}/steps/{complete,fail,sleep,wait-signal,invoke}`, `POST /v1/runs/{id}/{suspend,complete,fail,release}` |
| system | `GET /v1/workers`, `GET /v1/stats` |
| 運用 | `GET /healthz`, `GET /readyz`, `GET /metrics`, `GET /openapi.json`, `GET /docs`, `GET /`(Web UI) |

- 時刻は RFC 3339(UTC)、期間はミリ秒の整数で、フィールド名は `_ms` で終わります。ユーザーのペイロード(`input`, `output`, シグナルの `payload`,
  `metadata`)は任意の JSON で、サーバーは中身を解釈せずにそのまま保存します。
- エラーは RFC 9457 の `application/problem+json`(`{type, title, status, detail, code}`)で返ります。`code`(`not_found`, `lease_lost`, `invalid_state`, `idempotency_conflict`, `request_timeout`, `payload_too_large` など)で分岐できます。
- ロングポーリング(`poll`, `wait`)は、サーバーが接続を他のクライアントに回す必要があるときなどに早めに(空の結果で)返ることがあります。クライアントはそのまま再度呼び出してください(SDK は自動で行います)。
- サーバーが同時に保持する大きなレスポンス(タスク、終了した run、ステップ一覧)の合計はタスク予算(既定 32 MiB)で制限されます。予算が埋まっている間、
  `/v1/runs/wait` は終了した run の返却を待ち(存在しない ID はすぐ返します)、`/v1/runs/{id}/steps` は空きが出るまで待ちます。
- `--auth-token` を指定すると `/v1/*` と `/metrics` に `Authorization: Bearer <token>` が必要になります(`/healthz`, `/readyz`, `/openapi.json`, UI の HTML は認証不要)。

### 他の言語の SDK

OpenAPI 3.1 仕様から任意のジェネレーターでクライアントを生成できます。TypeScript SDK の低レベル層は
[`@hey-api/openapi-ts`](https://heyapi.dev/) で生成しています(`sdk/typescript/src/gen/`)。
ワーカーを別の言語で書く場合は、[docs/DESIGN.md](docs/DESIGN.md) の §3(実行モデル)と §4.2(ワーカープロトコル)に従ってください。

## AI エージェントから使う (CLI / MCP)

`chibitempo` バイナリはサーバーであると同時に、動いているサーバーを操作するクライアントでもあります。
コマンド体系は Temporal CLI(`temporal workflow ...` / `temporal schedule ...`)にならっています。
AI エージェントやスクリプトから使うことを前提に、次のように作ってあります。

- **非対話。** プロンプトもページャーもありません。まとめて操作するバッチモードは `--yes` が必須です(無ければ終了コード 2)。
- **JSON 出力。** `-o, --output auto|text|json|jsonl|none`(`CHIBITEMPO_OUTPUT`)。既定の `auto` は端末なら表、それ以外(パイプ、エージェント)なら JSON です。
  JSON は HTTP API のレスポンスそのもの(snake_case、キーの順序も API のまま)か、下で説明するラッパーです。`jsonl` は一覧とストリームを 1 行 1 値で出力します。
- **エラーは stderr に。** JSON モードでは 1 行の `{"error":{"code":"not_found","status":404,"message":"...", ...}}`。
  サーバーのエラー(RFC 9457 の problem)は `type` / `title` / `detail` / `run_id` などもそのまま含みます。
- **安定した終了コード**(下表)。`run execute` / `run result` / `run wait` は run の結果も終了コードで返します。
- JSON の引数(`--input`, `--metadata`, `--data`)はインライン、`@ファイル`、`-`(標準入力)のどれでもよく、送る前に検証します。
  CLI 自身が読み戻せない値(64 ビット浮動小数点数の範囲を超える数値、120 段より深い入れ子)は送らずに終了コード 2 にします。
  期間は `ms` / `s` / `m` / `h` / `d`(小文字)の単位付きの整数だけで、`30s` / `5m` / `1h30m` のように組み合わせられます
  (各単位は 1 回だけ、大きい順。単位の無い数値、`5M`、`1.5h`、`1y`、`1h1h`、`30m1h` などはエラー)。時刻は RFC 3339 です。
- 読み取り・待機・冪等な書き込みは、一時的な失敗(接続拒否、タイムアウト、408 / 429 / 502〜504)をバックオフ付きで再試行します
  (待機の再試行は残り時間だけを要求します)。
  run の開始とシグナル送信は、冪等キーが無ければ、リクエストが届いていないことが確実なとき(接続拒否)だけ再試行します。
  待機のロングポーリングは 1 回ごとに「サーバーが保持してよい時間 + 5 秒」で打ち切るので、応答しなくなったサーバーでも
  待機が終了予定から延びるのは最大 5 秒です。
- 成功は 2xx だけです。リダイレクトはたどらず(トークンが別の場所へ送られるため)、`--address` に指定すべき URL を示すエラー(終了コード 6)にします。
- 注意すべき状況は stderr の `note:` 行で知らせます: その workflow / queue をポーリングしているワーカーがいない、
  冪等キーで既存の run が返った(入力が違えばその旨)、run が別の名前のシグナルを待っている、など。
  注記のための問い合わせは再試行せず合計 1.5 秒までで、サーバーが答えなければ注記を省きます。
  待機の後の注記のために `--timeout` や `--command-timeout` を超えて待つことはありません。
  suspend 中の run が何を待っているかは、未確定のステップ(`status=waiting,retrying`)だけを取得して調べます。
- `chibitempo api` はレスポンスのボディをそのまま(整形だけして)出力するので、64 ビットを超える数値も変わりません。
  ほかのコマンドの JSON 出力は 64 ビットの数値として読み直すため、それを超える整数や 17 桁を超える小数は丸められます。
  `schedule update` は保存済みの `input` / `metadata` をバイト単位でそのまま送り返します。
- テキスト出力では、サーバー由来の文字列(ワーカー ID、エラーメッセージなど)の制御文字をエスケープして表示します。
  標準出力が閉じられたとき(`| head` など)は何も言わずに終了コード 0 で終わります。
  `--command-timeout` でコマンド全体の時間を制限できます。
- `chibitempo guide` はエージェント向けのガイド(概念、全コマンドの例、JSON の形、落とし穴)を、
  `chibitempo commands --json` は clap の定義から生成したコマンド・オプションの一覧を出力します。

```sh
chibitempo server status                                   # 到達できるか、準備できているか、トークンが通るか、バージョン、件数
chibitempo run start -w send-report -i '{"userId":"u-1"}' --idempotency-key report:u-1
chibitempo run execute -w nightly-backup --command-timeout 30m   # 開始して履歴を流し、結果を表示(失敗なら終了コード 1)
chibitempo run list --status failed -o json                # {"items": [...], "next_cursor": ...}
chibitempo run list --unfinished                           # 実行中のもの全部(pending / running / suspended)
chibitempo run list -s pending,suspended                   # 状態は複数指定できる(カンマ区切りか -s の繰り返し)
chibitempo run describe <run-id>                           # --summary で input / output を省く
chibitempo run steps <run-id>                              # どのステップが何回失敗したか
chibitempo run steps <run-id> -s waiting,retrying          # 未確定のステップだけ(何を待っているか)
chibitempo run show <run-id> --follow                      # 履歴(イベント)。--follow で完了まで追う
chibitempo run trace <run-id>                              # 子 run を含む木
chibitempo run result <run-id> --timeout 5m                # 出力を表示。失敗 / キャンセルなら 1、時間切れなら 124
chibitempo run wait <id1> <id2> --timeout 10m              # 複数の run を 1 本の接続で待つ
chibitempo run signal <run-id> --name approve -i '{"ok":true}'
chibitempo run cancel <run-id> --reason 'wrong input'
chibitempo run retry <run-id>                              # 失敗 / キャンセルした run を最後に完了したステップから再開
chibitempo run cancel --workflow import --status pending --dry-run   # バッチ: 対象を確認してから --yes
chibitempo schedule create nightly --cron '30 3 * * *' --tz Asia/Tokyo -w nightly-backup
chibitempo schedule upsert nightly --cron '0 4 * * *' -w nightly-backup   # 定義全体を置き換える(一時停止の状態は --paused を付けない限りそのまま)
chibitempo schedule pause nightly --reason 'ディスク移行'   # 理由は再開まで paused_reason に残る。再開は schedule unpause(resume でも可)
chibitempo worker list
chibitempo api GET '/v1/runs?status=failed&limit=5'       # 任意のエンドポイントを叩く抜け道
```

run の絞り込み(`run list` とバッチの `run cancel` / `retry` / `delete`)は `--status`、`--workflow`、`--queue`、`--schedule`、`--parent` を AND で組み合わせます。
`--status` には複数の状態を指定でき(どれかに当てはまる run)、`--unfinished` は `pending,running,suspended`、`--finished` は `completed,failed,cancelled` の略記です。
バッチは操作できる状態の run だけを選び(cancel は未完了、retry は failed / cancelled、delete は完了済み)、どれにも当たらない `--status`(`run cancel -s completed` など)は終了コード 2 にします。

`runs` / `schedules` / `workers` のような複数形も使えます。接続と出力のオプションは名詞の前後どちらにも置けます
(`chibitempo run list -o json` も `chibitempo -o json run list` も同じ)。ただし `serve` などサーバー側のコマンドの前には置けません。

| 終了コード | 意味 |
|---|---|
| 0 | 成功 |
| 1 | 待っていた run が失敗した / キャンセルされた |
| 2 | 引数・入力が不正、またはサーバーが拒否した(400、405、413) |
| 3 | 見つからない(404) |
| 4 | 競合(409: `invalid_state` / `lease_lost` / `step_conflict` / `idempotency_conflict`、`schedule create` で既に存在する) |
| 5 | 認証エラー(401 / 403) |
| 6 | サーバー・通信のエラー(5xx、408、429、リダイレクト、接続拒否、タイムアウト)。コード `response_unreadable` は書き込み自体は成功しているので繰り返さないこと |
| 124 | 待機または `--command-timeout` が先に終わった(run は動き続けている) |

JSON のラッパー: `run start` / `schedule trigger` は `{run, created, dashboard_url}`、`run wait` は `{runs, missing, pending}`、
`run delete` は `{deleted, run_id}`、複数の run やバッチの操作は `{action, matched, succeeded, failed, results}`、
`run result` は run の出力そのもの、`run count` は `{total, counts}`、`server status` は `{url, reachable, ready, auth, version, runs, ...}` です。
一覧は `{items, next_cursor}` で、`--all` はカーソルをたどって最大 10000 件まで取得します(超えたら `next_cursor` と stderr の注記で続きを示します)。

### 接続先とトークン

| フラグ | 環境変数 | 既定値 |
|---|---|---|
| `--address`(`--url`) | `CHIBITEMPO_URL` | `http://127.0.0.1:7777` |
| `--token` | `CHIBITEMPO_AUTH_TOKEN` | なし |
| `--token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | なし |
| `--env` | `CHIBITEMPO_ENV` | なし |
| `--command-timeout` | `CHIBITEMPO_COMMAND_TIMEOUT` | なし |
| `-o, --output` | `CHIBITEMPO_OUTPUT` | `auto` |
| `--time-format` | `CHIBITEMPO_TIME_FORMAT` | `relative`(`iso` / `raw`) |
| `--color` | `CHIBITEMPO_COLOR` | `auto`(`NO_COLOR` を尊重) |

環境変数は SDK や `chibitempo-shell` と共通です。トークンは出力にもエラーにも表示しません(`--token` はプロセス一覧から見えるので `--token-file` を推奨)。
接続先を名前で切り替えるには `chibitempo env set prod --url http://10.0.0.5:7777 --token-file /etc/chibitempo/token` のように登録し、
`--env prod`(または `CHIBITEMPO_ENV=prod`)で使います。設定は `~/.config/chibitempo/cli.json`(`CHIBITEMPO_CONFIG_FILE` で変更可、モード 0600)に保存され、
トークンそのものは `--token` を明示したときだけ保存します。優先順位はフラグ、`--env`、環境変数の順です。

トークンはそれを設定したサーバーにだけ送ります。名前付き環境のトークンはその環境の URL に、`CHIBITEMPO_AUTH_TOKEN(_FILE)` は `CHIBITEMPO_URL`
(未設定なら `http://127.0.0.1:7777`)にだけ送り、`--address` で別のサーバーを指したときは、コマンドラインに `--token` / `--token-file` が無い限り送りません
(401 になったときはエラーの `hint` が理由と対処を示します)。ループバック以外のホストへ平文の `http://` でトークンを送るときは、stderr に警告を 1 行出します。

HTTPS(TLS 終端のリバースプロキシの後ろのサーバー)に接続するには `cargo build --release --features tls` でビルドしてください。
既定のビルドと Docker イメージは平文の HTTP だけです(TLS を入れるとバイナリが約 1.4 MB 増えるため。静的リンクのビルドでも使えます)。
GitHub のリリースで配布する静的バイナリ([.github/workflows/release.yml](.github/workflows/release.yml))は `--features tls` 付きでビルドしています。
`localhost` は名前解決せずにループバックアドレスへ接続します。それ以外のホスト名は OS の名前解決を使うので、
静的リンク版を NSS の無い環境(Docker イメージの中など)で使うときは IP アドレスか `localhost` を指定してください。

### Temporal CLI との対応

| Temporal CLI | chibitempo |
|---|---|
| `temporal server start-dev` | `chibitempo server start-dev` |
| `temporal workflow start --type T --task-queue Q --workflow-id ID --input '{...}'` | `chibitempo run start -w T -q Q --idempotency-key ID -i '{...}'`(`--id` でも可) |
| `temporal workflow execute ...` | `chibitempo run execute ...` |
| `temporal workflow describe -w ID` | `chibitempo run describe <run-id>` |
| `temporal workflow list --query '...'` | `chibitempo run list --status ... --workflow ... --queue ...`(`--status` は複数指定可。`--unfinished` / `--finished`) |
| `temporal workflow count` | `chibitempo run count [--by-workflow]` |
| `temporal workflow show -w ID --follow` | `chibitempo run show <run-id> --follow` |
| `temporal workflow result -w ID` | `chibitempo run result <run-id>` |
| `temporal workflow trace -w ID` | `chibitempo run trace <run-id>` |
| `temporal workflow signal -w ID --name N --input '{...}'` | `chibitempo run signal <run-id> --name N -i '{...}'` |
| `temporal workflow cancel` / `terminate` | `chibitempo run cancel`(即座に止まる。terminate に相当。`run terminate` でも可) |
| `temporal workflow reset` | `chibitempo run retry`(失敗したステップから再開) |
| `temporal workflow delete` | `chibitempo run delete` |
| `temporal workflow cancel --query '...' --yes`(バッチ) | `chibitempo run cancel --status ... --workflow ... --yes`(`retry` / `delete` も同様) |
| `temporal schedule create / update / describe / list / delete / toggle / trigger` | `chibitempo schedule ...`(同名。`upsert` と、toggle の代わりの `pause` / `unpause` もある。`--pause --reason` の理由は `paused_reason` に保存) |
| `temporal task-queue describe`(ポーラー) | `chibitempo worker list` |
| `temporal operator cluster health` | `chibitempo server status` |
| `temporal env set / get / list / delete` | `chibitempo env set / get / list / delete` |

名前空間はありません。Temporal の workflow ID は run ID(サーバーが採番)と冪等キーに分かれています。クエリ言語の代わりにフィルタのフラグを使います。

### MCP サーバー

`chibitempo mcp` は Model Context Protocol のサーバーを標準入出力で動かします(JSON-RPC 2.0、依存追加なし)。
ツールは CLI と同じ処理を使い、結果を `structuredContent`(API の JSON)で返します。`list_runs`, `get_run`, `start_run`(`wait` で完了まで待てる),
`wait_runs`, `cancel_run`, `retry_run`, `delete_run`, `send_signal`, `list_steps`, `list_events`, `list_schedules`, `get_schedule`,
`upsert_schedule`, `pause_schedule`, `resume_schedule`, `trigger_schedule`, `delete_schedule`, `list_workers`, `get_stats` があり、
それぞれ JSON Schema と `readOnlyHint` / `destructiveHint` / `idempotentHint` を持ちます。`--read-only` を付けると読み取り専用のツールだけを公開します。

```sh
claude mcp add chibitempo -- chibitempo mcp                     # Claude Code
claude mcp add chibitempo -e CHIBITEMPO_URL=http://127.0.0.1:7777 \
  -e CHIBITEMPO_AUTH_TOKEN_FILE=/etc/chibitempo/token -- chibitempo mcp --read-only
```

他の MCP クライアントでは、stdio のサーバーとして `{"command": "chibitempo", "args": ["mcp"], "env": {"CHIBITEMPO_URL": "http://127.0.0.1:7777"}}` を登録してください。

- ツール呼び出しはそれぞれ別スレッドで動き、同時に 16 個までです。超えた分は順番待ちのキューに入り(最大 256 個。
  それも超えるとリトライ可能なエラー `busy`)、その間も `ping` やキャンセルにはすぐ応答します。
  `--command-timeout` / `CHIBITEMPO_COMMAND_TIMEOUT` はサーバーの寿命ではなく、呼び出しごとの制限時間として働きます。
  待機はその少し前(0.5 秒前。短い制限ならその 4 分の 1)に終わり、途中で打ち切られたことを `note` で伝えます。
- `notifications/cancelled` を受けると、キューで待っている呼び出しは実行されず、実行中の呼び出しはすぐに枠を空けます
  (送信済みの HTTP リクエストは中断できないため、その応答かタイムアウトまでバックグラウンドで続き、結果は捨てられます)。応答は送りません。
  処理中(キュー待ちを含む)の呼び出しと同じ id のリクエストは、id が null のエラーで拒否します。
  待機(`wait_runs`、`start_run` の `wait`)は 0 秒から 1 時間までで
  (それより長い値はエラー)、`_meta.progressToken` を付けると `notifications/progress` を送ります。
- 結果はコンテキストを節約するため、一覧・サマリー・`wait_runs`・`start_run` では run の入力と `error` 内のスタックトレースを省きます(`get_run` には含まれます)。
  ワーカーのいない pending の run には `hint` が付きます。`start_run` の待機が失敗しても結果には `run.id`・`created`・`wait_error` が入るので、
  同じ run を二重に起動せずに済みます。
- `list_runs` の `status` は状態の配列です(`["pending", "running", "suspended"]` で実行中のもの全部。文字列 1 つでも可)。
  `list_steps` の `status` も同様です(`["waiting", "retrying"]` で未確定のステップだけ)。
  `pause_schedule` は任意の `reason` を受け取り、スケジュールの `paused_reason` に保存します。
  期間は CLI と同じ単位付きの文字列(`"500ms"`、`"30s"`、`"5m"`、`"1h30m"`、`"2d"`)です。
  数値は単位が推測になるので受け付けません(`60` をミリ秒とは解釈しません。`0` だけは可)。
- JSON-RPC のメッセージは仕様どおりに検証します(バッチはプロトコル 2025-03-26 以前でだけ受け付けます)。標準入力が閉じると、
  実行中の呼び出しに最大 2 秒の猶予を与えて応答を書き出してから終了します。

### Claude Code のスキル

[skills/chibitempo/SKILL.md](skills/chibitempo/SKILL.md) は、エージェントがいつ・どう CLI を使うか(安全な使い方、よく使う手順、終了コード)をまとめた
Claude Code のスキルです。バイナリにも埋め込んであるので、リポジトリが無くてもインストールできます。

```sh
mkdir -p ~/.claude/skills/chibitempo                                  # すべてのプロジェクトで使う
chibitempo guide --skill > ~/.claude/skills/chibitempo/SKILL.md
mkdir -p .claude/skills/chibitempo && cp skills/chibitempo/SKILL.md .claude/skills/chibitempo/   # 1 つのプロジェクトだけ
```

## 運用

### 設定

`chibitempo serve` のすべてのフラグは環境変数でも指定できます(クライアントのコマンドの接続先と出力の設定は
[接続先とトークン](#接続先とトークン)を参照してください)。

| フラグ | 環境変数 | 既定値 | 説明 |
|---|---|---|---|
| `--listen` | `CHIBITEMPO_LISTEN` | `127.0.0.1:7777` | 待ち受けアドレス |
| `--db` | `CHIBITEMPO_DB` | `chibitempo.db` | SQLite ファイル(無ければ作成) |
| `--auth-token` | `CHIBITEMPO_AUTH_TOKEN` | なし | API に Bearer トークンを要求する |
| `--auth-token-file` | `CHIBITEMPO_AUTH_TOKEN_FILE` | なし | トークンをファイルから読む(systemd credential 向け) |
| `--insecure-no-auth` | `CHIBITEMPO_INSECURE_NO_AUTH` | | トークン無しでループバック以外のアドレスで待ち受けることを明示的に許可する |
| `--allowed-hosts` | `CHIBITEMPO_ALLOWED_HOSTS` | なし | トークン無しのとき、`localhost` 以外に受け付ける `Host` 名(カンマ区切り) |
| `--max-connections` | `CHIBITEMPO_MAX_CONNECTIONS` | `256` | 同時接続数の上限(1 接続あたり約 11 KiB。起動時に open file 上限を引き上げ、それに合わせて自動で下げる) |
| `--synchronous` | `CHIBITEMPO_SYNCHRONOUS` | `full` | `full` は電源断に耐える / `normal` は速い |
| `--cache-size-kib` | `CHIBITEMPO_CACHE_SIZE_KIB` | `4096` | SQLite のページキャッシュ(接続ごと) |
| `--mmap-size-mib` | `CHIBITEMPO_MMAP_SIZE_MIB` | `0` | SQLite の mmap サイズ |
| `--read-connections` | `CHIBITEMPO_READ_CONNECTIONS` | `2` | 読み取り専用接続の数 |
| `--threads` | `CHIBITEMPO_THREADS` | `2` | 非同期ランタイムのスレッド数 |
| `--lease-timeout` | `CHIBITEMPO_LEASE_TIMEOUT` | `30s` | ワーカーがリース期間を指定しない場合の既定値(TypeScript SDK は常に `leaseMs`(既定 30 秒)を指定する) |
| `--retention` | `CHIBITEMPO_RETENTION` | `30d` | 終了した run を削除するまでの期間(`0` で無期限) |
| `--max-body-bytes` | `CHIBITEMPO_MAX_BODY_BYTES` | `4194304` | リクエストボディの上限 |
| `--max-history-bytes` | `CHIBITEMPO_MAX_HISTORY_BYTES` | `33554432` | 1 つの run のステップ履歴(結果・エラー)の合計サイズ上限 |
| `--no-ui` | `CHIBITEMPO_NO_UI` | | Web UI を無効にする |
| `--log-format` | `CHIBITEMPO_LOG_FORMAT` | `text` | `text` / `json` |
| `--log` | `CHIBITEMPO_LOG` | `info` | ログフィルタ(`RUST_LOG` より優先。不正な値は起動エラー) |

### セキュリティ

- `127.0.0.1` 以外で待ち受けるには `--auth-token`(または `--auth-token-file`)が必要です。トークン無しで公開したい場合は
  `--insecure-no-auth` を明示する必要があります。
- トークン無しで動かしている間は、ブラウザ経由の攻撃を防ぐため、別オリジンからの状態変更リクエスト(`Sec-Fetch-Site` / `Origin` で判定)と、
  `localhost` / IP アドレス / `--allowed-hosts` 以外の `Host` ヘッダー(DNS リバインディング)を `403` で拒否します。
- HTTP サーバーにはヘッダー読み取り・アイドル・ボディ送信のタイムアウトと同時接続数の上限があります。
- `/docs` の API リファレンスは CDN から読み込むスクリプトをバージョン固定 + SRI ハッシュ付きで読み込み、専用の CSP で配信します。

### systemd

[deploy/systemd/chibitempo.service](deploy/systemd/chibitempo.service) は `DynamicUser`、`StateDirectory`、各種サンドボックス設定、
メモリ上限を入れたユニットです。

```sh
sudo install -m 0755 target/release/chibitempo /usr/local/bin/chibitempo
sudo install -d -m 0755 /etc/chibitempo
openssl rand -hex 32 | sudo install -m 0600 /dev/stdin /etc/chibitempo/auth-token
sudo install -m 0644 deploy/systemd/chibitempo.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now chibitempo
curl -H "Authorization: Bearer $(sudo cat /etc/chibitempo/auth-token)" http://127.0.0.1:7777/v1/stats
```

ユニットは既定で `/etc/chibitempo/auth-token` のトークンを `LoadCredential` で読み込み、API に Bearer トークンを要求します
(ファイルが無いとユニットは起動しません: status 243/CREDENTIALS)。トークン無しだと同じマシンのどのユーザー・プロセスからでも run を開始でき、
`chibitempo-shell` のジョブのコマンドも実行できてしまうためです。単一ユーザーのマシンでトークン無しで動かす場合は、ユニットの `LoadCredential=` と
`Environment=CHIBITEMPO_AUTH_TOKEN_FILE=` の 2 行を削除してください。ワーカー用ユニット(`chibitempo-worker@.service`, `chibitempo-shell.service`)も同じファイルを読み込みます。

TypeScript のワーカーを systemd で動かすためのテンプレートは
[deploy/systemd/chibitempo-worker@.service](deploy/systemd/chibitempo-worker@.service) です。

シェルジョブ(`chibitempo-shell`)用のユニットは [deploy/systemd/chibitempo-shell.service](deploy/systemd/chibitempo-shell.service) です。
トークンは `LoadCredential` + `CHIBITEMPO_AUTH_TOKEN_FILE` で渡し、停止時(`KillMode=mixed`)は新しいステップを始めず、実行中のコマンドを猶予付きで止め、
終了してから run をサーバーに返却します。コマンドは既定で一時的な UID(`DynamicUser`)で動き、`/tmp` と `/var/tmp` はユニット専用です。
状態ディレクトリ(`/var/lib/chibitempo-shell`)以外に書き込むジョブは、drop-in で `DynamicUser=no` と `User=backup` のような固定アカウントに切り替えてから、
そのアカウントが書き込めるディレクトリを `ReadWritePaths=` で、ホストの `/var/tmp` 以下は `BindPaths=` で、読むだけのディレクトリは `BindReadOnlyPaths=` で許可してください
(`ReadWritePaths=` は見え方を変えるだけで、ファイルの権限はそのまま適用されます)。`cp -a` や `rsync -a` によるグループの変更は許可されており、
サンドボックスで禁止されたシステムコールは SIGSYS で強制終了されず EPERM エラーになります。

### Docker

公開イメージ(CI の workflow を有効にすると、pull request 以外の `main` への push、`v*` タグ、手動実行で GHCR へ公開されます)。各公開には Asia/Tokyo の時刻と 7 文字の commit SHA を組み合わせたタグが付きます(例: `202609261014-164feea` は 2026-09-26 10:14 JST の `164feea`)。動く `:edge` と `sha-<完全な SHA>` は付きません。

```sh
docker pull ghcr.io/upamune/chibitempo:202609261014-164feea  # 公開時刻(JST)と短い SHA
docker pull ghcr.io/upamune/chibitempo:0.1.0                 # リリース(タグ v0.1.0)
```

手元でビルドする場合:

```sh
make docker   # または docker build -t chibitempo:dev .

docker run -d --name chibitempo --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -p 127.0.0.1:7777:7777 -v chibitempo:/data \
  -e CHIBITEMPO_AUTH_TOKEN=change-me ghcr.io/upamune/chibitempo:202609261014-164feea
```

Docker Compose 用の設定は [deploy/docker/compose.yaml](deploy/docker/compose.yaml) にあります。イメージは `CHIBITEMPO_IMAGE` で公開タグ(時刻タグかリリース)を指定します。トークンは secret ファイルで渡し、
読み取り専用のルートファイルシステム、全 capability の削除、`no-new-privileges`、メモリと PID の上限を設定済みです。
エージェントに渡して立てる手順は [エージェント向けセットアップ (コピペ用)](#エージェント向けセットアップ-コピペ用) にあります。

イメージの中身は静的リンクされたバイナリ 1 つだけです。

| | |
|---|---|
| ベース | `scratch`(シェル、libc、パッケージマネージャー無し) |
| サイズ | 圧縮 約 5.1 MB / 展開 約 18 MB |
| メモリ | アイドル時 約 4 MiB |
| ユーザー | 非 root(UID/GID 65532)。書き込めるのは `/data` だけなので `--read-only` で動く |
| ヘルスチェック | `HEALTHCHECK`(`chibitempo healthcheck` が `/readyz` を確認) |
| 脆弱性スキャン | バイナリに [cargo-auditable](https://github.com/rust-secure-code/cargo-auditable) で依存 crate の一覧を埋め込んでいるので、Trivy / Grype / Syft が中身の crate を検査できる |
| 再現性 | ビルド用イメージはダイジェストで固定、`Cargo.lock` を使う `--locked` ビルド |

- バイナリは musl ではなく **glibc の静的リンク**です。このプログラムは NSS(DNS や /etc/passwd の参照)を使わないので静的 glibc でも問題が無く、
  musl より約 1.8 倍のスループットが出ます(`tests/bench.rs` で計測)。
- コンテナ内では `0.0.0.0` で待ち受けるため、トークン(`CHIBITEMPO_AUTH_TOKEN` または `CHIBITEMPO_AUTH_TOKEN_FILE`)の指定が必須です。
  指定しないと起動を拒否します(意図的に認証無しで動かす場合は `CHIBITEMPO_INSECURE_NO_AUTH=true`)。
- バックアップ: `docker exec chibitempo chibitempo backup --db /data/chibitempo.db /data/backup.db`
- リストア(コンテナを止めてから): `docker run --rm -v chibitempo:/data ghcr.io/upamune/chibitempo:202609261014-164feea restore --db /data/chibitempo.db /data/backup.db`
  (ホストから持ち込むバックアップは、コンテナのユーザー(UID 65532)が読めるようにしてからボリュームに置いてください)
- SQLite の WAL は共有メモリとファイルロックを使うので、`/data` はローカルのボリュームにしてください(NFS / SMB は不可)。

#### CI でのビルドと公開

[.github/workflows/docker.yml](.github/workflows/docker.yml) は、イメージをビルドして次の順に処理します。

1. 起動テスト: 読み取り専用・capability 無しで起動して API を叩き、graceful stop の終了コードと、トークン無しでは起動を拒否することを確認
2. Trivy でスキャン: SARIF をワークフローの artifact (`trivy-sarif`) として残し、修正版のある HIGH / CRITICAL があれば失敗させる
3. pull request 以外(`main`、`v*` タグ、手動実行)では GHCR(`ghcr.io/<owner>/<repo>`)に push する。毎回 `YYYYMMDDHHmm-<短い SHA>`(Asia/Tokyo。例: `202609261014-164feea`)を付ける。`v*` の安定版では従来どおり `1.2.3` と `1.2` に加え `latest` も付く。`:edge` と `sha-<完全な SHA>` は付けない。SBOM と SLSA provenance 付き
4. cosign によるキーレス署名と、GitHub の artifact attestation

公開されたイメージは次のように検証できます。

```sh
cosign verify ghcr.io/upamune/chibitempo:202609261014-164feea \
  --certificate-identity-regexp 'https://github.com/upamune/chibitempo/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
gh attestation verify oci://ghcr.io/upamune/chibitempo:202609261014-164feea --owner upamune
```

ベースイメージのダイジェスト、Actions のコミット SHA、crate、npm パッケージは [.github/dependabot.yml](.github/dependabot.yml) で自動更新されます。

### バックアップとリストア

```sh
# サーバーを止めずに一貫したスナップショットを取る(VACUUM INTO)
chibitempo backup --db /var/lib/chibitempo/chibitempo.db /backup/chibitempo-$(date +%F).db

# リストア(サーバーを止めてから)
sudo systemctl stop chibitempo
sudo chibitempo restore --db /var/lib/chibitempo/chibitempo.db /backup/chibitempo-2026-09-25.db
sudo systemctl start chibitempo
```

ファイルを手でコピーして戻さないでください。古い `-wal` ファイルが残っていると、SQLite がそれを復元したファイルに適用して壊してしまいます。
`chibitempo restore` はバックアップを検査し(`integrity_check`、スキーマのバージョン)、`-wal` / `-shm` を片付け、元の DB を `<db>.pre-restore` として残し、
元のファイルの所有者とパーミッションを引き継いでアトミックに置き換えます。サーバーは DB ファイルをロックするので、
動作中のサーバーに対するリストアや、同じ DB での 2 つ目のサーバーの起動は拒否されます。
また、`<db>.pre-restore` が既に残っている場合(前回のリストアで退避した元データを守るため)、`<db>` がシンボリックリンクの場合、
他のプロセスが DB を開いていてチェックポイントできない場合も、何も変更せずに中断します。バックアップファイルは所有者だけが読めるモード(0600)で作成されます。

### メトリクスとヘルスチェック

- `GET /metrics`(Prometheus 形式): `chibitempo_runs{status}`, `chibitempo_runs_created_total`, `chibitempo_runs_finished_total{status}`,
  `chibitempo_steps_completed_total`, `chibitempo_steps_retried_total`, `chibitempo_leases_expired_total`,
  `chibitempo_schedule_fires_total`, `chibitempo_db_write_batches_total`, `chibitempo_db_write_jobs_total`,
  `chibitempo_db_size_bytes`, `chibitempo_wal_size_bytes`, `process_resident_memory_bytes` など
- `GET /healthz`(プロセスが生きている)、`GET /readyz`(DB に問い合わせられる)、`chibitempo healthcheck`(コンテナ用)、
  `chibitempo server status`(準備状態に加えて、トークンが通るか、バージョン、run の件数)

### データの保持とアップグレード

- 終了した run は `--retention`(既定 30 日)を過ぎると、ステップや履歴と一緒に自動で削除され、空き領域は徐々に OS に返されます。
- スキーマは `PRAGMA user_version` で管理され、新しいバージョンのバイナリは起動時に自動でマイグレーションします。
  新しいスキーマの DB を古いバイナリで開こうとすると起動を拒否します。

## パフォーマンス

計測環境: 4 vCPU のクラウド VM(Linux x86_64)、ローカル SSD(`fsync` 約 0.25 ms)、リリースビルド、既定の設定(`--synchronous full`)。

| 項目 | 結果 |
|---|---|
| サーバー単体のスループット(HTTP ルーター経由、5 ステップの run を開始 → リース → ステップ記録 → 完了) | 約 1,700 runs/s・8,500 steps/s(`--synchronous normal` では約 2,000 runs/s・10,000 steps/s) |
| 実際の HTTP + TypeScript SDK のワーカー 1 プロセス(3 ステップの run × 2,000、同時実行 64) | 約 530〜640 runs/s・1,600〜1,900 steps/s(ボトルネックは Node.js 側) |
| 同上(20 ステップの run × 500) | 約 2,500 steps/s |
| グループコミット | 1 トランザクション(fsync 1 回)あたり平均 約 28 操作 |
| メモリ(RSS) | アイドル時 約 12 MB、上記の負荷中のピーク 約 22 MB |
| Docker イメージ | 圧縮 約 5 MB。コンテナのメモリ使用量はアイドル時 約 4 MiB |
| バイナリ | 約 11 MB(依存ライブラリ無しの静的バイナリは約 12 MB。CLI と MCP サーバーを含む。`--features tls` はそれぞれ約 1.4 MB 増) |

再現方法:

```sh
cargo test --release --test bench -- --ignored --nocapture          # サーバー単体
./target/release/chibitempo serve --db /tmp/bench.db &
cd sdk/typescript && npm run bench                                   # HTTP + SDK(RUNS / STEPS / CONCURRENCY で調整)
```

ホビー用途では、ボトルネックになるのはほぼ確実にジョブ自身の処理時間です。1 台のマシンで 1 日に数百万ステップを
記録しても、サーバーの CPU とメモリはわずかしか使いません。

## 制限事項

- 1 台用です。サーバーの複製やフェイルオーバーはありません(SQLite ファイルのバックアップで対処します)。
- ワークフローのバージョニング(実行中の run があるときにステップ構成を変えるための仕組み)はありません。
  コードを変えるときは、実行中の run のステップキーの並びと矛盾しないようにしてください。
- ペイロードは JSON で、リクエストボディの上限(既定 4 MiB)に収まる必要があります。また 1 つの run のステップ履歴の合計は
  `--max-history-bytes`(既定 32 MiB)までです。超えるステップ結果は `413` で拒否され、ステップは失敗します。
  大きなデータはファイルやオブジェクトストレージに置き、パスや URL を渡してください。
- 1 つの run が無限に長く続くワークフロー(continue-as-new)はサポートしていません。定期的な処理は cron スケジュールで新しい run として起動してください。
- ワーカーの公式 SDK は TypeScript だけです(プロトコルは HTTP なので、他の言語でも実装できます)。シェルスクリプトは `chibitempo-shell` で動かせます。
- `chibitempo-shell` のワーカーを `SIGKILL` で止めると、実行中のコマンドは孤児プロセスとして残ります(systemd で動かせばユニットの停止時に cgroup ごと止まります)。

## 開発

```sh
make help      # タスク一覧
make test      # Rust のテスト
make lint      # rustfmt + clippy
make sdk       # SDK の依存インストール、型チェック、lint、ビルド
make e2e       # 実サーバーに対する SDK の E2E テスト
make openapi   # openapi.json と TypeScript クライアントの再生成
make check     # CI と同じ一式
```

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

CI、リリース、Docker イメージの GitHub Actions ワークフローは `.github/workflows/` にあります。GitHub Actions はこのディレクトリのワークフローを検出して実行します。
