# Run your first TypeScript job

**English** · [日本語](quickstart.ja.md) · [Documentation](README.md) · [Shell alternative](shell-jobs.md)

This job builds a report, then logs a simulated delivery. Each operation has its own checkpoint.

## Start the server

Use Linux on x86_64, Node.js 22.18 or later, and npm. Download the [release](https://github.com/upamune/chibitempo/releases)
or [build from source](development.md).

```sh
VERSION=v0.1.1
NAME="chibitempo-$VERSION-x86_64-linux-static"
BASE="https://github.com/upamune/chibitempo/releases/download/$VERSION"
curl -fsSLO "$BASE/$NAME.tar.gz"
curl -fsSLO "$BASE/$NAME.tar.gz.sha256"
sha256sum -c "$NAME.tar.gz.sha256" && tar -xzf "$NAME.tar.gz" && "./$NAME/chibitempo" serve
```

The server writes `chibitempo.db` in the current directory. Open the [dashboard](http://127.0.0.1:7777/) or the [API reference](http://127.0.0.1:7777/docs).

## Write the workflow and worker

Open a second terminal. Create the project and install the SDK.

```sh
mkdir my-jobs && cd my-jobs
npm init -y
npm pkg set type=module
npm install chibitempo
```

Save the workflow in `workflows.ts`. Replace the two functions at the end with your own report builder and mail service when you are ready.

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

async function buildReport(userId: string) { return { rows: [userId] }; }
async function sendMail(report: { rows: string[] }, options: { idempotencyKey: string }) { console.log('send', report, options); }
```

Save the long-running worker in `worker.ts`. It handles SIGINT, SIGTERM, and SIGHUP with a graceful shutdown.

```ts
import { Client, Worker } from 'chibitempo';
import { sendReport } from './workflows.ts';

await new Worker({ client: new Client(), workflows: [sendReport], concurrency: 4 }).run();
```

Start the worker and leave it running.

```sh
node worker.ts
```

## Submit a job

Open another terminal in `my-jobs`. Save this file as `client.ts`. The client reads `CHIBITEMPO_URL` and `CHIBITEMPO_AUTH_TOKEN` if set.

```ts
// client.ts
import { Client } from 'chibitempo';
import { sendReport } from './workflows.ts';

const client = new Client();
const handle = await client.start(sendReport, { userId: 'u-1' }, { idempotencyKey: 'report:u-1:2026-09' });
console.log(await handle.result());
```

```sh
node client.ts
```

The client prints `{ rows: 1 }`. Run it again with the same key to retrieve the existing result.

## Next steps

- Interrupt the [welcome example](../README.md#manual-quickstart) during its wait, then restart it to see step reuse. See [more examples](../sdk/typescript/examples/).
- Read the [execution guarantees](concepts.md#guarantees). Use `idempotencyKey` for external writes in case a worker stops before it records a result.
- For a persistent service, follow the [systemd](operations.md#systemd) or [Docker](operations.md#docker) instructions.
