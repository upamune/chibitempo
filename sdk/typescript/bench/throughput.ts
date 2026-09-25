/**
 * End-to-end throughput benchmark against a running server.
 *
 *   npm run build
 *   node bench/throughput.ts                       # uses CHIBITEMPO_URL / CHIBITEMPO_AUTH_TOKEN
 *   RUNS=5000 STEPS=5 CONCURRENCY=128 node bench/throughput.ts
 *
 * Starts RUNS runs of a workflow with STEPS trivial steps, executes them with
 * one in-process Worker and waits for every result. Reports runs/s and
 * steps/s for the whole lifecycle (start → lease → steps → complete → result).
 */
import { Client, defineWorkflow, silentLogger, Worker } from 'chibitempo';

const RUNS = Number(process.env['RUNS'] ?? 2000);
const STEPS = Number(process.env['STEPS'] ?? 3);
const CONCURRENCY = Number(process.env['CONCURRENCY'] ?? 64);
const START_BATCH = 200;

const bench = defineWorkflow({
  name: `bench-${process.pid}`,
  async run(ctx, input: { i: number }) {
    let sum = 0;
    for (let s = 0; s < STEPS; s++) {
      sum += await ctx.step(`step-${s}`, () => input.i + s);
    }
    return sum;
  },
});

const client = new Client();
const worker = new Worker({
  client,
  workflows: [bench],
  concurrency: CONCURRENCY,
  logger: silentLogger,
  handleSignals: false,
});
const running = worker.run();

const started = performance.now();
const handles = [];
for (let i = 0; i < RUNS; i += START_BATCH) {
  const batch = Array.from({ length: Math.min(START_BATCH, RUNS - i) }, (_, j) => client.start(bench, { i: i + j }));
  handles.push(...(await Promise.all(batch)));
}
await Promise.all(handles.map((h) => h.result()));
const seconds = (performance.now() - started) / 1000;

await worker.shutdown();
await running;

const fmt = (n: number) => Math.round(n).toLocaleString('en-US');
console.log(
  `${RUNS} runs x ${STEPS} steps, concurrency ${CONCURRENCY}: ${seconds.toFixed(2)} s, ` +
    `${fmt(RUNS / seconds)} runs/s, ${fmt((RUNS * STEPS) / seconds)} steps/s`,
);
