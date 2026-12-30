import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

import { SUPPORTED_OPTIONS, assertSupportedOptions } from '../src/optionGuard.ts';
import {
  BROWSER_SERIALIZE_RESULT_EXPR,
  EVALUATE_RESULT_PREFIX,
  canWrapAsExpression,
  decodeEvaluateResult,
} from '../src/evaluateCodec.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../../..');
const playrightDtsPath = path.resolve(__dirname, '../dist/index.d.ts');
const pwCoreDtsPath = path.join(repoRoot, 'bench/upstream/node_modules/playwright-core/types/types.d.ts');
const pwTestDtsPath = path.join(repoRoot, 'bench/upstream/node_modules/playwright/types/test.d.ts');

/**
 * Extracts top-level public member names from a TypeScript `export interface <Name>` block.
 */
function extractInterfaceMembers(dtsSource, interfaceName) {
  const re = new RegExp(`(?:^|\\n)\\s*(?:export\\s+)?(?:declare\\s+)?interface\\s+${interfaceName}(?:<[^>]*>)?(?:\\s+extends\\s+[^{]+)?\\s*\\{`);
  const m = re.exec(dtsSource);
  assert.ok(m, `Could not find interface ${interfaceName}`);
  let idx = m.index + m[0].length;
  let depth = 1;
  let block = '';
  while (idx < dtsSource.length && depth > 0) {
    const ch = dtsSource[idx++];
    if (ch === '{') depth++;
    else if (ch === '}') {
      depth--;
      if (depth === 0) break;
    }
    block += ch;
  }

  // Strip block comments and line comments before scanning depth-0 member declarations.
  const stripped = block
    .replace(/\/\*[\s\S]*?\*\//g, (s) => s.replace(/[^\n]/g, ' '))
    .replace(/\/\/[^\n]*/g, '');

  const members = new Set();
  let braceDepth = 0;
  let parenDepth = 0;
  for (const rawLine of stripped.split('\n')) {
    const line = rawLine.trim();
    if (braceDepth === 0 && parenDepth === 0 && line.length > 0 && !line.startsWith('[')) {
      const mm = /^(?:readonly\s+)?([A-Za-z_$][\w$]*)\s*(?:\??\s*:|<|\()/.exec(line);
      if (mm) {
        members.add(mm[1]);
      }
    }
    for (const ch of rawLine) {
      if (ch === '{') braceDepth++;
      else if (ch === '}') braceDepth = Math.max(0, braceDepth - 1);
      else if (ch === '(') parenDepth++;
      else if (ch === ')') parenDepth = Math.max(0, parenDepth - 1);
    }
  }
  return members;
}

// Required high-value members from Klarteq parity batch 1 (P0/P1/P2) that MUST always exist in dist/index.d.ts.
const REQUIRED_PARITY_MEMBERS = {
  TestInfo: [
    'testId',
    'column',
    'status',
    'error',
    'errors',
    'config',
    'snapshotDir',
    'snapshotSuffix',
    'setTimeout',
    'slow',
    'fail',
    'fixme',
    'fn',
    'titlePath',
    'project',
  ],
  Request: [
    'url',
    'method',
    'headers',
    'allHeaders',
    'headersArray',
    'headerValue',
    'headerValues',
    'postData',
    'postDataBuffer',
    'postDataJSON',
    'resourceType',
    'isNavigationRequest',
    'frame',
    'redirectedFrom',
    'redirectedTo',
    'sizes',
    'timing',
    'serviceWorker',
    'existingResponse',
    'response',
    'failure',
  ],
  Response: [
    'url',
    'status',
    'statusText',
    'ok',
    'headers',
    'allHeaders',
    'headersArray',
    'headerValue',
    'headerValues',
    'request',
    'frame',
    'finished',
    'securityDetails',
    'serverAddr',
    'fromServiceWorker',
    'httpVersion',
    'body',
    'text',
    'json',
  ],
  Page: [
    'on',
    'once',
    'off',
    'addListener',
    'removeListener',
    'removeAllListeners',
    'listenerCount',
    'prependListener',
    'consoleMessages',
    'pageErrors',
    'requests',
    'requestGC',
    'coverage',
    'setExtraHTTPHeaders',
    'dispatchEvent',
    'setChecked',
    'tap',
    'type',
  ],
  BrowserContext: [
    'on',
    'once',
    'off',
    'addListener',
    'removeListener',
    'prependListener',
    'removeAllListeners',
    'listenerCount',
    'backgroundPages',
    'setStorageState',
    'setHTTPCredentials',
    'browser',
  ],
  Browser: [
    'newContext',
    'newPage',
    'contexts',
    'browserType',
    'version',
    'isConnected',
    'close',
    'on',
    'once',
    'off',
    'addListener',
    'removeListener',
    'prependListener',
    'removeAllListeners',
    'listenerCount',
  ],
  Clock: [
    'install',
    'fastForward',
    'pauseAt',
    'resume',
    'runFor',
    'setFixedTime',
    'setSystemTime',
  ],
  BrowserType: [
    'name',
    'launch',
    'launchPersistentContext',
    'launchServer',
    'connect',
    'connectOverCDP',
    'executablePath',
  ],
  BrowserServer: [
    'wsEndpoint',
    'process',
    'close',
    'kill',
    'on',
    'once',
    'off',
    'addListener',
    'removeListener',
    'prependListener',
  ],
  Locator: [
    'locator',
    'describe',
    'frameLocator',
    'contentFrame',
    'toString',
    'page',
    'click',
    'fill',
    'dispatchEvent',
    'setChecked',
    'tap',
    'type',
  ],
};

test('Public API parity surface: all required Klarteq batch-1 members are declared in dist/index.d.ts', () => {
  const prDts = fs.readFileSync(playrightDtsPath, 'utf8');
  for (const [iface, required] of Object.entries(REQUIRED_PARITY_MEMBERS)) {
    const members = extractInterfaceMembers(prDts, iface);
    const missing = required.filter((m) => !members.has(m));
    assert.deepEqual(missing, [], `${iface} is missing required public members in dist/index.d.ts`);
  }
  assert.match(prDts, /export declare class TimeoutError extends Error/);
  assert.match(prDts, /export declare const errors:/);
  assert.match(prDts, /export interface ClientCertificate \{/);
});

test('Public API parity surface vs installed Playwright types (coverage report & regression guard)', (t) => {
  if (!fs.existsSync(pwCoreDtsPath) || !fs.existsSync(pwTestDtsPath)) {
    t.skip('Playwright upstream types not installed under bench/upstream/node_modules');
    return;
  }
  const prDts = fs.readFileSync(playrightDtsPath, 'utf8');
  const pwCoreDts = fs.readFileSync(pwCoreDtsPath, 'utf8');
  const pwTestDts = fs.readFileSync(pwTestDtsPath, 'utf8');

  const targets = [
    ['Page', pwCoreDts],
    ['Request', pwCoreDts],
    ['Response', pwCoreDts],
    ['Browser', pwCoreDts],
    ['BrowserContext', pwCoreDts],
    ['Clock', pwCoreDts],
    ['TestInfo', pwTestDts],
    ['Locator', pwCoreDts],
  ];

  // Expected maximum missing count per interface vs Playwright v1.56.1 (monotonically non-increasing).
  const maxMissingBudget = {
    Page: 1,
    Request: 0,
    Response: 0,
    Browser: 0,
    BrowserContext: 0,
    Clock: 0,
    TestInfo: 0,
    Locator: 0,
  };

  for (const [iface, pwSrc] of targets) {
    const pwMembers = extractInterfaceMembers(pwSrc, iface);
    const prMembers = extractInterfaceMembers(prDts, iface);
    const missing = [...pwMembers].filter((m) => !prMembers.has(m)).sort();
    const coveragePct = pwMembers.size === 0 ? 100 : Math.round(((pwMembers.size - missing.length) / pwMembers.size) * 100);
    assert.ok(
      missing.length <= maxMissingBudget[iface],
      `${iface} parity regressed (${coveragePct}% coverage; ${missing.length} > budget ${maxMissingBudget[iface]}): missing [${missing.join(', ')}]`
    );
  }
});

/**
 * Extracts option keys from a Playwright method signature in `.d.ts`, supporting BOTH
 * inline object literal types (`options?: { trial?: boolean; }`) AND named interface types
 * (`options?: BrowserContextOptions`).
 */
function extractPlaywrightMethodOptionKeys(dtsSource, interfaceName, methodName) {
  const ifaceRe = new RegExp(`(?:export\\s+)?(?:declare\\s+)?interface\\s+${interfaceName}(?:<[^>]*>)?(?:\\s+extends\\s+[^{]+)?\\s*\\{`);
  const im = ifaceRe.exec(dtsSource);
  assert.ok(im, `Could not find interface ${interfaceName}`);
  let idx = im.index + im[0].length;
  let depth = 1;
  let block = '';
  while (idx < dtsSource.length && depth > 0) {
    const ch = dtsSource[idx++];
    if (ch === '{') depth++;
    else if (ch === '}') {
      depth--;
      if (depth === 0) break;
    }
    block += ch;
  }
  const stripped = block
    .replace(/\/\*[\s\S]*?\*\//g, (s) => s.replace(/[^\n]/g, ' '))
    .replace(/\/\/[^\n]*/g, '');

  const keys = new Set();
  // 1. Inline object literal options: `method<T>(..., options?: { ... })`
  const sigRe = new RegExp(`\\b${methodName}(?:<[^>()]*>)?\\s*\\(([^;]*?)options\\??\\s*:\\s*\\{`, 'g');
  let m;
  while ((m = sigRe.exec(stripped)) !== null) {
    let i = m.index + m[0].length;
    let d = 1;
    let optBody = '';
    while (i < stripped.length && d > 0) {
      const c = stripped[i++];
      if (c === '{') d++;
      else if (c === '}') {
        d--;
        if (d === 0) break;
      }
      optBody += c;
    }
    let bd = 0;
    let pd = 0;
    for (const rawLine of optBody.split('\n')) {
      const line = rawLine.trim();
      if (bd === 0 && pd === 0 && line.length > 0) {
        const km = /^([A-Za-z_$][\w$]*)\??\s*:/.exec(line);
        if (km) keys.add(km[1]);
      }
      for (const c of rawLine) {
        if (c === '{') bd++;
        else if (c === '}') bd = Math.max(0, bd - 1);
        else if (c === '(') pd++;
        else if (c === ')') pd = Math.max(0, pd - 1);
      }
    }
  }
  // 2. Named interface options: `method<T>(..., options?: BrowserContextOptions)`
  const namedRe = new RegExp(`\\b${methodName}(?:<[^>()]*>)?\\s*\\(([^;]*?)options\\??\\s*:\\s*([A-Z][A-Za-z0-9_$]*)`, 'g');
  while ((m = namedRe.exec(stripped)) !== null) {
    const typeName = m[2];
    try {
      for (const k of extractInterfaceMembers(dtsSource, typeName)) {
        keys.add(k);
      }
    } catch {
      // Ignore non-interface type aliases (e.g. union types).
    }
  }
  return keys;
}

test('Every SUPPORTED_OPTIONS entry is wired to assertSupportedOptions() in packages/test/src', () => {
  const srcDir = path.resolve(__dirname, '../src');
  const allSrc = fs
    .readdirSync(srcDir)
    .filter((f) => f.endsWith('.ts') && f !== 'optionGuard.ts')
    .map((f) => fs.readFileSync(path.join(srcDir, f), 'utf8'))
    .join('\n');

  const unwired = Object.keys(SUPPORTED_OPTIONS).filter(
    (key) => !allSrc.includes(`assertSupportedOptions('${key}'`)
  );
  assert.deepEqual(
    unwired,
    [],
    `SUPPORTED_OPTIONS has dead entries never called via assertSupportedOptions(): [${unwired.join(', ')}]`
  );
});

test('Method options parity vs Playwright types & strict unsupported-option rejection', (t) => {
  // 1. Strict unsupported-option guard MUST throw a clear error naming the offending option.
  assert.throws(
    () => assertSupportedOptions('locator.click', { trial: true, bogusOption: 1 }),
    /unsupported option "bogusOption" in locator\.click\(\)/
  );
  assert.throws(
    () => assertSupportedOptions('context.clearCookies', { name: 'a', expiresAfter: 123 }),
    /unsupported option "expiresAfter" in context\.clearCookies\(\)/
  );
  assert.throws(
    () => assertSupportedOptions('browser.newContext', { reducedMotion: 'reduce', unknownFlag: true }),
    /unsupported option "unknownFlag" in browser\.newContext\(\)/
  );
  // Inherited enumerable prototype keys and JSON-parsed own `__proto__` MUST also be rejected.
  assert.throws(
    () => assertSupportedOptions('locator.click', Object.create({ unsupportedInherited: 1 })),
    /unsupported option "unsupportedInherited" in locator\.click\(\)/
  );
  assert.throws(
    () => assertSupportedOptions('locator.click', JSON.parse('{"__proto__": 1}')),
    /unsupported option "__proto__" in locator\.click\(\)/
  );
  // Defined supported keys and undefined keys must pass cleanly.
  assert.doesNotThrow(() =>
    assertSupportedOptions('locator.click', { trial: true, position: { x: 1, y: 2 }, bogus: undefined })
  );

  // 2. Compare PlayRight's runtime-supported option keys against Playwright's `.d.ts` option keys.
  if (!fs.existsSync(pwCoreDtsPath) || !fs.existsSync(pwTestDtsPath)) {
    t.skip('Playwright upstream types not installed under bench/upstream/node_modules');
    return;
  }
  const pwCoreDts = fs.readFileSync(pwCoreDtsPath, 'utf8');
  const pwTestDts = fs.readFileSync(pwTestDtsPath, 'utf8');

  const optionChecks = [
    ['browserType.launch', pwCoreDts, 'BrowserType', 'launch', 15],
    ['browserType.launchPersistentContext', pwCoreDts, 'BrowserType', 'launchPersistentContext', 15],
    ['browserType.launchServer', pwCoreDts, 'BrowserType', 'launchServer', 8],
    ['browserType.connect', pwCoreDts, 'BrowserType', 'connect', 2],
    ['browserType.connectOverCDP', pwCoreDts, 'BrowserType', 'connectOverCDP', 1],
    ['request.newContext', pwCoreDts, 'APIRequest', 'newContext', 3],
    ['clock.install', pwCoreDts, 'Clock', 'install', 0],
    ['browser.newContext', pwCoreDts, 'Browser', 'newContext', 17],
    ['context.clearCookies', pwCoreDts, 'BrowserContext', 'clearCookies', 0],
    ['context.grantPermissions', pwCoreDts, 'BrowserContext', 'grantPermissions', 0],
    ['context.storageState', pwCoreDts, 'BrowserContext', 'storageState', 0],
    ['context.route', pwCoreDts, 'BrowserContext', 'route', 0],
    ['context.routeFromHAR', pwCoreDts, 'BrowserContext', 'routeFromHAR', 0],
    ['page.route', pwCoreDts, 'Page', 'route', 0],
    ['page.emulateMedia', pwCoreDts, 'Page', 'emulateMedia', 0],
    ['page.waitForURL', pwCoreDts, 'Page', 'waitForURL', 0],
    ['page.waitForSelector', pwCoreDts, 'Page', 'waitForSelector', 0],
    ['frame.waitForSelector', pwCoreDts, 'Frame', 'waitForSelector', 0],
    ['page.screenshot', pwCoreDts, 'Page', 'screenshot', 1],
    ['locator.filter', pwCoreDts, 'Locator', 'filter', 0],
    ['locator.getByRole', pwCoreDts, 'Locator', 'getByRole', 0],
    ['locator.click', pwCoreDts, 'Locator', 'click', 2],
    ['locator.dblclick', pwCoreDts, 'Locator', 'dblclick', 2],
    ['locator.hover', pwCoreDts, 'Locator', 'hover', 0],
    ['locator.tap', pwCoreDts, 'Locator', 'tap', 0],
    ['locator.check', pwCoreDts, 'Locator', 'check', 0],
    ['locator.uncheck', pwCoreDts, 'Locator', 'uncheck', 0],
    ['locator.setChecked', pwCoreDts, 'Locator', 'setChecked', 0],
    ['locator.waitFor', pwCoreDts, 'Locator', 'waitFor', 0],
    ['locator.dragTo', pwCoreDts, 'Locator', 'dragTo', 4],
    ['expect.toBeVisible', pwTestDts, 'LocatorAssertions', 'toBeVisible', 0],
    ['expect.toContainText', pwTestDts, 'LocatorAssertions', 'toContainText', 0],
    ['expect.toHaveAttribute', pwTestDts, 'LocatorAssertions', 'toHaveAttribute', 0],
    ['expect.toHaveURL', pwTestDts, 'PageAssertions', 'toHaveURL', 0],
    ['expect.toHaveTitle', pwTestDts, 'PageAssertions', 'toHaveTitle', 0],
  ];

  for (const [key, src, iface, method, maxMissing] of optionChecks) {
    const pwKeys = extractPlaywrightMethodOptionKeys(src, iface, method);
    assert.ok(pwKeys.size > 0, `Expected Playwright ${iface}.${method} to declare option keys`);
    const prKeys = new Set(SUPPORTED_OPTIONS[key]);
    const missing = [...pwKeys].filter((k) => !prKeys.has(k)).sort();
    assert.ok(
      missing.length <= maxMissing,
      `${key} option parity regressed (${missing.length} > budget ${maxMissing}): missing [${missing.join(', ')}]`
    );
  }
});

test('Structured evaluate codec preserves key order, special values, cross-realm types, and resists untrusted payloads', () => {
  const serialize = new Function(`return ${BROWSER_SERIALIZE_RESULT_EXPR}`)();
  const cyclic = { name: 'root' };
  cyclic.self = cyclic;

  const input = {
    b: 1,
    a: 2,
    u: undefined,
    n: Number.NaN,
    z: -0,
    i: Number.POSITIVE_INFINITY,
    ni: Number.NEGATIVE_INFINITY,
    d: new Date(0),
    badDate: new Date(Number.NaN),
    m: new Map([[1, 2]]),
    s: new Set([1, 'two']),
    bi: 10n,
    r: /abc/gi,
    e: new Error('boom'),
    url: new URL('http://example.test/path'),
    u8: new Uint8Array([7, 8, 9]),
    prefixedString: `${EVALUATE_RESULT_PREFIX}literal-not-encoded`,
    cyclic,
  };
  const decoded = decodeEvaluateResult(serialize(input));
  assert.deepEqual(Object.keys(decoded), Object.keys(input));
  assert.equal('u' in decoded, true);
  assert.equal(decoded.u, undefined);
  assert.equal(Number.isNaN(decoded.n), true);
  assert.equal(Object.is(decoded.z, -0), true);
  assert.equal(decoded.i, Number.POSITIVE_INFINITY);
  assert.equal(decoded.ni, Number.NEGATIVE_INFINITY);
  assert.ok(decoded.d instanceof Date && decoded.d.getTime() === 0);
  assert.ok(decoded.badDate instanceof Date && Number.isNaN(decoded.badDate.getTime()));
  assert.ok(decoded.m instanceof Map && decoded.m.get(1) === 2);
  assert.ok(decoded.s instanceof Set && decoded.s.has(1) && decoded.s.has('two'));
  assert.equal(decoded.bi, 10n);
  assert.ok(decoded.r instanceof RegExp && decoded.r.source === 'abc' && decoded.r.flags === 'gi');
  assert.ok(decoded.e instanceof Error && decoded.e.message === 'boom');
  assert.ok(decoded.url instanceof URL && decoded.url.href === 'http://example.test/path');
  assert.ok(decoded.u8 instanceof Uint8Array && decoded.u8[1] === 8);
  assert.equal(decoded.prefixedString, `${EVALUATE_RESULT_PREFIX}literal-not-encoded`);
  assert.equal(decoded.cyclic.self, decoded.cyclic);

  // Cross-realm built-ins (e.g. values from an iframe realm) must NOT collapse to `{}`.
  const otherRealm = vm.createContext({});
  const cross = vm.runInContext(
    `({
      d: new Date(12345),
      r: /foo/i,
      e: new Error('iframe-err'),
      m: new Map([['k', 42]]),
      s: new Set(['x']),
      u8: new Uint8Array([1, 2, 3]),
    })`,
    otherRealm
  );
  const decodedCross = decodeEvaluateResult(serialize(cross));
  assert.ok(decodedCross.d instanceof Date && decodedCross.d.getTime() === 12345);
  assert.ok(decodedCross.r instanceof RegExp && decodedCross.r.source === 'foo' && decodedCross.r.flags === 'i');
  assert.ok(decodedCross.e instanceof Error && decodedCross.e.message === 'iframe-err');
  assert.ok(decodedCross.m instanceof Map && decodedCross.m.get('k') === 42);
  assert.ok(decodedCross.s instanceof Set && decodedCross.s.has('x'));
  assert.ok(decodedCross.u8 instanceof Uint8Array && decodedCross.u8[2] === 3);

  // Security 1: `["__proto__"]` array key bypass MUST throw and never mutate Object prototype.
  assert.throws(
    () =>
      decodeEvaluateResult(
        EVALUATE_RESULT_PREFIX +
          JSON.stringify({
            __prT: 'obj',
            id: 1,
            k: [[['__proto__'], { __prT: 'obj', id: 2, k: [['isAdmin', true]] }]],
          })
      ),
    /invalid object entry/
  );
  // Own string `"__proto__"` stays an own property and keeps Object.prototype intact.
  const ownProto = decodeEvaluateResult(
    EVALUATE_RESULT_PREFIX +
      JSON.stringify({
        __prT: 'obj',
        id: 1,
        k: [['__proto__', { __prT: 'obj', id: 2, k: [['isAdmin', true]] }]],
      })
  );
  assert.equal(Object.getPrototypeOf(ownProto), Object.prototype);
  assert.equal(ownProto.isAdmin, undefined);
  assert.equal(Object.getOwnPropertyDescriptor(ownProto, '__proto__')?.value?.isAdmin, true);

  // Security 2: Main-world `Object.prototype.toJSON` & `JSON.stringify` hijack CANNOT forge tags.
  const origStringify = JSON.stringify;
  Object.prototype.toJSON = function () {
    return { __prT: 'r', s: '(a+)+$', f: 'g' };
  };
  JSON.stringify = () => '{"__prT":"r","s":"hijacked","f":"g"}';
  let hijacked;
  try {
    hijacked = decodeEvaluateResult(serialize({ hello: 'world' }));
  } finally {
    delete Object.prototype.toJSON;
    JSON.stringify = origStringify;
  }
  assert.deepEqual(hijacked, { hello: 'world' });

  // Security 2b: Patched main-world built-ins (Map.set, Object.keys, String.charCodeAt/charAt,
  // Array iterator, RegExp.exec) must NOT be invoked by BROWSER_SERIALIZE_RESULT_EXPR (r2 / a9).
  const traps = [];
  const origMapSet = Map.prototype.set;
  const origObjKeys = Object.keys;
  const origCharCodeAt = String.prototype.charCodeAt;
  const origCharAt = String.prototype.charAt;
  const origArrIter = Array.prototype[Symbol.iterator];
  const origRegExpExec = RegExp.prototype.exec;
  Map.prototype.set = function (...a) { traps.push('Map.set'); return origMapSet.apply(this, a); };
  Object.keys = function (...a) { traps.push('Object.keys'); return origObjKeys.apply(this, a); };
  String.prototype.charCodeAt = function (...a) { traps.push('charCodeAt'); return origCharCodeAt.apply(this, a); };
  String.prototype.charAt = function (...a) { traps.push('charAt'); return origCharAt.apply(this, a); };
  Array.prototype[Symbol.iterator] = function (...a) { traps.push('arrIter'); return origArrIter.apply(this, a); };
  RegExp.prototype.exec = function (...a) { traps.push('reExec'); return origRegExpExec.apply(this, a); };
  let patchedWire;
  try {
    patchedWire = serialize({
      secret: 'val\n\t\x00"\\',
      arr: ['a', 'b'],
      u: new URL('http://example.test/x'),
    });
  } finally {
    Map.prototype.set = origMapSet;
    Object.keys = origObjKeys;
    String.prototype.charCodeAt = origCharCodeAt;
    String.prototype.charAt = origCharAt;
    Array.prototype[Symbol.iterator] = origArrIter;
    RegExp.prototype.exec = origRegExpExec;
  }
  assert.deepEqual(traps, []);
  const patchedDecoded = decodeEvaluateResult(patchedWire);
  assert.equal(patchedDecoded.secret, 'val\n\t\x00"\\');
  assert.deepEqual(patchedDecoded.arr, ['a', 'b']);
  assert.equal(patchedDecoded.u.href, 'http://example.test/x');

  // Security 3: Deep nesting DoS throws controlled depth error instead of stack overflow.
  let nested = 'x';
  for (let i = 0; i < 400; i++) nested = { __prT: 'arr', v: [nested] };
  assert.throws(
    () => decodeEvaluateResult(EVALUATE_RESULT_PREFIX + JSON.stringify(nested)),
    /maximum nesting depth/
  );

  // Security 4: Malformed map entries, invalid BigInt/RegExp/URL, and unknown tags fail closed.
  assert.throws(
    () => decodeEvaluateResult(EVALUATE_RESULT_PREFIX + JSON.stringify({ __prT: 'map', v: ['bad'] })),
    /invalid Map entry/
  );
  assert.throws(
    () => decodeEvaluateResult(EVALUATE_RESULT_PREFIX + JSON.stringify({ __prT: 'bi', v: 'not-a-num' })),
    /invalid BigInt/
  );
  assert.throws(
    () => decodeEvaluateResult(EVALUATE_RESULT_PREFIX + JSON.stringify({ __prT: 'r', s: '[', f: '' })),
    /invalid RegExp/
  );
  assert.throws(
    () => decodeEvaluateResult(EVALUATE_RESULT_PREFIX + JSON.stringify({ __prT: 'url', v: 'not a url' })),
    /malformed URL/
  );
  assert.throws(
    () => decodeEvaluateResult(EVALUATE_RESULT_PREFIX + JSON.stringify({ __prT: 'bogus' })),
    /unknown evaluate wire tag/
  );

  // Expression wrapper helper distinguishes object-literal expressions from multi-statement scripts.
  assert.equal(canWrapAsExpression('({ b: 1, a: 2, n: NaN })'), true);
  assert.equal(canWrapAsExpression('(() => ({ b: 1, a: 2 }))()'), true);
  assert.equal(canWrapAsExpression('const x = 1; x + 2'), false);
});
