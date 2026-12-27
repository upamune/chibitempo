<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo/lockup-reverse.svg">
    <img src="assets/brand/logo/lockup-classic.svg" alt="chibitempo" width="320">
  </picture>
</h1>

**1 台で動くワークフローエンジン。TypeScript とシェルに対応。**

各ステップの結果を SQLite に保存し、ワーカーが落ちても続きから再開します。

## クイックスタート

Linux(x86_64)と Node.js 22.18 以上で動きます。

### 1. サーバーを起動する

[リリース](https://github.com/upamune/chibitempo/releases)のバイナリをダウンロードして起動します。

```sh
VERSION=v0.1.0
NAME="chibitempo-$VERSION-x86_64-linux-static"
curl -fsSL "https://github.com/upamune/chibitempo/releases/download/$VERSION/$NAME.tar.gz" | tar -xz
"./$NAME/chibitempo" serve
```

データはカレントディレクトリの `chibitempo.db` に保存されます。ダッシュボードは <http://127.0.0.1:7777/> で開けます。

### 2. SDK をインストールする

別の端末で、npm から SDK をインストールします。

```sh
mkdir my-jobs && cd my-jobs
npm init -y
npm pkg set type=module
npm install chibitempo
```

### 3. ワークフローを書いて実行する

`welcome.ts` を作成します。

```ts
import { Client, defineWorkflow, Worker } from 'chibitempo';

const welcome = defineWorkflow({
  name: 'welcome',
  async run(ctx, input: { email: string }) {
    const user = await ctx.step('create-user', () => {
      console.log('ユーザーを作成');
      return { id: crypto.randomUUID(), email: input.email };
    });

    await ctx.sleep('wait', '10s');

    await ctx.step('send-mail', ({ idempotencyKey }) => {
      // 実際の送信では、二重送信を防ぐために idempotencyKey をメールサービスへ渡す
      console.log('メールを送信', user.email, idempotencyKey);
    });

    return { userId: user.id };
  },
});

const client = new Client();
// handleSignals: false にすると Ctrl+C で即座に落ちる(再開を試すため)
const worker = new Worker({ client, workflows: [welcome], handleSignals: false });
const running = worker.run();

// 同じ idempotencyKey で再実行すると、新しく始めずに同じ実行の続きを待つ
const handle = await client.start(
  welcome,
  { email: 'ada@example.com' },
  { idempotencyKey: 'welcome:ada' },
);
console.log('結果', await handle.result());

await worker.shutdown();
await running;
```

```sh
node welcome.ts
```

「ユーザーを作成」が表示されたら、10 秒の待機中に Ctrl+C で止めて、もう一度実行してください。ユーザーは作り直されず、続きからメールの送信に進みます。

[ドキュメント](docs/README.md)
