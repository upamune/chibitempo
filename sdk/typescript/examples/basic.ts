/**
 * A basic job: two checkpointed steps and a durable sleep, with the worker and
 * the client in one process.
 *
 *   chibitempo serve &              # start the server (http://127.0.0.1:7777)
 *   npm run build
 *   node examples/basic.ts          # Node.js >= 22.18 runs TypeScript directly
 *
 * Kill the process during the sleep and start it again: the run resumes after
 * the sleep without repeating the first step.
 */

import { Client, defineWorkflow, Worker } from 'chibitempo';

export const welcome = defineWorkflow({
  name: 'example-welcome',
  retry: { maxAttempts: 5, initialInterval: '2s' },
  async run(ctx, input: { email: string }) {
    const user = await ctx.step('create-user', () => {
      ctx.log.info('creating user', { email: input.email });
      return { id: `user-${Date.now()}`, email: input.email };
    });
    await ctx.sleep('wait-a-bit', '10s');
    await ctx.step('send-mail', ({ idempotencyKey }) => {
      // Pass idempotencyKey to your mail provider so a retry never sends twice.
      ctx.log.info('sending welcome mail', { to: user.email, idempotencyKey });
    });
    return { userId: user.id };
  },
});

const client = new Client();
const worker = new Worker({ client, workflows: [welcome] });
const stopped = worker.run();

// The idempotency key makes re-running this script attach to the same run.
const handle = await client.start(welcome, { email: 'ada@example.com' }, { idempotencyKey: 'welcome:ada' });
console.log(`run ${handle.id} (${handle.created ? 'started' : 'already existed'})`);
console.log('result:', await handle.result());

await worker.shutdown();
await stopped;
