// Process table snapshots from `ps`, on macOS and Linux.
import { execFileSync } from 'node:child_process';

// One -o per column: procps (Linux) and BSD ps (macOS) both accept this form.
// `lstart` is five tokens ("Thu Dec 11 17:32:50 2026") on both.
const PS_ARGS = ['-A', '-ww', '-o', 'pid=', '-o', 'ppid=', '-o', 'pgid=', '-o', 'rss=', '-o', 'time=',
  '-o', 'lstart=', '-o', 'command='];

/** CPU time as printed by `ps -o time` ("1:02.33", "01:02:03", "1-02:03:04") to seconds. */
export function parseCpuTime(text) {
  let days = 0;
  let rest = text.trim();
  const dash = rest.indexOf('-');
  if (dash !== -1) {
    days = Number(rest.slice(0, dash));
    rest = rest.slice(dash + 1);
  }
  const parts = rest.split(':').map(Number);
  let seconds = 0;
  for (const part of parts) seconds = seconds * 60 + part;
  const total = days * 86400 + seconds;
  return Number.isFinite(total) ? total : 0;
}

// pid ppid pgid rss time  <lstart: 3 date tokens, HH:MM:SS, YYYY>  command (keeps its own spacing).
// The order of the date tokens depends on the locale ("Thu Dec 10" or "Thu 10 Dec"); snapshot()
// runs ps under LC_ALL=C, and the pattern accepts either order.
const LINE = /^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+(\S+)\s+(\S+\s+\S+\s+\S+\s+\d+:\d+:\d+\s+\d+)\s+(.*)$/;

/** Parses the output of `ps` with PS_ARGS into process records. */
export function parsePs(output) {
  const procs = [];
  for (const line of output.split('\n')) {
    const m = LINE.exec(line);
    if (!m) continue;
    procs.push({
      pid: Number(m[1]),
      ppid: Number(m[2]),
      pgid: Number(m[3]),
      rssKb: Number(m[4]),
      cpuSeconds: parseCpuTime(m[5]),
      lstart: m[6].replace(/\s+/g, ' '),
      command: m[7],
    });
  }
  return procs;
}

/** A process identity that survives pid reuse: pid plus start time. */
export function procKey(proc) {
  return `${proc.pid}@${proc.lstart}`;
}

export function snapshot() {
  const env = { ...process.env, LC_ALL: 'C' };
  return parsePs(execFileSync('ps', PS_ARGS, { encoding: 'utf8', env, maxBuffer: 64 * 1024 * 1024 }));
}
