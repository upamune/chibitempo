<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo/lockup-reverse.svg">
    <img src="assets/brand/logo/lockup-classic.svg" alt="chibitempo" width="320">
  </picture>
</h1>

[English](README.md) · **日本語** · [再開デモ](https://upamune.github.io/chibitempo/ja/#workflow)

**[Blood](https://github.com/anomalyco/blood) で書かれた、1 台で動くワークフローエンジン。**

[Blood SDK](sdk/blood/README.ja.md) や [TypeScript SDK](sdk/typescript/README.ja.md) でワークフローを書いたり、シェルでジョブを実行したりできます。完了したステップの結果をローカルの SQLite ファイルに保存するので、
ワーカーが落ちても、再起動すると保存済みの結果を使って続きから処理できます。

> Blood 製の SQLite 実装 [bsqlite](https://github.com/anomalyco/blood/tree/v0.0.23/pkg/bsqlite) を使います。**新規 DB（スキーマ 1002）が必要です。** [旧版からの切り替え](docs/operations.ja.md#データの保持とアップグレード) · [性能測定](docs/bsqlite-performance.ja.md)

## AI エージェントで始める

Linux ホストで作業できるエージェントに、このプロンプトを貼り付けてください。

```text
下記の手順で chibitempo の公式バイナリを検証し、この Linux ホストで systemd サービスとして起動してください。
公開先は 127.0.0.1:7777 に限定し、認証を有効にしてください。トークンは表示しないでください。
/readyz と認証付きの /v1/stats を確認し、両方のステータスコードとダッシュボードの URL を教えてください。
https://github.com/upamune/chibitempo/blob/main/docs/agent-setup.ja.md
```

[セットアップ手順を確認する](docs/agent-setup.ja.md)

## 手動で試す

この例には Linux (x86_64)、Node.js 22.18 以上、npm が必要です。

### 1. サーバーを起動する

[リリース](https://github.com/upamune/chibitempo/releases)のバイナリをダウンロードして起動します。

```sh
VERSION=v0.1.2
NAME="chibitempo-$VERSION-x86_64-linux-static"
BASE="https://github.com/upamune/chibitempo/releases/download/$VERSION"
curl -fsSLO "$BASE/$NAME.tar.gz"
curl -fsSLO "$BASE/$NAME.tar.gz.sha256"
sha256sum -c "$NAME.tar.gz.sha256" && tar -xzf "$NAME.tar.gz" && "./$NAME/chibitempo" serve
```

データはカレントディレクトリの `chibitempo.db` に保存されます。ダッシュボードは <http://127.0.0.1:7777/> で開けます。

### 2. SDK をインストールする

別の端末で、npm から [TypeScript SDK](sdk/typescript/README.ja.md) をインストールします。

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

ダッシュボードで `create-user` の完了を確認したら、10 秒の待機中にワーカーを Ctrl+C で止め、もう一度 `node welcome.ts` を実行してください。
保存済みのユーザー ID を再利用し、待機が終わるとメール送信のログが出ます。実際にメールは送信しません。

[ドキュメント](https://upamune.github.io/chibitempo/ja/docs/) · [Markdown](docs/README.ja.md)
