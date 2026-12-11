// Markdown summary of a run, written next to report.json.

const mb = (kb) => (kb == null ? 'n/a' : `${(kb / 1024).toFixed(1)} MB`);

export function renderMarkdown(r) {
  const lines = [];
  lines.push(`# ${r.scenario} (${r.tool})`, '');
  if (r.valid) {
    lines.push('**Valid run:** every agent ran and exited as planned.', '');
  } else {
    lines.push('**NOT A VALID RUN: do not compare these numbers.**', '');
    for (const p of r.problems) lines.push(`- ${p}`);
    lines.push('');
  }
  lines.push(`Host: ${r.host.platform}/${r.host.arch}. Wall time: ${(r.wallMs / 1000).toFixed(1)} s` +
    `${r.timedOut ? ' (TIMED OUT, sampling stopped)' : ''}. ${r.samples} samples every ${r.intervalMs} ms, ` +
    `${r.processesSeen} processes attributed.`);
  if (r.playright) lines.push(`Binary: \`${r.playright}\``);
  lines.push('');

  lines.push('## Agents', '', '| Agent | Exit | Bad exit |', '|---|---|---|');
  for (const a of r.agents) {
    const exit = a.exit ? (a.exit.error ?? (a.exit.signal ?? `code ${a.exit.code}`)) : 'still running';
    const bad = a.badExit?.missed ? `missed (exited before ${(a.badExit.plannedAtMs / 1000).toFixed(1)} s)` : a.badExit ? (a.badExit.error ?? `${a.badExit.signal}${a.badExit.group ? ' (group)' : ''} at ${(a.badExit.afterMs / 1000).toFixed(1)} s`) : '';
    lines.push(`| ${a.id} | ${exit} | ${bad} |`);
  }
  lines.push('');

  lines.push('## Peak memory and CPU', '');
  lines.push('The per-category column is each category\'s share at the moment of the total peak, not its own peak.', '');
  lines.push(`Peak summed RSS: **${mb(r.peak.rssKb)}**` +
    (r.peak.at ? `, ${((r.peak.at - r.startedAt) / 1000).toFixed(1)} s into the run.` : '.'));
  lines.push('', '| Category | RSS at total peak | CPU time |', '|---|---|---|');
  const cats = new Set([...Object.keys(r.peak.byCategory ?? {}), ...Object.keys(r.cpuSecondsByCategory ?? {})]);
  for (const c of [...cats].sort()) {
    lines.push(`| ${c} | ${mb(r.peak.byCategory?.[c])} | ${(r.cpuSecondsByCategory?.[c] ?? 0).toFixed(1)} s |`);
  }
  lines.push('');
  lines.push('Summed RSS counts shared pages once per process, so it overstates the real footprint. ' +
    'CPU time is the last value sampled per process: a process that lived less than one sampling period is missed ' +
    '(the PlayRight browsing agent starts one short `playright open` per step, so it is undercounted more than ' +
    'the long-lived Playwright one).');
  lines.push('');

  lines.push('## Left behind', '');
  lines.push(...leftovers('Right after the run', r.leftovers.afterRun));
  if (r.leftovers.afterStop) lines.push(...leftovers('After the stop commands', r.leftovers.afterStop));
  for (const s of r.stop ?? []) {
    if (!s.ok) lines.push(`Stop command failed: \`${s.command.join(' ')}\`: ${s.error}`, '');
  }

  lines.push('## Disk', '', '| Path | Before | After | Growth |', '|---|---|---|---|');
  for (const d of r.disk) {
    const growth = d.beforeKb == null || d.afterKb == null ? 'n/a' : mb(d.afterKb - d.beforeKb);
    lines.push(`| \`${d.path}\` | ${mb(d.beforeKb)} | ${mb(d.afterKb)} | ${growth} |`);
  }
  lines.push('', `Logs, workload copies and report.json: \`${r.outDir}\`. Short temp dir: \`${r.tmpDir}\`.`, '');
  return lines.join('\n');
}

function leftovers(title, list) {
  if (!list || list.length === 0) return [`**${title}:** nothing.`, ''];
  const out = [`**${title}:** ${list.length} process(es).`, '', '| PID | Category | Command |', '|---|---|---|'];
  for (const p of list) out.push(`| ${p.pid} | ${p.category} | \`${p.command.replace(/\|/g, '\\|')}\` |`);
  out.push('');
  return out;
}
