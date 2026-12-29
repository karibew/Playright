import test from 'node:test';
import assert from 'node:assert/strict';
import { parseCpuTime, parsePs, procKey } from '../lib/ps.mjs';
import { Tracker } from '../lib/tracker.mjs';
import { expand, loadScenario, planAgents } from '../lib/scenario.mjs';
import { reap } from '../lib/reap.mjs';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

test('parseCpuTime reads macOS and Linux formats', () => {
  assert.equal(parseCpuTime('0:00.04'), 0.04);
  assert.equal(parseCpuTime('1:02.50'), 62.5);
  assert.equal(parseCpuTime('01:02:03'), 3723);
  assert.equal(parseCpuTime('1-00:00:01'), 86401);
});

test('parsePs keeps the command with its spacing', () => {
  const out = [
    '  101     1   101  2048   0:01.50 Thu Dec 11 17:32:50 2026 /usr/bin/node  server.mjs --port 4300',
    '  202   101   202 10240   1:00.00 Thu Dec  1 09:05:07 2026 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless',
    '    1     0     1 29664  17:38.98 Thu 10 Dec 12:31:04 2026     /sbin/launchd',
    'garbage line',
  ].join('\n');
  const procs = parsePs(out);
  assert.equal(procs.length, 3);
  assert.equal(procs[2].lstart, 'Thu 10 Dec 12:31:04 2026', 'day-first locales parse too');
  assert.equal(procs[2].command, '/sbin/launchd');
  assert.deepEqual(procs[0], {
    pid: 101, ppid: 1, pgid: 101, rssKb: 2048, cpuSeconds: 1.5,
    lstart: 'Thu Dec 11 17:32:50 2026', command: '/usr/bin/node  server.mjs --port 4300',
  });
  assert.equal(procs[1].lstart, 'Thu Dec 1 09:05:07 2026');
  assert.equal(procs[1].command, '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --headless');
});

const P = (pid, ppid, command, extra = {}) => ({
  pid, ppid, pgid: pid, rssKb: 100, cpuSeconds: 1, lstart: `start-${pid}`, command, ...extra,
});

test('tracker follows children and keeps orphans attributed', () => {
  const t = new Tracker({ categories: [{ name: 'browser', pattern: /chrome/ }] });
  t.addRoot(10);
  t.observe([P(10, 1, 'agent'), P(12, 11, 'chrome renderer'), P(11, 10, 'chrome')]);
  assert.equal(t.tracked.size, 3, 'a child listed before its parent is still attributed');
  // The agent dies: chrome is reparented to pid 1 but keeps its pid and start time.
  const after = [P(11, 1, 'chrome'), P(12, 11, 'chrome renderer'), P(99, 1, 'unrelated')];
  t.observe(after);
  assert.deepEqual(t.alive(after).map((e) => e.pid).sort(), [11, 12]);
  assert.equal(t.peak.rssKb, 300);
  assert.equal(t.peak.byCategory.browser, 200);
});

test('tracker does not attribute a reused pid', () => {
  const t = new Tracker();
  t.addRoot(10);
  t.observe([P(10, 1, 'agent')]);
  const reused = [P(10, 1, 'someone else', { lstart: 'later' })];
  t.observe(reused);
  assert.equal(t.alive(reused).length, 0);
});

test('tracker attributes a detached daemon by command prefix, but not one from before the run', () => {
  const old = P(50, 1, '/repo/target/release/playright daemon run');
  const t = new Tracker({ baselineKeys: new Set([procKey(old)]), commandPrefixes: ['/repo/target/release/playright'] });
  const procs = [old, P(60, 1, '/repo/target/release/playright daemon run'), P(61, 60, 'Google Chrome')];
  t.observe(procs);
  assert.deepEqual(t.alive(procs).map((e) => e.pid).sort(), [60, 61]);
});

test('tracker attributes a group member whose parent died between samples, but not the harness group', () => {
  const t = new Tracker({ excludePgids: [5] });
  t.addRoot(10);
  t.observe([P(10, 1, 'agent', { pgid: 10 })]);
  // The intermediate parent (pid 11) came and went between samples: the grandchild is reparented
  // to pid 1 but stays in the agent's group.
  const procs = [P(12, 1, 'grandchild', { pgid: 10 }), P(13, 1, 'harness helper', { pgid: 5 })];
  t.observe(procs);
  assert.deepEqual(t.alive(procs).map((e) => e.pid), [12]);
});

test('tracker ignores a later group with the id of an attributed group that emptied', () => {
  const t = new Tracker();
  t.addRoot(10);
  t.observe([P(10, 1, 'agent', { pgid: 10 })]);
  t.observe([]); // group 10 is gone: its id may be handed out again
  // pid 10 reused by an unrelated process that led a new group 10 and already exited.
  const procs = [P(30, 1, 'stranger', { pgid: 10, lstart: 'later' })];
  t.observe(procs);
  assert.equal(t.alive(procs).length, 0);
});

test('tracker reports agents it never saw', () => {
  const t = new Tracker();
  t.addRoot(10);
  t.addRoot(20);
  t.observe([P(10, 1, 'agent')]);
  assert.deepEqual(t.unobservedRoots(), [20]);
});

test('reap signals only the process with the recorded start time', async () => {
  const sent = [];
  const kill = (pid, signal) => sent.push([pid, signal]);
  // pid 7 now belongs to another process: never signalled.
  const reused = await reap({ pid: 7, lstart: 'old' }, { snapshot: () => [P(7, 1, 'x', { lstart: 'new' })], kill, waitMs: 0 });
  assert.equal(reused, 'not-ours');
  assert.deepEqual(sent, []);
  // pid 8 is ours and exits on SIGTERM.
  let alive = true;
  const stopped = await reap({ pid: 8, lstart: 'start-8' }, {
    snapshot: () => (alive ? [P(8, 1, 'y')] : []),
    kill: (pid, signal) => { sent.push([pid, signal]); alive = false; },
    waitMs: 0,
  });
  assert.equal(stopped, 'stopped');
  assert.deepEqual(sent, [[8, 'SIGTERM']]);
  // pid 9 exits shortly after SIGTERM: reap polls and returns well before waitMs.
  let polls = 0;
  const started = Date.now();
  const early = await reap({ pid: 9, lstart: 'start-9' }, {
    snapshot: () => (++polls <= 2 ? [P(9, 1, 'z')] : []),
    kill: (pid, signal) => { sent.push([pid, signal]); },
    waitMs: 2000,
    pollMs: 20,
  });
  assert.equal(early, 'stopped');
  assert.ok(Date.now() - started < 500, 'reap returned promptly after process exited');
});

test('a scenario can extend another and replace its top-level keys', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-bench-unit-'));
  fs.writeFileSync(path.join(dir, 'base.json'), JSON.stringify({ name: 'base', workload: 'w', agents: [{ name: 'a', command: ['x'] }] }));
  fs.writeFileSync(path.join(dir, 'child.json'), JSON.stringify({ extends: 'base.json', name: 'child', badExits: [{ agent: 'a-0' }] }));
  const s = loadScenario(path.join(dir, 'child.json'));
  assert.equal(s.name, 'child');
  assert.equal(s.agents.length, 1);
  assert.equal(s.workload, path.join(dir, 'w'));
  assert.equal(s.badExits.length, 1);
  assert.equal('extends' in s, false);
});

test('expand fails loudly on an unknown placeholder', () => {
  assert.equal(expand('{a}-{b}', { a: 1, b: 'x' }), '1-x');
  assert.throws(() => expand('{nope}', {}), /unknown placeholder/);
});

test('planAgents gives each agent its index, port and copy', () => {
  const scenario = {
    name: 's', workload: '/w', portBase: 5000, env: { SHARED: '{out}/rt' },
    agents: [
      { name: 'tests', count: 2, copyWorkload: true, command: ['run', '{port}', '{workdir}'] },
      { name: 'browse', count: 1, command: ['b', '{index}'], env: { THINK: '10' } },
    ],
  };
  const agents = planAgents(scenario, { out: '/o', bench: '/b', workload: '/w', playright: '/p', tmp: '/t' });
  assert.deepEqual(agents.map((a) => [a.id, a.port, a.cwd]), [
    ['tests-0', 5000, '/o/agents/tests-0'],
    ['tests-1', 5001, '/o/agents/tests-1'],
    ['browse-0', 5002, '/w'],
  ]);
  assert.deepEqual(agents[1].command, ['run', '5001', '/o/agents/tests-1']);
  assert.equal(agents[0].env.SHARED, '/o/rt');
  assert.equal(agents[2].env.THINK, '10');
  assert.equal(agents[2].env.PORT, '5002');
});
