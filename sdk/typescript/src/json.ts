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
    const out: Record<string, unknown> = {};
    for (const [k, item] of Object.entries(obj)) {
      const v = normalize(item, k, `${path}.${k}`, label, ancestors);
      if (v !== undefined) {
        out[k] = v;
      }
    }
    return out;
  } finally {
    ancestors.delete(obj);
  }
}

function notSerializable(label: string, path: string, what: string): SerializationError {
  return new SerializationError(
    `${label} is not JSON-serializable: found a ${what} at ${path}; convert it to plain JSON (objects, arrays, strings, numbers, booleans, null) first`,
  );
}
