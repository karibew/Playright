//! `fullyParallel: true` and `test.describe.configure({ mode: 'parallel' })` (issue #116):
//! tests in a single spec file execute concurrently across available workers while preserving
//! `describe.serial` and non-`fullyParallel` sequential execution.
//!
//! None of these specs opens a page. Run with `--test-threads=1`, as CI does.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "pr-fully-parallel-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        Self { runtime_dir, project_dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_MAX_WORKERS", "4")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED");
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn test_json(&self, args: &[&str]) -> (bool, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let text = Self::text(&out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?} (exit {:?}):\n{text}", out.status.code())
        });
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{text}"));
        (out.status.success(), report, text)
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimingEntry {
    start: u64,
    end: u64,
    parallel_index: usize,
}

fn read_timings(path: &std::path::Path) -> Vec<TimingEntry> {
    let raw = std::fs::read_to_string(path).expect("timing log written");
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<TimingEntry>(l).expect("valid timing JSON line"))
        .collect()
}

fn max_concurrency(entries: &[TimingEntry]) -> usize {
    let mut events: Vec<(u64, i32)> = Vec::with_capacity(entries.len() * 2);
    for e in entries {
        events.push((e.start, 1));
        events.push((e.end, -1));
    }
    // End events before start events at the same timestamp so back-to-back sequential tests count as 1.
    events.sort_by_key(|&(ts, delta)| (ts, delta));
    let mut cur = 0i32;
    let mut max = 0i32;
    for (_, delta) in events {
        cur += delta;
        if cur > max {
            max = cur;
        }
    }
    max as usize
}

#[test]
fn test_fully_parallel_runs_single_file_tests_concurrently() {
    let env = RunnerEnv::new("concurrent");
    let log_path = env.project_dir.join("timings.jsonl");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  workers: 4,
});
"#,
    );
    env.write(
        "tests/parallel.spec.ts",
        &format!(
            r#"import fs from 'node:fs';
import {{ test, expect }} from '@crewkit/playright';

const LOG = {log:?};
const delay = (ms: number) => new Promise((r) => setTimeout(r, ms));

for (const name of ['t1', 't2', 't3', 't4']) {{
  test(name, async ({{}}, testInfo) => {{
    const start = Date.now();
    await delay(400);
    const end = Date.now();
    fs.appendFileSync(LOG, JSON.stringify({{ title: name, start, end, parallelIndex: testInfo.parallelIndex }}) + '\n');
    expect(1).toBe(1);
  }});
}}
"#,
            log = log_path.to_string_lossy()
        ),
    );

    let (ok, report, text) = env.test_json(&[]);
    assert!(ok, "fullyParallel run failed:\n{text}");

    // Results preserve declaration order.
    let titles: Vec<&str> = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            assert_eq!(t["status"], "passed", "{t:#}");
            t["title"].as_str().unwrap()
        })
        .collect();
    assert_eq!(titles, vec!["t1", "t2", "t3", "t4"]);

    let timings = read_timings(&log_path);
    assert_eq!(timings.len(), 4);
    let max_conc = max_concurrency(&timings);
    assert!(
        max_conc >= 2,
        "expected tests in one file to overlap under fullyParallel: true (max_concurrency={max_conc}, timings={timings:?})"
    );
    let distinct_slots: BTreeSet<usize> = timings.iter().map(|t| t.parallel_index).collect();
    assert!(
        distinct_slots.len() >= 2,
        "expected multiple worker slots to be used (slots={distinct_slots:?})"
    );
    let span_ms = timings.iter().map(|t| t.end).max().unwrap()
        - timings.iter().map(|t| t.start).min().unwrap();
    assert!(
        span_ms < 1_300,
        "4 x 400ms tests should complete concurrently in < 1300ms, took {span_ms}ms"
    );
}

#[test]
fn test_fully_parallel_preserves_serial_blocks_and_non_parallel_mode() {
    // 1. `describe.serial` stays serial and skips after failure even when `fullyParallel: true`.
    let env = RunnerEnv::new("serial");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  workers: 4,
});
"#,
    );
    env.write(
        "tests/mixed.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('par-1', async () => {
  expect(1).toBe(1);
});

test.describe.serial('seq', () => {
  test('s1 fails', async () => {
    expect(1).toBe(2);
  });
  test('s2 skipped', async () => {
    expect(1).toBe(1);
  });
});

test('par-2', async () => {
  expect(1).toBe(1);
});
"#,
    );
    let (ok, report, text) = env.test_json(&[]);
    assert!(!ok, "expected failure from s1:\n{text}");
    let statuses: Vec<(&str, &str)> = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["title"].as_str().unwrap(), t["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        statuses,
        vec![
            ("par-1", "passed"),
            ("s1 fails", "failed"),
            ("s2 skipped", "skipped"),
            ("par-2", "passed"),
        ]
    );

    // 2. `fullyParallel: false` keeps tests in one file sequential on a single worker.
    let seq_env = RunnerEnv::new("default-seq");
    let seq_log = seq_env.project_dir.join("seq.jsonl");
    seq_env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  fullyParallel: false,
  workers: 4,
});
"#,
    );
    seq_env.write(
        "tests/seq.spec.ts",
        &format!(
            r#"import fs from 'node:fs';
import {{ test, expect }} from '@crewkit/playright';

const LOG = {log:?};
const delay = (ms: number) => new Promise((r) => setTimeout(r, ms));

for (const name of ['a', 'b', 'c']) {{
  test(name, async ({{}}, testInfo) => {{
    const start = Date.now();
    await delay(150);
    const end = Date.now();
    fs.appendFileSync(LOG, JSON.stringify({{ title: name, start, end, parallelIndex: testInfo.parallelIndex }}) + '\n');
    expect(1).toBe(1);
  }});
}}
"#,
            log = seq_log.to_string_lossy()
        ),
    );
    let (ok, _report, text) = seq_env.test_json(&[]);
    assert!(ok, "sequential run failed:\n{text}");
    let seq_timings = read_timings(&seq_log);
    assert_eq!(seq_timings.len(), 3);
    assert_eq!(
        max_concurrency(&seq_timings),
        1,
        "expected fullyParallel: false to run one file's tests sequentially: {seq_timings:?}"
    );

    // 3. `test.describe.configure({ mode: 'parallel' })` enables per-test concurrency even when `fullyParallel: false`.
    let cfg_env = RunnerEnv::new("configure-parallel");
    let cfg_log = cfg_env.project_dir.join("cfg.jsonl");
    cfg_env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './tests',
  fullyParallel: false,
  workers: 4,
});
"#,
    );
    cfg_env.write(
        "tests/configured.spec.ts",
        &format!(
            r#"import fs from 'node:fs';
import {{ test, expect }} from '@crewkit/playright';

test.describe.configure({{ mode: 'parallel' }});

const LOG = {log:?};
const delay = (ms: number) => new Promise((r) => setTimeout(r, ms));

for (const name of ['p1', 'p2', 'p3', 'p4']) {{
  test(name, async ({{}}, testInfo) => {{
    const start = Date.now();
    await delay(400);
    const end = Date.now();
    fs.appendFileSync(LOG, JSON.stringify({{ title: name, start, end, parallelIndex: testInfo.parallelIndex }}) + '\n');
    expect(1).toBe(1);
  }});
}}
"#,
            log = cfg_log.to_string_lossy()
        ),
    );
    let (ok, _report, text) = cfg_env.test_json(&[]);
    assert!(ok, "describe.configure({{ mode: 'parallel' }}) failed:\n{text}");
    let cfg_timings = read_timings(&cfg_log);
    assert_eq!(cfg_timings.len(), 4);
    assert!(
        max_concurrency(&cfg_timings) >= 2,
        "expected describe.configure({{ mode: 'parallel' }}) to overlap tests: {cfg_timings:?}"
    );
}
