/** Escapes a JS string literal safely (including U+2028/U+2029 and `</`). */
function jsString(value: string): string {
  return JSON.stringify(value)
    .replace(/\u2028/g, '\\u2028')
    .replace(/\u2029/g, '\\u2029')
    .replace(/<\//g, '<\\/');
}

/**
 * Serializes a JavaScript argument passed to `page.evaluate`, `frame.evaluate`,
 * `worker.evaluate`, `waitForFunction`, `addInitScript`, or `JSHandle.evaluate`
 * into a JS expression that reconstructs non-JSON built-in types in the browser
 * (`RegExp`, `Date`, `URL`, `Map`, `Set`, `BigInt`, `NaN`, `Infinity`, `-0`,
 * `undefined`, `Uint8Array`, `Error`), matching Playwright's argument serialization.
 */
export function serializeEvaluateArg(value: unknown, seen: Set<object> = new Set()): string {
  if (value === undefined) return 'undefined';
  if (value === null) return 'null';
  const t = typeof value;
  if (t === 'boolean') return value ? 'true' : 'false';
  if (t === 'string') return jsString(value as string);
  if (t === 'bigint') return `${value}n`;
  if (t === 'number') {
    const n = value as number;
    if (Object.is(n, -0)) return '-0';
    if (Number.isNaN(n)) return 'NaN';
    if (n === Infinity) return 'Infinity';
    if (n === -Infinity) return '-Infinity';
    return String(n);
  }
  if (t !== 'object') {
    return 'undefined';
  }
  const obj = value as object;
  if (obj instanceof String) return jsString(obj.valueOf());
  if (obj instanceof Number) return serializeEvaluateArg(obj.valueOf(), seen);
  if (obj instanceof Boolean) return obj.valueOf() ? 'true' : 'false';
  if (obj instanceof RegExp) {
    return `new RegExp(${jsString(obj.source)},${jsString(obj.flags)})`;
  }
  if (obj instanceof Date) {
    const ms = obj.getTime();
    return `new Date(${typeof ms === 'number' && Number.isFinite(ms) ? ms : 'NaN'})`;
  }
  if (obj instanceof URL) {
    return `new URL(${jsString(obj.href)})`;
  }
  if (obj instanceof Uint8Array) {
    return `new Uint8Array([${Array.from(obj).join(',')}])`;
  }
  if (obj instanceof Error) {
    return `(() => { const e = new Error(${jsString(obj.message)}); e.name = ${jsString(obj.name)}; return e; })()`;
  }
  if (seen.has(obj)) {
    return 'undefined';
  }
  seen.add(obj);
  try {
    if (obj instanceof Map) {
      const pairs: string[] = [];
      for (const [k, v] of obj.entries()) {
        pairs.push(`[${serializeEvaluateArg(k, seen)},${serializeEvaluateArg(v, seen)}]`);
      }
      return `new Map([${pairs.join(',')}])`;
    }
    if (obj instanceof Set) {
      const items: string[] = [];
      for (const v of obj.values()) {
        items.push(serializeEvaluateArg(v, seen));
      }
      return `new Set([${items.join(',')}])`;
    }
    if (Array.isArray(obj)) {
      const items: string[] = [];
      for (let i = 0; i < obj.length; i++) {
        items.push(serializeEvaluateArg(obj[i], seen));
      }
      return `[${items.join(',')}]`;
    }
    const entries: string[] = [];
    for (const [k, v] of Object.entries(obj)) {
      const keyLit = k === '__proto__' ? '["__proto__"]' : jsString(k);
      entries.push(`${keyLit}:${serializeEvaluateArg(v, seen)}`);
    }
    return `{${entries.join(',')}}`;
  } finally {
    seen.delete(obj);
  }
}
