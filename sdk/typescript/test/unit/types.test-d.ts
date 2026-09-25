import { describe, expectTypeOf, it } from 'vitest';
import {
  type Client,
  defineWorkflow,
  type RunHandle,
  type WorkflowContext,
  type WorkflowInput,
  type WorkflowOutput,
} from '../../src/index.js';

declare const client: Client;

const withInput = defineWorkflow({
  name: 'typed',
  async run(ctx, input: { userId: string }) {
    expectTypeOf(ctx).toEqualTypeOf<WorkflowContext<{ userId: string }>>();
    expectTypeOf(ctx.input).toEqualTypeOf<{ userId: string }>();
    const n = await ctx.step('n', () => 42);
    expectTypeOf(n).toEqualTypeOf<number>();
    const s = await ctx.step('s', { retry: { maxAttempts: 2 } }, async () => 'x');
    expectTypeOf(s).toEqualTypeOf<string>();
    const signal = await ctx.waitForSignal<{ ok: boolean }>('approve');
    expectTypeOf(signal).toEqualTypeOf<{ ok: boolean } | null>();
    return { user: input.userId, n };
  },
});

const noInput = defineWorkflow({
  name: 'no-input',
  run: async (ctx) => {
    const child = await ctx.invoke('child', withInput, { userId: 'u' });
    expectTypeOf(child).toEqualTypeOf<{ user: string; n: number }>();
    const untyped = await ctx.invoke<number>('by-name', 'other', { any: 'thing' });
    expectTypeOf(untyped).toEqualTypeOf<number>();
    return 1;
  },
});

describe('type inference', () => {
  it('infers input and output types from run', () => {
    expectTypeOf<WorkflowInput<typeof withInput>>().toEqualTypeOf<{ userId: string }>();
    expectTypeOf<WorkflowOutput<typeof withInput>>().toEqualTypeOf<{ user: string; n: number }>();
    expectTypeOf<WorkflowOutput<typeof noInput>>().toEqualTypeOf<number>();
  });

  it('types client.start and handles', () => {
    expectTypeOf(client.start(withInput, { userId: 'u' })).resolves.toEqualTypeOf<
      RunHandle<{ user: string; n: number }>
    >();
    expectTypeOf(client.start(noInput)).resolves.toEqualTypeOf<RunHandle<number>>();
    expectTypeOf(client.start<string>('by-name', 1)).resolves.toEqualTypeOf<RunHandle<string>>();
    // @ts-expect-error input is required
    void client.start(withInput);
    // @ts-expect-error wrong input type
    void client.start(withInput, { userId: 1 });
  });
});
