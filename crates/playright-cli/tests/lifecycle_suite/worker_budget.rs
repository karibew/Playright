//! Two real runners with one daemon. Keep the first worker busy until SIGKILL.
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static BUDGET_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_budget_dir(tag: &str) -> PathBuf {
    let seq = BUDGET_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/pr-bdg-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

struct Fixture(PathBuf, Vec<Child>);

impl Fixture {
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.0)
            .env("PLAYRIGHT_RUNTIME_DIR", self.0.join("rt"))
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_MAX_WORKERS", "1")
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .stdin(Stdio::null());
        cmd
    }

    fn start(&mut self, name: &str) {
        let child = self
            .command()
            .args(["test", "--workers=4"])
            .env("RUN_NAME", name)
            .stderr(fs::File::create(self.0.join(name)).unwrap())
            .spawn()
            .unwrap();
        self.1.push(child);
    }

    fn wait_for(&mut self, index: usize, file: &str, value: &str) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !fs::read_to_string(self.0.join(file))
            .unwrap_or_default()
            .contains(value)
        {
            assert!(
                self.1[index].try_wait().unwrap().is_none() && Instant::now() < deadline,
                "missing {value} in {file}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for child in &mut self.1 {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.command().args(["daemon", "stop"]).output();
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn queued_runner_inherits_slot_after_sigkill() {
    let _shared = crate::common::shared_test_guard();
    let mut env = Fixture(unique_budget_dir("sk"), vec![]);
    fs::create_dir_all(env.0.join("tests")).unwrap();
    fs::create_dir(env.0.join("rt")).unwrap();
    fs::write(env.0.join("rt/config.toml"), "[daemon]\nmax_workers = 2\n").unwrap();
    fs::write(
        env.0.join("tests/run.spec.ts"),
        r#"import {test} from '@crewkit/playright';
import {appendFileSync} from 'node:fs';
test('lease', async ({ page, context }) => {
  const second = await context.newPage();
  await second.goto('data:text/html,second-page');
  await page.goto('data:text/html,private-page-name');
  appendFileSync('workers', process.env.RUN_NAME + '\n');
  if (process.env.RUN_NAME === 'first') await new Promise(resolve => setTimeout(resolve, 20000));
});
"#,
    )
    .unwrap();
    env.start("first");
    env.wait_for(0, "workers", "first");
    env.start("second");
    env.wait_for(1, "second", "waiting for worker slots");
    assert_eq!(
        fs::read_to_string(env.0.join("workers")).unwrap(),
        "first\n"
    );
    let out = env.command().args(["top", "--json"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(view["runs"][env.1[0].id().to_string()]["phase"], "running");
    assert_eq!(view["runs"][env.1[1].id().to_string()]["phase"], "waiting");
    assert_eq!(view["max_workers"], 1);
    assert_eq!(view["by_kind"]["runner"]["processes"], 2);
    assert_eq!(view["by_kind"]["daemon"]["processes"], 1);
    assert!(view["total"]["rss_bytes"].as_u64().unwrap() > 0);
    let processes = view["processes"].as_array().unwrap();
    assert_eq!(
        view["total"]["rss_bytes"],
        processes
            .iter()
            .map(|p| p["rss_bytes"].as_u64().unwrap())
            .sum::<u64>()
    );
    assert!(processes
        .iter()
        .any(|p| p["kind"] == "worker" && p["run_pid"] == env.1[0].id()));
    assert_eq!(view["by_kind"]["worker"]["processes"], 1);
    assert_eq!(view["by_kind"]["reaper"]["processes"], 3);
    assert!(processes.iter().any(|p| p["kind"] == "reaper"
        && p["pid"] == view["daemon_reaper_pid"]
        && p["run_pid"].is_null()));
    for runner in &env.1 {
        let pid = runner.id();
        let reaper = &view["runs"][pid.to_string()]["reaper_pid"];
        assert!(processes
            .iter()
            .any(|p| p["kind"] == "reaper" && p["pid"] == *reaper && p["run_pid"] == pid));
    }
    let tabs = view["sessions"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    for tab in tabs {
        assert_eq!(tab["state"], "HOT");
        let id = tab["id"].as_str().unwrap();
        assert_eq!(view["session_workers"][id]["run_pid"], env.1[0].id());
        assert_eq!(tab["worker_pid"], tabs[0]["worker_pid"]);
    }
    assert!(
        view["by_kind"]["renderer"]["processes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(!view.to_string().contains("private-page-name"));
    assert!(!view.to_string().contains("RUN_NAME"));
    let human = env.command().args(["top", "--once"]).output().unwrap();
    assert!(human.status.success());
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(
        text.contains("waiting") && text.contains("workers 1/1"),
        "{text}"
    );
    assert!(!text.contains('\x1b'));
    env.1[0].kill().unwrap();
    env.1[0].wait().unwrap();
    assert!(env.1[1].wait().unwrap().success());
    assert_eq!(
        fs::read_to_string(env.0.join("workers")).unwrap(),
        "first\nsecond\n"
    );
}

#[test]
fn queued_runner_honors_global_timeout_while_waiting_for_slots() {
    let _shared = crate::common::shared_test_guard();
    let mut env = Fixture(unique_budget_dir("gt"), vec![]);
    fs::create_dir_all(env.0.join("tests")).unwrap();
    fs::create_dir(env.0.join("rt")).unwrap();
    fs::write(
        env.0.join("global-teardown.ts"),
        "import { writeFileSync } from 'node:fs';\nexport default async function () { if (process.env.RUN_NAME === 'second') writeFileSync('teardown.ran', '1'); }\n",
    )
    .unwrap();
    fs::write(
        env.0.join("playright.config.ts"),
        "import { defineConfig } from '@crewkit/playright';\nexport default defineConfig({ testDir: './tests', globalTeardown: './global-teardown.ts' });\n",
    )
    .unwrap();
    fs::write(
        env.0.join("tests/run.spec.ts"),
        r#"import {test} from '@crewkit/playright';
import {appendFileSync} from 'node:fs';
test('hold', async () => {
  appendFileSync('workers', process.env.RUN_NAME + '\n');
  if (process.env.RUN_NAME === 'first') await new Promise(resolve => setTimeout(resolve, 20000));
});
"#,
    )
    .unwrap();
    env.start("first");
    env.wait_for(0, "workers", "first");

    let started = Instant::now();
    let out = env
        .command()
        .args(["test", "--workers=1", "--global-timeout=600", "--output", "second-results"])
        .env("RUN_NAME", "second")
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "expected exit 1:\n{stderr}");
    assert!(
        stderr.contains("Timed out waiting 600ms for the entire test run"),
        "missing global timeout message:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(12),
        "second runner waited {elapsed:?} instead of timing out promptly"
    );
    assert!(
        env.0.join("teardown.ran").exists(),
        "globalTeardown did not run after global-timeout during budget::reserve"
    );
    let last_run: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.0.join("second-results/.last-run.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(last_run["status"], "interrupted", "{last_run:#}");
    assert_eq!(
        fs::read_to_string(env.0.join("workers")).unwrap(),
        "first\n"
    );
}
