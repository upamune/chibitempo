import { SerializationError } from './errors.js';

/**
 * Converts `value` into the plain JSON value that the server will store, and
 * which a later replay will therefore observe:
 *
 * * `undefined` at the top level becomes `null`; inside objects it is dropped
 *   and inside arrays it becomes `null` (standard `JSON.stringify` rules);
 * * objects with `toJSON()` (e.g. `Date`) are converted with it;
 * * non-finite numbers become `null`.
 *
 * Values that JSON cannot represent faithfully are rejected instead of being
 * silently mangled.
 *
 * @param label Describes the value in error messages, e.g. `output of step "fetch"`.
 * @throws {SerializationError} for `bigint`, functions, symbols, `Map`, `Set`,
 *   `WeakMap`, `WeakSet` and circular references.
 */
export function toJsonValue(value: unknown, label: string): unknown {
  const normalized = normalize(value, '', '$', label, new Set());
  return normalized === undefined ? null : normalized;
}

function normalize(value: unknown, key: string, path: string, label: string, ancestors: Set<object>): unknown {
  switch (typeof value) {
    case 'undefined':
    case 'string':
    case 'boolean':
      return value;
    case 'number':
      return Number.isFinite(value) ? value : null;
    case 'bigint':
    case 'function':
    case 'symbol':
      throw notSerializable(label, path, typeof value);
    default:
      break;
  }
  if (value === null) {
    return null;
  }
  const obj = value as object;
  const toJSON = (obj as { toJSON?: unknown }).toJSON;
  if (typeof toJSON === 'function') {
    return normalize(toJSON.call(obj, key), key, path, label, ancestors);
  }
  if (obj instanceof Map || obj instanceof Set || obj instanceof WeakMap || obj instanceof WeakSet) {
    throw notSerializable(label, path, obj.constructor.name);
  }
  if (ancestors.has(obj)) {
    throw new SerializationError(`${label} is not JSON-serializable: circular reference at ${path}`);
  }
  ancestors.add(obj);
  try {
    if (Array.isArray(obj)) {
      return obj.map((item: unknown, i) => {
        const v = normalize(item, String(i), `${path}[${i}]`, label, ancestors);
        return v === undefined ? null : v;
      });
    }
    const entries: [string, unknown][] = [];
    for (const [k, item] of Object.entries(obj)) {
      const v = normalize(item, k, `${path}.${k}`, label, ancestors);
      if (v !== undefined) {
        entries.push([k, v]);
      }
    }
    // Define own properties even for JSON keys such as "__proto__".
    return Object.fromEntries(entries);
  } finally {
    ancestors.delete(obj);
  }
}

function notSerializable(label: string, path: string, what: string): SerializationError {
  return new SerializationError(
    `${label} is not JSON-serializable: found a ${what} at ${path}; convert it to plain JSON (objects, arrays, strings, numbers, booleans, null) first`,
  );
}

/** Values that JSON represents natively. */
type JsonPrimitive = string | number | boolean | null;

/** `true` if `T` is `any`. */
type IsAny<T> = 0 extends 1 & T ? true : false;

/** Keys of `T` that may be missing or `undefined` (dropped from JSON when `undefined`). */
type OptionalKeys<T> = {
  [K in keyof T]-?: string extends K
    ? never
    : number extends K
      ? never
      : // biome-ignore lint/complexity/noBannedTypes: `{}` detects optional properties.
        {} extends Pick<T, K>
        ? K
        : undefined extends T[K]
          ? K
          : never;
}[keyof T];

/** `true` for property types that never appear in JSON: `undefined` and methods. */
// biome-ignore lint/suspicious/noConfusingVoidType: methods typed `() => void` return `undefined`.
type Omitted<V> = [V] extends [undefined | void]
  ? true
  : [Exclude<V, undefined>] extends [(...args: never[]) => unknown]
    ? true
    : false;

/** Keys that appear in the JSON form of `T`; `Optional` selects the optional or the required ones. */
type JsonKeys<T, Optional extends boolean> = {
  [K in keyof T]-?: K extends symbol
    ? never
    : Omitted<T[K]> extends true
      ? never
      : (K extends OptionalKeys<T> ? true : false) extends Optional
        ? K
        : never;
}[keyof T];

type JsonifyObject<T> = Flatten<
  { [K in JsonKeys<T, false>]: Jsonify<T[K]> } & { [K in JsonKeys<T, true>]?: Jsonify<Exclude<T[K], undefined>> }
>;

type Flatten<T> = { [K in keyof T]: T[K] };

/**
 * The type of a `T` value after it was stored as JSON: what workflow code
 * receives from `ctx.step()` / `ctx.invoke()` and what `handle.result()`
 * returns, on the first execution and on replays alike (see
 * {@link toJsonValue}):
 *
 * * `undefined` becomes `null`; object properties that may be `undefined`
 *   become optional (they are dropped when `undefined`); methods disappear;
 * * objects with `toJSON()` are replaced by its result (`Date` → `string`);
 * * `Map`, `Set`, `bigint`, symbols and functions cannot be stored (`never`).
 *
 * `any` and `unknown` are left as they are.
 *
 * @example
 * type T = Jsonify<{ at: Date; note?: string; n: number | undefined }>;
 * // { at: string; note?: string; n?: number }
 */
export type Jsonify<T> =
  IsAny<T> extends true
    ? // biome-ignore lint/suspicious/noExplicitAny: `any` stays `any`.
      any
    : unknown extends T
      ? unknown
      : T extends JsonPrimitive
        ? T
        : // biome-ignore lint/suspicious/noConfusingVoidType: steps returning `void` store `null`.
          T extends undefined | void
          ? null
          : T extends bigint | symbol | ((...args: never[]) => unknown)
            ? never
            : T extends { toJSON(...args: never[]): infer J }
              ? Jsonify<J>
              : T extends
                    | ReadonlyMap<unknown, unknown>
                    | ReadonlySet<unknown>
                    | WeakMap<object, unknown>
                    | WeakSet<object>
                ? never
                : T extends ArrayBufferView
                  ? Record<string, number>
                  : T extends readonly unknown[]
                    ? { -readonly [K in keyof T]: Jsonify<T[K]> }
                    : T extends object
                      ? JsonifyObject<T>
                      : never;

/**
 * `true` (or `boolean`) if JSON does not preserve values of type `T` in a way
 * that code expecting a `T` could notice: objects with `toJSON()` (`Date`)
 * arrive as what it returns, functions and methods disappear, `Map`, `Set`,
 * typed arrays, `bigint` and symbols cannot be stored. `any` and `unknown`
 * are fine. Nesting deeper than 10 levels (e.g. of recursive types) is not
 * checked.
 */
export type ChangesInJson<T, Depth extends unknown[] = []> = Depth['length'] extends 10
  ? false
  : IsAny<T> extends true
    ? false
    : unknown extends T
      ? false
      : // biome-ignore lint/suspicious/noConfusingVoidType: `void` inputs mean "no input".
        T extends JsonPrimitive | undefined | void
        ? false
        : T extends bigint | symbol | ((...args: never[]) => unknown)
          ? true
          : T extends { toJSON(...args: never[]): unknown }
            ? true
            : T extends
                  | ReadonlyMap<unknown, unknown>
                  | ReadonlySet<unknown>
                  | WeakMap<object, unknown>
                  | WeakSet<object>
                  | ArrayBufferView
              ? true
              : T extends readonly unknown[]
                ? ChangesInJson<T[number], [...Depth, 0]>
                : T extends object
                  ? { [K in keyof T]-?: K extends symbol ? false : ChangesInJson<T[K], [...Depth, 0]> }[keyof T]
                  : true;
