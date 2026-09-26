// Worker process used by the end-to-end tests (runs the built SDK from dist/).
//
// Environment:
//   CHIBITEMPO_URL        server URL
//   SIDE_CHANNEL          file that step functions append progress lines to
//   HANG_STEP             if "1", the step `two` never finishes (so the test can kill -9 the process)
//   MAX_BLOCK_MS          the Worker's maxEventLoopBlockMs
//   SHUTDOWN_GRACE_MS     the Worker's shutdownGraceMs
//   STEP_STOP_TIMEOUT_MS  the Worker's stepStopTimeoutMs

import { appendFileSync } from 'node:fs';
import { Client, defineWorkflow, Worker } from '../../../dist/index.js';

const sideChannel = process.env.SIDE_CHANNEL;
const hang = process.env.HANG_STEP === '1';

function note(line) {
  if (sideChannel) {
    appendFileSync(sideChannel, `${line}\n`);
  }
}

const crashy = defineWorkflow({
  name: 'e2e-crashy',
  async run(ctx, input) {
    const one = await ctx.step('one', () => {
      note('one');
      return input.base + 1;
    });
    const two = await ctx.step('two', async ({ signal }) => {
      note('two-start');
      if (hang) {
        await new Promise((resolve) => signal.addEventListener('abort', resolve));
      }
      note('two-done');
      return one + 1;
    });
    return ctx.step('three', () => {
      note('three');
      return two + 1;
    });
  },
});

/** Blocks the event loop for `input.ms` on its first attempt (a synchronous computation). */
const busy = defineWorkflow({
  name: 'e2e-busy',
  concurrency: 1,
  run: (ctx, input) =>
    ctx.step('busy', () => {
      note('busy-start');
      const end = Date.now() + (ctx.attempt === 1 ? input.ms : 0);
      while (Date.now() < end) {
        // spin
      }
      note('busy-done');
      return input.ms;
    }),
});

/** Waits `input.ms` (honouring its signal). */
const wait = defineWorkflow({
  name: 'e2e-wait',
  concurrency: 1,
  run: (ctx, input) =>
    ctx.step(
      'wait',
      ({ signal }) =>
        new Promise((resolve, reject) => {
          note('wait-start');
          const timer = setTimeout(() => resolve(input.ms), input.ms);
          signal.addEventListener('abort', () => {
            clearTimeout(timer);
            reject(signal.reason);
          });
        }),
    ),
});

/** Runs `input.ms`, ignoring its signal. */
const stubborn = defineWorkflow({
  name: 'e2e-stubborn',
  concurrency: 1,
  run: (ctx, input) =>
    ctx.step(
      'ignore',
      () =>
        new Promise((resolve) => {
          note('stubborn-start');
          setTimeout(() => {
            note('stubborn-done');
            resolve(input.ms);
          }, input.ms);
        }),
    ),
});

const number = (name) => (process.env[name] === undefined ? undefined : Number(process.env[name]));
const client = new Client();
const worker = new Worker({
  client,
  workflows: [crashy, busy, wait, stubborn],
  leaseMs: 1_000,
  pollWaitMs: 1_000,
  maxEventLoopBlockMs: number('MAX_BLOCK_MS'),
  shutdownGraceMs: number('SHUTDOWN_GRACE_MS'),
  stepStopTimeoutMs: number('STEP_STOP_TIMEOUT_MS'),
});
await worker.run();
