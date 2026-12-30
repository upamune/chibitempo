/**
 * A nightly backup job that shells out to `tar` (with `runShellCommand` from
 * `@upamune/pulse/shell`), with step retries, a step timeout and a cron
 * schedule.
 *
 *   BACKUP_SOURCE=$HOME/notes BACKUP_DIR=/tmp/backups node examples/backup.ts
 *   node examples/backup.ts --now        # also start one backup right away
 *
 * The worker upserts the schedule on start; stop it with Ctrl-C (a running
 * backup gets up to 30 s to finish, then is handed back to the server).
 */

import { randomBytes } from 'node:crypto';
import { mkdir, readdir, rename, rm, stat } from 'node:fs/promises';
import { join } from 'node:path';
import { Client, defineWorkflow, NonRetryableError, Worker } from '@upamune/pulse';
import { runShellCommand } from '@upamune/pulse/shell';

interface BackupInput {
  source: string;
  destination: string;
  keep: number;
}

/** Input of the nightly run (and of `--now`). */
const nightly: BackupInput = {
  source: process.env['BACKUP_SOURCE'] ?? process.cwd(),
  destination: process.env['BACKUP_DIR'] ?? '/tmp/pulse-backups',
  keep: 7,
};

export const backup = defineWorkflow({
  name: 'example-backup',
  timeout: '2h',
  retry: { maxAttempts: 4, initialInterval: '30s', backoffCoefficient: 2, maxInterval: '10m' },
  schedules: [
    {
      id: 'example-nightly-backup',
      cron: '0 3 * * *',
      timezone: 'Asia/Tokyo',
      input: nightly,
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
      // Each attempt writes a file of its own and renames it into place once
      // complete: an attempt that was stopped half-way never leaves a
      // truncated archive under the final name, and two attempts that
      // overlap (a worker frozen past its lease, say) never write into the
      // same file.
      const partial = join(input.destination, `.backup-${ctx.runId}-${randomBytes(4).toString('hex')}.partial`);
      ctx.log.info('creating archive', { file, attempt });
      try {
        // runShellCommand stops tar (its whole process group) when the step
        // times out, the run is cancelled or the worker stops, and also when
        // the worker process dies: a tar started with node:child_process
        // would keep running then, next to the attempt that replaces it.
        await runShellCommand({ run: ['tar', '-czf', partial, '-C', input.source, '.'], signal });
        await rename(partial, file);
      } finally {
        await rm(partial, { force: true });
      }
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
/** Stops waiting for the `--now` run once the worker has stopped. */
const stopWaiting = new AbortController();

if (process.argv.includes('--now')) {
  // Start a run directly rather than with `client.schedules.trigger()`: the
  // worker upserts the schedule only once it runs, so the stored definition
  // may still be missing or out of date at this point.
  const handle = await client.start(backup, nightly);
  void handle.result({ signal: stopWaiting.signal }).then(
    (result) => console.log('backup finished:', result),
    (err: unknown) => {
      if (!stopWaiting.signal.aborted) {
        console.error('backup failed:', err);
      }
    },
  );
}

await worker.run();
// A backup handed back to the server on shutdown is not finished; without
// this, waiting for its result would keep the process alive.
stopWaiting.abort();
