//! Runner fixes found in the review of the integration branch (#72, #63, #62).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::process::Command as StdCommand;

use serde_json::Value;

use crate::common::{find_test as find, RunnerEnv};

fn new_env(name: &str) -> RunnerEnv {
    RunnerEnv::with_shared_single_engine("pi", name, "chromium", None)
        .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
        .with_env("GIT_CONFIG_NOSYSTEM", "1")
}

fn config(extra: &str) -> String {
    format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{ testDir: './tests', workers: 1, {extra} use: {{ engine: 'chromium' }} }});\n"
    )
}

/// R-72-1: the worker sends `test_teardown` as soon as the body ends, and the runner allowed
/// only a fixed 15s for everything left, whatever the test timeout. An afterEach that takes
/// longer than that but stays within the test timeout is a pass, as in Playwright.
#[test]
fn slow_after_each_within_the_test_timeout_passes() {
    let env = new_env("afe")
        .with_env("PLAYRIGHT_TEARDOWN_WATCHDOG_GRACE_MS", "400")
        .with_env("PLAYRIGHT_POST_BODY_ALLOWANCE_MS", "400");
    env.write("playright.config.ts", &config("timeout: 3000,"));
    env.write(
        "tests/slow.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.afterEach(async () => {
  await new Promise((r) => setTimeout(r, 650));
});

test('body is quick, afterEach is slow', async () => {
  expect(1).toBe(1);
});
"#,
    );
    let (code, report, text) = env.test_json_code(&[]);
    let t = find(&report, "body is quick, afterEach is slow");
    assert_eq!(t["status"], "passed", "{text}\n{report:#}");
    assert_eq!(code, Some(0), "{text}");
}

/// R-runner-6: an afterEach exceeding the test timeout must fail cleanly in JS (neither
/// silently passing under POST_BODY_ALLOWANCE_MS nor getting SIGKILLed by the Rust watchdog).
#[test]
fn after_each_exceeding_timeout_fails_cleanly_in_js() {
    let env = new_env("afe-to");
    env.warm_engine();
    env.write("playright.config.ts", &config("timeout: 600,"));
    env.write(
        "tests/after-each-timeout.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
import fs from 'node:fs';
import path from 'node:path';

const pidFile = path.join(process.cwd(), 'worker-pid.txt');

test.describe('exceeds timeout within post-body allowance', () => {
  test.afterEach(async () => {
    await new Promise((r) => setTimeout(r, 2000));
  });

  test('slow afterEach exceeds 600ms timeout', async () => {
    fs.writeFileSync(pidFile, String(process.pid));
    expect(1).toBe(1);
  });
});

test.describe('hanging afterEach', () => {
  test.afterEach(async () => {
    await new Promise((r) => setTimeout(r, 30000));
  });

  test('hanging afterEach fails in JS', async () => {
    expect(1).toBe(1);
  });
});

test('worker was not killed and respawned', async () => {
  const firstPid = Number(fs.readFileSync(pidFile, 'utf8'));
  expect(process.pid).toBe(firstPid);
});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["tests/after-each-timeout.spec.ts"], 60);
    let slow = find(&report, "slow afterEach exceeds 600ms timeout");
    assert_eq!(slow["status"], "failed", "{text}\n{report:#}");
    assert_eq!(slow["errorMessage"], r#"Test timeout of 600ms exceeded while running "afterEach" hook."#, "{report:#}");
    let hanging = find(&report, "hanging afterEach fails in JS");
    assert_eq!(hanging["status"], "failed", "{text}\n{report:#}");
    assert_eq!(hanging["errorMessage"], r#"Test timeout of 600ms exceeded while running "afterEach" hook."#, "{report:#}");
    let same_worker = find(&report, "worker was not killed and respawned");
    assert_eq!(same_worker["status"], "passed", "{text}\n{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-72-2: the watchdog of a test started at `test_begin`, before the previous group's
/// afterAll and the new group's beforeAll, so two slow hooks (each within the timeout) got the
/// test killed and blamed.
#[test]
fn slow_hooks_before_the_test_do_not_trip_the_watchdog() {
    let env = new_env("hooks").with_env("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS", "300");
    env.write("playright.config.ts", &config("timeout: 1100,"));
    env.write(
        "tests/hooks.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.describe('first', () => {
  test.afterAll(async () => {
    await new Promise((r) => setTimeout(r, 800));
  });
  test('first test', async () => {
    expect(1).toBe(1);
  });
});

test.describe('second', () => {
  test.beforeAll(async () => {
    await new Promise((r) => setTimeout(r, 800));
  });
  test('second test', async () => {
    expect(2).toBe(2);
  });
});
"#,
    );
    let (code, report, text) = env.test_json_code(&[]);
    assert_eq!(find(&report, "first test")["status"], "passed", "{text}\n{report:#}");
    assert_eq!(find(&report, "second test")["status"], "passed", "{text}\n{report:#}");
    assert_eq!(code, Some(0), "{text}");
}

/// R-72-3: a test the watchdog killed (a synchronous loop) went into `exclude_tests`, so
/// `retries` never applied. It is retried in a new worker, and fails with the timeout message
/// once its retries are used up.
#[test]
fn watchdog_killed_test_is_retried_in_a_new_worker() {
    let env = new_env("wdr").with_env("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS", "300");
    env.warm_engine();
    env.write("playright.config.ts", &config("timeout: 400, retries: 1,"));
    env.write(
        "tests/loop.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('hangs once', async ({}, testInfo) => {
  if (testInfo.retry === 0) {
    for (;;) {}
  }
  expect(testInfo.retry).toBe(1);
});

test('hangs every time', async () => {
  for (;;) {}
});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["tests/loop.spec.ts"], 120);
    let once = find(&report, "hangs once");
    assert_eq!(once["status"], "passed", "{text}\n{report:#}");
    assert_eq!(once["retry"], 1, "{report:#}");
    let always = find(&report, "hangs every time");
    assert_eq!(always["status"], "failed", "{report:#}");
    assert_eq!(always["retry"], 1, "{report:#}");
    assert_eq!(always["errorMessage"], "Test timeout of 400ms exceeded.", "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-63-1: without `projects` in the config, failures are saved under the engine name but
/// `--last-failed` looked them up under "", so it reran nothing.
#[test]
fn last_failed_without_projects_reruns_the_failure() {
    let env = new_env("lf");
    env.write(
        "tests/lf.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('good', async () => {
  expect(1).toBe(1);
});

test('bad', async () => {
  expect(1).toBe(2);
});
"#,
    );
    let (code, _, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    let (code, report, text) = env.test_json_code(&["--last-failed"]);
    assert_eq!(report["tests"].as_array().map(|a| a.len()), Some(1), "{text}\n{report:#}");
    assert_eq!(find(&report, "bad")["status"], "failed", "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

#[test]
fn list_last_failed_without_projects_lists_only_the_failure() {
    let env = new_env("list-lf");
    env.write(
        "tests/lf.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('good', async () => {
  expect(1).toBe(1);
});

test('bad', async () => {
  expect(1).toBe(2);
});
"#,
    );
    let (code, _, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    let out = env.run(&["test", "--list", "--last-failed", "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    let listed: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("bad JSON: {e}\n{stdout}\n{stderr}"));
    assert_eq!(listed["total"], 1, "{listed:#}");
    let tests = listed["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 1, "{listed:#}");
    assert_eq!(tests[0]["titlePath"], serde_json::json!(["bad"]), "{listed:#}");
}

/// R-63-2: `git ls-files --others` prints paths relative to the working directory, and they
/// were joined to the repository root, so a new untracked spec was missed from a subdirectory.
#[test]
fn only_changed_sees_untracked_specs_from_a_subdirectory() {
    let env = new_env("oc");
    env.write("tests/old.spec.ts", "import { test } from '@crewkit/playright';\ntest('old', async () => {});\n");
    let git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(&env.project_dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "initial"]);
    env.write(
        "tests/sub/new.spec.ts",
        "import { test } from '@crewkit/playright';\ntest('brand new', async () => {});\n",
    );
    let sub = env.project_dir.join("tests/sub");
    let out = env.run_in(
        &sub,
        &["test", "--config", "../../playright.config.ts", "--only-changed", "--list", "--json"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(listed["total"], 1, "{listed:#}");
    assert_eq!(listed["tests"][0]["title"], "brand new", "{listed:#}");
}

/// R-62-1: a test still running when the run stops (`--global-timeout`) vanished from every
/// report and `.last-run.json` said "passed". It is reported as interrupted and the run fails.
#[test]
fn global_timeout_reports_the_running_test_as_interrupted() {
    let env = new_env("gt");
    env.warm_engine();
    let marker = env.project_dir.join("began.txt");
    env.write(
        "tests/slow.spec.ts",
        &format!(
            r#"import {{ test }} from '@crewkit/playright';
import fs from 'node:fs';

test('very slow test', async () => {{
  fs.writeFileSync({marker:?}, 'x');
  await new Promise((r) => setTimeout(r, 40000));
}});
"#,
            marker = marker.to_string_lossy()
        ),
    );
    let (code, report, text) = env.test_json_bounded(&["--global-timeout", "1000"], 60);
    assert_eq!(code, Some(1), "{text}");
    assert!(marker.exists(), "the slow test never began within the global timeout:\n{text}");
    let t = find(&report, "very slow test");
    assert_eq!(t["status"], "interrupted", "{report:#}");
    assert_eq!(report["stats"]["interrupted"], 1, "{report:#}");
    let last = std::fs::read_to_string(env.project_dir.join("test-results/.last-run.json")).unwrap();
    let last: Value = serde_json::from_str(&last).unwrap();
    assert_eq!(last["status"], "failed", "{last:#}");
}

/// R-62-1, `--global-timeout` striking while no test is in flight: the last run must not say
/// "passed", and it records why it stopped.
#[test]
fn global_timeout_with_no_test_in_flight_does_not_save_passed() {
    let env = new_env("gt0");
    env.write("playright.config.ts", &config("globalSetup: './setup.ts',"));
    env.write(
        "setup.ts",
        "export default async function () { await new Promise((r) => setTimeout(r, 800)); }\n",
    );
    env.write(
        "tests/ok.spec.ts",
        "import { test } from '@crewkit/playright';\ntest('ok', async () => {});\n",
    );
    let out = env.run(&["test", "--global-timeout", "350", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let last = std::fs::read_to_string(env.project_dir.join("test-results/.last-run.json")).unwrap();
    let last: Value = serde_json::from_str(&last).unwrap();
    assert_ne!(last["status"], "passed", "{last:#}");
}

/// R-62-1, `--max-failures`: the failure of one worker stops the others, and the test a stopped
/// worker was running is reported as interrupted instead of vanishing. Whether the second
/// worker began its test before the stop depends on the slots the daemon grants, so a marker
/// file tells.
#[test]
fn max_failures_reports_the_other_workers_running_test_as_interrupted() {
    let env = new_env("mf").with_env("PLAYRIGHT_MAX_WORKERS", "2");
    env.warm_engine();
    env.write("playright.config.ts", &config("").replace("workers: 1", "workers: 2"));
    let marker = env.project_dir.join("began.txt");
    env.write(
        "tests/a-fail.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
import fs from 'node:fs';

test('fails late', async () => {{
  const deadline = Date.now() + 1500;
  while (!fs.existsSync({marker:?}) && Date.now() < deadline) {{
    await new Promise((r) => setTimeout(r, 25));
  }}
  expect(1).toBe(2);
}});
"#,
            marker = marker.to_string_lossy()
        ),
    );
    env.write(
        "tests/b-slow.spec.ts",
        &format!(
            r#"import {{ test }} from '@crewkit/playright';
import fs from 'node:fs';

test('still running', async () => {{
  fs.writeFileSync({marker:?}, 'x');
  await new Promise((r) => setTimeout(r, 40000));
}});
"#,
            marker = marker.to_string_lossy()
        ),
    );
    let (code, report, text) = env.test_json_bounded(&["-x"], 60);
    assert_eq!(code, Some(1), "{text}");
    if marker.exists() {
        assert_eq!(find(&report, "still running")["status"], "interrupted", "{report:#}");
    } else {
        eprintln!("the daemon granted one slot: nothing was running when the run stopped");
    }
}

/// R-runner-4: a beforeAll that blocks the event loop every time, with `retries: 1`, must end
/// as a failure after the attempts are used up, not respawn workers forever.
#[test]
fn hanging_before_all_with_retries_ends_after_the_attempts() {
    let env = new_env("bah").with_env("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS", "300");
    env.warm_engine();
    env.write("playright.config.ts", &config("timeout: 400, retries: 1,"));
    env.write(
        "tests/hang.spec.ts",
        r#"import { test } from '@crewkit/playright';

test.describe('group', () => {
  test.beforeAll(() => {
    for (;;) {}
  });
  test('never starts', async () => {});
});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["tests/hang.spec.ts"], 60);
    let t = find(&report, "never starts");
    assert_eq!(t["status"], "failed", "{text}\n{report:#}");
    assert_eq!(t["retry"], 1, "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-runner-2: the last test owns its suite teardown, including any timeout.
#[test]
fn never_ending_final_after_all_fails_with_a_hook_timeout() {
    let env = new_env("aah");
    env.write("playright.config.ts", &config("timeout: 500,"));
    env.write(
        "tests/after.spec.ts",
        r#"import { test } from '@crewkit/playright';

test.afterAll(() => new Promise(() => {}));
test('fine', async () => {});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["tests/after.spec.ts"], 60);
    assert_eq!(find(&report, "fine")["status"], "failed", "{report:#}");
    assert!(find(&report, "fine")["errorMessage"].as_str().unwrap().contains(r#""afterAll" hook timeout of 500ms exceeded."#), "{text}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-runner-2, the watchdog side: a final afterAll that blocks the event loop is killed
/// while the final test is still in flight, and the run ends.
#[test]
fn blocking_final_after_all_is_killed_by_the_watchdog() {
    let env = new_env("aab").with_env("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS", "300");
    env.write("playright.config.ts", &config("timeout: 400,"));
    env.write(
        "tests/after.spec.ts",
        r#"import { test } from '@crewkit/playright';

test.afterAll(() => {
  for (;;) {}
});
test('fine', async () => {});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["tests/after.spec.ts"], 60);
    assert_eq!(find(&report, "fine")["status"], "failed", "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-runner-6: an assertion failing near the end of the timeout, followed by post-body work
/// that runs past `start + timeout + grace`, must keep its own error instead of getting
/// "Test timeout" from the watchdog.
#[test]
fn late_failure_keeps_its_error_through_slow_post_body_work() {
    let env = new_env("late").with_env("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS", "300");
    env.warm_engine();
    env.write("playright.config.ts", &config("timeout: 1000,"));
    env.write(
        "tests/late.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.afterEach(async () => {
  await new Promise((r) => setTimeout(r, 700));
});

test('fails late', async () => {
  await new Promise((r) => setTimeout(r, 750));
  expect(1).toBe(2);
});
"#,
    );
    let (_, report, text) = env.test_json_bounded(&["tests/late.spec.ts"], 60);
    let t = find(&report, "fails late");
    assert_eq!(t["status"], "failed", "{report:#}");
    assert!(
        !t["errorMessage"].as_str().unwrap_or_default().contains("Test timeout"),
        "{text}\n{report:#}"
    );
}

/// R-63-1 with projects: the failures are saved and looked up under the project's name.
#[test]
fn last_failed_with_projects_reruns_the_failure() {
    let env = new_env("lfp");
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({ testDir: './tests', workers: 1, projects: [{ name: 'main', use: { engine: 'chromium' } }] });\n",
    );
    env.write(
        "tests/lf.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('good', async () => {
  expect(1).toBe(1);
});

test('bad', async () => {
  expect(1).toBe(2);
});
"#,
    );
    let (code, _, text) = env.test_json_code(&[]);
    assert_eq!(code, Some(1), "{text}");
    let (code, report, text) = env.test_json_code(&["--last-failed"]);
    assert_eq!(report["tests"].as_array().map(|a| a.len()), Some(1), "{text}\n{report:#}");
    assert_eq!(find(&report, "bad")["projectName"], "main", "{report:#}");
    assert_eq!(code, Some(1), "{text}");
}

/// R-PR-15 / R-runner-5: the engine warm-up must not hang the worker when the daemon never
/// answers, and must return `'failed'` (not `'ready'`) when the client rejects or returns no
/// session id.
#[test]
fn warm_up_gives_up_when_the_daemon_never_answers() {
    let module = concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test/src/warmup.ts");
    let script = format!(
        r#"import {{ warmEngine }} from {module:?};
const never = {{ send: () => new Promise(() => {{}}) }};
const rejecting = {{ send: async () => {{ throw new Error('daemon refused'); }} }};
const noSid = {{ send: async () => ({{ data: {{ payload: {{}} }} }}) }};
const t0 = Date.now();
const stalled = await warmEngine(never, 'chromium', 300);
const failed = await warmEngine(rejecting, 'chromium', 300);
const missingSid = await warmEngine(noSid, 'chromium', 300);
const ready = await warmEngine({{ send: async () => ({{ data: {{ payload: {{ session_id: 's' }} }} }}) }}, 'chromium', 300);
console.log(JSON.stringify({{ stalled, failed, missingSid, ready, ms: Date.now() - t0 }}));
"#
    );
    let out = StdCommand::new("node")
        .args(["--input-type=module", "-e", &script])
        .output()
        .expect("node");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["stalled"], "stalled", "{v}");
    assert_eq!(v["failed"], "failed", "{v}");
    assert_eq!(v["missingSid"], "failed", "{v}");
    assert_eq!(v["ready"], "ready", "{v}");
    assert!(v["ms"].as_u64().unwrap() < 5000, "{v}");
}

#[test]
fn failure_limit_waits_for_worker_fixture_cleanup() {
    let env = new_env("max-worker-cleanup");
    env.write("playright.config.ts", &config(""));
    env.write(
        "tests/cleanup.spec.ts",
        r#"import { test as base } from '@crewkit/playright';
import fs from 'node:fs';
const test = base.extend({
  service: [async ({}, use) => {
    await use('ready');
    await new Promise(resolve => setTimeout(resolve, 150));
    fs.writeFileSync('closed.txt', 'closed');
  }, {scope: 'worker'}],
});
test('fails', ({service}) => { throw new Error(service); });
test('never started', () => { throw new Error('unexpected'); });
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["-x"], 30);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(report["stats"]["failed"], 1, "{report:#}");
    assert!(env.project_dir.join("closed.txt").exists(), "{text}");
    assert!(text.contains("1 did not run"), "{text}");
}

#[test]
fn worker_fixture_shutdown_cannot_hang_or_exit_silently() {
    for (name, shutdown) in [("fixture-exit", "process.exit(0)"), ("fixture-loop", "for (;;) {}")] {
        let env = new_env(name).with_env("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS", "300");
        env.write("playright.config.ts", &config("timeout: 400,"));
        env.write(
            "tests/cleanup.spec.ts",
            &format!(r#"import {{ test as base }} from '@crewkit/playright';
const test = base.extend({{
  service: [async ({{}}, use) => {{ await use('ready'); {shutdown} }}, {{scope: 'worker'}}],
}});
test('finishes', ({{service}}) => {{}});
"#),
        );
        let (code, _, text) = env.test_json_bounded(&[], 30);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("worker process exited unexpectedly") || text.contains("Worker fixture teardown timeout"), "{text}");
    }
}

#[test]
fn worker_context_survives_between_tests() {
    let env = new_env("worker-context");
    env.write(
        "tests/contexts.spec.ts",
        r#"import { test as base, expect } from '@crewkit/playright';
const test = base.extend({
  ctx: [async ({browser}, use) => {
    const ctx = await browser.newContext();
    await use(ctx);
    await ctx.close();
  }, {scope: 'worker'}],
});
let page;
test('first', async ({ctx}) => {
  page = await ctx.newPage();
  await page.setContent('<title>still open</title>');
});
test('second', async ({ctx}) => {
  expect(await page.title()).toBe('still open');
  await (await ctx.newPage()).close();
});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&[], 45);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(report["stats"]["passed"], 2, "{report:#}");
}

#[test]
fn failure_limit_preserves_results_and_teardown_errors() {
    let env = new_env("limit-teardown");
    env.write(
        "tests/fail.spec.ts",
        r#"import { test as base } from '@crewkit/playright';
const test = base.extend({
  service: [async ({}, use) => {
    await use('ready');
    throw new Error('shutdown marker');
  }, {scope: 'worker'}],
});
test('first', ({service}) => { throw new Error('first failure'); });
test('second', ({service}) => { throw new Error('second failure'); });
test('never started', () => {});
"#,
    );
    let (code, report, text) = env.test_json_bounded(&["--max-failures=2"], 30);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(report["stats"]["failed"], 2, "{report:#}");
    assert!(text.contains("shutdown marker"), "{text}");
    assert!(text.contains("1 did not run"), "{text}");
}
