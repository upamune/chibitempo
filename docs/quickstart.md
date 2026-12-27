# TypeScript で最初のジョブを実行する

[ドキュメント](README.md) · [シェルスクリプトを使う場合](shell-jobs.md)

この例では、レポートの作成と送信を別々のステップにします。送信はログ出力で代用します。

## サーバーを起動する

ビルドには Clang 16 以上と LLD、サンプルには Node.js 22.18 以上と npm が必要です。Debian / Ubuntu では `sudo apt install clang lld` でビルドツールを導入できます。

```sh
git clone https://github.com/upamune/chibitempo.git
cd chibitempo
make blood
make run
```

`make blood` は [Blood](https://github.com/anomalyco/blood) の指定バージョンを `~/.blood` にインストールします。[Nix](development.md) を使う場合は代わりに `nix develop` を実行します。

`make run` はサーバーをビルドし、`./chibitempo.db` を開いて起動します。起動中は[ダッシュボード](http://127.0.0.1:7777/)と [API リファレンス](http://127.0.0.1:7777/docs)を利用できます。

## ワークフローとワーカーを書く

別の端末でリポジトリのルートから次を実行し、作成した `my-jobs` に以下のファイルを置きます。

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
node worker.ts
```

## ジョブを投入する

別の端末で同じ `my-jobs` に移動し、次のファイルを作成します。

```ts
// client.ts
import { Client } from 'chibitempo';
import { sendReport } from './workflows.ts';

const client = new Client(); // CHIBITEMPO_URL / CHIBITEMPO_AUTH_TOKEN を参照
const handle = await client.start(sendReport, { userId: 'u-1' }, { idempotencyKey: 'report:u-1:2026-09' });
console.log(await handle.result()); // { rows: number } 型
```

```sh
node client.ts
```

`{ rows: 1 }` が表示されたら完了です。同じキーで再実行すると、既存の run の結果を取得します。

## 次に試すこと

- [README のクイックスタート](../README.md#クイックスタート)の `welcome.ts` を実行し、待機中に止めて再実行すると、最初のステップの結果が再利用されます。ほかの例は[サンプル](../sdk/typescript/examples/)にあります。
- [実行の保証](concepts.md#保証とセマンティクス)を確認してください。処理後、結果が保存される前にワーカーが落ちた場合、そのステップは再実行されることがあります。外部への書き込みには `idempotencyKey` を使います。
- サーバーを常駐させる場合は [systemd](operations.md#systemd) または [Docker](operations.md#docker) の手順を参照してください。
