#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { pkgRoot, resolveBinaryPath } from './resolveBinary.mjs';

async function main() {
  if (process.env.PLAYRIGHT_RESOLVING_SYSTEM_BIN === '1') {
    process.exit(2);
  }
  const binPath = await resolveBinaryPath();
  const child = spawn(binPath, process.argv.slice(2), {
    stdio: 'inherit',
    env: {
      ...process.env,
      PLAYRIGHT_TEST_PKG_DIR: process.env.PLAYRIGHT_TEST_PKG_DIR || pkgRoot,
    },
  });

  const forwardSignal = (sig) => {
    try {
      child.kill(sig);
    } catch {
      // Child already exited
    }
  };
  for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    process.on(sig, forwardSignal);
  }

  child.on('error', (err) => {
    for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
      process.off(sig, forwardSignal);
    }
    console.error(`[playright] Failed launching ${binPath}: ${err.message}`);
    process.exit(1);
  });

  child.on('exit', (code, signal) => {
    for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
      process.off(sig, forwardSignal);
    }
    if (signal) {
      process.kill(process.pid, signal);
      return;
    }
    process.exit(code ?? 1);
  });
}

main().catch((err) => {
  console.error(`[playright] ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
