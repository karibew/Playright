// Scenario files: which agents to start, with which commands, and what to measure.
import fs from 'node:fs';
import path from 'node:path';

/** Replaces `{name}` placeholders with `vars[name]`; an unknown placeholder is an error. */
export function expand(text, vars) {
  return String(text).replace(/\{(\w+)\}/g, (match, name) => {
    if (!(name in vars) || vars[name] == null) throw new Error(`unknown placeholder ${match} in "${text}"`);
    return String(vars[name]);
  });
}

/** Reads a scenario; `"extends": "<file>"` starts from another scenario and replaces its top-level keys. */
function readScenario(file, seen = new Set()) {
  if (seen.has(file)) throw new Error(`${file}: "extends" loops`);
  seen.add(file);
  const own = JSON.parse(fs.readFileSync(file, 'utf8'));
  if (!own.extends) return own;
  const base = readScenario(path.resolve(path.dirname(file), own.extends), seen);
  const { extends: _ignored, ...rest } = own;
  return { ...base, ...rest };
}

export function loadScenario(file, { workload } = {}) {
  const scenario = readScenario(file);
  if (!scenario.name || !Array.isArray(scenario.agents) || scenario.agents.length === 0) {
    throw new Error(`${file}: a scenario needs a name and at least one agent group`);
  }
  const base = path.dirname(file);
  const chosen = workload ?? scenario.workload;
  scenario.workload = chosen ? path.resolve(base, chosen) : null;
  return scenario;
}

/**
 * Expands agent groups ({ name, count, command, env, copyWorkload, cwd, startDelayMs })
 * into one entry per agent, each with its own index, port and, if asked, its own workload copy.
 */
export function planAgents(scenario, vars) {
  const portBase = scenario.portBase ?? 4300;
  const agents = [];
  let index = 0;
  for (const group of scenario.agents) {
    const count = group.count ?? 1;
    for (let i = 0; i < count; i += 1, index += 1) {
      const id = `${group.name}-${i}`;
      const port = portBase + index;
      const workdir = group.copyWorkload ? path.join(vars.out, 'agents', id) : null;
      if (group.copyWorkload && !scenario.workload) {
        throw new Error(`agent group ${group.name}: copyWorkload needs a workload directory`);
      }
      const local = { ...vars, index, port, id, workdir: workdir ?? vars.workload };
      // Only the variables the scenario sets: the inherited environment is added at spawn time,
      // so a dry run never prints it.
      const env = { PORT: String(port), AGENT_INDEX: String(index) };
      for (const [k, v] of Object.entries({ ...scenario.env, ...group.env })) env[k] = expand(String(v), local);
      agents.push({
        id,
        index,
        port,
        copyFrom: workdir ? scenario.workload : null,
        workdir,
        cwd: workdir ?? expand(group.cwd ?? '{workload}', local),
        command: group.command.map((part) => expand(part, local)),
        env,
        startDelayMs: group.startDelayMs ?? 0,
      });
    }
  }
  return agents;
}
