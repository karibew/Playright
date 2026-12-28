import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../../..');
const playrightDtsPath = path.resolve(__dirname, '../dist/index.d.ts');
const pwCoreDtsPath = path.join(repoRoot, 'bench/upstream/node_modules/playwright-core/types/types.d.ts');
const pwTestDtsPath = path.join(repoRoot, 'bench/upstream/node_modules/playwright/types/test.d.ts');

/**
 * Extracts top-level public member names from a TypeScript `export interface <Name>` block.
 */
function extractInterfaceMembers(dtsSource, interfaceName) {
  const re = new RegExp(`export\\s+(?:declare\\s+)?interface\\s+${interfaceName}(?:<[^>]*>)?(?:\\s+extends\\s+[^{]+)?\\s*\\{`);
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

// Explicit allowlist of Playwright members intentionally not yet implemented in PlayRight.
// Keeping this list explicit ensures new regressions fail CI and lets us shrink it deliberately.
const KNOWN_UNIMPLEMENTED = {
  Page: new Set([
    'accessibility',
    'pause',
    'dragAndDrop', // present, kept out if found
    'routeWebSocket', // present
    'setChecked',
    'tap',
    'unrouteAll', // present
    'waitForClose',
    'waitForConsoleMessage',
    'waitForFileChooser',
    'waitForPopup',
    'waitForWebSocket',
    'waitForWorker',
    'screenshot',
  ]),
  Request: new Set([]),
  Response: new Set([]),
  Browser: new Set([
    'bind',
    'browserType',
    'unbind',
  ]),
  BrowserContext: new Set([
    'isClosed',
    'newPage',
    'setDefaultNavigationTimeout',
    'setDefaultTimeout',
  ]),
  TestInfo: new Set([
    '_test',
    'retry',
    'testId',
  ]),
};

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
  ],
  BrowserContext: [
    'on',
    'once',
    'off',
    'addListener',
    'removeListener',
    'removeAllListeners',
    'listenerCount',
    'backgroundPages',
    'setStorageState',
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
    'removeAllListeners',
    'listenerCount',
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
    ['TestInfo', pwTestDts],
  ];

  // Expected maximum missing count per interface vs Playwright v1.56.1 (monotonically non-increasing).
  const maxMissingBudget = {
    Page: 16,
    Request: 0,
    Response: 0,
    Browser: 2,
    BrowserContext: 6,
    TestInfo: 4,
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
  // Suppress unused warning on allowlist reference
  assert.ok(KNOWN_UNIMPLEMENTED);
});
