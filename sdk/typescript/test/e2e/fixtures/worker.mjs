// Worker process used by the end-to-end tests (runs the built SDK from dist/).
//
// Environment:
//   CHIBITEMPO_URL  server URL
//   SIDE_CHANNEL    file that step functions append progress lines to
//   HANG_STEP       if "1", the step `two` never finishes (so the test can kill -9 the process)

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

const client = new Client();
const worker = new Worker({ client, workflows: [crashy], leaseMs: 1_000, pollWaitMs: 1_000 });
await worker.run();
