#!/usr/bin/env node
// Starts a local server, waits until it answers, runs an agent, then stops the server.
// Mirrors an agent that starts its own dev server for its worktree.
//
//   with-server.mjs <health url> <server command...> -- <agent command...>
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

// Its own process group, so stopping it also stops what it spawned (next dev starts workers).
const server = spawn(serverCmd[0], serverCmd.slice(1), { stdio: 'inherit', detached: true });
let serverExited = false;
server.on('exit', () => { serverExited = true; });

async function stopServer() {
  if (serverExited) return;
  for (const signal of ['SIGTERM', 'SIGKILL']) {
    try { process.kill(-server.pid, signal); } catch { return; }
    for (let i = 0; i < 30 && !serverExited; i += 1) await sleep(100);
    if (serverExited) return;
  }
}

for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, async () => { await stopServer(); process.exit(128 + (signal === 'SIGINT' ? 2 : 15)); });
}

let ready = false;
for (let i = 0; i < 240 && !serverExited; i += 1) {
  try {
    const res = await fetch(url);
    if (res.ok) { ready = true; break; }
  } catch { /* not listening yet */ }
  await sleep(250);
}
if (!ready) {
  console.error(`with-server.mjs: ${url} did not answer within 60 s${serverExited ? ' (the server exited)' : ''}`);
  await stopServer();
  process.exit(1);
}

const agent = spawn(agentCmd[0], agentCmd.slice(1), { stdio: 'inherit' });
const code = await new Promise((resolve) => {
  agent.on('exit', (c, s) => resolve(c ?? (s ? 128 : 1)));
  agent.on('error', (err) => { console.error(err.message); resolve(1); });
});
await stopServer();
process.exit(code);
