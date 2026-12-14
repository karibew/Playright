import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { pathToFileURL } from 'node:url';
import {
  parseAriaTemplate,
  parseYaml,
  unshiftAriaTemplate,
  type AriaTemplateRoleNode,
} from '../src/ariaTemplate.ts';
import {
  setActiveExpectContext,
  type ActiveExpectContext,
} from '../src/expect.ts';
import { expect } from '../src/index.ts';
import { LocatorImpl } from '../src/locator.ts';
import { PageImpl } from '../src/page.ts';
import { PlayRightRpcError, type DaemonClient } from '../src/ipc.ts';

function makeExpectContext(
  tmpDir: string,
  overrides: Partial<ActiveExpectContext> = {}
): ActiveExpectContext {
  const specFile = path.join(tmpDir, 'aria.spec.ts');
  const snapshotDir = overrides.snapshotDir ?? '__screenshots__';
  return {
    testInfo: {
      title: 'aria snapshot test',
      titlePath: ['suite', 'aria snapshot test'],
      file: specFile,
      line: 1,
      retry: 0,
      projectName: 'chromium',
      project: { name: 'chromium', use: {} },
      workerIndex: 0,
      parallelIndex: 0,
      repeatEachIndex: 0,
      outputDir: path.join(tmpDir, 'test-results'),
      snapshotPath: (...segments: string[]) =>
        path.join(tmpDir, snapshotDir, path.basename(specFile), ...segments),
      timeout: 30_000,
      expectedStatus: 'passed',
      attachments: [],
      annotations: [],
      tags: [],
      attach: async () => {},
      outputPath: (...p: string[]) => path.join(tmpDir, 'test-results', ...p),
    },
    engine: 'chromium',
    updateSnapshots: false,
    defaultExpectTimeout: 5000,
    snapshotDir,
    softErrors: [],
    ...overrides,
  };
}

interface RecordedRpcCall {
  sessionId: string;
  cmd: string;
  params: Record<string, unknown>;
}

function makeFakeClient(handlers: {
  ariaSnapshot: () => string;
  assertLocator?: (params: Record<string, unknown>) => void;
}) {
  const calls: RecordedRpcCall[] = [];
  const client = {
    send: async (sessionId: string, cmd: string, params: Record<string, unknown>) => {
      calls.push({ sessionId, cmd, params });
      if (cmd === 'locator_query') {
        const query = params.query as { query?: string } | undefined;
        if (query?.query === 'aria_snapshot') {
          return { ok: true, data: { payload: handlers.ariaSnapshot() } };
        }
      }
      if (cmd === 'assert_locator') {
        if (handlers.assertLocator) {
          handlers.assertLocator(params);
        }
        return { ok: true, data: {} };
      }
      throw new Error(`Unexpected RPC command in test: ${cmd}`);
    },
  } as unknown as DaemonClient;
  return { client, calls };
}

function makeFakeLocator(client: DaemonClient, selector = '#app') {
  return new LocatorImpl(client, 'sess-1', [{ kind: 'css', selector }]);
}

function makeFakePage(client: DaemonClient) {
  return new PageImpl(client, '/tmp/fake.sock', 'sess-1', {});
}

describe('ariaTemplate YAML 1.2 parser', () => {
  it('parses flow sequences, flow mappings, single-pair flow mappings, and trailing commas', () => {
    const t1 = parseAriaTemplate('[button "OK", link "Home",]') as AriaTemplateRoleNode;
    assert.equal(t1.role, 'fragment');
    assert.equal(t1.children?.length, 2);
    assert.deepEqual(t1.children?.[0], { kind: 'role', role: 'button', name: 'OK' });
    assert.deepEqual(t1.children?.[1], { kind: 'role', role: 'link', name: 'Home' });

    const t2 = parseAriaTemplate('- list: [listitem: A, listitem: B,]') as AriaTemplateRoleNode;
    assert.equal(t2.role, 'list');
    assert.equal(t2.children?.length, 2);
    assert.deepEqual(t2.children?.[0], {
      kind: 'role',
      role: 'listitem',
      name: '',
      children: [{ kind: 'text', text: { raw: 'A', normalized: 'A' } }],
    });
    assert.deepEqual(t2.children?.[1], {
      kind: 'role',
      role: 'listitem',
      name: '',
      children: [{ kind: 'text', text: { raw: 'B', normalized: 'B' } }],
    });

    const t3 = parseAriaTemplate(`
      - list:
          [
            { /children: equal }, # strict mode
            { listitem: "First" },
            { listitem: "Second" },
          ]
    `) as AriaTemplateRoleNode;
    assert.equal(t3.role, 'list');
    assert.equal(t3.containerMode, 'equal');
    assert.equal(t3.children?.length, 2);

    const t4 = parseAriaTemplate('- { heading "Title": "Hello" }') as AriaTemplateRoleNode;
    assert.equal(t4.role, 'heading');
    assert.equal(t4.name, 'Title');
    assert.deepEqual(t4.children, [{ kind: 'text', text: { raw: 'Hello', normalized: 'Hello' } }]);
  });

  it('parses literal (|, |-, |+, |2) and folded (>, >-, >+) block scalars', () => {
    const literalClip = parseAriaTemplate(unshiftAriaTemplate(`
      - paragraph: |
          line 1
          line 2
    `)) as AriaTemplateRoleNode;
    assert.deepEqual(literalClip.children?.[0], {
      kind: 'text',
      text: { raw: 'line 1\nline 2\n', normalized: 'line 1 line 2' },
    });

    const literalStrip = parseAriaTemplate(unshiftAriaTemplate(`
      - paragraph: |- # strip trailing newline
          line 1

          line 2
    `)) as AriaTemplateRoleNode;
    assert.deepEqual(literalStrip.children?.[0], {
      kind: 'text',
      text: { raw: 'line 1\n\nline 2', normalized: 'line 1 line 2' },
    });

    const literalKeep = parseAriaTemplate(
      '- paragraph: |+\n    hello\n\n'
    ) as AriaTemplateRoleNode;
    assert.deepEqual(literalKeep.children?.[0], {
      kind: 'text',
      text: { raw: 'hello\n\n', normalized: 'hello' },
    });

    const explicitIndent = parseAriaTemplate(
      '- paragraph: |2-\n      indented\n    normal'
    ) as AriaTemplateRoleNode;
    assert.deepEqual(explicitIndent.children?.[0], {
      kind: 'text',
      text: { raw: '  indented\nnormal', normalized: 'indented normal' },
    });

    const folded = parseAriaTemplate(unshiftAriaTemplate(`
      - paragraph: >-
          hello
          world

          second paragraph
    `)) as AriaTemplateRoleNode;
    assert.deepEqual(folded.children?.[0], {
      kind: 'text',
      text: { raw: 'hello world\nsecond paragraph', normalized: 'hello world second paragraph' },
    });

    const foldedMoreIndented = parseAriaTemplate(
      '- paragraph: >-\n    first\n      code line\n    last'
    ) as AriaTemplateRoleNode;
    assert.deepEqual(foldedMoreIndented.children?.[0], {
      kind: 'text',
      text: { raw: 'first\n  code line\nlast', normalized: 'first code line last' },
    });

    const seqBlockScalar = parseAriaTemplate(
      '- |-\n  heading "Welcome"'
    ) as AriaTemplateRoleNode;
    assert.equal(seqBlockScalar.role, 'heading');
    assert.equal(seqBlockScalar.name, 'Welcome');
  });

  it('parses anchors, aliases, and merge keys (<<)', () => {
    const scalarAlias = parseAriaTemplate(unshiftAriaTemplate(`
      - &btn button "OK"
      - *btn
    `)) as AriaTemplateRoleNode;
    assert.equal(scalarAlias.role, 'fragment');
    assert.equal(scalarAlias.children?.length, 2);
    assert.deepEqual(scalarAlias.children?.[0], { kind: 'role', role: 'button', name: 'OK' });
    assert.deepEqual(scalarAlias.children?.[1], { kind: 'role', role: 'button', name: 'OK' });

    const seqAlias = parseAriaTemplate(unshiftAriaTemplate(`
      - list "First": &items
        - listitem: A
        - listitem: B
      - list "Second": *items
    `)) as AriaTemplateRoleNode;
    assert.equal(seqAlias.role, 'fragment');
    assert.equal(seqAlias.children?.length, 2);
    const secondList = seqAlias.children?.[1] as AriaTemplateRoleNode;
    assert.equal(secondList.role, 'list');
    assert.equal(secondList.name, 'Second');
    assert.equal(secondList.children?.length, 2);

    const mapAlias = parseAriaTemplate(unshiftAriaTemplate(`
      - &nav
        navigation:
          - link "Home"
      - *nav
    `)) as AriaTemplateRoleNode;
    assert.equal(mapAlias.role, 'fragment');
    assert.equal(mapAlias.children?.length, 2);
    assert.equal((mapAlias.children?.[1] as AriaTemplateRoleNode).role, 'navigation');

    const flowAlias = parseAriaTemplate(
      '- list "One": &f [listitem: X, listitem: Y]\n- list "Two": *f'
    ) as AriaTemplateRoleNode;
    assert.equal(flowAlias.children?.length, 2);
    assert.equal((flowAlias.children?.[1] as AriaTemplateRoleNode).children?.length, 2);

    const blockScalarAlias = parseAriaTemplate(unshiftAriaTemplate(`
      - paragraph: &bio |-
          Hello
          World
      - paragraph: *bio
    `)) as AriaTemplateRoleNode;
    assert.equal(blockScalarAlias.children?.length, 2);
    assert.deepEqual(
      (blockScalarAlias.children?.[1] as AriaTemplateRoleNode).children,
      [{ kind: 'text', text: { raw: 'Hello\nWorld', normalized: 'Hello World' } }]
    );

    const merged = parseYaml(`
base: &base
  a: 1
  b: 2
derived:
  <<: *base
  b: 99
  c: 3
`);
    assert.equal(merged?.kind, 'map');
    const derived = merged.kind === 'map' ? merged.entries[1].value : null;
    assert.equal(derived?.kind, 'map');
    if (derived?.kind === 'map') {
      const asObj = Object.fromEntries(
        derived.entries.map((e) => [String(e.key.value), e.value.kind === 'scalar' ? e.value.value : null])
      );
      assert.deepEqual(asObj, { a: 1, b: 99, c: 3 });
    }

    assert.throws(() => parseAriaTemplate('- *missing'), /Undefined alias \*missing/);
  });

  it('parses compact nested sequences (- - item), tags, multi-line scalars, and document markers', () => {
    const nested = parseYaml('- - a\n  - b\n- - - c');
    assert.equal(nested?.kind, 'seq');
    if (nested?.kind === 'seq') {
      assert.equal(nested.items.length, 2);
      assert.equal(nested.items[0].kind, 'seq');
      if (nested.items[0].kind === 'seq') {
        assert.equal(nested.items[0].items.length, 2);
      }
      assert.equal(nested.items[1].kind, 'seq');
    }
    // Aria template semantics still reject sequence-of-sequence with Playwright's message (not YAML error)
    assert.throws(
      () => parseAriaTemplate('- - button "OK"'),
      /Sequence items should be strings or maps/
    );

    // Tags like !!str prevent plain-scalar coercion
    const tagged = parseAriaTemplate(unshiftAriaTemplate(`
      - link "Docs":
        - text: !!str 42
        - /url: !!str true
    `)) as AriaTemplateRoleNode;
    assert.deepEqual(tagged.children?.[0], {
      kind: 'text',
      text: { raw: '42', normalized: '42' },
    });
    assert.deepEqual(tagged.props?.url, { raw: 'true', normalized: 'true' });

    // Multi-line double-quoted, single-quoted, and plain scalars
    const multiQuoted = parseAriaTemplate(`
- paragraph: "hello
    world"
- paragraph: 'foo
    ''bar'''
- paragraph: first line
    second line
`) as AriaTemplateRoleNode;
    assert.equal(multiQuoted.children?.length, 3);
    assert.equal((multiQuoted.children?.[0] as AriaTemplateRoleNode).children?.[0]?.kind, 'text');
    assert.deepEqual(
      ((multiQuoted.children?.[0] as AriaTemplateRoleNode).children?.[0] as { text: { raw: string } }).text.raw,
      'hello world'
    );
    assert.deepEqual(
      ((multiQuoted.children?.[1] as AriaTemplateRoleNode).children?.[0] as { text: { raw: string } }).text.raw,
      "foo 'bar'"
    );
    assert.deepEqual(
      ((multiQuoted.children?.[2] as AriaTemplateRoleNode).children?.[0] as { text: { raw: string } }).text.raw,
      'first line second line'
    );

    // Document markers --- and ...
    const withMarkers = parseAriaTemplate(`---
- heading /Welcome, \\d+/ [level=1]
- checkbox "Agree" [checked=mixed] [disabled]
- button "Save" [pressed=true] [active]
- textbox "Email" [invalid=spelling]:
  - /placeholder: you@example.com
- /children: deep-equal
...
`) as AriaTemplateRoleNode;
    assert.equal(withMarkers.role, 'fragment');
    assert.equal(withMarkers.containerMode, 'deep-equal');
    assert.equal(withMarkers.children?.length, 4);
    const h = withMarkers.children?.[0] as AriaTemplateRoleNode;
    assert.deepEqual(h.name, { pattern: 'Welcome, \\d+' });
    assert.equal(h.level, 1);
    const cb = withMarkers.children?.[1] as AriaTemplateRoleNode;
    assert.equal(cb.checked, 'mixed');
    assert.equal(cb.disabled, true);
    const btn = withMarkers.children?.[2] as AriaTemplateRoleNode;
    assert.equal(btn.pressed, true);
    assert.equal(btn.active, true);
    const tb = withMarkers.children?.[3] as AriaTemplateRoleNode;
    assert.equal(tb.invalid, 'spelling');
    assert.deepEqual(tb.props?.placeholder, { raw: 'you@example.com', normalized: 'you@example.com' });
  });

  it('rejects tabs as indentation, non-sequence roots, invalid regexes, and unsupported attributes', () => {
    assert.throws(() => parseAriaTemplate('\t- button'), /Tabs are not allowed/);
    assert.throws(() => parseAriaTemplate('heading: Hi'), /Aria snapshot must be a YAML sequence/);
    assert.throws(() => parseAriaTemplate('- heading /(/'), /Invalid regular expression/);
    assert.throws(() => parseAriaTemplate('- button [unknown=1]'), /Unsupported attribute \[unknown\]/);
  });
});

describe('expect().toMatchAriaSnapshot() with .aria.yml snapshot files', () => {
  it('creates missing snapshot file, matches on subsequent run, fails on diff, and updates with updateSnapshots', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-aria-snap-'));
    const ctx = makeExpectContext(tmp, { updateSnapshots: false });
    setActiveExpectContext(ctx);

    let currentAria = '- heading "Dashboard" [level=1]\n- button "Save"';
    let shouldMatch = true;
    const { client, calls } = makeFakeClient({
      ariaSnapshot: () => currentAria,
      assertLocator: (params) => {
        if (!shouldMatch) {
          throw new PlayRightRpcError({
            code: 'ASSERTION_FAILED',
            message: `expect(locator).toMatchAriaSnapshot(expected) failed\n\nExpected:\n${(params.assertion as { expected: string }).expected}\n\nReceived:\n${currentAria}`,
            expected: (params.assertion as { expected: string }).expected,
            actual: currentAria,
          });
        }
      },
    });
    const loc = makeFakeLocator(client);

    try {
      const snapFile = ctx.testInfo.snapshotPath('dashboard.aria.yml');

      // 1. Missing snapshot with updateSnapshots=false writes file and throws
      await assert.rejects(
        () => expect(loc).toMatchAriaSnapshot({ name: 'dashboard.aria.yml' }),
        (err: Error) => err.message.includes("A snapshot doesn't exist at") && err.message.includes(snapFile)
      );
      assert.equal(fs.existsSync(snapFile), true);
      assert.equal(fs.readFileSync(snapFile, 'utf8'), `${currentAria}\n`);

      // 2. Subsequent run matches existing snapshot via assert_locator
      await expect(loc).toMatchAriaSnapshot({ name: 'dashboard.aria.yml', timeout: 1234 });
      const assertCall = calls.find((c) => c.cmd === 'assert_locator');
      assert.ok(assertCall);
      assert.equal(assertCall.params.timeout_ms, 1234);
      const payload = assertCall.params.assertion as { assert: string; template: AriaTemplateRoleNode; expected: string };
      assert.equal(payload.assert, 'to_match_aria_snapshot');
      assert.equal(payload.template.role, 'fragment');
      assert.equal(payload.template.children?.length, 2);

      // 3. Mismatch with updateSnapshots=false fails with Snapshot path and records metadata
      shouldMatch = false;
      currentAria = '- heading "Settings" [level=1]';
      await assert.rejects(
        () => expect(loc).toMatchAriaSnapshot({ name: 'dashboard.aria.yml' }),
        (err: Error) => err.message.includes('Snapshot:') && err.message.includes(snapFile)
      );
      assert.equal(ctx.lastActual, currentAria);

      // 4. updateSnapshots=true overwrites mismatched snapshot and passes
      ctx.updateSnapshots = true;
      await expect(loc).toMatchAriaSnapshot({ name: 'dashboard.aria.yml' });
      assert.equal(fs.readFileSync(snapFile, 'utf8'), `${currentAria}\n`);

      // 5. updateSnapshots=true on a brand new nested snapshot creates it and passes
      await expect(loc).toMatchAriaSnapshot({ name: 'nested/dir/fresh.aria.yml' });
      const nestedFile = ctx.testInfo.snapshotPath('nested', 'dir', 'fresh.aria.yml');
      assert.equal(fs.readFileSync(nestedFile, 'utf8'), `${currentAria}\n`);
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('preserves regex templates when updateSnapshots=true and snapshot already matches', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-aria-regex-'));
    const ctx = makeExpectContext(tmp, { updateSnapshots: true });
    setActiveExpectContext(ctx);

    const { client, calls } = makeFakeClient({
      ariaSnapshot: () => '- heading "Welcome, 42" [level=1]',
      assertLocator: () => {
        // Matches regex template
      },
    });
    const loc = makeFakeLocator(client);

    try {
      const snapFile = ctx.testInfo.snapshotPath('welcome.aria.yml');
      const regexTemplate = '- heading /Welcome, \\d+/ [level=1]\n';
      fs.mkdirSync(path.dirname(snapFile), { recursive: true });
      fs.writeFileSync(snapFile, regexTemplate, 'utf8');

      await expect(loc).toMatchAriaSnapshot({ name: 'welcome.aria.yml' });
      // File on disk must NOT be clobbered since the regex template matched
      assert.equal(fs.readFileSync(snapFile, 'utf8'), regexTemplate);
      assert.equal(calls.filter((c) => c.cmd === 'locator_query').length, 0);
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('auto-generates sequential .aria.yml names when name is omitted and appends .aria.yml when extensionless', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-aria-auto-'));
    const ctx = makeExpectContext(tmp, { updateSnapshots: true });
    setActiveExpectContext(ctx);

    let step = 0;
    const { client } = makeFakeClient({
      ariaSnapshot: () => `- button "Step ${++step}"`,
    });
    const loc = makeFakeLocator(client);

    try {
      await expect(loc).toMatchAriaSnapshot();
      await expect(loc).toMatchAriaSnapshot({ timeout: 2000 });
      await expect(loc).toMatchAriaSnapshot({ name: 'sidebar' });

      const firstPath = ctx.testInfo.snapshotPath('suite-aria-snapshot-test-1.aria.yml');
      const secondPath = ctx.testInfo.snapshotPath('suite-aria-snapshot-test-2.aria.yml');
      const thirdPath = ctx.testInfo.snapshotPath('sidebar.aria.yml');

      assert.equal(fs.readFileSync(firstPath, 'utf8'), '- button "Step 1"\n');
      assert.equal(fs.readFileSync(secondPath, 'utf8'), '- button "Step 2"\n');
      assert.equal(fs.readFileSync(thirdPath, 'utf8'), '- button "Step 3"\n');
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('supports expect(page).toMatchAriaSnapshot() with snapshot files, rejects .not, and works with expect.soft', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-aria-page-'));
    const ctx = makeExpectContext(tmp, { updateSnapshots: false });
    setActiveExpectContext(ctx);

    const { client, calls } = makeFakeClient({
      ariaSnapshot: () => '- main:\n  - heading "Home" [level=1]',
    });
    const page = makeFakePage(client);
    const loc = makeFakeLocator(client);

    try {
      // .not with snapshot file is rejected
      await assert.rejects(
        () => expect(loc).not.toMatchAriaSnapshot({ name: 'nope.aria.yml' }),
        /cannot be used with snapshot files/
      );
      await assert.rejects(
        () => expect(page).not.toMatchAriaSnapshot(),
        /cannot be used with snapshot files/
      );

      // .not with inline template string still works
      await expect(loc).not.toMatchAriaSnapshot('- heading "Absent"');
      const lastCall = calls[calls.length - 1];
      assert.equal(lastCall.cmd, 'assert_locator');
      assert.equal(lastCall.params.negate, true);

      // Empty name is rejected
      await assert.rejects(
        () => expect(loc).toMatchAriaSnapshot({ name: '' }),
        /non-empty string/
      );

      // expect.soft records missing snapshot error without throwing
      await expect.soft(page).toMatchAriaSnapshot({ name: 'page.aria.yml' });
      assert.equal(ctx.softErrors?.length, 1);
      assert.match(ctx.softErrors![0].message, /A snapshot doesn't exist at/);
      const pageSnap = ctx.testInfo.snapshotPath('page.aria.yml');
      assert.equal(fs.readFileSync(pageSnap, 'utf8'), '- main:\n  - heading "Home" [level=1]\n');

      // Malformed existing .aria.yml fails with parse error when updateSnapshots=false,
      // and is repaired when updateSnapshots=true
      const badSnap = ctx.testInfo.snapshotPath('broken.aria.yml');
      fs.writeFileSync(badSnap, 'not_a_sequence: true\n', 'utf8');
      await assert.rejects(
        () => expect(loc).toMatchAriaSnapshot({ name: 'broken.aria.yml' }),
        (err: Error) => err.message.includes('broken.aria.yml') && err.message.includes('YAML sequence')
      );
      ctx.updateSnapshots = true;
      await expect(loc).toMatchAriaSnapshot({ name: 'broken.aria.yml' });
      assert.equal(fs.readFileSync(badSnap, 'utf8'), '- main:\n  - heading "Home" [level=1]\n');
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('built dist/index.js and dist/index.d.ts expose AriaSnapshotOptions and file overloads', async () => {
    const distDir = path.resolve(import.meta.dirname, '..', 'dist');
    const distDts = fs.readFileSync(path.join(distDir, 'index.d.ts'), 'utf8');
    assert.match(distDts, /export interface AriaSnapshotOptions extends TimeoutOption/);
    assert.match(distDts, /toMatchAriaSnapshot\(options\?: AriaSnapshotOptions\): Promise<void>;/);

    const distMod = await import(pathToFileURL(path.join(distDir, 'index.js')).href);
    assert.equal(typeof distMod.expect, 'function');
  });
});
