/**
 * A length of time: a number of milliseconds, or a string made of one or more
 * `<number><unit>` parts with the units `ms`, `s`, `m`, `h` and `d`, e.g.
 * `"500ms"`, `"30s"`, `"5m"`, `"2h"`, `"1d"`, `"1h30m"` or `"1.5s"`.
 */
export type Duration = number | string;

const UNIT_MS: Readonly<Record<string, number>> = {
  ms: 1,
  s: 1_000,
  m: 60_000,
  h: 3_600_000,
  d: 86_400_000,
};

const WHOLE = /^(?:\s*\d+(?:\.\d+)?\s*(?:ms|s|m|h|d))+\s*$/;
const PART = /(\d+(?:\.\d+)?)\s*(ms|s|m|h|d)/g;

/**
 * Converts a {@link Duration} to whole milliseconds (rounded to the nearest
 * integer).
 *
 * @throws {TypeError} if `value` is neither a number nor a string.
 * @throws {RangeError} if `value` is negative, not finite or not a valid duration string.
 */
export function toMillis(value: Duration): number {
  if (typeof value === 'number') {
    if (!Number.isFinite(value) || value < 0) {
      throw new RangeError(`invalid duration ${value}: expected a finite, non-negative number of milliseconds`);
    }
    return Math.round(value);
  }
  if (typeof value !== 'string') {
    throw new TypeError(
      `invalid duration: expected a number of milliseconds or a string like "30s", got ${typeof value}`,
    );
  }
  const trimmed = value.trim();
  if (/^\d+$/.test(trimmed)) {
    return Number(trimmed);
  }
  if (!WHOLE.test(trimmed)) {
    throw new RangeError(`invalid duration "${value}": expected e.g. "500ms", "30s", "5m", "2h", "1d" or "1h30m"`);
  }
  let total = 0;
  for (const match of trimmed.matchAll(PART)) {
    const [, amount = '0', unit = 'ms'] = match;
    total += Number(amount) * (UNIT_MS[unit] ?? 1);
  }
  return Math.round(total);
}
