// Stops leftover processes by exact pid, only while pid and start time still match.
import { snapshot as psSnapshot } from './ps.mjs';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/**
 * Sends SIGTERM, then SIGKILL, to `entry.pid`, checking before each signal that the process
 * with that pid still has the start time recorded in `entry.lstart` (pids are reused).
 * Returns what happened: 'gone', 'not-ours', 'stopped' or 'survived'.
 */
export async function reap(
  entry,
  { snapshot = psSnapshot, kill = process.kill.bind(process), waitMs = 2000, pollMs = 50 } = {},
) {
  const current = () => snapshot().find((p) => p.pid === entry.pid);
  let sent = false;
  for (const signal of ['SIGTERM', 'SIGKILL']) {
    const proc = current();
    if (!proc) return sent ? 'stopped' : 'gone';
    if (proc.lstart !== entry.lstart) return sent ? 'stopped' : 'not-ours';
    try {
      kill(entry.pid, signal);
      sent = true;
    } catch {
      return sent ? 'stopped' : 'gone';
    }
    const deadline = Date.now() + waitMs;
    while (true) {
      const after = current();
      if (!after || after.lstart !== entry.lstart) return 'stopped';
      const remaining = deadline - Date.now();
      if (remaining <= 0) break;
      await sleep(Math.min(pollMs, remaining));
    }
  }
  const proc = current();
  return proc && proc.lstart === entry.lstart ? 'survived' : 'stopped';
}
