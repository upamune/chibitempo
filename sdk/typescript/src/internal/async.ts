/**
 * Longest delay a single `setTimeout` supports (2^31 - 1 ms, about 24.8 days).
 * Node.js fires longer delays after 1 ms instead.
 */
export const MAX_TIMER_DELAY_MS = 2_147_483_647;

/**
 * Like `setTimeout`, but also correct for delays longer than
 * {@link MAX_TIMER_DELAY_MS} (the timer is re-armed until the delay has
 * elapsed). Negative and `NaN` delays fire on the next timer tick.
 *
 * @returns A function that cancels the timer.
 */
export function setLongTimeout(callback: () => void, ms: number): () => void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const arm = (remaining: number): void => {
    const step = Math.min(remaining, MAX_TIMER_DELAY_MS);
    timer = setTimeout(() => {
      if (remaining > step) {
        arm(remaining - step);
      } else {
        callback();
      }
    }, step);
  };
  arm(Math.max(0, ms || 0));
  return () => clearTimeout(timer);
}

/**
 * Resolves after `ms` milliseconds, or rejects with `signal.reason` as soon as
 * `signal` is aborted. Delays of any length are supported.
 */
export function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason);
      return;
    }
    const onAbort = (): void => {
      cancel();
      reject(signal?.reason);
    };
    const cancel = setLongTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

/** An `AbortSignal` that follows several others, with explicit cleanup. */
export interface LinkedSignal {
  readonly signal: AbortSignal;
  /** Removes the listeners installed on the source signals. */
  dispose(): void;
}

/**
 * Returns a signal that aborts (with the same reason) as soon as any of
 * `signals` aborts. Call `dispose()` when done so long-lived source signals do
 * not accumulate listeners.
 */
export function linkSignals(...signals: ReadonlyArray<AbortSignal | undefined>): LinkedSignal {
  const controller = new AbortController();
  const sources = signals.filter((s): s is AbortSignal => s !== undefined);
  const listeners: Array<() => void> = [];
  const dispose = (): void => {
    sources.forEach((s, i) => {
      const listener = listeners[i];
      if (listener) {
        s.removeEventListener('abort', listener);
      }
    });
    listeners.length = 0;
  };
  for (const source of sources) {
    if (source.aborted) {
      controller.abort(source.reason);
      dispose();
      break;
    }
    const listener = (): void => {
      controller.abort(source.reason);
      dispose();
    };
    listeners.push(listener);
    source.addEventListener('abort', listener, { once: true });
  }
  return { signal: controller.signal, dispose };
}

/** A promise that never settles. Used for workflow branches that must stop silently. */
export function never<T>(): Promise<T> {
  return new Promise<T>(() => {});
}

/** Resolves on the next turn of the event loop, after pending I/O callbacks. */
export function nextMacrotask(): Promise<void> {
  return new Promise((resolve) => setImmediate(resolve));
}
