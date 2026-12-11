// Runs the harness on fake agents (sh and sleep only): no browser, no server.
import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const BENCH = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const RUN = path.join(BENCH, 'run.mjs');

test('with-server.mjs starts the server, runs the agent, and leaves nothing behind', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-bench-test-'));
  const scenarioFile = path.join(dir, 'scenario.json');
  const server = "require('http').createServer((q, s) => s.end('ok')).listen(process.env.PORT)";
  fs.writeFileSync(scenarioFile, JSON.stringify({
    name: 'server agent',
    tool: 'fake',
    portBase: 4900 + (process.pid % 90),
    agents: [{
      name: 'served',
      cwd: dir,
      command: [process.execPath, `${BENCH}/agents/with-server.mjs`, 'http://127.0.0.1:{port}/', process.execPath, '-e', server,
        '--', 'sh', '-c', 'curl -fsS http://127.0.0.1:$PORT/ > answer.txt'],
    }],
  }));
  const out = path.join(dir, 'out');
  execFileSync(process.execPath, [RUN, '--scenario', scenarioFile, '--out', out,
    '--interval-ms', '150', '--grace-ms', '500'], { stdio: 'pipe' });
  const report = JSON.parse(fs.readFileSync(path.join(out, 'report.json'), 'utf8'));
  assert.equal(report.agents[0].exit.code, 0, fs.readFileSync(path.join(out, 'logs', 'served-0.log'), 'utf8'));
  assert.equal(fs.readFileSync(path.join(dir, 'answer.txt'), 'utf8'), 'ok');
  assert.ok(report.processesSeen >= 2, 'the server was attributed to the agent');
  assert.deepEqual(report.leftovers.afterRun, []);
});

test('reports orphans, survives a SIGKILLed agent, and reaps only what it attributed', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-bench-test-'));
  const scenarioFile = path.join(dir, 'scenario.json');
  fs.writeFileSync(scenarioFile, JSON.stringify({
    name: 'fake agents',
    tool: 'fake',
    agents: [
      // Leaves a child behind: `sleep 61` is orphaned when the shell exits after 1.5 s.
      { name: 'leaky', cwd: dir, command: ['sh', '-c', 'sleep 61 & sleep 1.5'] },
      // Clean agent.
      { name: 'clean', cwd: dir, command: ['sh', '-c', 'sleep 1'] },
      // Killed with SIGKILL while its child runs: the child is orphaned.
      { name: 'killed', cwd: dir, command: ['sh', '-c', 'sleep 62 & wait'] },
    ],
    badExits: [{ agent: 'killed-0', afterMs: 800, signal: 'SIGKILL' }],
    categories: [{ name: 'sleep', pattern: '^sleep ' }],
  }));
  const out = path.join(dir, 'out');
  execFileSync(process.execPath, [RUN, '--scenario', scenarioFile, '--out', out,
    '--interval-ms', '150', '--grace-ms', '300', '--reap'], { stdio: 'pipe' });

  const report = JSON.parse(fs.readFileSync(path.join(out, 'report.json'), 'utf8'));
  const leftover = report.leftovers.afterRun.map((p) => p.command).sort();
  assert.deepEqual(leftover, ['sleep 61', 'sleep 62']);
  assert.equal(report.agents.find((a) => a.id === 'killed-0').badExit.signal, 'SIGKILL');
  assert.equal(report.agents.find((a) => a.id === 'clean-0').exit.code, 0);
  assert.ok(report.peak.rssKb > 0);
  assert.ok(fs.readFileSync(path.join(out, 'report.md'), 'utf8').includes('sleep 61'));

  // --reap stopped both orphans, by exact pid.
  const pids = report.leftovers.afterRun.map((p) => p.pid);
  const alive = execFileSync('ps', ['-axo', 'pid='], { encoding: 'utf8' }).split('\n').map(Number);
  for (const pid of pids) assert.ok(!alive.includes(pid), `pid ${pid} should have been reaped`);
});
