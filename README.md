<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/logo/lockup-reverse.svg">
    <img src="assets/brand/logo/lockup-classic.svg" alt="chibitempo" width="320">
  </picture>
</h1>

**English** · [日本語](README.ja.md) · [Try the recovery demo](https://upamune.github.io/chibitempo/#workflow)

**A durable workflow engine written in [Blood](https://github.com/anomalyco/blood).**

Write workflows with the [Blood SDK](sdk/blood/README.md) or the [TypeScript SDK](sdk/typescript/README.md), or run shell jobs. chibitempo saves each completed step's result in a local SQLite file.
When a worker restarts, it reuses those results and picks up where it left off.

> chibitempo uses [bsqlite](https://github.com/anomalyco/blood/tree/v0.0.23/pkg/bsqlite), a SQLite implementation written in Blood. **Start with a fresh database (schema 1002).** [Switching from older versions](docs/operations.md#retention-and-upgrades) · [Benchmarks](docs/bsqlite-performance.md)

## Get started with an AI agent

Paste this prompt into a coding agent that can run commands on your Linux host.

```text
Follow the guide below to verify the official chibitempo binary and run it on this Linux host with systemd.
Bind only to 127.0.0.1:7777. Enable authentication and keep the token secret.
Check /readyz and authenticated /v1/stats. Report both status codes and the dashboard URL.
https://github.com/upamune/chibitempo/blob/main/docs/agent-setup.md
```

[Review the setup instructions](docs/agent-setup.md)

## Manual quickstart

This example uses Linux (x86_64), Node.js 22.18 or later, and npm.

### 1. Start the server

Download the [release](https://github.com/upamune/chibitempo/releases), check its SHA-256 checksum, and start the server.

```sh
VERSION=v0.1.2
NAME="chibitempo-$VERSION-x86_64-linux-static"
BASE="https://github.com/upamune/chibitempo/releases/download/$VERSION"
curl -fsSLO "$BASE/$NAME.tar.gz"
curl -fsSLO "$BASE/$NAME.tar.gz.sha256"
sha256sum -c "$NAME.tar.gz.sha256" && tar -xzf "$NAME.tar.gz" && "./$NAME/chibitempo" serve
```

The server stores its data in `chibitempo.db` in the current directory. Open the [dashboard](http://127.0.0.1:7777/) to follow the run.

### 2. Install the SDK

In a second terminal, create a project and install the [TypeScript SDK](sdk/typescript/README.md) from [npm](https://www.npmjs.com/package/chibitempo).

```sh
mkdir my-jobs && cd my-jobs
npm init -y
npm pkg set type=module
npm install chibitempo
```

### 3. Run a workflow and interrupt it

Save the following as `welcome.ts`. It creates a user ID, waits ten seconds, and logs a simulated email.

```ts
import { Client, defineWorkflow, Worker } from 'chibitempo';

const welcome = defineWorkflow({
  name: 'welcome',
  async run(ctx, input: { email: string }) {
    const user = await ctx.step('create-user', () => {
      console.log('Creating user');
      return { id: crypto.randomUUID(), email: input.email };
    });

    await ctx.sleep('wait', '10s');

    await ctx.step('send-mail', ({ idempotencyKey }) => {
      // Pass idempotencyKey to your mail provider to deduplicate retries.
      console.log('Sending mail', user.email, idempotencyKey);
    });

    return { userId: user.id };
  },
});

const client = new Client();
// Let Ctrl+C interrupt the worker so we can test recovery.
const worker = new Worker({ client, workflows: [welcome], handleSignals: false });
const running = worker.run();

// Reusing this key after a restart returns a handle to the same run.
const handle = await client.start(
  welcome,
  { email: 'ada@example.com' },
  { idempotencyKey: 'welcome:ada' },
);
console.log('Result', await handle.result());

await worker.shutdown();
await running;
```

```sh
node welcome.ts
```

Once the dashboard shows `create-user` completed, press Ctrl+C in the worker terminal during the ten-second wait.
Run `node welcome.ts` again. The worker reuses the saved user ID and logs the email when the wait ends.

A step can run again if the worker stops before its result is saved. Use the step's idempotency key for external writes.

[Documentation](https://upamune.github.io/chibitempo/docs/) · [Markdown](docs/README.md) · [Design](docs/DESIGN.md) · [MIT license](LICENSE)
