/**
 * Structured value codec for `page.evaluate()`, `frame.evaluate()`, `locator.evaluate()`,
 * `locator.evaluateAll()`, and `worker.evaluate()`.
 *
 * Returning an opaque JSON string from the browser keeps exact JS object property insertion
 * order across Rust's `serde_json` (which uses BTreeMap), preserves `undefined` object
 * properties, and round-trips `NaN`, `Infinity`, `-Infinity`, `-0`, `BigInt`, `Date`,
 * `RegExp`, `URL`, `Error`, `Map`, `Set`, `Uint8Array`, and cyclic references identically on
 * Chromium and WebKit.
 */

export const EVALUATE_RESULT_PREFIX = '__PR_EVAL_V1__:';

/** Browser-side serializer expression that returns a tagged JSON string. */
export const BROWSER_SERIALIZE_RESULT_EXPR = `(function __prSer(root) {
  const seen = new Map();
  let nextId = 1;
  function enc(v) {
    if (v === undefined) return { __prT: 'u' };
    if (v === null) return null;
    const t = typeof v;
    if (t === 'boolean' || t === 'string') return v;
    if (t === 'number') {
      if (Number.isNaN(v)) return { __prT: 'NaN' };
      if (v === Infinity) return { __prT: 'Inf' };
      if (v === -Infinity) return { __prT: '-Inf' };
      if (Object.is(v, -0)) return { __prT: '-0' };
      return v;
    }
    if (t === 'bigint') return { __prT: 'bi', v: v.toString() };
    if (t === 'symbol' || t === 'function') return { __prT: 'u' };
    if (v instanceof Date) return { __prT: 'd', v: v.getTime() };
    if (v instanceof RegExp) return { __prT: 'r', s: v.source, f: v.flags };
    if (typeof URL === 'function' && v instanceof URL) return { __prT: 'url', v: v.href };
    if (v instanceof Error) {
      return {
        __prT: 'err',
        name: String(v.name || 'Error'),
        message: String(v.message || ''),
        stack: typeof v.stack === 'string' ? v.stack : undefined,
      };
    }
    if (v instanceof Uint8Array) return { __prT: 'u8', v: Array.from(v) };
    if (seen.has(v)) return { __prT: 'ref', id: seen.get(v) };
    const id = nextId++;
    seen.set(v, id);
    if (v instanceof Map) {
      const entries = [];
      for (const [mk, mv] of v.entries()) entries.push([enc(mk), enc(mv)]);
      return { __prT: 'map', id, v: entries };
    }
    if (v instanceof Set) {
      const items = [];
      for (const sv of v.values()) items.push(enc(sv));
      return { __prT: 'set', id, v: items };
    }
    if (Array.isArray(v)) {
      const arr = new Array(v.length);
      for (let i = 0; i < v.length; i++) arr[i] = enc(v[i]);
      return { __prT: 'arr', id, v: arr };
    }
    // DOM nodes / Window cannot be cloned by value; Playwright returns undefined for Window/Node.
    if (typeof Node === 'function' && v instanceof Node) return { __prT: 'u' };
    if (v === globalThis) return { __prT: 'u' };
    const pairs = [];
    for (const key of Object.keys(v)) {
      pairs.push([key, enc(v[key])]);
    }
    return { __prT: 'obj', id, k: pairs };
  }
  return ${JSON.stringify(EVALUATE_RESULT_PREFIX)} + JSON.stringify(enc(root));
})`;

/** Reconstructs a JS value from a tagged wire string produced by `BROWSER_SERIALIZE_RESULT_EXPR`. */
export function decodeEvaluateResult(wire: unknown): unknown {
  if (typeof wire !== 'string' || !wire.startsWith(EVALUATE_RESULT_PREFIX)) {
    return wire;
  }
  const parsed = JSON.parse(wire.slice(EVALUATE_RESULT_PREFIX.length)) as unknown;
  const refs = new Map<number, unknown>();

  function dec(node: unknown): unknown {
    if (node === null || typeof node !== 'object') return node;
    const obj = node as Record<string, unknown>;
    const tag = obj.__prT;
    if (typeof tag !== 'string') return node;
    switch (tag) {
      case 'u':
        return undefined;
      case 'NaN':
        return Number.NaN;
      case 'Inf':
        return Number.POSITIVE_INFINITY;
      case '-Inf':
        return Number.NEGATIVE_INFINITY;
      case '-0':
        return -0;
      case 'bi':
        return BigInt(String(obj.v));
      case 'd':
        return new Date(Number(obj.v));
      case 'r':
        return new RegExp(String(obj.s ?? ''), String(obj.f ?? ''));
      case 'url':
        return new URL(String(obj.v));
      case 'err': {
        const e = new Error(String(obj.message ?? ''));
        e.name = String(obj.name ?? 'Error');
        if (typeof obj.stack === 'string') e.stack = obj.stack;
        return e;
      }
      case 'u8':
        return new Uint8Array(Array.isArray(obj.v) ? (obj.v as number[]) : []);
      case 'ref':
        return refs.get(Number(obj.id));
      case 'arr': {
        const out: unknown[] = [];
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        const items = Array.isArray(obj.v) ? obj.v : [];
        for (let i = 0; i < items.length; i++) out.push(dec(items[i]));
        return out;
      }
      case 'map': {
        const out = new Map<unknown, unknown>();
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        const entries = Array.isArray(obj.v) ? (obj.v as Array<[unknown, unknown]>) : [];
        for (const [k, v] of entries) out.set(dec(k), dec(v));
        return out;
      }
      case 'set': {
        const out = new Set<unknown>();
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        const items = Array.isArray(obj.v) ? obj.v : [];
        for (const v of items) out.add(dec(v));
        return out;
      }
      case 'obj': {
        const out: Record<string, unknown> = {};
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        const pairs = Array.isArray(obj.k) ? (obj.k as Array<[string, unknown]>) : [];
        for (const [k, v] of pairs) {
          if (k === '__proto__') {
            Object.defineProperty(out, k, {
              value: dec(v),
              writable: true,
              enumerable: true,
              configurable: true,
            });
          } else {
            out[k] = dec(v);
          }
        }
        return out;
      }
      default:
        return node;
    }
  }

  return dec(parsed);
}
