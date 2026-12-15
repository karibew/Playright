//! E2E tests for issues #52 (cross-origin iframes and frame actions: `frame.evaluate()`,
//! `frame.goto()`, `frame.waitForLoadState()`, `frame.content()`, `page.frames()` / `page.frame()`)
//! and #45 (live frame lifecycle events: `frameattached`, `framenavigated`, `framedetached`).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

fn start_server(origin_label: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let Ok(n) = socket.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&data).to_string();
                let raw_target = head.split_whitespace().nth(1).unwrap_or("/");
                let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
                let body = match path {
                    "/host" => {
                        let cross_src = query
                            .strip_prefix("cross=")
                            .unwrap_or("about:blank");
                        format!(
                            r#"<!doctype html>
<html>
<head><title>Host Page</title></head>
<body>
  <h1>Host</h1>
  <iframe name="cross-frame" src="{cross_src}"></iframe>
</body>
</html>"#
                        )
                    }
                    "/dynamic" => r#"<!doctype html>
<html>
<head><title>Dynamic Frames</title></head>
<body>
  <h1>Dynamic</h1>
  <script>
    window.__addFrame = (name, src) => {
      const f = document.createElement('iframe');
      f.name = name;
      f.src = src;
      document.body.appendChild(f);
    };
    window.__removeFrame = (name) => {
      const f = document.querySelector(`iframe[name="${name}"]`);
      if (f) f.remove();
    };
  </script>
</body>
</html>"#
                        .to_string(),
                    "/child-a" => format!(
                        r#"<!doctype html>
<html>
<head><title>Child A ({origin_label})</title></head>
<body>
  <p id="msg">hello-from-child-a-{origin_label}</p>
  <script>window.__frameVal = 'alpha-{origin_label}';</script>
</body>
</html>"#
                    ),
                    "/child-b" => format!(
                        r#"<!doctype html>
<html>
<head><title>Child B ({origin_label})</title></head>
<body>
  <p id="msg">hello-from-child-b-{origin_label}</p>
  <script>window.__frameVal = 'beta-{origin_label}';</script>
</body>
</html>"#
                    ),
                    _ => "<!doctype html><html><body>ok</body></html>".to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

#[cfg(target_os = "macos")]
const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
const PROJECTS: &[&str] = &["chromium"];

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-fr-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("rt");
        let project_dir = dir.join("proj");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n",
                projects = PROJECTS
                    .iter()
                    .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
                    .collect::<String>()
            ),
        );
        env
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
            .env("PLAYRIGHT_MAX_HOT_TABS", "6")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!(
                "no JSON report for {args:?}:\n{}{}",
                stdout,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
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

fn assert_all_passed(report: &Value, expected_min: u64) {
    let passed = report["stats"]["passed"].as_u64().unwrap_or(0);
    let failed = report["stats"]["failed"].as_u64().unwrap_or(0);
    assert!(
        failed == 0 && passed >= expected_min,
        "expected >= {expected_min} passed and 0 failed, got passed={passed}, failed={failed}:\n{}",
        serde_json::to_string_pretty(report).unwrap_or_default()
    );
}

#[test]
fn cross_origin_frames_and_lifecycle_events() {
    let origin_a = start_server("originA");
    let origin_b = start_server("originB");
    let env = RunnerEnv::new("xorigin", &origin_a);

    env.write(
        "tests/frames.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';

const ORIGIN_B = '{origin_b}';

test('cross-origin frame actions: evaluate, content, goto, waitForLoadState', async ({{ page }}) => {{
  await page.goto(`/host?cross=${{ORIGIN_B}}/child-a`);

  // Wait until the cross-origin frame appears in page.frames().
  let crossFrame = page.frame({{ name: 'cross-frame' }});
  for (let i = 0; i < 30 && !crossFrame; i++) {{
    await page.waitForTimeout(50);
    crossFrame = page.frame({{ name: 'cross-frame' }});
  }}
  expect(crossFrame).not.toBeNull();
  expect(crossFrame!.isDetached()).toBe(false);
  expect(crossFrame!.parentFrame()).toBe(page.mainFrame());
  expect(page.mainFrame().childFrames()).toContain(crossFrame);

  await crossFrame!.waitForLoadState('load');

  const val = await crossFrame!.evaluate((suffix: string) => `${{(window as any).__frameVal}}:${{suffix}}`, 'ok');
  expect(val).toBe('alpha-originB:ok');

  const html = await crossFrame!.content();
  expect(html).toContain('hello-from-child-a-originB');

  const title = await crossFrame!.title();
  expect(title).toContain('Child A (originB)');

  await crossFrame!.goto(`${{ORIGIN_B}}/child-b`, {{ waitUntil: 'load' }});
  await crossFrame!.waitForLoadState('domcontentloaded');

  const valB = await crossFrame!.evaluate(() => (window as any).__frameVal);
  expect(valB).toBe('beta-originB');
  expect(await crossFrame!.content()).toContain('hello-from-child-b-originB');
}});

test('live frame lifecycle events: frameattached, framenavigated, framedetached', async ({{ page }}) => {{
  await page.goto('/dynamic');

  const attached: string[] = [];
  const navigated: string[] = [];
  const detached: string[] = [];

  page.on('frameattached', (f) => attached.push(f.name() || f.url()));
  page.on('framenavigated', (f) => navigated.push(f.url()));
  page.on('framedetached', (f) => detached.push(f.name() || f.url()));

  const attachPromise = page.waitForEvent('frameattached');
  const navPromise = page.waitForEvent('framenavigated', (f) => f.url().includes('/child-a'));
  await page.evaluate((src: string) => (window as any).__addFrame('dyn', src), `${{ORIGIN_B}}/child-a`);

  const dynFrame = await attachPromise;
  const navFrame = await navPromise;
  expect(navFrame.url()).toContain('/child-a');
  expect(attached.length).toBeGreaterThan(0);
  expect(navigated.some((u) => u.includes('/child-a'))).toBe(true);

  const detachPromise = page.waitForEvent('framedetached');
  await page.evaluate(() => (window as any).__removeFrame('dyn'));
  const gone = await detachPromise;
  expect(gone.isDetached()).toBe(true);
  expect(detached.length).toBeGreaterThan(0);

  let evalThrew = false;
  try {{
    await gone.evaluate(() => 1);
  }} catch {{
    evalThrew = true;
  }}
  expect(evalThrew).toBe(true);
  expect(dynFrame).toBeDefined();
}});
"#
        ),
    );

    let report = env.test_json(&["tests/frames.spec.ts"]);
    assert_all_passed(&report, (PROJECTS.len() as u64) * 2);
}
