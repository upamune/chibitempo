/**
 * An approval flow with signals: the run waits (durably, for up to a day)
 * until someone approves or rejects it.
 *
 *   node examples/approval.ts worker                  # terminal 1
 *   node examples/approval.ts request 5000            # terminal 2: prints the run id
 *   node examples/approval.ts approve <run-id> yes    # or "no"
 */

import { Client, defineWorkflow, SignalTimeoutError, Worker } from '@upamune/pulse';

interface Decision {
  approved: boolean;
  by: string;
}

export const expense = defineWorkflow({
  name: 'example-expense-approval',
  async run(ctx, input: { amount: number; requester: string }) {
    await ctx.step('notify-approver', () => {
      ctx.log.info('approval requested', { amount: input.amount, requester: input.requester, run_id: ctx.runId });
    });

    let decision: Decision;
    try {
      decision = await ctx.waitForSignal<Decision>('decision', { timeout: '1d' });
    } catch (err) {
      if (err instanceof SignalTimeoutError) {
        return { status: 'expired' as const };
      }
      throw err;
    }
    if (!decision.approved) {
      return { status: 'rejected' as const, by: decision.by };
    }
    const paymentId = await ctx.step('pay', ({ idempotencyKey }) => {
      // Call the payment API with `idempotencyKey` here.
      return `payment-${idempotencyKey}`;
    });
    return { status: 'paid' as const, by: decision.by, paymentId };
  },
});

const client = new Client();
const [command, ...args] = process.argv.slice(2);

switch (command) {
  case 'worker':
    await new Worker({ client, workflows: [expense] }).run();
    break;
  case 'request': {
    const handle = await client.start(expense, { amount: Number(args[0] ?? 100), requester: 'ada' });
    console.log(handle.id);
    break;
  }
  case 'approve': {
    const [runId, answer] = args;
    if (!runId) {
      throw new Error('usage: approve <run-id> [yes|no]');
    }
    const handle = client.getHandle<{ status: string }>(runId);
    await handle.signal('decision', { approved: answer !== 'no', by: 'grace' } satisfies Decision);
    console.log(await handle.result({ timeout: '30s' }));
    break;
  }
  default:
    console.error('usage: node examples/approval.ts worker | request [amount] | approve <run-id> [yes|no]');
    process.exitCode = 2;
}
