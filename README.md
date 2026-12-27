<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo/lockup-reverse.svg">
    <img src="assets/brand/logo/lockup-classic.svg" alt="chibitempo" width="320">
  </picture>
</h1>

**1 台で動くワークフローエンジン。TypeScript とシェルに対応。**

各ステップの結果を SQLite に保存し、ワーカーが落ちても続きから再開します。

```ts
const user = await ctx.step('create-user', () => createUser(email));
await ctx.sleep('wait', '10s');
await ctx.step('send-mail', ({ idempotencyKey }) => sendMail(user, { idempotencyKey }));
```

[再開デモ](https://upamune.github.io/chibitempo/ja/#workflow) · [ドキュメント](docs/README.md) · [English](https://upamune.github.io/chibitempo/) · [MIT](LICENSE)

## クイックスタート

Clang 16 以上、LLD、Node.js 22.18 以上を用意し、リポジトリのルートで実行します。

```sh
# 端末 1 — Blood をインストールしてサーバーを起動
make blood && make run

# 端末 2 — サンプルを実行
make sdk-build && node sdk/typescript/examples/basic.ts
```

10 秒の待機中にサンプルを止めて再実行しても、[実行履歴](http://127.0.0.1:7777/)には `create-user` が 1 回だけ記録されます。
