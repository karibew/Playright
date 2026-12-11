// Attributes processes to a benchmark run, and keeps them attributed after they are orphaned.
import { procKey } from './ps.mjs';

/**
 * A process belongs to the run when:
 * - it is an agent the harness started (a root), or
 * - its parent belongs to the run (parent pid and parent start time both match), or
 * - it did not exist before the run and its command starts with one of `commandPrefixes`
 *   (for a daemon that detaches with setsid, whose parent may exit before the first sample).
 * Once attributed, a process stays attributed under its pid + start time, even when it is
 * reparented to pid 1: that is how orphans are found after the run.
 */
export class Tracker {
  constructor({ baselineKeys = new Set(), commandPrefixes = [], categories = [] } = {}) {
    this.baselineKeys = baselineKeys;
    this.commandPrefixes = commandPrefixes.filter(Boolean);
    this.categories = categories; // [{ name, pattern: RegExp }], first match wins
    this.pendingRoots = new Set();
    this.tracked = new Map(); // key -> { pid, lstart, command, category, cpuSeconds, peakRssKb }
    this.peak = { rssKb: 0, at: null, byCategory: {} };
    this.samples = 0;
  }

  addRoot(pid) {
    this.pendingRoots.add(pid);
  }

  category(command) {
    for (const { name, pattern } of this.categories) if (pattern.test(command)) return name;
    return 'other';
  }

  #track(proc) {
    const key = procKey(proc);
    if (this.tracked.has(key)) return false;
    this.tracked.set(key, {
      pid: proc.pid,
      lstart: proc.lstart,
      command: proc.command,
      category: this.category(proc.command),
      cpuSeconds: 0,
      peakRssKb: 0,
    });
    return true;
  }

  /** Updates attribution from one `ps` snapshot and returns the run's live processes in it. */
  observe(procs, now = Date.now()) {
    const byPid = new Map(procs.map((p) => [p.pid, p]));
    for (const proc of procs) {
      if (this.pendingRoots.has(proc.pid) && !this.baselineKeys.has(procKey(proc))) {
        this.pendingRoots.delete(proc.pid);
        this.#track(proc);
      }
      if (
        !this.baselineKeys.has(procKey(proc)) &&
        this.commandPrefixes.some((prefix) => proc.command.startsWith(prefix))
      ) {
        this.#track(proc);
      }
    }
    // Children of attributed processes, to a fixed point (a parent may be listed after its child).
    let changed = true;
    while (changed) {
      changed = false;
      for (const proc of procs) {
        const parent = byPid.get(proc.ppid);
        if (parent && this.tracked.has(procKey(parent)) && this.#track(proc)) changed = true;
      }
    }

    const live = procs.filter((p) => this.tracked.has(procKey(p)));
    let total = 0;
    const byCategory = {};
    for (const proc of live) {
      const entry = this.tracked.get(procKey(proc));
      entry.cpuSeconds = Math.max(entry.cpuSeconds, proc.cpuSeconds);
      entry.peakRssKb = Math.max(entry.peakRssKb, proc.rssKb);
      total += proc.rssKb;
      byCategory[entry.category] = (byCategory[entry.category] ?? 0) + proc.rssKb;
    }
    if (total > this.peak.rssKb) this.peak = { rssKb: total, at: now, byCategory };
    this.samples += 1;
    return { rssKb: total, byCategory, live: live.length };
  }

  /** Attributed processes still alive in `procs` (same pid and same start time). */
  alive(procs) {
    const liveKeys = new Set(procs.map(procKey));
    return [...this.tracked.entries()].filter(([key]) => liveKeys.has(key)).map(([, entry]) => entry);
  }

  /** CPU seconds per category, from the last value seen for each process. */
  cpuByCategory() {
    const out = {};
    for (const entry of this.tracked.values()) {
      out[entry.category] = (out[entry.category] ?? 0) + entry.cpuSeconds;
    }
    return out;
  }
}
