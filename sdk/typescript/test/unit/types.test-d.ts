import { describe, expectTypeOf, it } from 'vitest';
import {
  type Client,
  defineWorkflow,
  type Jsonify,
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
    expectTypeOf(signal).toEqualTypeOf<{ ok: boolean }>();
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

interface User {
  name: string;
  born: Date;
  nickname?: string;
  email: string | undefined;
  greet(): string;
}

const jsonOutputs = defineWorkflow({
  name: 'json-outputs',
  async run(ctx) {
    const at = await ctx.step('now', () => new Date());
    expectTypeOf(at).toEqualTypeOf<string>();
    const nothing = await ctx.step('void', () => {});
    expectTypeOf(nothing).toEqualTypeOf<null>();
    const found = await ctx.step('find', async () => [] as User[]).then((users) => users[0]);
    expectTypeOf(found).toEqualTypeOf<{ name: string; born: string; nickname?: string; email?: string } | undefined>();
    const maybe = await ctx.step('maybe', (): User | undefined => undefined);
    expectTypeOf(maybe).toEqualTypeOf<{ name: string; born: string; nickname?: string; email?: string } | null>();
    return { at: new Date(), list: [new Date(), undefined] as const, tuple: [1, 'a'] as [number, string] };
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

  it('types results as the JSON values they are delivered as', () => {
    expectTypeOf<WorkflowOutput<typeof jsonOutputs>>().toEqualTypeOf<{
      at: string;
      list: [string, null];
      tuple: [number, string];
    }>();
    expectTypeOf<Jsonify<unknown>>().toEqualTypeOf<unknown>();
    // biome-ignore lint/suspicious/noExplicitAny: checks that `any` is preserved.
    expectTypeOf<Jsonify<any>>().toBeAny();
    expectTypeOf<Jsonify<Record<string, number>>>().toEqualTypeOf<{ [x: string]: number }>();
    expectTypeOf<Jsonify<Map<string, number>>>().toBeNever();
    expectTypeOf<Jsonify<readonly string[]>>().toEqualTypeOf<string[]>();
    expectTypeOf<Jsonify<{ a: number | undefined; b: undefined }>>().toEqualTypeOf<{ a?: number }>();
  });

  it('rejects workflow input types that JSON does not preserve', () => {
    interface Tree {
      name: string;
      children: Tree[];
    }
    class Account {
      constructor(readonly id: string) {}
      label(): string {
        return this.id;
      }
    }
    defineWorkflow({ name: 'tree', run: (_ctx, input: Tree) => input.children.length });
    defineWorkflow({ name: 'record', run: (_ctx, input: Record<string, { at: string; n?: number }>) => input });
    defineWorkflow({ name: 'maybe', run: (_ctx, input: { a: string | undefined; b?: number[] }) => input.a });
    defineWorkflow({ name: 'anything', run: (_ctx, input: unknown) => input });
    defineWorkflow({ name: 'nullable-optional', run: (_ctx, input?: string | null) => input });
    // @ts-expect-error a Date arrives as a string
    defineWorkflow({ name: 'date', run: (_ctx, input: { at: Date }) => input.at.getTime() });
    // @ts-expect-error a Date deep inside arrives as a string too
    defineWorkflow({ name: 'deep-date', run: (_ctx, input: { items: { at: Date }[] }) => input });
    // @ts-expect-error methods are lost
    defineWorkflow({ name: 'class', run: (_ctx, input: Account) => input.label() });
    // @ts-expect-error a Map cannot be stored
    defineWorkflow({ name: 'map', run: (_ctx, input: { m: Map<string, number> }) => input });
    // @ts-expect-error a null input arrives as undefined
    defineWorkflow({ name: 'nullable', run: (_ctx, input: string | null) => input });
  });

  it('types an optional input as possibly undefined, which is what arrives without one', () => {
    const optional = defineWorkflow({
      name: 'optional-input',
      run: (ctx, input?: { n: number }) => {
        expectTypeOf(ctx.input).toEqualTypeOf<{ n: number } | undefined>();
        return input?.n ?? 0;
      },
    });
    void client.start(optional);
    void client.start(optional, { n: 1 });
  });

  it('requires schedule inputs when the workflow requires an input', () => {
    defineWorkflow({
      name: 'scheduled',
      schedules: [{ id: 'with-input', cron: '@daily', input: { full: true } }],
      run: (_ctx, input: { full: boolean }) => input.full,
    });
    defineWorkflow({
      name: 'scheduled-without-input',
      schedules: [{ id: 'no-input', cron: '@daily' }],
      run: () => 1,
    });
    defineWorkflow({
      name: 'scheduled-missing-input',
      // @ts-expect-error input is required
      schedules: [{ id: 'missing', cron: '@daily' }],
      run: (_ctx, input: { full: boolean }) => input.full,
    });
    void client.schedules.upsert('a', { workflow: withInput, cron: '@daily', input: { userId: 'u' } });
    void client.schedules.upsert('b', { workflow: noInput, cron: '@daily' });
    void client.schedules.upsert('c', { workflow: 'by-name', cron: '@daily', input: { anything: 1 } });
    // @ts-expect-error input is required
    void client.schedules.upsert('d', { workflow: withInput, cron: '@daily' });
    // @ts-expect-error wrong input type
    void client.schedules.upsert('e', { workflow: withInput, cron: '@daily', input: { wrong: true } });
  });
});
