#!/usr/bin/env node
// Starts a local server, waits until it answers, runs an agent, then stops the server.
// Mirrors an agent that starts its own dev server for its worktree.
//
//   with-server.mjs <health url> <server command...> -- <agent command...>
//
// The server runs in its own process group, and stopping it waits for the whole group to be
// gone (next dev starts workers). The agent runs in its own process group too. SIGINT / SIGTERM
// to this wrapper are passed to the agent's whole group and stop the server, so the wrapper
// itself never leaves anything behind.
import { spawn } from 'node:child_process';

const [url, ...rest] = process.argv.slice(2);
const sep = rest.indexOf('--');
if (!url || sep < 1 || sep === rest.length - 1) {
  console.error('usage: with-server.mjs <health url> <server command...> -- <agent command...>');
  process.exit(2);
}
const serverCmd = rest.slice(0, sep);
const agentCmd = rest.slice(sep + 1);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function resolveGraceMs() {
  const raw = process.env.WITH_SERVER_GRACE_MS;
  if (raw === undefined || raw.trim() === '') return 3000;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) return 3000;
  return Math.min(30_000, Math.max(100, Math.trunc(parsed)));
}
const graceMs = resolveGraceMs();

const server = spawn(serverCmd[0], serverCmd.slice(1), { stdio: 'inherit', detached: true });
let serverExited = false;
server.on('exit', () => { serverExited = true; });
let agent = null;

function groupAlive(pgid) {
  try {
    process.kill(-pgid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

async function waitGroupExit(pgid, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  while (groupAlive(pgid)) {
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    await sleep(Math.min(50, remaining));
  }
}

async function stopServer() {
  for (const signal of ['SIGTERM', 'SIGKILL']) {
    if (!groupAlive(server.pid)) return;
    try { process.kill(-server.pid, signal); } catch { return; }
    await waitGroupExit(server.pid, graceMs);
  }
}

let stopping = false;
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, async () => {
    if (stopping) return;
    stopping = true;
    if (agent) {
      // The agent has its own group: signal all of it, so its children (a browser, a CLI call in
      // flight) are not orphaned by the wrapper.
      for (const s of [signal, 'SIGKILL']) {
        if (!groupAlive(agent.pid)) break;
        try { process.kill(-agent.pid, s); } catch { break; }
        await waitGroupExit(agent.pid, graceMs);
      }
    }
    await stopServer();
    process.exit(128 + (signal === 'SIGINT' ? 2 : 15));
  });
}

let ready = false;
const readyBy = Date.now() + 60_000;
while (Date.now() < readyBy && !serverExited && !stopping) {
  try {
    const res = await fetch(url, { signal: AbortSignal.timeout(2000) });
    if (res.ok) { ready = true; break; }
  } catch { /* not listening yet */ }
  await sleep(50);
}
if (stopping) await new Promise(() => {}); // the signal handler exits
if (!ready) {
  console.error(`with-server.mjs: ${url} did not answer within 60 s${serverExited ? ' (the server exited)' : ''}`);
  await stopServer();
  process.exit(1);
}

agent = spawn(agentCmd[0], agentCmd.slice(1), { stdio: 'inherit', detached: true });
const code = await new Promise((resolve) => {
  agent.on('exit', (c, s) => resolve(c ?? (s ? 128 : 1)));
  agent.on('error', (err) => { console.error(err.message); resolve(1); });
});
if (stopping) await new Promise(() => {});
await stopServer();
process.exit(code);
