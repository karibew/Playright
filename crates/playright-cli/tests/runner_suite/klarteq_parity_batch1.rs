//! End-to-end parity regressions for Klarteq Batch 1 (P0 #1–#6, P1 #7–#13, P2 #14–#20).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::common::{playright_bin, RunnerEnv};

fn spawn_parity_server() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp = if path.starts_with("/api") {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    } else if path.starts_with("/redir") {
                        "HTTP/1.1 302 Found\r\nLocation: /api\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if path.starts_with("/500") {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnon"
                    } else if path.starts_with("/favicon.ico") {
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 67\r\nConnection: close\r\n\r\n<!doctype html><title>T</title><h1>Salut</h1><label>Nom<input></label>"
                    };
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn sdk_dir() -> PathBuf {
    repo_root().join("packages/test")
}

#[test]
fn klarteq_parity_kit_passes_under_bun_and_node_with_playwright_json_and_cli_flags() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq", "kit");
    let (port, stop) = spawn_parity_server();
    let work = &env.project_dir;
    let kit_src = repo_root().join("bench/parity-kit");

    std::fs::copy(kit_src.join("gaps.spec.ts"), work.join("gaps.spec.ts")).unwrap();
    std::fs::copy(kit_src.join("param.spec.ts"), work.join("param.spec.ts")).unwrap();
    let cfg = std::fs::read_to_string(kit_src.join("playwright.config.ts"))
        .unwrap()
        .replace("39978", &port.to_string());
    std::fs::write(work.join("playwright.config.ts"), cfg).unwrap();

    // 1. Run all 15 tests under Bun (default when available) + verify Playwright JSON schema.
    let json_bun = work.join("out-bun.json");
    let out_bun = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("JSON_OUT", &json_bun)
        .args(["test", "gaps.spec.ts", "param.spec.ts"])
        .output()
        .expect("run playright test under bun");
    let bun_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_bun.stdout),
        String::from_utf8_lossy(&out_bun.stderr)
    );
    assert!(out_bun.status.success(), "Kit failed under Bun:\n{bun_text}");
    assert!(json_bun.is_file(), "JSON output file missing");
    let parsed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_bun).unwrap()).unwrap();
    assert!(parsed.get("config").is_some(), "missing config key");
    assert!(parsed.get("errors").is_some(), "missing errors key");
    assert!(parsed.get("stats").is_some(), "missing stats key");
    let suites = parsed["suites"].as_array().expect("missing suites array");
    assert_eq!(suites.len(), 2, "expected 2 file suites in JSON report");
    let spec_count: usize = suites
        .iter()
        .map(|s| s["specs"].as_array().map(|a| a.len()).unwrap_or(0))
        .sum();
    assert_eq!(spec_count, 15, "expected 15 specs in Playwright JSON report");
    assert_eq!(parsed["stats"]["expected"].as_u64(), Some(15));
    assert_eq!(parsed["stats"]["unexpected"].as_u64(), Some(0));

    // Item #20: no untracked `.playright/` created in the project root.
    assert!(
        !work.join(".playright").exists(),
        "unexpected .playright/ directory created at project root"
    );

    // 2. Run all 15 tests under Node (`PLAYRIGHT_JS_RUNTIME=node`), including `param.spec.ts`.
    let json_node = work.join("out-node.json");
    let out_node = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("PLAYRIGHT_JS_RUNTIME", "node")
        .env("JSON_OUT", &json_node)
        .args(["test", "gaps.spec.ts", "param.spec.ts"])
        .output()
        .expect("run playright test under node");
    let node_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_node.stdout),
        String::from_utf8_lossy(&out_node.stderr)
    );
    assert!(out_node.status.success(), "Kit failed under Node:\n{node_text}");

    // 3. Item #6: `gaps.spec.ts:2` selects ONLY line 2 (1 test), not lines 2..5.
    let list_line = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .args(["test", "gaps.spec.ts:2", "--list"])
        .output()
        .expect("list gaps.spec.ts:2");
    let list_line_out = String::from_utf8_lossy(&list_line.stdout);
    assert!(list_line.status.success(), "{list_line_out}");
    assert!(
        list_line_out.contains("Total: 1 test in 1 file"),
        "expected exact 1 test for gaps.spec.ts:2, got:\n{list_line_out}"
    );

    // 4. Item #12: substring target (`gaps`), `-g`, and `--browser chromium`.
    let list_sub = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .args(["test", "gaps", "--list"])
        .output()
        .expect("list gaps substring");
    assert!(
        String::from_utf8_lossy(&list_sub.stdout).contains("Total: 14 tests in 1 file"),
        "expected substring `gaps` to match 14 tests:\n{}",
        String::from_utf8_lossy(&list_sub.stdout)
    );

    let list_g = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .args(["test", "-g", "P0-1", "--browser", "chromium", "--list"])
        .output()
        .expect("list -g --browser");
    assert!(
        list_g.status.success()
            && String::from_utf8_lossy(&list_g.stdout).contains("Total: 1 test in 1 file"),
        "expected `-g P0-1 --browser chromium` to succeed with 1 test:\n{}{}",
        String::from_utf8_lossy(&list_g.stdout),
        String::from_utf8_lossy(&list_g.stderr)
    );

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn klarteq_parity_conditions_identity_and_fixture_teardown_capsule() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq", "extra");
    let (port, stop) = spawn_parity_server();
    let work = &env.project_dir;

    // Local conditional-exports package to verify Item #4 (`NODE_OPTIONS=--conditions=react-server`).
    let pkg_dir = work.join("node_modules/cond-probe");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    std::fs::write(
        pkg_dir.join("package.json"),
        r#"{"name":"cond-probe","type":"module","exports":{".":{"react-server":"./server.mjs","default":"./client.mjs"}}}"#,
    )
    .unwrap();
    std::fs::write(pkg_dir.join("server.mjs"), "export const mode = 'react-server';\n").unwrap();
    std::fs::write(
        pkg_dir.join("client.mjs"),
        "throw new Error('This module cannot be imported from a Client Component module');\n",
    )
    .unwrap();

    std::fs::write(
        work.join("playwright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from "@playwright/test";
export default defineConfig({{
  testDir: ".",
  workers: 1,
  timeout: 15000,
  use: {{ baseURL: "http://127.0.0.1:{port}" }},
}});"#
        ),
    )
    .unwrap();

    std::fs::write(
        work.join("extra.spec.ts"),
        r#"import { test, expect } from "@playwright/test";
import { mode } from "cond-probe";

test("NODE_OPTIONS --conditions=react-server forwarded to worker", () => {
  expect(mode).toBe("react-server");
});

test("route.request() and requestfailed preserve Request identity and new API surface", async ({ page, context, browser }) => {
  expect(context.browser()).toBe(browser);
  expect(Array.isArray(context.backgroundPages())).toBe(true);
  expect(typeof context.listenerCount).toBe("function");
  expect(typeof browser.listenerCount).toBe("function");
  expect(typeof page.prependListener).toBe("function");

  const seen = new Set<unknown>();
  let failedSame = false;
  let routeSame = false;
  page.on("request", (r) => seen.add(r));
  page.on("requestfailed", (r) => {
    if (seen.has(r) && r.failure()?.errorText) failedSame = true;
  });
  await page.route("**/api", async (route) => {
    const req = route.request();
    seen.add(req);
    routeSame = true;
    await route.abort("failed");
  });

  await page.goto("/");
  await page.evaluate(() => fetch("/api").catch(() => "aborted"));
  await expect.poll(() => failedSame).toBe(true);
  expect(routeSame).toBe(true);

  const msgs = await page.consoleMessages();
  expect(Array.isArray(msgs)).toBe(true);
  const reqs = await page.requests();
  expect(reqs.length).toBeGreaterThan(0);
  const sizes = await reqs[0].sizes();
  expect(typeof sizes.requestHeadersSize).toBe("number");
  expect(typeof reqs[0].timing().startTime).toBe("number");
});

const teardownTest = test.extend<{ badFixture: string }>({
  badFixture: async ({ page }, use) => {
    await page.goto("/");
    await use("ok");
    throw new Error("fixture-teardown-boom");
  },
});

teardownTest("fixture teardown failure is recorded in failure-capsule.json", async ({ badFixture }) => {
  expect(badFixture).toBe("ok");
});
"#,
    )
    .unwrap();

    let out = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("NODE_OPTIONS", "--conditions=react-server")
        .args(["test", "extra.spec.ts"])
        .output()
        .expect("run extra.spec.ts");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("2 passed") && text.contains("1 failed"),
        "expected 2 passed + 1 intentional teardown failure:\n{text}"
    );

    // Item #19: verify failure-capsule.json contains both the teardown message and stack trace.
    let results_root = work.join("test-results");
    let mut found_capsule = None;
    if let Ok(entries) = std::fs::read_dir(&results_root) {
        for e in entries.flatten() {
            let cap = e.path().join("failure-capsule.json");
            if cap.is_file() {
                found_capsule = Some(cap);
                break;
            }
        }
    }
    let cap_path = found_capsule.expect("expected failure-capsule.json to be materialized");
    let cap_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cap_path).unwrap()).unwrap();
    let fail_msg = cap_json["failure"]["message"].as_str().unwrap_or("");
    let fail_stack = cap_json["failure"]["stack"].as_str().unwrap_or("");
    assert!(
        fail_msg.contains("fixture-teardown-boom"),
        "capsule missing fixture teardown message: {cap_json}"
    );
    assert!(
        fail_stack.contains("fixture-teardown-boom") && fail_stack.contains("extra.spec.ts"),
        "capsule missing fixture teardown stack: {cap_json}"
    );

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn klarteq_migrate_report_discovers_all_configs_and_scopes_to_test_dir() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq", "migrate");
    let work = &env.project_dir;
    std::fs::create_dir_all(work.join("e2e")).unwrap();
    std::fs::create_dir_all(work.join("src")).unwrap();

    std::fs::write(
        work.join("playwright.config.ts"),
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './e2e' });\n",
    )
    .unwrap();
    std::fs::write(
        work.join("playwright-smoke.config.ts"),
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './e2e' });\n",
    )
    .unwrap();
    std::fs::write(
        work.join("e2e/login.spec.ts"),
        "import { test, expect } from '@playwright/test';\ntest('login', async ({ page }) => { await page.goto('/'); });\n",
    )
    .unwrap();
    // Unrelated unit tests outside Playwright's `testDir` must NOT inflate spec counts.
    for i in 0..5 {
        std::fs::write(
            work.join(format!("src/util{i}.test.ts")),
            "import { describe, it, expect } from 'vitest';\nit('adds', () => expect(1+1).toBe(2));\n",
        )
        .unwrap();
    }

    let out = Command::new(playright_bin())
        .current_dir(work)
        .args(["migrate", "--report", "--json"])
        .output()
        .expect("run migrate --report");
    assert!(
        out.status.success(),
        "migrate --report failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(
        report["summary"]["configFiles"].as_u64(),
        Some(2),
        "expected both playwright.config.ts and playwright-smoke.config.ts: {report}"
    );
    assert_eq!(
        report["summary"]["specFiles"].as_u64(),
        Some(1),
        "expected only e2e/login.spec.ts, ignoring src/*.test.ts: {report}"
    );
    assert_eq!(report["summary"]["estimatedTests"].as_u64(), Some(1));
}
