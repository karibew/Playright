// Runs the harness on fake agents: sh, sleep, curl and a tiny Node server. No browser.
import test, { describe, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const BENCH = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const RUN = path.join(BENCH, 'run.mjs');
const TINY_SERVER = "require('http').createServer((q, s) => s.end('ok')).listen(process.env.PORT)";

const tempDirs = [];
after(() => {
  while (tempDirs.length > 0) {
    fs.rmSync(tempDirs.pop(), { recursive: true, force: true });
  }
});

function spawnAsync(cmd, args, options = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'], ...options });
    let stdout = '';
    let stderr = '';
    child.stdout?.setEncoding('utf8');
    child.stdout?.on('data', (chunk) => { stdout += chunk; });
    child.stderr?.setEncoding('utf8');
    child.stderr?.on('data', (chunk) => { stderr += chunk; });
    child.on('error', reject);
    child.on('close', (status, signal) => resolve({ status, signal, stdout, stderr }));
  });
}

/** Writes the scenario in a fresh temp dir, runs the harness on it, returns status and report. */
async function runHarness(scenario, extraArgs = [], env = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-bench-test-'));
  tempDirs.push(dir);
  const file = path.join(dir, 'scenario.json');
  fs.writeFileSync(file, JSON.stringify(typeof scenario === 'function' ? scenario(dir) : scenario));
  const out = path.join(dir, 'out');
  const res = await spawnAsync(
    process.execPath,
    [RUN, '--scenario', file, '--out', out, '--interval-ms', '120', '--grace-ms', '350', ...extraArgs],
    { env: { ...process.env, ...env } },
  );
  const reportFile = path.join(out, 'report.json');
  const report = fs.existsSync(reportFile) ? JSON.parse(fs.readFileSync(reportFile, 'utf8')) : null;
  return { dir, out, status: res.status, stdout: res.stdout, stderr: res.stderr, report };
}

const alivePids = async () =>
  (await spawnAsync('ps', ['-A', '-o', 'pid='])).stdout.split('\n').map(Number);

let nextPort = 4900 + ((process.pid * 7) % 800);
const port = () => {
  const allocated = nextPort;
  nextPort += 10;
  return allocated;
};

describe('parallel-agents integration', { concurrency: true }, () => {
  test('reports orphans, survives a SIGKILLed agent, and reaps only what it attributed', async () => {
    const { status, report, out } = await runHarness((dir) => ({
      name: 'fake agents',
      tool: 'fake',
      agents: [
        // Leaves a child behind: `sleep 61` is orphaned when the shell exits after 1.0 s.
        { name: 'leaky', cwd: dir, command: ['sh', '-c', 'sleep 61 & sleep 1.0'] },
        { name: 'clean', cwd: dir, command: ['sh', '-c', 'sleep 0.6'] },
        // Killed with SIGKILL while its child runs: the child is orphaned.
        { name: 'killed', cwd: dir, command: ['sh', '-c', 'sleep 62 & wait'] },
      ],
      badExits: [{ agent: 'killed-0', afterMs: 600, signal: 'SIGKILL' }],
      categories: [{ name: 'sleep', pattern: '^sleep ' }],
    }), ['--reap']);
    assert.equal(status, 0);
    assert.equal(report.valid, true, report.problems.join('; '));
    assert.deepEqual(report.leftovers.afterRun.map((p) => p.command).sort(), ['sleep 61', 'sleep 62']);
    assert.equal(report.agents.find((a) => a.id === 'killed-0').badExit.signal, 'SIGKILL');
    assert.ok(report.peak.rssKb > 0);
    assert.ok(fs.readFileSync(path.join(out, 'report.md'), 'utf8').includes('sleep 61'));
    const alive = await alivePids();
    for (const p of report.leftovers.afterRun) assert.ok(!alive.includes(p.pid), `pid ${p.pid} should have been reaped`);
  });

  test('stop commands run, and leftovers are checked again after them', async () => {
    const { status, report } = await runHarness((dir) => ({
      name: 'stop',
      tool: 'fake',
      agents: [{ name: 'daemonish', cwd: dir, command: ['sh', '-c', `sleep 63 & echo $! > ${dir}/child.pid; sleep 0.6`] }],
      stop: [['sh', '-c', `kill $(cat ${dir}/child.pid)`]],
    }));
    assert.equal(status, 0);
    assert.deepEqual(report.leftovers.afterRun.map((p) => p.command), ['sleep 63']);
    assert.deepEqual(report.leftovers.afterStop, []);
    assert.equal(report.stop[0].ok, true);
  });

  test('with-server.mjs starts the server, runs the agent, and leaves nothing behind', async () => {
    const { status, report, dir, out } = await runHarness((d) => ({
      name: 'server agent',
      tool: 'fake',
      portBase: port(),
      agents: [{
        name: 'served',
        cwd: d,
        command: [process.execPath, `${BENCH}/agents/with-server.mjs`, 'http://127.0.0.1:{port}/', process.execPath, '-e', TINY_SERVER,
          '--', 'sh', '-c', 'curl -fsS http://127.0.0.1:$PORT/ > answer.txt; sleep 0.6'],
        // The sleep keeps the server up across several samples: on a fast machine the whole
        // agent otherwise fits between two samples, and the server is never seen.
      }],
    }), [], { WITH_SERVER_GRACE_MS: '400' });
    assert.equal(status, 0, fs.readFileSync(path.join(out, 'logs', 'served-0.log'), 'utf8'));
    assert.equal(fs.readFileSync(path.join(dir, 'answer.txt'), 'utf8'), 'ok');
    assert.ok(report.processesSeen >= 2, 'the server was attributed to the agent');
    assert.deepEqual(report.leftovers.afterRun, []);
  });

  test('with-server.mjs on SIGTERM stops the agent and every process of the server group', async () => {
    // The server is a shell that keeps a grandchild in its group, like next dev's workers. That
    // grandchild ignores SIGTERM, so only waiting for the whole group (then SIGKILL) stops it.
    // The agent is a shell with its own child: both must go when the wrapper gets SIGTERM.
    const { report } = await runHarness((d) => ({
      name: 'server agent, terminated',
      tool: 'fake',
      portBase: port(),
      agents: [{
        name: 'served',
        cwd: d,
        command: [process.execPath, `${BENCH}/agents/with-server.mjs`, 'http://127.0.0.1:{port}/',
          'sh', '-c', `sh -c 'trap "" TERM; sleep 64' & exec ${process.execPath} -e "${TINY_SERVER}"`,
          '--', 'sh', '-c', 'sleep 65; true'],
      }],
      badExits: [{ agent: 'served-0', afterMs: 1000, signal: 'SIGTERM' }],
    }), [], { WITH_SERVER_GRACE_MS: '400' });
    assert.equal(report.agents[0].badExit.signal, 'SIGTERM');
    assert.equal(report.valid, true, report.problems.join('; '));
    assert.deepEqual(report.leftovers.afterRun, [], JSON.stringify(report.leftovers.afterRun));
  });

  test('a failing agent makes the run invalid and the harness exit 1', async () => {
    const { status, report, stdout } = await runHarness((dir) => ({
      name: 'failing',
      tool: 'fake',
      agents: [{ name: 'bad', cwd: dir, command: ['sh', '-c', 'sleep 0.3; exit 3'] }],
    }));
    assert.equal(status, 1);
    assert.equal(report.valid, false);
    assert.match(report.problems.join('\n'), /bad-0 failed \(exit 3\)/);
    assert.match(stdout, /NOT A VALID RUN/);
  });

  for (const [label, withSlowAgent] of [['while other agents still run', true], ['after every agent finished', false]]) {
    test(`a bad exit planned after its agent finished makes the run invalid (${label})`, async () => {
      const agents = (dir) => [
        { name: 'quick', cwd: dir, command: ['sh', '-c', 'sleep 0.2'] },
        ...(withSlowAgent ? [{ name: 'slow', cwd: dir, command: ['sh', '-c', 'sleep 1.5'] }] : []),
      ];
      const { status, report } = await runHarness((dir) => ({
        name: 'missed bad exit',
        tool: 'fake',
        agents: agents(dir),
        badExits: [{ agent: 'quick-0', afterMs: 1200, signal: 'SIGKILL' }],
      }));
      assert.equal(status, 1);
      assert.equal(report.valid, false);
      assert.match(report.problems.join('\n'), /quick-0 exited at .* before its bad exit at 1\.2 s/);
    });
  }

  test('--workload is relative to the current directory, not to the scenario file', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-bench-wl-'));
    tempDirs.push(dir);
    fs.mkdirSync(path.join(dir, 'wl'));
    fs.mkdirSync(path.join(dir, 'scenarios'));
    const file = path.join(dir, 'scenarios', 's.json');
    fs.writeFileSync(file, JSON.stringify({ name: 'wl', tool: 'fake', agents: [{ name: 'a', command: ['true'] }] }));
    const res = await spawnAsync(
      process.execPath,
      [RUN, '--scenario', file, '--workload', 'wl', '--dry-run', '--out', path.join(dir, 'out')],
      { cwd: dir },
    );
    assert.equal(res.status, 0, res.stderr);
    assert.equal(JSON.parse(res.stdout).agents[0].cwd, fs.realpathSync(path.join(dir, 'wl')));
  });

  test('--dry-run prints the scenario variables, never the inherited environment', async () => {
    const { status, stdout } = await runHarness((dir) => ({
      name: 'dry',
      tool: 'fake',
      env: { VISIBLE: 'yes' },
      agents: [{ name: 'a', cwd: dir, command: ['true'] }],
    }), ['--dry-run'], { BENCH_SECRET_PROBE: 'must-not-appear' });
    assert.equal(status, 0);
    assert.match(stdout, /"VISIBLE": "yes"/);
    assert.doesNotMatch(stdout, /must-not-appear/);
  });

  test('an unknown agent in badExits is refused before anything starts', async () => {
    const { status, stderr, report } = await runHarness((dir) => ({
      name: 'typo',
      tool: 'fake',
      agents: [{ name: 'a', cwd: dir, command: ['sleep', '30'] }],
      badExits: [{ agent: 'nope-0' }],
    }));
    assert.equal(status, 2);
    assert.match(stderr, /no agent named nope-0/);
    assert.equal(report, null);
  });
});
