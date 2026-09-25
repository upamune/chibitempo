/**
 * A nightly backup job that shells out to `tar`, with step retries, a step
 * timeout and a cron schedule.
 *
 *   BACKUP_SOURCE=$HOME/notes BACKUP_DIR=/tmp/backups node examples/backup.ts
 *   node examples/backup.ts --now        # also trigger one run right away
 *
 * The worker upserts the schedule on start; stop it with Ctrl-C (a running
 * backup gets up to 30 s to finish, then is handed back to the server).
 */

import { execFile } from 'node:child_process';
import { mkdir, readdir, rm, stat } from 'node:fs/promises';
import { join } from 'node:path';
import { promisify } from 'node:util';
import { Client, defineWorkflow, NonRetryableError, Worker } from 'chibitempo';

const run = promisify(execFile);

interface BackupInput {
  source: string;
  destination: string;
  keep: number;
}

export const backup = defineWorkflow({
  name: 'example-backup',
  timeout: '2h',
  retry: { maxAttempts: 4, initialInterval: '30s', backoffCoefficient: 2, maxInterval: '10m' },
  schedules: [
    {
      id: 'example-nightly-backup',
      cron: '0 3 * * *',
      timezone: 'Asia/Tokyo',
      input: {
        source: process.env['BACKUP_SOURCE'] ?? process.cwd(),
        destination: process.env['BACKUP_DIR'] ?? '/tmp/chibitempo-backups',
        keep: 7,
      },
    },
  ],
  async run(ctx, input: BackupInput) {
    await ctx.step('check-source', async () => {
      const info = await stat(input.source).catch(() => undefined);
      if (!info?.isDirectory()) {
        // Retrying cannot fix a missing directory.
        throw new NonRetryableError(`source ${input.source} is not a directory`);
      }
    });

    // The step's key is stable across retries, so the archive name is too.
    const archive = await ctx.step('archive', { timeout: '30m' }, async ({ signal, attempt }) => {
      await mkdir(input.destination, { recursive: true });
      const file = join(input.destination, `backup-${ctx.runId}.tar.gz`);
      ctx.log.info('creating archive', { file, attempt });
      // `signal` kills tar when the step times out, the run is cancelled or the worker stops.
      await run('tar', ['-czf', file, '-C', input.source, '.'], { signal });
      const { size } = await stat(file);
      return { file, size };
    });

    const removed = await ctx.step('prune-old', async () => {
      const files = (await readdir(input.destination)).filter((f) => f.startsWith('backup-')).sort();
      const old = files.slice(0, Math.max(0, files.length - input.keep));
      await Promise.all(old.map((f) => rm(join(input.destination, f))));
      return old;
    });

    return { ...archive, removed };
  },
});

const client = new Client();
const worker = new Worker({ client, workflows: [backup] });

if (process.argv.includes('--now')) {
  const handle = await client.schedules.trigger('example-nightly-backup').catch(async () => {
    // The schedule does not exist yet on the very first start; start directly.
    const input = backup.schedules[0]?.input;
    return client.start(backup, input ?? { source: process.cwd(), destination: '/tmp/chibitempo-backups', keep: 7 });
  });
  void handle.result().then(
    (result) => console.log('backup finished:', result),
    (err: unknown) => console.error('backup failed:', err),
  );
}

await worker.run();
