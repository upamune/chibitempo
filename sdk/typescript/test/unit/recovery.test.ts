import * as fc from 'fast-check';
import { expect, it } from 'vitest';
import { defineWorkflow } from '../../src/index.js';
import { createHarness } from '../support/harness.js';

const value = fc.oneof(
  fc.constantFrom(null, false, 0, ''),
  fc.jsonValue({ maxDepth: 3 }),
  fc.jsonValue({ maxDepth: 1 }).map((v) => ({ ['__proto__']: v })),
);
const history = fc
  .array(value, { minLength: 1, maxLength: 8 })
  .chain((outputs) => fc.record({ outputs: fc.constant(outputs), cut: fc.integer({ min: 0, max: outputs.length }) }));

it('replays every committed output and only executes the unfinished suffix', async () => {
  await fc.assert(
    fc.asyncProperty(history, async ({ outputs, cut }) => {
      const h = createHarness();
      try {
        const keys = outputs.map((_, i) => `archive-${i}`);
        const calls: string[] = [];
        const workflow = defineWorkflow({
          name: 'recovery',
          async run(ctx) {
            const results = [];
            for (const [i, key] of keys.entries()) {
              results.push(
                await ctx.step<unknown>(key, () => {
                  calls.push(key);
                  return outputs[i];
                }),
              );
            }
            return results;
          },
        });
        const run = h.server.startRun(workflow.name);
        for (const [i, key] of keys.slice(0, cut).entries()) {
          h.server.completeStepDirect(run.id, key, outputs[i]);
        }
        h.startWorker([workflow]);
        const result = await h.client.getHandle(run.id).result();
        expect(calls).toEqual(keys.slice(cut));
        // Use the wire representation, including JSON's normalization of -0.
        const expected = JSON.parse(JSON.stringify(outputs));
        expect(result).toStrictEqual(expected);
        const steps = await h.client.runs.steps(run.id);
        expect(steps.map((s) => s.key)).toEqual(keys);
        expect(steps.map((s) => s.output)).toStrictEqual(expected);
      } finally {
        await h.cleanup();
      }
    }),
    { numRuns: 100, seed: Number(process.env['VERIFY_SEED'] ?? 0xc41b1) },
  );
});
