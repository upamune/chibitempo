# chibitempo TypeScript SDK

[chibitempo](https://github.com/upamune/chibitempo#readme) は 1 台のマシンで動く Temporal 風の durable execution エンジンです。
この SDK を使うと、ジョブ(ワークフロー)を TypeScript の普通の async 関数として書くだけで、
各ステップの結果がサーバー(SQLite)にチェックポイントされ、ワーカーのクラッシュ・デプロイ・再起動の後も
**最後に完了したステップから再開**できます。

- ランタイム依存ゼロ(`fetch` と Node.js 標準ライブラリのみ)。ESM + 型定義付き。Node.js 22 以上
- `defineWorkflow` から入力・出力の型が推論され、`client.start()` / `ctx.invoke()` まで型が通る
- ステップの自動リトライ(指数バックオフ + ジッター、durable)、durable sleep、シグナル、子ワークフロー、cron スケジュール
- ワーカーの同時実行数制限(全体 / ワークフロー単位)、専用スレッドからのリース heartbeat、SIGINT / SIGTERM / SIGHUP での graceful shutdown
- 低レベル HTTP クライアントは OpenAPI から自動生成(`src/gen/`)
- **シェルジョブ**: `chibitempo-shell` コマンドで、シェルスクリプトのジョブを JSON の定義だけで durable に(TypeScript 不要)

## 目次

- [インストール](#インストール)
- [クイックスタート](#クイックスタート)
- [実行モデルと決定性のルール](#実行モデルと決定性のルール)
- [WorkflowContext API](#workflowcontext-api)
- [リトライ](#リトライ)
- [シグナル](#シグナル)
- [スケジュール (cron)](#スケジュール-cron)
- [子ワークフロー](#子ワークフロー)
- [キャンセル](#キャンセル)
- [Worker と graceful shutdown](#worker-と-graceful-shutdown)
- [シェルジョブ (chibitempo-shell)](#シェルジョブ-chibitempo-shell)
- [Client API](#client-api)
- [エラー型](#エラー型)
- [ログ](#ログ)
- [Duration の書式](#duration-の書式)
- [生成クライアントの再生成](#生成クライアントの再生成)
- [開発とテスト](#開発とテスト)
- [ライセンス](#ライセンス)

## インストール

```sh
npm install chibitempo
```

npm に公開されるまでは、リポジトリの `sdk/typescript` から `npm pack` で作ったパッケージを入れます
(手順はリポジトリの README の [クイックスタート](https://github.com/upamune/chibitempo#2-ワークフローとワーカーを書く))。

サーバーを起動しておきます(デフォルトは `http://127.0.0.1:7777`)。

```sh
chibitempo serve --db /var/lib/chibitempo/chibitempo.db
```

SDK は次の環境変数を既定値として使います。

| 変数 | 意味 | 既定値 |
|---|---|---|
| `CHIBITEMPO_URL` | サーバーの URL | `http://127.0.0.1:7777` |
| `CHIBITEMPO_AUTH_TOKEN` | Bearer トークン(サーバーを `--auth-token` 付きで起動した場合) | なし |
| `CHIBITEMPO_AUTH_TOKEN_FILE` | トークンを読むファイル。`token` オプションも `CHIBITEMPO_AUTH_TOKEN` もない場合に使い、前後の空白は取り除く(systemd の `LoadCredential` 向け)。読めない・空の場合は `new Client()` がエラーを投げる | なし |
| `CHIBITEMPO_LOG_LEVEL` | 既定のコンソールロガーのレベル (`debug` / `info` / `warn` / `error`) | `info` |

## クイックスタート

```ts
// workflows.ts
import { defineWorkflow } from 'chibitempo';

export const sendReport = defineWorkflow({
  name: 'send-report',
  retry: { maxAttempts: 5 },                   // このワークフローのステップの既定リトライポリシー
  timeout: '1h',                               // run 全体のタイムアウト
  async run(ctx, input: { userId: string }) {  // 入力の型はここから推論される
    const data = await ctx.step('load', () => loadReport(input.userId));
    await ctx.sleep('cool-down', '5m');        // durable sleep: プロセスが落ちても OK
    await ctx.step('send', ({ idempotencyKey }) => sendMail(data, { idempotencyKey }));
    return { sent: true, rows: data.rows.length }; // 出力の型も推論される
  },
});
```

```ts
// worker.ts — ワーカープロセス(常駐)
import { Client, Worker } from 'chibitempo';
import { sendReport } from './workflows.js';

const worker = new Worker({ client: new Client(), workflows: [sendReport], concurrency: 4 });
await worker.run(); // SIGINT / SIGTERM / SIGHUP で graceful shutdown して resolve する
```

```ts
// client.ts — ジョブの投入と結果の取得
import { Client } from 'chibitempo';
import { sendReport } from './workflows.js';

const client = new Client();
const handle = await client.start(sendReport, { userId: 'u-123' }, { idempotencyKey: 'report:u-123:2026-09' });
const result = await handle.result(); // { sent: boolean; rows: number } 型
```

`'./workflows.js'` はコンパイル後の JavaScript を import します。Node.js 22.18 以上で `node worker.ts` のように
TypeScript をそのまま実行する場合は `'./workflows.ts'` を import してください。

`defineWorkflow` は呼び出した時点でオプション(ワークフロー名・キュー名、`concurrency`、リトライポリシー、
`timeout` などの Duration、スケジュールの `id` / `cron`)を検証し、不正なら `RangeError` / `TypeError` を投げます。
設定ミスは各 run の実行時ではなく、モジュールの読み込み時(ワーカーの起動時)に分かります。

リポジトリの [`sdk/typescript/examples/`](https://github.com/upamune/chibitempo/tree/HEAD/sdk/typescript/examples) に動かせるサンプルがあります(`npm run build` 後、Node.js 22.18 以降なら `node examples/basic.ts` で直接実行できます)。

- [`examples/basic.ts`](https://github.com/upamune/chibitempo/blob/HEAD/sdk/typescript/examples/basic.ts) — ステップ + durable sleep の基本形
- [`examples/backup.ts`](https://github.com/upamune/chibitempo/blob/HEAD/sdk/typescript/examples/backup.ts) — `chibitempo/shell` の `runShellCommand` で `tar` を実行し、一時ファイルから `rename` で置くバックアップ。リトライ、ステップタイムアウト、cron スケジュール
- [`examples/approval.ts`](https://github.com/upamune/chibitempo/blob/HEAD/sdk/typescript/examples/approval.ts) — シグナルを使った承認フロー
- [`examples/jobs.json`](https://github.com/upamune/chibitempo/blob/HEAD/sdk/typescript/examples/jobs.json) — `chibitempo-shell` 用のシェルジョブ定義(バックアップ、一時ファイルの掃除、ヘルスチェック)

## 実行モデルと決定性のルール

ワーカーは run をリース(貸し出し)するたびに**ワークフロー関数を先頭から実行し直します**。
`ctx.step(key, fn)` はそのキーの結果が既に記録されていれば `fn` を呼ばずに記録済みの値を返すので、
実際に実行されるのは新しい仕事だけです(メモ化されたリプレイ)。

- `ctx.sleep` / `ctx.waitForSignal` / `ctx.invoke` / リトライ待ちのステップのように「今は進めない」分岐はブロックされます。
  実行中のステップも API 呼び出しも無く、ブロックされた分岐がある状態になると、SDK は run を
  **suspend** してメモリから捨てます。タイマー・シグナル・子 run の完了でサーバーが run を再びキューに載せ、
  次のワーカーがリプレイして続きから実行します。
- ワークフロー関数が return / throw すると、実行中のステップを待ってから run を完了 / 失敗させます。

このため、ワークフローのコードには次のルールがあります。

1. **副作用はステップの中で行う。** ステップ外のコードは実行のたびに再実行されます。
2. **ステップの外は決定的に。** 同じ入力と同じ記録済み結果に対して、同じキー・同じ種類のステップを呼ぶこと。
   `Date.now()`、`Math.random()`、外部 API の結果などで分岐したい場合は、その値をステップで取得して記録します。
   ```ts
   const now = await ctx.step('now', () => Date.now());
   ```
3. **キーを別の種類のステップで再利用しない。** 例えば `ctx.step('a')` として記録されたキーを後から
   `ctx.sleep('a')` として使うと `NonDeterminismError` で run が失敗します。
4. **ステップは at-least-once。** ステップ関数の実行後、結果を記録する前にワーカーが落ちると再実行されます
   (結果の記録は exactly-once)。外部 API には `StepContext.idempotencyKey`(`<runId>:<stepKey>`)を渡してください。
5. **ステップの結果・入力・出力は JSON。** `undefined` は `null` になり、`Date` は ISO 文字列になります
   (初回実行でも記録後の値が返るので、初回とリプレイで値が変わりません)。`bigint`、関数、`Map`、`Set`、
   循環参照などは `SerializationError` になります。戻り値の型もこれに合わせて `Jsonify<T>` になります
   (`ctx.step('now', () => new Date())` は `Promise<string>`、`undefined` を返しうるステップは `... | null`)。
   ワークフローの入力の型(`run` の `input` の注釈)も JSON のままの形にしてください。`Date`、`Map`、`Set`、
   メソッドを持つクラスのインスタンスなど JSON で形が変わる型は `defineWorkflow` がコンパイル時に拒否します
   (`at: Date` ではなく `at: string` にして、ワークフロー内で `new Date(input.at)` する)。入力なしで起動された run
   (`client.start(wf)`、入力を省略したスケジュールや `ctx.invoke`)では `input` は `undefined` です。
   JSON では区別できないため `null` の入力も `undefined` として届くので、`T | null` ではなく省略可能な入力
   (`input?: T`)を宣言してください(`T | null` だけの入力型はコンパイル時に拒否されます)。
6. **ステップ以外の Promise を長く await しない。** 他の分岐がブロックされている間に `setTimeout` や
   ステップ外の `fetch` を待っていると、その間に run が suspend され、その処理は再実行時にやり直しになります
   (ブロック中の分岐が無ければ suspend はされません)。待つ処理はステップ・`ctx.sleep` にしてください。

同じキーを 1 回の実行中に複数回使うと、呼び出し順に `key`, `key#2`, `key#3`, ... というキーになります。
ループ内で同じキーを使っても構いませんが、呼び出し順は決定的である必要があります。

**結果が渡される順序。** ステップ・シグナル・子ワークフローなどの結果は、呼び出し順ではなく
「サーバーがステップを確定させた順」に 1 つずつワークフローへ渡されます。この順序はステップの `seq`
(run ごとに 1, 2, 3, ... と確定した順に振られる番号。`client.runs.steps()` の `Step.seq`)で、サーバーの時計には依存しません
(NTP などで時計が戻っても変わりません)。初回実行でもリプレイでも同じ順序なので、
次のようなコードもリプレイで別の分岐に入ったり、別の要素の結果を受け取ったりしません。

```ts
// 先に届いた方が勝つ。リプレイでも同じ方が勝つ
const decision = await Promise.race([
  ctx.waitForSignal('cancel').then(() => 'cancelled'),
  ctx.step('work', () => doWork()),
]);

// 要素ごとの後続ステップ(自動で save, save#2, ... になる)も、リプレイで同じ要素に対応する
await Promise.all(ids.map(async (id) => {
  const row = await ctx.step(`fetch:${id}`, () => fetchRow(id));
  await ctx.step('save', () => save(row));
}));
```

ただし、これはステップ間のワークフローコードがタイマーやステップ外の I/O を待たない場合に限ります(ルール 6)。
`seq` には欠番が無いので、SDK はある結果より前に確定したステップをすべて把握しているかどうかが分かります。
把握していれば結果をすぐに渡します。把握していない場合(応答がまだ届いていない API 呼び出しがある、
または実行中にシグナルや子 run の完了が届いた場合)は、先に始まった API 呼び出しの完了を待ち、その後に確定したステップを
1 回の読み取り(`after_seq` 付きの `listRunSteps`)で確認してから、先に確定したものから順に渡します。
実行中に届いたシグナルや子 run の結果は、suspend せずに同じ実行の中で受け取ります。

## WorkflowContext API

`run(ctx, input)` の `ctx`(`WorkflowContext<In>`)で使えるもの:

| メンバー | 説明 |
|---|---|
| `ctx.runId` | run の ID |
| `ctx.workflow` | ワークフロー名 |
| `ctx.attempt` | この run がワーカーにリースされた回数(初回は 1)。suspend からの再開のたびに増え、クラッシュやリース喪失で中断した実行も数える |
| `ctx.input` | 入力(`run` の第 2 引数と同じ。入力なしで起動された run では `undefined`) |
| `ctx.signal` | `AbortSignal`。キャンセル、リース喪失(タイムアウト等)、ワーカー停止で abort される |
| `ctx.log` | run に紐づいたロガー。リプレイ中は出力されない(同じログが重複しない) |
| `ctx.isReplaying` | 記録済みステップをリプレイ中なら `true` |
| `ctx.step(key, fn)` / `ctx.step(key, options, fn)` | ステップを実行し結果を記録する。`options`: `{ retry?, timeout? }` |
| `ctx.sleep(key, duration)` | durable sleep |
| `ctx.sleepUntil(key, date)` | 指定時刻まで durable sleep(`Date`、ISO 文字列、epoch ミリ秒) |
| `ctx.waitForSignal<T>(name, { key?, timeout? })` | シグナルを待ち、ペイロードを返す(ペイロード無しのシグナルは `null`)。タイムアウトすると `SignalTimeoutError` を投げる |
| `ctx.invoke(key, workflow, input, { queue?, timeout?, metadata? })` | 子ワークフローを起動して結果を待つ |

ステップ関数は `StepContext` を受け取ります。

```ts
await ctx.step('upload', { timeout: '2m' }, async ({ attempt, runAttempt, signal, runId, stepKey, idempotencyKey }) => {
  // signal: ステップのタイムアウト、キャンセル、リース喪失、ワーカー停止で abort される
  await fetch(url, { method: 'PUT', body, signal, headers: { 'Idempotency-Key': idempotencyKey } });
});
```

`timeout` を超えたステップは `signal` が abort され、その試行は `StepTimeoutError` で失敗します(リトライ対象)。
`signal` を無視する関数はバックグラウンドで走り続けるので、長い処理には必ず `signal` を渡してください。

`attempt` は**結果をサーバーに報告できた試行だけ**を数えます。ワーカーのクラッシュやリースの喪失で中断した試行は
記録されないので、次の実行でも同じ `attempt` になり、リトライポリシーの `maxAttempts` とバックオフにも数えられません。
`runAttempt` は run がリースされた回数(`ctx.attempt` と同じ)で、リースのたびに増えます。sleep やシグナル待ち、
リトライの待ちから再開したときにも、中断された実行の後にも増えます。同じステップの `attempt` が同じなのに `runAttempt` が
違う実行が 2 回あったら、前の実行は中断されています。たとえばステップが `idempotencyKey` ごとに開始を記録しておけば、
中断された実行の後片付けをしたり、中断が多すぎたら諦めたりできます。

```ts
await ctx.step('import', async ({ attempt, runAttempt, idempotencyKey }) => {
  const earlier = await startedExecutions(idempotencyKey); // 例: 自前のテーブルに記録した開始
  if (earlier.some((e) => e.attempt === attempt && e.runAttempt < runAttempt)) {
    await cleanUpPartialImport(idempotencyKey); // 同じ試行が前に中断されている
  }
  await recordStart(idempotencyKey, { attempt, runAttempt });
  // ...
});
```

ワークフローのコードが `ctx` の操作以外(`ctx.step` の外の `fetch` や、解決しない Promise)を待っていると、
run は進みも suspend もせず、リースとワーカーのスロットを持ったままになります(止まるのは run の `timeout` のときだけ)。
その状態が 60 秒続くと、実行ごとに 1 回だけ警告をログに出します(run は中断しません)。I/O は `ctx.step` の中で行い、
待つときは `ctx.sleep` / `ctx.waitForSignal` を使ってください。

## リトライ

ステップが例外を投げると、リトライポリシーに従って再試行されます。既定値:

```ts
{ maxAttempts: 3, initialInterval: '1s', backoffCoefficient: 2, maxInterval: '5m' }
```

`n` 回目の失敗後の待ち時間は `min(initialInterval * backoffCoefficient^(n-1), maxInterval)` に ±10% のジッターを加えたものです。
ただしサーバーは 1 秒より短い待ち時間を 1 秒に引き上げます(サーバーの `--min-retry-delay`)。
リトライは **durable** です。ステップはサーバー上で `retrying` になり、run は suspend され、待ち時間が過ぎると再開されます
(何時間のバックオフでもワーカーのリソースを消費しません)。

ポリシーは `defaults ← defineWorkflow({ retry }) ← ctx.step(key, { retry })` の順にフィールド単位でマージされます。

```ts
import { NonRetryableError } from 'chibitempo';

await ctx.step('charge', { retry: { maxAttempts: 10, nonRetryableErrors: ['ValidationError'] } }, async () => {
  if (!validCard) throw new NonRetryableError('card rejected', { data: { reason: 'expired' } }); // 即失敗
  return chargeCard();
});
```

- `maxAttempts: Infinity` と 1 秒未満の `initialInterval` の組み合わせは避けてください。失敗し続けるステップが
  run の続く限り毎秒何度もリトライし、サーバーの書き込みとディスクを他のワークフローと奪い合います。`defineWorkflow` の
  `retry` がそうなっていれば定義時にプロセス警告(`ChibitempoWarning`、コード `CHIBITEMPO_RETRY_STORM`)を出し、
  `ctx.step` の `retry` オプションなら、ワークフローとステップキーごとに 1 回だけ警告をログに出します。
- `NonRetryableError` を投げるか、`error.name` が `nonRetryableErrors` に含まれる場合は即座に失敗します。
- ステップの戻り値が大きすぎてサーバーに拒否された場合(`413 payload_too_large`: リクエストボディの上限 `--max-body-bytes`、
  または run のステップ履歴の上限 `--max-history-bytes` を超える)も、リトライしても同じ結果になるので即座に失敗します。
  ワークフローには `info.name` が `'StepOutputTooLargeError'` の `StepFailedError` が投げられます。
  大きなデータはストレージに置き、ステップからはその参照(キーなど)を返してください。
- 戻り値が JSON にできない場合(`SerializationError`)もリトライせずに失敗します。
- 試行回数を使い切ると、ワークフローには `StepFailedError` が投げられます。catch して補償処理を書くこともできます。
  catch しなければ run が失敗し、`client.runs.retry(runId)` / `handle.retry()` で**失敗したステップから**再開できます
  (完了済みのステップはそのまま)。バグを直したワーカーをデプロイしてから retry する、という運用ができます。

ワーカー内の API 呼び出し(ポーリング、heartbeat、スケジュールの登録と `pruneSchedules` による削除、
run 実行中の呼び出し: ステップの記録、sleep / シグナル待ち / 子 run の開始、suspend、run の完了・失敗)と `handle.result()` は、
一時的な失敗(応答なし・タイムアウト、408、429、5xx)を指数バックオフで自動的にリトライします。サーバーが
`Retry-After` を返したら(`503 unavailable`、ディスクの空きが少ないときの `507 insufficient_storage` など)、少なくともその時間
(最大 60 秒)待ちます。
`Client` のその他のメソッド(`client.start()`、`client.runs.*`、`client.schedules.*`、`client.workers()`、`client.stats()`)は
基本的にリトライせず、`ConnectionError` / `ApiError` を投げます。ただし、送り直しても安全な呼び出しは、サーバーが
「処理しなかった」と答えた場合(503 / 507)に限り、しばらくリトライします([Client API](#client-api) を参照)。

## シグナル

```ts
import { SignalTimeoutError } from 'chibitempo';

const approval = defineWorkflow({
  name: 'approval',
  async run(ctx, input: { amount: number }) {
    try {
      const decision = await ctx.waitForSignal<{ approved: boolean }>('decision', { timeout: '1d' });
      return decision.approved ? 'approved' : 'rejected';
    } catch (err) {
      if (err instanceof SignalTimeoutError) return 'expired'; // 1 日以内に届かなかった
      throw err;
    }
  },
});

// 別のプロセスから
await client.runs.signal(runId, 'decision', { approved: true });
// あるいは
await client.getHandle(runId).signal('decision', { approved: true }, { idempotencyKey: 'mail-click-123' });
```

- `timeout` を過ぎると `SignalTimeoutError`(`signalName`, `stepKey`, `timeoutMs`)が投げられます。
  タイムアウトも記録されるので、リプレイでも同じように投げられます。ペイロード無しで送られたシグナル
  (`handle.signal('go')`)は `null` を返すので、タイムアウトと区別できます。
- ワークフローが待ち始める前に届いたシグナルはバッファされ、`waitForSignal` の時点で即座に消費されます。
- 待っている間 run は suspend され、シグナルが届くとすぐに再開されます。
- ステップキーの既定値は `signal:<name>` です。同じ名前を複数回待つと `signal:<name>#2` ... になります。
- `idempotencyKey` を付けると同じシグナルの二重送信を防げます。同じキーで送り直すと何も届けずに最初の送信結果
  (`duplicate: true`)が返ります。そのシグナルで run が終わった後でも同じなので、応答が失われた送信は安全にリトライできます。
  キーは 1 つのシグナルを表します。同じ名前ならペイロードが違っても重複扱いで最初のペイロードが有効なままですが、
  別の名前のシグナルに同じキーを使うと `ApiError`(409 `idempotency_conflict`)になります。

## スケジュール (cron)

ワークフローにスケジュールを宣言すると、ワーカー起動時にサーバーへ upsert されます。
定義が変わらない限り次回発火時刻は維持されるので、ワーカーを何度再起動しても発火が重複したり飛んだりしません。
ワークフローが入力を必須とする場合、スケジュールの `input` も必須です(型エラーになります)。
スケジュールの定義(不正な `id` や Duration など)は `defineWorkflow` の時点で検証されます。

```ts
const nightly = defineWorkflow({
  name: 'nightly-backup',
  schedules: [
    {
      id: 'nightly-backup',
      cron: '0 3 * * *',           // 5 フィールド、秒付き 6 フィールド、@daily などのマクロ
      timezone: 'Asia/Tokyo',       // 既定 UTC
      input: { full: true },
      overlapPolicy: 'skip',        // 前回の run が終わっていなければスキップ(既定)。'allow' で並行実行
      catchupWindow: '6h',          // サーバー停止中に逃した発火を起動時に 1 回だけ実行する猶予(既定 24h)
    },
  ],
  async run(ctx, input: { full: boolean }) { /* ... */ },
});
```

クライアントからも操作できます: `client.schedules.upsert(id, { workflow, cron, ... })`, `get`, `list`, `pause`, `resume`,
`trigger`(今すぐ 1 回実行)、`delete`。

**スケジュールの削除・リネーム。** コードからスケジュールを消したり `id` を変えたりしても、サーバー上の古いスケジュールは
**削除されずに発火し続けます**。`client.schedules.delete(id)` で削除するか、ワーカーを `pruneSchedules: true` で起動してください。
`pruneSchedules` を有効にすると、ワーカーは起動時に「自分が担当するワークフロー・キューのスケジュールのうち、コードで宣言されていないもの」
を削除します(クライアントから同じワークフローに作ったスケジュールも削除されるので、スケジュールをすべてコードで宣言する場合にだけ使ってください)。

## 子ワークフロー

```ts
import { ChildRunFailedError } from 'chibitempo';

const parent = defineWorkflow({
  name: 'parent',
  async run(ctx, input: { ids: string[] }) {
    // 並列に起動して待つ
    const results = await Promise.all(input.ids.map((id) => ctx.invoke(`resize:${id}`, resizeImage, { id })));
    try {
      await ctx.invoke('notify', notify, { count: results.length }, { timeout: '10m' });
    } catch (err) {
      if (err instanceof ChildRunFailedError) ctx.log.warn('notify failed', { child: err.childRunId });
      else throw err;
    }
    return results;
  },
});
```

- 子 run の出力が `invoke` の戻り値になり、型は子ワークフローの定義から推論されます。
- 子が失敗・キャンセルされると `ChildRunFailedError`(`childRunId`, `childError`, `cancelled`)が投げられます。
- 親が終了・キャンセルされると、実行中の子 run はキャンセルされます。
- ワークフロー名の文字列でも起動できます: `ctx.invoke<Out>('key', 'workflow-name', input)`。

## キャンセル

```ts
await client.runs.cancel(runId, 'no longer needed'); // または handle.cancel(reason)
```

run(と子孫の run)は即座に `cancelled` になります。実行中のワーカーは次の heartbeat(`leaseMs / 3` ごと)か
API 呼び出しでそれを知り、`ctx.signal` とステップの `signal` を abort して実行を静かに破棄します。
`handle.result()` は `RunCancelledError` を投げます。キャンセルされた run も `retry()` で再開できます。

## Worker と graceful shutdown

```ts
const worker = new Worker({
  client,
  workflows: [a, b],
  queue: 'default',          // ワークフローの queue 宣言から推論。1 つの Worker は 1 つのキューを担当(下記)
  concurrency: 10,           // 同時に実行する run の最大数
  leaseMs: 30_000,           // リース期間。heartbeat は leaseMs / 3 ごと。サーバーの --lease-timeout ではなくこの値が使われる
  pollWaitMs: 30_000,        // ロングポーリングの待ち時間
  shutdownGraceMs: 30_000,   // 停止時に実行中の run を待つ時間
  stepStopTimeoutMs: 15_000, // 中断したステップ関数が戻るのを待つ上限(下記)
  workerId: 'host-a:1',      // 既定は <hostname>:<pid>:<random>。Worker ごとに一意にすること(下記)
  logger,                    // 既定はコンソール
  handleSignals: true,       // SIGINT / SIGTERM / SIGHUP を処理する
  pruneSchedules: false,     // true: 宣言されていないスケジュールを起動時に削除する
  heartbeatThread: true,     // heartbeat を専用スレッドから送る(false: 従来どおり event loop から)
  maxEventLoopBlockMs: 300_000, // event loop がこれより長く止まったら、専用スレッドもリースの延長をやめる
});
await worker.run();
```

- **キューはワークフロー側で宣言してください**(`defineWorkflow({ queue: 'emails' })`)。`client.start()` と
  `ctx.invoke()` は、ワークフローが宣言したキュー(無ければ `default`)に run を入れます。Worker の `queue`
  オプションだけで `'emails'` を指定し、ワークフローが queue を宣言していないと、`client.start(wf)` の run は
  `default` に入り、そのワーカーには届かずに `pending` のままになります(スケジュールだけは Worker のキューで
  登録されます)。この組み合わせでは起動時に警告をログに出します。
- ポーリングは空きスロット数だけタスクを要求します。`defineWorkflow({ concurrency })` を指定すると
  ワークフロー単位の同時実行数も制限されます(1 台のマシン上のワーカー 1 つあたり)。
  ロングポーリング中に制限の空いたワークフローがあれば、実行中のポーリングを中断せずに
  追加のポーリングを送ります(サーバーが既にリースした run を取りこぼさないため)。
- 2 つ以上のワークフローを登録していて、どれにも `concurrency` がない場合は、起動時に 1 回だけ警告を出します。
  サーバーは既定で実行中の run が少ないワークフローから配るので、1 つのワークフローが大量に溜まっても(一括起動や
  バックフィル)、他のワークフローの run は後回しにされません。ただし、1 つのワークフローの長くかかる run が Worker の
  スロット(`concurrency`)をすべて埋めると、他のワークフローの run はスロットが空くまで待たされます。古い順に配るサーバー
  (`--dispatch-order fifo` や、公平な配布より古いバージョン)では、溜まった分が捌けるまで待たされます。
  溜まりうるワークフローや長くかかるワークフローに `concurrency` を付けるか、キューと Worker を分けてください。
- ワークフローに `timeout` があると、ポーリングでその値(`default_timeout_ms`)をサーバーに伝えます。CLI やダッシュボード、
  生の API から timeout なしで起動された run にも、リースされた時点で定義の timeout が適用され、ハングした run が
  スロットを占有し続けることがありません。このフィールドを知らない古いサーバーが 400 を返した場合は、フィールドを外して
  送り直し、以後は送りません(その場合、timeout が効くのは `client.start` / `ctx.invoke` / 宣言したスケジュールで
  起動した run だけです)。
- 実行中のすべての run のリースを 1 本の heartbeat でまとめて延長します。リースを失った run は abort されます。
  heartbeat のタイムアウトはリースの残り時間に収まるように決まり、失敗したらすぐにバックオフ付きで再送するので、
  1 回の応答の遅れでリースを失うことはありません。
- **heartbeat は専用スレッドから送ります**(`heartbeatThread`、既定 `true`)。`node:worker_threads` のスレッドが自分の
  接続(`Client` の URL・トークン・ヘッダーを使う)で heartbeat を送るので、あるステップが同期処理で event loop を塞いでも
  (重い計算、巨大な `JSON.parse` など)、同じ Worker の他の run のリースは切れません。以前は、塞いでいる間に無関係な run の
  リースが切れて別のワーカーでステップが二重に実行され、塞ぐ時間がリースより長いと同じ run が何度も再実行され続けました。
  ただし、塞いでいる間は同じ Worker のすべての run が止まるので、CPU を使う処理は `worker_threads` や子プロセスで行うか、
  別の Worker プロセスに分けてください。event loop が `leaseMs / 3` を超えて止まると、そのとき実行中だったワークフロー名を
  付けて警告をログに出します(1 分に 1 回まで)。警告には、その間にスレッドがリースを延長できたかどうかも書かれます。
  プロセス全体が止まっていた場合(`SIGSTOP`、VM の一時停止、スワップ、CPU 不足)はスレッドも動けないので、
  「スレッドも止まっていた(リースを失った可能性がある)」という警告になります。スレッドは Worker ごとに 1 本で、
  メモリ(RSS)が約 15 MB 増えます。
- 本当に固まったプロセスの run がいつまでも他のワーカーに渡らない、ということがないように、event loop が
  `maxEventLoopBlockMs`(既定 5 分)を超えて止まっていると、スレッドはリースの延長をやめてエラーをログに出します。
  このエラー(と、event loop が動き出したときの警告)は、止まっている event loop を待たずにスレッドが stderr に直接書きます
  (`Worker` の `logger` が `createConsoleLogger` のものならその形式で 1 回だけ、それ以外のロガーならテキスト形式で書いたうえで、
  event loop が動き出してからロガーにも渡します)。
  リースが切れた run は別のワーカーが引き継ぎます(event loop が動き出すとスレッドは延長を再開しますが、その間に
  切れたリースは失われています)。
- `heartbeatThread: false` のとき、`Client` に独自の `fetch` を渡したとき、Node.js 以外のランタイム、スレッドを起動できない
  ときは(スレッドが異常終了したときもその時点から)、従来どおり event loop から heartbeat を送ります。この場合、
  ステップの中の同期処理(`execSync`、巨大な `JSON.parse`、zlib の `*Sync`)が event loop を約 2/3·`leaseMs`(既定で 20 秒)以上
  止めると、その Worker のすべての run がリースを失い、実行中のステップは最初からやり直しになります(別のワーカーがいれば、
  止まっていた側の実行と並走することもあります)。外部コマンドは `chibitempo/shell` の `runShellCommand` で起動してください。
- `leaseMs` を短くすると落ちたワーカーからの引き継ぎは速くなります(最後の heartbeat から 2/3〜1×`leaseMs`)が、
  スワップやネットワークの一時的な詰まり(スレッドを使わない場合は GC も)で誤ってリースを失いやすくなります。
- ステップを始める前に、最後にサーバーが確認したリースの期限が過ぎていないか(または 1 秒以内に迫っていないか)を
  確かめます。過ぎていたら、その run だけの heartbeat でリースを確認してから始め、サーバーがもうリースを認めなければ
  (プロセスの凍結や event loop の停止の間に run が別のワーカーに渡った)ステップを始めずに実行を破棄します。
  ポーリングの応答を処理した時点でリースの期限が過ぎているタスク(凍結していた間にソケットに溜まっていた応答など)も
  同じように確認し、サーバーがまだこのワーカーにリースしていれば実行し、そうでなければ警告を出して捨てます。
- サーバーのディスクの空きが少なく、スケジュールの登録が `507 insufficient_storage` で拒否された場合は、警告を出して
  ポーリング(run の実行)を先に始め、スケジュールはバックグラウンドで登録し直します。
- **graceful shutdown**: `SIGINT` / `SIGTERM` / `SIGHUP`(端末や tmux のセッションを閉じると送られる。または `worker.shutdown()`)でポーリングを止め、
  実行中の run を最大 `shutdownGraceMs` 待ちます。この間、run は**新しいステップを開始しません**。実行中のステップは
  最後まで実行されて記録され、次のステップの手前で run はサーバーに返却されます(次のワーカーがそのステップから始めます)。
  猶予が過ぎても残った run は `AbortSignal`(理由 `WorkerShutdownError`)で中断され、サーバーに返却(release)されるので、
  別のワーカーが最後のチェックポイントからすぐに再開します。シグナルをもう一度送ると猶予を待たずに中断します。
- 中断(キャンセル、リースの喪失、停止)されたステップ関数が実際に戻るまで、run はワーカーのスロット(ワークフローの
  `concurrency` の枠も)を使い続け、停止時の返却もその後になります(その間もリースは延長されます)。同じステップの
  新しい試行が、止めている最中の古い試行と同時に動かないようにするためです。待つのは最大 `stepStopTimeoutMs`
  (既定 15 秒。`chibitempo/shell` のワークフローは自動的に `killGracePeriod` + 3 秒以上になります)なので、
  ステップ関数は `signal` を尊重し、それより早く戻るようにしてください。`signal` を無視してそれより長く動くステップ関数は、
  run が返却された後もプロセスの中で動き続け、別のワーカーが始めた同じステップの次の試行と並走しえます。
  停止した時点でそういうステップ関数が残っていると、Worker はエラーをログに出し、シグナル(`handleSignals`)で停止した
  ときは `run()` が戻った 1 秒後にプロセスを終了します(終了コード 1。`process.exitCode` が設定されていればその値)。
  `worker.shutdown()` で止めたときは終了しないので、ログを見てプロセスを終了してください。最後にポーリングを中断したうえでサーバーに登録解除
  (`deregisterWorker`)を送るので、中断したポーリングにサーバーがリースしていた run(応答が届かなかったもの)も
  リース期限を待たずにすぐ別のワーカーへ渡ります(登録解除に失敗しても停止は妨げません)。
  登録解除はその `workerId` にリースされているすべての run を返却するので、`workerId` は `Worker` インスタンスごとに
  一意にしてください。1 つのプロセスでキューごとに複数の `Worker` を動かす場合も同じ id を共有してはいけません
  (一方の停止がもう一方の実行中の run を返却し、ステップが二重に実行されます)。既定値は一意です。
  同じプロセスで同じサーバーに対して同じ id の `Worker` が動いている間は、`run()` が `RangeError` で失敗します。
- 1 つの run の失敗(例外、シリアライズできない値、同期的な throw、await する前に失敗したステップなど)でプロセスが落ちることはありません。

## シェルジョブ (chibitempo-shell)

シェルスクリプトで書かれたジョブは、TypeScript を書かずにそのまま durable にできます。
パッケージに含まれる `chibitempo-shell` コマンドが JSON のジョブ定義を読み込んでワーカーとして動き、
各コマンドを 1 つの durable なステップとして実行します。

- 完了したコマンドは記録され、ワーカーのクラッシュ・再起動・デプロイの後は**中断したステップから**再開します(完了済みのコマンドは再実行しません)
- 失敗したコマンド(終了コードが 0 以外、シグナルで終了、タイムアウト)は指数バックオフで自動リトライ
- cron スケジュール、ダッシュボードからのキャンセル・リトライ・履歴の確認、ステップごとのタイムアウト
- ランタイム依存ゼロ。設定は JSON(YAML パーサーは不要)

### クイックスタート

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
chibitempo-shell validate --config jobs.json        # ファイルを検証するだけ
chibitempo-shell --config jobs.json                 # ワーカーとして常駐(スケジュールも登録される)

# 別の端末・cron・CI から今すぐ 1 回実行し、終わるまで待つ(終了コードが結果を表す)
chibitempo-shell start nightly-backup --config jobs.json --wait
```

より実践的な例(バックアップ・一時ファイルの掃除・ヘルスチェック)は [`examples/jobs.json`](https://github.com/upamune/chibitempo/blob/HEAD/sdk/typescript/examples/jobs.json)、
systemd で動かすユニットはリポジトリの `deploy/systemd/chibitempo-shell.service` にあります(手順は [シェルジョブ](https://github.com/upamune/chibitempo/blob/HEAD/docs/shell-jobs.md#systemd-で常駐させる))。

### ジョブ定義ファイル

トップレベルは `{ "env"?: {...}, "jobs": [...] }` です。`env` はすべてのジョブの環境変数になります(ジョブ側の `env` が優先)。

| ジョブのフィールド | 説明 |
|---|---|
| `name` | ワークフロー名(必須、サーバー全体で一意) |
| `description` | 説明(任意) |
| `queue` | キュー(既定 `default`)。キューごとに 1 つのワーカーが動く |
| `concurrency` | このジョブを同時に実行する run の最大数(ワーカーごと)。同じキューにジョブが 2 つ以上あるとき、指定の無いジョブは `--concurrency` − 1(最低 1)になります。1 つのジョブに溜まった run が枠を埋めて、他のジョブの run を待たせないようにするためです(起動時にログに出ます) |
| `timeout` | run 全体のタイムアウト(`"4h"` など)。ジョブにもステップにも無いと、止まったコマンドが run とワーカーの枠をキャンセルされるまで占有し続けるので、起動時に警告します |
| `retry` | ステップの既定リトライポリシー `{ maxAttempts, initialInterval, backoffCoefficient, maxInterval, nonRetryableErrors }` |
| `env` | 全ステップの環境変数 |
| `inputEnv` | run の入力(`start -e` や `--input`)で上書きしてよい環境変数。名前のリスト、または名前と値の正規表現のオブジェクト(`{ "KEEP": "[0-9]{1,3}" }`。値全体が一致する必要があり、`""` は任意の値)。既定は空(下記「セキュリティ」) |
| `cwd` | 作業ディレクトリ。相対パスは定義ファイルのディレクトリ基準(既定はワーカーのカレントディレクトリ) |
| `killGracePeriod` | 停止時に SIGTERM を送ってから SIGKILL するまでの猶予(既定 `"10s"`) |
| `outputTailBytes` | 各ステップの結果に記録する stdout / stderr それぞれの末尾のバイト数(既定 4096、0〜1048576) |
| `logOutput` | コマンドの出力の行をワーカーのログに流すか: `true`(既定、すべて)、`"stderr"`(stderr だけ)、`false`(流さない)。流す行数には上限があります(下記「コマンドの実行のされ方」)。記録される出力の末尾はこの設定によらず同じです |
| `schedules` | cron スケジュールの配列 `{ id?, cron, timezone?, overlapPolicy?, catchupWindow?, timeout?, paused?, env? }`。`id` の既定はジョブ名(複数あるときは `<name>:1`, `<name>:2`, ...)。`env` はそのスケジュールが起動する run の入力になる |
| `steps` | ステップの配列(必須、1 つ以上) |

| ステップのフィールド | 説明 |
|---|---|
| `name` | ステップ名 = durable なステップキー(ジョブ内で一意) |
| `run` | 文字列なら `/bin/sh -c` で実行。配列なら `["prog", "arg1", ...]` をシェルを通さずに実行 |
| `cwd` / `env` | このステップだけの作業ディレクトリ・環境変数 |
| `timeout` | 1 回の試行の上限。超えるとプロセスグループに SIGTERM(猶予後 SIGKILL)を送り、リトライ対象の失敗になる |
| `retry` | このステップのリトライポリシー(ジョブの `retry` と既定値にフィールド単位で上書き) |
| `continueOnError` | `true` なら、リトライを使い切って失敗しても run を失敗させずに次のステップへ進む |
| `outputTailBytes` / `logOutput` | このステップだけの値(ジョブの値より優先) |

未知のフィールドはエラーになります(`//` で始まるキーはコメントとして無視)。エラーメッセージには
`jobs.json: jobs[1].steps[0].run: expected a command string ...` のようにフィールドのパスが含まれます。

**ジョブ定義の変更について。** 実行中の run は再開時に新しい定義で続きを実行します。完了済みのステップは
名前で判定されるので、名前を変えずにコマンドだけ変えても完了済みの run では再実行されません。

### コマンドの実行のされ方

- コマンドは独立したプロセスグループ(新しいセッション)で起動され、stdin は `/dev/null` です。
  Linux では `oom_score_adj` を 500 に上げて起動するので、メモリが足りなくなるとカーネルはワーカーではなくコマンドを止めます
  (ワーカーが止められると、同じワーカーの他の run もリースを失うため)。
- stdout / stderr は 1 行ずつワーカーのログに出力されます(`step` と `stream` フィールド付き。`logOutput` で stderr だけ・出さないも選べます)。
  `tar -v` や `rsync -av` のように大量の行を書くコマンドでワーカーのメモリが溢れたり、journald のレート制限で他のジョブのログまで
  消えたりしないよう、ログに流す行数には上限があります: ステップごとに毎秒 100 行(一度に 1,000 行まで)、ワーカー全体で毎秒 250 行
  (一度に 2,000 行まで。journald の既定の上限である 30 秒あたり 10,000 件を下回る)で、ワーカーの stdout に書き出し待ちが 1 MiB を超えている間は
  流しません。超えた行は捨て、5 秒ごと(とコマンドの終了時)に `1234 lines suppressed (stdout)` のように捨てた行数を 1 行で出します。
  結果として記録される出力の末尾(下記)は、この上限にも `logOutput` にも影響されません。
- ステップの結果として `{ exitCode, durationMs, stdoutTail, stderrTail }` が記録されます(各出力の末尾 `outputTailBytes`、既定 4 KiB。UTF-8 の文字境界で切り詰め)。
  ダッシュボードや `client.runs.steps(runId)` で確認できます。
- 終了コードが 0 以外・シグナルでの終了・タイムアウトは `ShellCommandFailed` エラーになり、リトライポリシーに従って再試行されます。
  エラーの `data` に `exitCode`、`signal`、`timedOut`、`stdoutTail`、`stderrTail` が入ります。
- コマンドが終了した時点で、そのプロセスグループに残っているプロセス(`&` でバックグラウンドに回したものなど)は SIGKILL されます。
  また、コマンドの終了から 2 秒後に stdout / stderr のパイプを閉じるので、それを持ったまま残ったプロセスは次の書き込みで
  SIGPIPE により終了します。ステップより長生きするプロセスは、できれば専用の systemd ユニットなどサービスマネージャーから
  起動してください。どうしてもステップから切り離す場合は、次のように前景の `setsid -f -w` で新しいセッションのシェルを起動し、
  そのシェルからバックグラウンドで起動して、3 つの標準入出力をすべてリダイレクトしてください。

  ```sh
  setsid -f -w sh -c 'cmd </dev/null >/dev/null 2>&1 &' </dev/null >/dev/null 2>&1
  ```

  `-w` を付けると、`setsid` は新しいセッションのシェルが `cmd` を起動して終わるまで待つので、ステップのコマンドが終わる時点で
  `cmd` は確実にグループの外にいます。`-w` の無い `setsid -f cmd` はフォークした直後に戻り、`setsid cmd &` はすぐに次へ進むので、
  子が新しいセッションに移る前にステップのコマンドが終了し、グループごと SIGKILL されることがあります(負荷の高いマシンでは
  100 回中 9〜47 回)。同梱の systemd ユニットでは、そうしたプロセスもユニットの cgroup に属するので、ユニットの停止・再起動で止まります。
- run のキャンセル、リースの喪失、ワーカーの停止ではプロセスグループ全体に SIGTERM を送り、`killGracePeriod` 後に SIGKILL します。
  この中断は失敗した試行としては数えられず、run は別のワーカー(再起動後のワーカー)で中断したステップから再開します。
  run が返却されるのはコマンドが終了した後なので、止めたコマンドとそのステップの次の試行が同時に動くことはありません
  (例外は、ワーカーがリースより長く止まったときと、次の項目の見張りが止められないプロセスが残ったとき。
  [並走させたくないステップ](https://github.com/upamune/chibitempo/blob/HEAD/docs/shell-jobs.md#並走させたくないステップ))。
- ワーカー自身が `kill -9` や OOM killer で突然死んだ場合も、コマンドは残りません。コマンドのプロセスグループには小さな見張り
  (`ps` では `/bin/sh -c ... chibitempo-guard`)がいて、ワーカーとの間のパイプが閉じたことに気づくと、グループ全体に SIGTERM を、
  `killGracePeriod` 後に SIGKILL を送ります(コマンドは見張りのシェルを置き換えて `exec` されるので、PID・終了コード・シグナルの扱いは
  見張りが無い場合と同じです)。run はリースが切れた後(既定で 20〜30 秒後)に別のワーカーで再実行されるので、SIGTERM で終わる
  コマンドは再実行と重なりません。SIGTERM を無視するコマンドが再実行と重ならないようにするには、`killGracePeriod` を `--lease` より
  短くしてください。グループから出たプロセス(上の `setsid`)や、`ssh` の先・`docker run` のコンテナのようにワーカーの外で動く処理は
  止まりません。`/bin/sh` が無い環境と、ワーカーがコンテナの PID 1 の場合(そのときはコンテナの終了でコマンドも止まります)は
  見張りを使いません。
- ワーカーの停止中(`--shutdown-grace` の間)は新しいステップを開始しません。実行中のコマンドは最後まで実行され、
  次のステップの手前で run が返却されます。

コマンドには次の環境変数が渡されます(優先度の低い順: ワーカーの環境 → ジョブの `env` → ステップの `env` → run の入力の `env`)。

| 変数 | 内容 |
|---|---|
| `CHIBITEMPO_RUN_ID` | run の ID |
| `CHIBITEMPO_WORKFLOW` | ジョブ(ワークフロー)名 |
| `CHIBITEMPO_STEP_KEY` | ステップキー(ステップ名) |
| `CHIBITEMPO_ATTEMPT` | このステップの試行回数(1 から)。数えるのは結果(失敗)が記録された試行だけで、ワーカーのクラッシュやリースの喪失で中断した試行は数えません |
| `CHIBITEMPO_RUN_ATTEMPT` | この run がワーカーに渡された回数(1 から、`ctx.attempt`)。クラッシュ後の引き継ぎのたびに増えるので、同じステップの再実行に気づけます |
| `CHIBITEMPO_IDEMPOTENCY_KEY` | `<run ID>:<ステップキー>`。リトライや再開をまたいで同じ値 |
| `CHIBITEMPO_SHELL_CONFIG` | ワーカーの定義ファイルの絶対パス(`chibitempo-shell` のワーカーのみ。`start` の `--config` の既定値) |

ステップは **at-least-once** です(コマンドが終わってから結果が記録されるまでの間にワーカーが落ちると、もう一度実行されます)。
`CHIBITEMPO_RUN_ID` / `CHIBITEMPO_IDEMPOTENCY_KEY` を出力ファイル名や外部 API の冪等キーに使い、
2 回実行されても問題ないスクリプトにしてください(例: `[ -s "$out" ] && exit 0` で完成済みの成果物を再利用する。
並走したコピー同士にも効かせるには `flock` と組み合わせます: [並走させたくないステップ](https://github.com/upamune/chibitempo/blob/HEAD/docs/shell-jobs.md#並走させたくないステップ))。
ワーカーを落とすコマンドの再実行を打ち切るには、`CHIBITEMPO_ATTEMPT` ではなく `CHIBITEMPO_RUN_ATTEMPT` を見てください
(例: `[ "$CHIBITEMPO_RUN_ATTEMPT" -le 5 ] || { echo "taken over too often" >&2; exit 1; }`)。
ワーカー自身の `CHIBITEMPO_AUTH_TOKEN` はコマンドには渡されません。代わりに `chibitempo-shell` のワーカーは、接続先とトークンファイル
(`--url` / `--token-file` で指定した場合も)を `CHIBITEMPO_URL` / `CHIBITEMPO_AUTH_TOKEN_FILE` として、定義ファイルの絶対パスを
`CHIBITEMPO_SHELL_CONFIG` としてコマンドに渡します。そのため、ステップから `chibitempo-shell start other-job` を呼ぶと、同じサーバーに、
同じファイルのジョブのキューとタイムアウトで run を開始できます(`chibitempo-shell` が `PATH` に無ければフルパスで。同梱の systemd ユニットでは
`/opt/chibitempo-shell/node_modules/.bin/chibitempo-shell`)。トークンを `--token` で直接渡したワーカーのコマンドは認証できません。

### コマンドラインリファレンス

```text
chibitempo-shell [run] --config <file> [options]   ジョブを実行するワーカー(SIGINT / SIGTERM で graceful shutdown)
chibitempo-shell start <job> [options]             run を 1 つ開始する
chibitempo-shell validate --config <file>          定義ファイルを検証して終了
```

| オプション | 説明 |
|---|---|
| `--url` / `--token` / `--token-file` | 接続先とトークン(既定は `CHIBITEMPO_URL` / `CHIBITEMPO_AUTH_TOKEN` / `CHIBITEMPO_AUTH_TOKEN_FILE`)。`--token` は `ps` から見えるので `--token-file` を推奨 |
| `--concurrency <n>` | 同時に実行する run の数(キューごと、既定 4)。ジョブが 2 つ以上あるキューでは、`concurrency` の無いジョブは 1 つ少ない数まで |
| `--prune-schedules` | このファイルのジョブのスケジュールのうち、ファイルに無くなったものを起動時に削除する |
| `--shutdown-grace <time>` | 停止時(SIGTERM / SIGINT / SIGHUP)に実行中のステップの完了を待つ時間(既定 30s)。この間は新しいステップを始めない。過ぎたらコマンドを止め、終了したら run をサーバーに返却する。2 回目の SIGTERM / SIGINT で猶予を打ち切り、3 回目で残ったコマンドを SIGKILL する |
| `--lease <time>` / `--worker-id <id>` | リース期間(既定 30s)/ ワーカー ID |
| `--log-level` / `--log-format` | `debug` / `info` / `warn` / `error`、`text` / `json`(journald なら `json` が便利) |
| `start`: `--config <file>` | ジョブのキューとタイムアウトをファイルから取り、入力を事前に検証する(既定は `CHIBITEMPO_SHELL_CONFIG`。ワーカーのコマンドの中ではワーカーの定義ファイル) |
| `start`: `--queue <queue>` | run のキュー(既定: 定義ファイルのジョブの `queue`、無ければ `default`)。`default` 以外のキューのジョブは、定義ファイルか `--queue` が無いとどのワーカーにも実行されません(その場合は警告を表示) |
| `start`: `--input <json>` / `-e KEY=VALUE` | run の入力(`{"env":{...}}`)。`-e` は繰り返し指定可 |
| `start`: `--idempotency-key <key>` | 同じキーで 2 回目以降は既存の run を返す(cron からの二重起動防止) |
| `start`: `--wait [--timeout <time>]` | 完了まで待ち、出力(JSON)を stdout に書く |

終了コード: `0` 成功、`1` run が失敗・キャンセルされた(`--wait`)またはワーカーのエラー、`2` 引数や定義ファイルの誤り、
`3` サーバーのエラーまたは接続できない、`124` `--wait --timeout` の時間切れ、`130` `--wait` 中に中断(後の 2 つは run 自体は続きます)。

### セキュリティ

- run を開始できる人(API トークンを持つ人)は、ジョブの入力を自由に決められます。`PATH`、`LD_PRELOAD`、`BASH_ENV`、
  `GIT_SSH_COMMAND` のような環境変数は固定のコマンドにも任意の処理を実行させられるため、入力からの環境変数は
  **ジョブの `inputEnv` に列挙した名前だけ**受け付けます(既定はなし。`true` で無制限)。許可されていない変数を含む run は失敗します。
- 許可した変数の**値**はそのままコマンドに渡ります。`inputEnv` をオブジェクトにして値の正規表現を指定し(例:
  `{ "KEEP": "[1-9][0-9]{0,2}", "SOURCE": "/srv/app/[A-Za-z0-9_-]+" }`。一致しない値の run は失敗します)、
  コマンドの中では必ず `"$KEEP"` のように引用符で囲んでください。`$((KEEP + 1))` のような算術展開には使わないでください
  (`/bin/sh` が bash の環境では値が式として評価され、`KEEP='a[$(コマンド)]'` でコマンドが実行されます)。`eval` や引用符なしの展開も同様です。
- サーバーは `--auth-token` 付きで起動し、ワーカーにはトークンを `--token-file` / `CHIBITEMPO_AUTH_TOKEN_FILE`(systemd の `LoadCredential`)で渡してください。
- ワーカーを `kill -9` した場合、実行中のコマンドは見張りによって止められます(上記「コマンドの実行のされ方」)。グループの外に出たプロセスも
  含めて確実に止めるには systemd で動かしてください。ユニットの停止・再起動時に cgroup ごと止まります(同梱のユニットは `KillMode=mixed`)。

### TypeScript から使う(`chibitempo/shell`)

```ts
import { Client, Worker } from 'chibitempo';
import { defineShellWorkflow } from 'chibitempo/shell';

const backup = defineShellWorkflow({
  name: 'backup',
  retry: { maxAttempts: 5 },
  schedules: [{ id: 'backup-nightly', cron: '0 3 * * *', timezone: 'Asia/Tokyo' }],
  steps: [
    { name: 'dump', run: 'pg_dump mydb > "/srv/backup/mydb-$CHIBITEMPO_RUN_ID.sql"', timeout: '30m' },
    { name: 'upload', run: ['rclone', 'copy', '/srv/backup', 'remote:backup'] },
  ],
});

await new Worker({ client: new Client(), workflows: [backup] }).run();
```

`steps` を省略すると、run ごとに入力でステップを渡すワークフローになります(`client.start(wf, { steps: [...] })`)。
この場合は run を開始できる人がワーカー上で任意のコマンドを実行できるので、信頼できるクライアントだけで使ってください。
自前のワークフローの中でコマンドを実行したい場合は `runShellCommand({ run, cwd, env, timeoutMs, signal, onOutput })` を
`ctx.step` の中で呼べます(プロセスグループの停止、見張り、`oom_score_adj`(`oomScoreAdj` で変更、`null` で継承のまま)、出力の末尾の記録、
`ShellCommandFailed` は同じです)。ステップから子プロセスを起動するときは、`child_process` を直接使うよりこちらを使ってください。
`spawn` の `signal` による中止は直接の子に SIGTERM を送るだけで、ワーカーが SIGKILL されると子は再実行と並んで動き続けます。
`env` を省略した場合も、ワーカーの `CHIBITEMPO_AUTH_TOKEN` はコマンドに渡されません(必要なら `env` で明示的に渡してください)。

## Client API

```ts
const client = new Client({ baseUrl, token, fetch, headers, requestTimeout, retryUnavailableFor });
// Node.js では fetch を渡さない限り node:http(keep-alive、1 Client あたり最大 128 接続)で通信します。
// 組み込みの fetch より CPU とメモリの消費がずっと少なく、ワーカーの負荷の大半を占めていたためです。

const handle = await client.start(workflowOrName, input, {
  queue, idempotencyKey, startAt, delay, timeout, metadata,
});
handle.id; handle.created;        // created: idempotencyKey で既存 run が返った場合は false
await handle.result({ timeout, signal }); // 完了を待つ(サーバー再起動にも耐える。下記)
await handle.describe();          // 現在の状態 (Run)
await handle.cancel(reason);
await handle.retry();
await handle.signal(name, payload, { idempotencyKey });
client.getHandle<Out>(runId);

await client.runs.get(runId);
await client.runs.summary(runId);              // input / output を含まない軽い取得(状態のポーリング向け)
await client.runs.list({ status, workflow, queue, scheduleId, parentRunId, limit, cursor });
for await (const run of client.runs.iterate({ status: 'failed' })) { /* 全ページを遅延取得 */ }
await client.runs.list({ status: ['pending', 'running', 'suspended'] }); // status は配列でも指定可(この例は未完了の run)
await client.runs.cancel(runId, reason);
await client.runs.retry(runId);
await client.runs.signal(runId, name, payload);
await client.runs.wait(runId, { timeout: '30s' }); // 1 回だけロングポーリング
await client.runs.steps(runId);                // 作成順のすべてのステップ
await client.runs.steps(runId, { afterSeq: 5 }); // seq が 5 より大きい(後で確定した)ステップだけを seq 順に
await client.runs.steps(runId, { status: ['waiting', 'retrying'] }); // 未確定のステップだけ(run が何を待っているか)
await client.runs.events(runId, { after, limit });
await client.runs.delete(runId);

await client.schedules.upsert(id, options);  // get / list / delete / pause / resume / trigger
await client.schedules.pause(id, { reason: 'ディスク移行中' }); // 理由は再開まで Schedule.paused_reason に残る
await client.workers();
await client.stats();
client.api;                                  // 生成された低レベル SDK (ChibitempoApi)
```

レスポンスの型(`Run`, `Step`, `Schedule`, `ErrorInfo` など)は OpenAPI から生成されたもので、
フィールド名はサーバーの JSON と同じ snake_case です。

- **`handle.result()` の待ち合わせ:** 同じ `Client` で同時に待っている `result()` はすべて、数本の
  `POST /v1/runs/wait` ロングポーリング(1 本あたり最大 1000 run)を共有します。数千の run を同時に待っても
  接続数は数本で済み、サーバーの `--max-connections` を食いつぶしてワーカーを待たせることがありません。
  タイムアウトや `signal` で 1 つの待ちをやめても、他の待ちには影響しません。
- **リトライ:** `handle.result()` 以外のメソッドはリクエストを 1 回だけ送り、失敗すると `ConnectionError`(応答なし、または応答の途中で切断。
  サーバーの再起動中など)か `ApiError` を投げます。必要なら呼び出し側でリトライしてください。`client.start()` をリトライするときは
  `idempotencyKey` を付けてください(応答だけが失われた場合に run が二重に作られません)。
  例外として、送り直しても安全な呼び出し(読み取り、`runs.cancel` / `runs.delete`、`trigger` 以外のスケジュール操作、
  `idempotencyKey` 付きの `start` / `signal`)は、サーバーが処理せずに `503 unavailable`(停止中・混雑)や
  `507 insufficient_storage`(ディスクの空きが少ない)を返した場合、バックオフとサーバーの `Retry-After` の長い方だけ待って
  送り直します。合計で `retryUnavailableFor`(既定 `"30s"`、`0` でリトライしない)を過ぎたら `ApiError` を投げます。
  `idempotencyKey` のない `start` / `signal` は二重に実行されるおそれがあるので、503 / 507 でもそのまま投げます。
- **`idempotencyKey` のスコープ:** キーはワークフローをまたいでサーバー全体で一意です。同じキーで別のワークフローを
  `start()` すると `IdempotencyConflictError` になるので、`'send-report:u-123'` のようにワークフロー名を含めてください。
  同じワークフローなら既存の run が返り(`created === false`)、2 回目の `input` やオプションは無視されます。

生成された低レベル SDK は `chibitempo/api` からも使えます。

```ts
import { ChibitempoApi, createClient, createConfig } from 'chibitempo/api';

const api = new ChibitempoApi({
  client: createClient(createConfig({ baseUrl: 'http://127.0.0.1:7777', auth: process.env.CHIBITEMPO_AUTH_TOKEN })),
});
const { data, error } = await api.getStats(); // HTTP エラーでも throw せず { data, error, response } を返す
```

## エラー型

すべて `ChibitempoError` を継承しています(`error.name` はクラス名)。

| クラス | いつ | 主なフィールド |
|---|---|---|
| `ApiError` | サーバーがエラーステータスを返した(`507` は `code` が `insufficient_storage`: サーバーのディスクの空きが少なく、新しい run・シグナル・スケジュールを受け付けない) | `status`, `code` (`not_found`, `invalid_state`, ...), `problem`, `retryAfterMs`(`Retry-After` があれば) |
| `ConnectionError` | 完全なレスポンスが得られない(接続失敗、タイムアウト、成功レスポンスの本文を読んでいる途中で接続が切れた。最後の場合サーバーは処理済みのことがある) | `cause` |
| `StepFailedError` | ステップが最終的に失敗した(ワークフロー内で投げられる) | `stepKey`, `attempts`, `info` (最後のエラー) |
| `StepOutputTooLargeError` | ステップの戻り値がサーバーに大きすぎるとして拒否された(413)。リトライせずにステップを失敗させ、ワークフローには `info.name` がこの名前の `StepFailedError` として届く | `stepKey`, `data.detail` |
| `ChildRunFailedError` | 子 run が失敗 / キャンセルされた(`StepFailedError` のサブクラス) | `childRunId`, `childError`, `cancelled` |
| `RunFailedError` | `handle.result()`: run が失敗した(サーバーが失敗させた `RunTimedOut` と、ワーカーが続けて落ちた `LeaseExpiredRepeatedly` を含む) | `runId`, `info` |
| `RunCancelledError` | `handle.result()`: run がキャンセルされた | `runId`, `info` |
| `WaitTimeoutError` | `handle.result({ timeout })` が時間切れ | `runId`, `timeoutMs` |
| `NonRetryableError` | ステップ内で投げるとリトライせず即失敗 | `data` |
| `StepTimeoutError` | ステップの試行が `timeout` を超えた | `stepKey`, `timeoutMs` |
| `SignalTimeoutError` | `ctx.waitForSignal(name, { timeout })` がタイムアウトした(ワークフロー内で投げられる) | `signalName`, `stepKey`, `timeoutMs` |
| `IdempotencyConflictError` | `client.start()`: `idempotencyKey` が別のワークフローの run で使われている(サーバーの `409 idempotency_conflict`) | `idempotencyKey`, `workflow`, `existingRunId`, `existingWorkflow` |
| `NonDeterminismError` | キーが別の種類のステップで再利用された(サーバーの `409 step_conflict`)。run は失敗する | `stepKey` |
| `LeaseLostError` | リースを失った(キャンセル、タイムアウト、期限切れ)。`AbortSignal` の理由として使われる | `runId`, `runStatus` |
| `WorkerShutdownError` | ワーカー停止で中断された。`AbortSignal` の理由として使われる | |
| `SerializationError` | 値が JSON にできない | |

ワークフローが投げたエラーは `ErrorInfo` `{ name, message, stack?, data? }` として保存されます。
`data` はエラーの `data` プロパティ(JSON にできる場合)か、Node.js の `code`(`ENOENT` など)から作られます。

## ログ

`Logger` は `debug` / `info` / `warn` / `error(message, fields?)` を持つだけのインターフェースなので、
pino などを簡単に差し込めます。

```ts
import pino from 'pino';
import type { Logger } from 'chibitempo';

const p = pino();
const logger: Logger = {
  debug: (msg, f) => p.debug(f ?? {}, msg),
  info: (msg, f) => p.info(f ?? {}, msg),
  warn: (msg, f) => p.warn(f ?? {}, msg),
  error: (msg, f) => p.error(f ?? {}, msg),
};
new Worker({ client, workflows, logger });
```

既定のロガーは `createConsoleLogger({ level, format: 'text' | 'json' })` で作れます。`silentLogger` は何も出力しません。

## Duration の書式

時間を受け取る引数はミリ秒の数値か文字列を受け付けます: `500`, `"500ms"`, `"30s"`, `"5m"`, `"2h"`, `"1d"`, `"1h30m"`, `"1.5s"`。
`setTimeout` の上限(約 24.8 日)を超える長さ(`"30d"` など)も正しく扱われます。

## 生成クライアントの再生成

`src/gen/` は [`@hey-api/openapi-ts`](https://heyapi.dev/) がリポジトリルートの `openapi.json` から生成したコードです。
**手で編集しないでください。** サーバーの API を変更したら次を実行します。

```sh
# リポジトリルートで OpenAPI ドキュメントを更新
cargo run -- openapi -o openapi.json
# SDK を再生成
cd sdk/typescript
npm run generate
```

設定は `openapi-ts.config.ts` にあります(fetch クライアント、ランタイム依存なし)。
`npm run generate:check` は再生成して `src/gen/` に差分が無いことを確認します(CI 用)。

## 開発とテスト

```sh
npm install
npm run check       # typecheck + lint (Biome) + ユニットテスト
npm run build       # dist/ に ESM と .d.ts を出力
npm run test:e2e    # 実サーバーを起動する E2E テスト
npm run format      # Biome で整形と安全な自動修正(設定はリポジトリルートの biome.jsonc)
```

- ユニットテスト(`test/unit/`)は HTTP API のインメモリ実装(`test/support/fake-server.ts`)に対して動き、
  サーバーは不要です。
- E2E テスト(`test/e2e/`)は `CHIBITEMPO_BIN`(既定 `../../target/debug/chibitempo`)のバイナリを空きポートと
  一時 DB で起動し、ワーカーの `kill -9`、サーバーの再起動(SIGTERM / SIGKILL)、durable sleep、
  `Promise.all` による並列ステップ、シグナル、リトライ、キャンセル、子ワークフロー、cron スケジュール、
  同時実行数制限、タイムアウト、ワーカーの graceful shutdown、認証トークン、ボディサイズとステップ履歴の上限、
  `chibitempo-shell`(リトライ、`kill -9` からの再開、cron、`start --wait` の終了コード)などを検証します。
  バイナリが無い場合はスキップされます。先に `cargo build` してください。
  テストが失敗すると、そのファイルのサーバーのログ(既定で 1 リクエスト 1 行。`CHIBITEMPO_E2E_SERVER_LOG` で変えられる)と
  ワーカーのログを `CHIBITEMPO_E2E_LOG_DIR`(既定はリポジトリの `target/e2e-logs/`)に残します。

## ライセンス

[MIT License](LICENSE) です(chibitempo 本体と同じ)。

ただし `src/gen/client/` と `src/gen/core/`(ビルド後は `dist/gen/client/` と `dist/gen/core/`)は、`npm run generate` が
[@hey-api/openapi-ts](https://github.com/hey-api/openapi-ts) からコピーする HTTP クライアントのランタイムで、
© Hey API(MIT License)です。ライセンス全文は [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) にあり、npm パッケージにも含まれます。
