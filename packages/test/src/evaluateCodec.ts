/**
 * Structured value codec for `page.evaluate()`, `frame.evaluate()`, `locator.evaluate()`,
 * `locator.evaluateAll()`, `worker.evaluate()`, and `JSHandle.evaluate()`.
 *
 * Returning a tagged wire string from the browser keeps exact JS object property insertion
 * order across Rust's `serde_json` (which uses BTreeMap), preserves `undefined` object
 * properties, and round-trips `NaN`, `Infinity`, `-Infinity`, `-0`, `BigInt`, `Date`
 * (including `Invalid Date`), `RegExp`, `URL`, `Error`, `Map`, `Set`, `Uint8Array`,
 * cross-realm built-ins, and cyclic references identically on Chromium and WebKit.
 *
 * Security:
 * - Browser-side serialization emits the JSON wire string directly without calling mutable
 *   `window.JSON.stringify` or letting `Object.prototype.toJSON` hijack wrapper tags.
 * - Host-side decoding enforces strict structural validation, recursion/node/size bounds,
 *   and `Object.defineProperty` on string keys so untrusted page payloads cannot pollute
 *   object prototypes or crash the Node/Bun worker.
 */

export const EVALUATE_RESULT_PREFIX = '__PR_EVAL_V1__:';

const MAX_DECODE_DEPTH = 256;
const MAX_DECODE_NODES = 200_000;
const MAX_BIGINT_DIGITS = 10_000;
const MAX_UINT8_LENGTH = 50_000_000;

/**
 * Returns true if `rawExpr` parses as a standalone JS expression (e.g. `({ b: 1, a: 2 })` or
 * `(() => ({ a: 1 }))()`), so callers can wrap `await (${rawExpr})` safely without `eval`
 * (preserving CSP compatibility) while still routing object literals through `evaluateCodec`.
 */
export function canWrapAsExpression(rawExpr: string): boolean {
  try {
    // Syntax check only; never invoked.
    // eslint-disable-next-line no-new-func
    new Function(`return (${rawExpr});`);
    return true;
  } catch {
    return false;
  }
}

/**
 * Browser-side serializer expression that returns a tagged JSON string directly without
 * invoking `JSON.stringify` (immune to `Object.prototype.toJSON` / `window.JSON.stringify`
 * tampering in untrusted pages).
 */
export const BROWSER_SERIALIZE_RESULT_EXPR = `(function __prSer(root) {
  const seen = new Map();
  let nextId = 1;
  const objToString = Object.prototype.toString;
  const dateGetTime = Date.prototype.getTime;
  const mapForEach = Map.prototype.forEach;
  const setForEach = Set.prototype.forEach;
  const MAX_DEPTH = ${MAX_DECODE_DEPTH};

  function esc(s) {
    let out = '"';
    for (let i = 0; i < s.length; i++) {
      const c = s.charCodeAt(i);
      if (c === 34) out += '\\\\"';
      else if (c === 92) out += '\\\\\\\\';
      else if (c === 8) out += '\\\\b';
      else if (c === 9) out += '\\\\t';
      else if (c === 10) out += '\\\\n';
      else if (c === 12) out += '\\\\f';
      else if (c === 13) out += '\\\\r';
      else if (c < 32) {
        const hex = c.toString(16);
        out += '\\\\u' + (hex.length === 1 ? '000' : '00') + hex;
      } else {
        out += s.charAt(i);
      }
    }
    return out + '"';
  }

  function enc(v, depth) {
    if (depth > MAX_DEPTH) return '{"__prT":"u"}';
    if (v === undefined) return '{"__prT":"u"}';
    if (v === null) return 'null';
    const t = typeof v;
    if (t === 'boolean') return v ? 'true' : 'false';
    if (t === 'string') return esc(v);
    if (t === 'number') {
      if (Number.isNaN(v)) return '{"__prT":"NaN"}';
      if (v === Infinity) return '{"__prT":"Inf"}';
      if (v === -Infinity) return '{"__prT":"-Inf"}';
      if (Object.is(v, -0)) return '{"__prT":"-0"}';
      return String(v);
    }
    if (t === 'bigint') return '{"__prT":"bi","v":' + esc(v.toString()) + '}';
    if (t === 'symbol' || t === 'function') return '{"__prT":"u"}';

    let tag = '';
    try {
      tag = objToString.call(v);
    } catch (_) {
      return '{"__prT":"u"}';
    }

    // Window / global / DOM nodes cannot be cloned by value; Playwright returns undefined.
    if (v === globalThis || tag === '[object Window]' || tag === '[object global]') {
      return '{"__prT":"u"}';
    }
    try {
      if (
        (typeof Node === 'function' && v instanceof Node) ||
        (typeof v.nodeType === 'number' && typeof v.nodeName === 'string')
      ) {
        return '{"__prT":"u"}';
      }
    } catch (_) {
      return '{"__prT":"u"}';
    }

    if (tag === '[object Date]' || v instanceof Date) {
      let ms = NaN;
      try { ms = dateGetTime.call(v); } catch (_) {}
      return '{"__prT":"d","v":' + (Number.isNaN(ms) ? 'null' : String(ms)) + '}';
    }
    if (tag === '[object RegExp]' || v instanceof RegExp) {
      return '{"__prT":"r","s":' + esc(String(v.source)) + ',"f":' + esc(String(v.flags)) + '}';
    }
    if (tag === '[object URL]' || (typeof URL === 'function' && v instanceof URL)) {
      return '{"__prT":"url","v":' + esc(String(v.href)) + '}';
    }
    if (tag === '[object Error]' || tag === '[object DOMException]' || v instanceof Error) {
      const stackPart = typeof v.stack === 'string' ? ',"stack":' + esc(v.stack) : '';
      return '{"__prT":"err","name":' + esc(String(v.name || 'Error')) + ',"message":' + esc(String(v.message || '')) + stackPart + '}';
    }
    if (tag === '[object Uint8Array]' || v instanceof Uint8Array) {
      let body = '';
      for (let i = 0; i < v.length; i++) {
        if (i > 0) body += ',';
        body += String(v[i] & 255);
      }
      return '{"__prT":"u8","v":[' + body + ']}';
    }

    if (seen.has(v)) return '{"__prT":"ref","id":' + String(seen.get(v)) + '}';
    const id = nextId++;
    seen.set(v, id);

    if (tag === '[object Map]' || v instanceof Map) {
      let body = '';
      let first = true;
      mapForEach.call(v, function(mv, mk) {
        if (!first) body += ',';
        first = false;
        body += '[' + enc(mk, depth + 1) + ',' + enc(mv, depth + 1) + ']';
      });
      return '{"__prT":"map","id":' + String(id) + ',"v":[' + body + ']}';
    }
    if (tag === '[object Set]' || v instanceof Set) {
      let body = '';
      let first = true;
      setForEach.call(v, function(sv) {
        if (!first) body += ',';
        first = false;
        body += enc(sv, depth + 1);
      });
      return '{"__prT":"set","id":' + String(id) + ',"v":[' + body + ']}';
    }
    if (Array.isArray(v)) {
      let body = '';
      for (let i = 0; i < v.length; i++) {
        if (i > 0) body += ',';
        body += enc(v[i], depth + 1);
      }
      return '{"__prT":"arr","id":' + String(id) + ',"v":[' + body + ']}';
    }

    let keys;
    try {
      keys = Object.keys(v);
    } catch (_) {
      return '{"__prT":"u"}';
    }
    let body = '';
    for (let i = 0; i < keys.length; i++) {
      const key = keys[i];
      let propVal;
      try {
        propVal = v[key];
      } catch (_) {
        propVal = undefined;
      }
      if (i > 0) body += ',';
      body += '[' + esc(key) + ',' + enc(propVal, depth + 1) + ']';
    }
    return '{"__prT":"obj","id":' + String(id) + ',"k":[' + body + ']}';
  }

  return ${JSON.stringify(EVALUATE_RESULT_PREFIX)} + enc(root, 0);
})`;

/** Reconstructs a JS value from a tagged wire string produced by `BROWSER_SERIALIZE_RESULT_EXPR`. */
export function decodeEvaluateResult(wire: unknown): unknown {
  if (typeof wire !== 'string' || !wire.startsWith(EVALUATE_RESULT_PREFIX)) {
    return wire;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(wire.slice(EVALUATE_RESULT_PREFIX.length)) as unknown;
  } catch {
    throw new Error('PlayRight: malformed evaluate wire payload');
  }
  const refs = new Map<number, unknown>();
  let nodeCount = 0;

  function dec(node: unknown, depth: number): unknown {
    if (depth > MAX_DECODE_DEPTH) {
      throw new Error('PlayRight: evaluate result exceeds maximum nesting depth');
    }
    if (++nodeCount > MAX_DECODE_NODES) {
      throw new Error('PlayRight: evaluate result exceeds maximum node count');
    }
    if (node === null || typeof node !== 'object' || Array.isArray(node)) {
      return node;
    }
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
      case 'bi': {
        if (
          typeof obj.v !== 'string' ||
          obj.v.length === 0 ||
          obj.v.length > MAX_BIGINT_DIGITS ||
          !/^-?\d+$/.test(obj.v)
        ) {
          throw new Error('PlayRight: invalid BigInt in evaluate wire payload');
        }
        return BigInt(obj.v);
      }
      case 'd': {
        if (obj.v === null) return new Date(Number.NaN);
        if (typeof obj.v !== 'number') {
          throw new Error('PlayRight: invalid Date in evaluate wire payload');
        }
        return new Date(obj.v);
      }
      case 'r': {
        if (typeof obj.s !== 'string' || typeof obj.f !== 'string') {
          throw new Error('PlayRight: invalid RegExp in evaluate wire payload');
        }
        try {
          return new RegExp(obj.s, obj.f);
        } catch {
          throw new Error('PlayRight: invalid RegExp pattern/flags in evaluate wire payload');
        }
      }
      case 'url': {
        if (typeof obj.v !== 'string') {
          throw new Error('PlayRight: invalid URL in evaluate wire payload');
        }
        try {
          return new URL(obj.v);
        } catch {
          throw new Error('PlayRight: malformed URL in evaluate wire payload');
        }
      }
      case 'err': {
        const e = new Error(typeof obj.message === 'string' ? obj.message : '');
        e.name = typeof obj.name === 'string' && obj.name ? obj.name : 'Error';
        if (typeof obj.stack === 'string') e.stack = obj.stack;
        return e;
      }
      case 'u8': {
        if (!Array.isArray(obj.v) || obj.v.length > MAX_UINT8_LENGTH) {
          throw new Error('PlayRight: invalid Uint8Array in evaluate wire payload');
        }
        const bytes = new Uint8Array(obj.v.length);
        for (let i = 0; i < obj.v.length; i++) {
          const b = obj.v[i];
          if (typeof b !== 'number' || !Number.isFinite(b)) {
            throw new Error('PlayRight: invalid Uint8Array byte in evaluate wire payload');
          }
          bytes[i] = b & 255;
        }
        return bytes;
      }
      case 'ref': {
        if (typeof obj.id !== 'number') {
          throw new Error('PlayRight: invalid ref id in evaluate wire payload');
        }
        return refs.get(obj.id);
      }
      case 'arr': {
        if (!Array.isArray(obj.v)) {
          throw new Error('PlayRight: invalid array in evaluate wire payload');
        }
        const out: unknown[] = [];
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        for (let i = 0; i < obj.v.length; i++) {
          out.push(dec(obj.v[i], depth + 1));
        }
        return out;
      }
      case 'map': {
        if (!Array.isArray(obj.v)) {
          throw new Error('PlayRight: invalid Map in evaluate wire payload');
        }
        const out = new Map<unknown, unknown>();
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        for (let i = 0; i < obj.v.length; i++) {
          const entry = obj.v[i];
          if (!Array.isArray(entry) || entry.length < 2) {
            throw new Error('PlayRight: invalid Map entry in evaluate wire payload');
          }
          out.set(dec(entry[0], depth + 1), dec(entry[1], depth + 1));
        }
        return out;
      }
      case 'set': {
        if (!Array.isArray(obj.v)) {
          throw new Error('PlayRight: invalid Set in evaluate wire payload');
        }
        const out = new Set<unknown>();
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        for (let i = 0; i < obj.v.length; i++) {
          out.add(dec(obj.v[i], depth + 1));
        }
        return out;
      }
      case 'obj': {
        if (!Array.isArray(obj.k)) {
          throw new Error('PlayRight: invalid object in evaluate wire payload');
        }
        const out: Record<string, unknown> = {};
        if (typeof obj.id === 'number') refs.set(obj.id, out);
        for (let i = 0; i < obj.k.length; i++) {
          const pair = obj.k[i];
          if (!Array.isArray(pair) || pair.length < 2 || typeof pair[0] !== 'string') {
            throw new Error('PlayRight: invalid object entry in evaluate wire payload');
          }
          Object.defineProperty(out, pair[0], {
            value: dec(pair[1], depth + 1),
            writable: true,
            enumerable: true,
            configurable: true,
          });
        }
        return out;
      }
      default:
        throw new Error(`PlayRight: unknown evaluate wire tag "${tag}"`);
    }
  }

  return dec(parsed, 0);
}
