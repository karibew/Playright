//! v0.3.5 Playwright parity: locator assertions (`toBeEmpty`, `toBeAttached`, `toBeEditable`,
//! `toHaveId`, `toHaveValues`, `toHaveAccessibleName`, `toHaveAccessibleDescription`),
//! `locator.setChecked`, `locator.setInputFiles` with in-memory files or an empty list, and the
//! generic `expect` additions (`toBeOK`, `toPass`, `toContainEqual`, asymmetric matchers).
//!
//! Expected verdicts and messages were recorded from Playwright 1.65.2 on the same markup
//! (`fixtures/v035_assertions_page.html`).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const PAGE: &str = include_str!("fixtures/v035_assertions_page.html");

fn respond(socket: &mut std::net::TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes());
}

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let raw_path = req.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or("/");
                let html = "text/html; charset=utf-8";
                match path {
                    "/page" => respond(&mut socket, "200 OK", html, PAGE),
                    "/json" => respond(&mut socket, "200 OK", "application/json", "{\"a\":1}"),
                    "/gone" => respond(&mut socket, "404 Not Found", "text/plain", "gone away"),
                    "/favicon.ico" => respond(&mut socket, "204 No Content", "image/x-icon", ""),
                    _ => respond(&mut socket, "404 Not Found", html, "<!doctype html><title>404</title>"),
                }
            });
        }
    });
    format!("http://{addr}")
}

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-v035-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        // Both engines run every spec: the page JS of these assertions differs per engine.
        let projects: String = PROJECTS
            .iter()
            .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
            .collect();
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 expect: {{ toPass: {{ timeout: 300 }} }},\n  \
                 projects: [\n{projects}  ],\n}});\n"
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
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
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
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this file on Node (the built
        // `dist/`), the runtime npm users get, instead of Bun.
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

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?}:\n{}", Self::text(&out))
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{}", Self::text(&out)))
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

/// The engines every spec runs on: WebKit exists only on macOS.
const PROJECTS: &[&str] = if cfg!(target_os = "macos") { &["chromium", "webkit"] } else { &["chromium"] };

fn assert_all_passed(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        for project in PROJECTS {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["projectName"] == *project)
                .unwrap_or_else(|| panic!("no result titled {title:?} on {project} in {report:#}"));
            assert_eq!(r["status"], "passed", "{title} on {project}: {r:#}");
        }
    }
    assert_eq!(tests.len(), PROJECTS.len() * titles.len(), "unexpected test count in {report:#}");
}

/// Shared helpers for the specs: `fails(p)` returns the failure message of an assertion, or
/// fails the test when the assertion passed.
const PRELUDE: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
async function fails(p: Promise<unknown> | (() => unknown)): Promise<string> {
  try {
    if (typeof p === 'function') await p(); else await p;
  } catch (e) {
    return String((e as Error).message);
  }
  throw new Error('expected the assertion to fail, it passed');
}
"#;

const LOCATOR_SPEC: &str = r#"
test('toHaveId', async ({ page }) => {
  await page.goto(B + '/page');
  const el = page.locator('#hasid');
  await expect(el).toHaveId('hasid');
  await expect(el).toHaveId(/has/);
  await expect(el).not.toHaveId('nope', { timeout: 200 });
  const bad = await fails(expect(el).toHaveId('nope', { timeout: 200 }));
  expect(bad).toContain('toHaveId');
  expect(bad).toContain('hasid');
  const neg = await fails(expect(el).not.toHaveId('hasid', { timeout: 200 }));
  expect(neg).toContain('not.toHaveId');
  // The id is set later: the assertion retries until it holds.
  await page.evaluate(() => setTimeout(() => { document.getElementById('plain')!.id = 'later'; }, 150));
  await expect(page.locator('div', { hasText: 'plain' })).toHaveId('later');
});

test('toBeEmpty', async ({ page }) => {
  await page.goto(B + '/page');
  await expect(page.locator('#i-empty')).toBeEmpty();
  await expect(page.locator('#t-empty')).toBeEmpty();
  // A container is empty when its text content is blank, child elements or not.
  await expect(page.locator('#d-empty')).toBeEmpty();
  await expect(page.locator('#d-kids')).toBeEmpty();
  await expect(page.locator('#i-full')).not.toBeEmpty();
  await expect(page.locator('#d-text')).not.toBeEmpty({ timeout: 200 });
  const full = await fails(expect(page.locator('#i-full')).toBeEmpty({ timeout: 200 }));
  expect(full).toContain('toBeEmpty()');
  expect(full).toContain('notEmpty');
  const neg = await fails(expect(page.locator('#d-empty')).not.toBeEmpty({ timeout: 200 }));
  expect(neg).toContain('not.toBeEmpty()');
  // A locator that matches nothing fails in both directions.
  await fails(expect(page.locator('#missing')).toBeEmpty({ timeout: 200 }));
  await fails(expect(page.locator('#missing')).not.toBeEmpty({ timeout: 200 }));
  // Retries until the value is cleared.
  await page.evaluate(() => setTimeout(() => { (document.getElementById('i-full') as HTMLInputElement).value = ''; }, 150));
  await expect(page.locator('#i-full')).toBeEmpty();
});

test('toBeAttached', async ({ page }) => {
  await page.goto(B + '/page');
  await expect(page.locator('#plain')).toBeAttached();
  // Hidden elements are attached.
  await expect(page.locator('#d2')).toBeAttached();
  await expect(page.locator('#missing')).not.toBeAttached();
  await expect(page.locator('#missing')).toBeAttached({ attached: false });
  const missing = await fails(expect(page.locator('#missing')).toBeAttached({ timeout: 200 }));
  expect(missing).toContain('toBeAttached()');
  expect(missing).toContain('element(s) not found');
  const present = await fails(expect(page.locator('#plain')).toBeAttached({ attached: false, timeout: 200 }));
  expect(present).toContain('toBeAttached({ attached: false })');
  expect(present).toContain('Received: attached');
  const neg = await fails(expect(page.locator('#plain')).not.toBeAttached({ timeout: 200 }));
  expect(neg).toContain('not.toBeAttached()');
  // Several matches are a strict-mode violation, as in Playwright.
  const strict = await fails(expect(page.locator('span')).toBeAttached({ timeout: 200 }));
  expect(strict).toContain('strict mode violation');
  // Waits for the element to be added, then to be removed.
  await page.evaluate(() => setTimeout(() => { document.body.insertAdjacentHTML('beforeend', '<p id="late">late</p>'); }, 150));
  await expect(page.locator('#late')).toBeAttached();
  await page.evaluate(() => setTimeout(() => { document.getElementById('late')!.remove(); }, 150));
  await expect(page.locator('#late')).not.toBeAttached();
});

test('toBeEditable', async ({ page }) => {
  await page.goto(B + '/page');
  await expect(page.locator('#i-empty')).toBeEditable();
  await expect(page.locator('#ce')).toBeEditable();
  await expect(page.locator('#rtb2')).toBeEditable();
  await expect(page.locator('#sel')).toBeEditable();
  await expect(page.locator('#ro')).toBeEditable({ editable: false });
  await expect(page.locator('#dis')).toBeEditable({ editable: false });
  await expect(page.locator('#ro')).not.toBeEditable();
  // A label stands for its control (a read-only input here).
  await expect(page.locator('#lbl')).not.toBeEditable();
  const ro = await fails(expect(page.locator('#ro')).toBeEditable({ timeout: 200 }));
  expect(ro).toContain('toBeEditable()');
  expect(ro).toContain('Received: readOnly');
  const dis = await fails(expect(page.locator('#dis')).toBeEditable({ timeout: 200 }));
  expect(dis).toContain('Received: disabled');
  const rtb = await fails(expect(page.locator('#rtb')).toBeEditable({ timeout: 200 }));
  expect(rtb).toContain('Received: readOnly');
  const neg = await fails(expect(page.locator('#i-empty')).not.toBeEditable({ timeout: 200 }));
  expect(neg).toContain('not.toBeEditable()');
  // An element that can be neither edited nor read-only fails at once, in both directions.
  const msg = 'Element is not an <input>, <textarea>, <select> or [contenteditable] and does not have a role allowing [aria-readonly]';
  const started = Date.now();
  expect(await fails(expect(page.locator('#plain')).toBeEditable({ timeout: 3000 }))).toContain(msg);
  expect(await fails(expect(page.locator('#plain')).not.toBeEditable({ timeout: 3000 }))).toContain(msg);
  expect(await fails(expect(page.locator('#btn')).toBeEditable({ timeout: 3000 }))).toContain(msg);
  expect(Date.now() - started).toBeLessThan(2500);
  // Retries until the field becomes editable.
  await page.evaluate(() => setTimeout(() => { document.getElementById('ro')!.removeAttribute('readonly'); }, 150));
  await expect(page.locator('#ro')).toBeEditable();
});

test('toHaveValues', async ({ page }) => {
  await page.goto(B + '/page');
  const multi = page.locator('#multi');
  await expect(multi).toHaveValues(['a', 'c']);
  await expect(multi).toHaveValues([/A/i, 'c']);
  await expect(multi).not.toHaveValues(['a'], { timeout: 200 });
  await expect(multi).not.toHaveValues(['c', 'a'], { timeout: 200 });
  const bad = await fails(expect(multi).toHaveValues(['a'], { timeout: 200 }));
  expect(bad).toContain('toHaveValues(expected)');
  expect(bad).toContain('"c"');
  const neg = await fails(expect(multi).not.toHaveValues(['a', 'c'], { timeout: 200 }));
  expect(neg).toContain('not.toHaveValues(expected)');
  const started = Date.now();
  const single = await fails(expect(page.locator('#sel')).toHaveValues(['a'], { timeout: 3000 }));
  expect(single).toContain('Not a select element with a multiple attribute');
  const singleNeg = await fails(expect(page.locator('#sel')).not.toHaveValues(['a'], { timeout: 3000 }));
  expect(singleNeg).toContain('Not a select element with a multiple attribute');
  expect(Date.now() - started).toBeLessThan(2500);
  await multi.selectOption(['b']);
  await expect(multi).toHaveValues(['b']);
});

test('toHaveAccessibleName', async ({ page }) => {
  await page.goto(B + '/page');
  const named = page.locator('#named');
  await expect(named).toHaveAccessibleName('Full Name');
  await expect(named).toHaveAccessibleName('full name', { ignoreCase: true });
  await expect(named).toHaveAccessibleName(/^Full/);
  await expect(page.locator('#b-desc')).toHaveAccessibleName('X');
  await expect(named).not.toHaveAccessibleName('full name', { timeout: 200 });
  // A string is matched whole, not as a substring.
  const sub = await fails(expect(named).toHaveAccessibleName('Full', { timeout: 200 }));
  expect(sub).toContain('toHaveAccessibleName(expected)');
  expect(sub).toContain('Received: "Full Name"');
  const neg = await fails(expect(named).not.toHaveAccessibleName('Full Name', { timeout: 200 }));
  expect(neg).toContain('not.toHaveAccessibleName(expected)');
});

test('toHaveAccessibleDescription', async ({ page }) => {
  await page.goto(B + '/page');
  // aria-describedby includes hidden targets.
  await expect(page.locator('#b-desc')).toHaveAccessibleDescription('First desc Hidden desc');
  await expect(page.locator('#b-adesc')).toHaveAccessibleDescription('Aria desc');
  await expect(page.locator('#b-title')).toHaveAccessibleDescription('Title desc');
  await expect(page.locator('#b-title')).toHaveAccessibleDescription(/title DESC/, { ignoreCase: true });
  // A dangling aria-describedby wins over the title: the description is empty.
  await expect(page.locator('#b-both')).toHaveAccessibleDescription('');
  const both = await fails(expect(page.locator('#b-both')).toHaveAccessibleDescription('T', { timeout: 200 }));
  expect(both).toContain('Received: ""');
  const vis = await fails(expect(page.locator('#b-desc')).toHaveAccessibleDescription('First desc', { timeout: 200 }));
  expect(vis).toContain('toHaveAccessibleDescription(expected)');
  const neg = await fails(expect(page.locator('#b-title')).not.toHaveAccessibleDescription('Title desc', { timeout: 200 }));
  expect(neg).toContain('not.toHaveAccessibleDescription(expected)');
  await page.evaluate(() => setTimeout(() => { document.getElementById('d1')!.textContent = 'Changed'; }, 150));
  await expect(page.locator('#b-desc')).toHaveAccessibleDescription('Changed Hidden desc');
});
"#;

const ACTIONS_SPEC: &str = r#"
import path from 'node:path';

test('setChecked', async ({ page }) => {
  await page.goto(B + '/page');
  const cb = page.locator('#cb');
  await cb.setChecked(true);
  expect(await cb.isChecked()).toBe(true);
  // Already in the wanted state: nothing changes.
  await cb.setChecked(true);
  expect(await cb.isChecked()).toBe(true);
  await cb.setChecked(false);
  expect(await cb.isChecked()).toBe(false);
  const rcb = page.locator('#rcb');
  await rcb.setChecked(true);
  await expect(rcb).toHaveAttribute('aria-checked', 'true');
  await rcb.setChecked(false);
  await expect(rcb).toHaveAttribute('aria-checked', 'false');
});

test('check() on a list that replaces the checkbox after saving', async ({ page }) => {
  await page.goto(B + '/page');
  await page.getByRole('checkbox', { name: 'one' }).check();
  await expect(page.getByRole('checkbox', { name: 'one' })).toBeChecked();
  await page.getByRole('checkbox', { name: 'two' }).uncheck();
  await expect(page.getByRole('checkbox', { name: 'two' })).not.toBeChecked();
  await page.getByRole('checkbox', { name: 'one' }).setChecked(false);
  await expect(page.getByRole('checkbox', { name: 'one' })).not.toBeChecked();
});

const files = (sel: string, page: any) => page.locator(sel).evaluate((el: HTMLInputElement) =>
  JSON.stringify([...el.files!].map((f) => [f.name, f.type, f.size])));
const takeLog = async (page: any) => {
  const t = await page.locator('#log').textContent();
  await page.evaluate(() => { document.getElementById('log')!.textContent = ''; });
  return t || '';
};

test('setInputFiles with paths and an empty list', async ({ page }) => {
  await page.goto(B + '/page');
  const input = page.locator('#files');
  await input.setInputFiles([path.resolve('fixtures/data.json'), path.resolve('fixtures/note.txt')]);
  expect(await files('#files', page)).toBe(JSON.stringify([['data.json', 'application/json', 7], ['note.txt', 'text/plain', 5]]));
  expect(await takeLog(page)).toBe('files:input:true:true:2;files:change:true:false:2;');
  // An empty list clears the selection and fires the events, each time.
  await input.setInputFiles([]);
  expect(await files('#files', page)).toBe('[]');
  expect(await takeLog(page)).toBe('files:input:true:true:0;files:change:true:false:0;');
  await input.setInputFiles([]);
  expect(await takeLog(page)).toBe('files:input:true:true:0;files:change:true:false:0;');
  const notFile = await fails(page.locator('#log').setInputFiles([], { timeout: 500 }));
  expect(notFile).toContain('Node is not an HTMLInputElement');
  const notFileInput = await fails(page.locator('#hasid').setInputFiles([], { timeout: 500 }));
  expect(notFileInput).toContain('Not an input[type=file] element');
});

test('setInputFiles with in-memory files', async ({ page }) => {
  await page.goto(B + '/page');
  const input = page.locator('#files');
  // The given MIME type wins over the name's extension.
  await input.setInputFiles({ name: 'a.txt', mimeType: 'application/json', buffer: Buffer.from('xyz') });
  expect(await files('#files', page)).toBe(JSON.stringify([['a.txt', 'application/json', 3]]));
  expect(await takeLog(page)).toBe('files:input:true:true:1;files:change:true:false:1;');
  expect(await input.evaluate(async (el: HTMLInputElement) => el.files![0].text())).toBe('xyz');
  // A label stands for its file input.
  await page.locator('#filelbl').setInputFiles({ name: 'l.txt', mimeType: 'text/plain', buffer: Buffer.from('l') });
  expect(await files('#file2', page)).toBe(JSON.stringify([['l.txt', 'text/plain', 1]]));
  await takeLog(page);
  // Without a MIME type, it is guessed from the name.
  await input.setInputFiles([
    { name: 'a.bin', mimeType: 'text/plain', buffer: Buffer.from('1') },
    { name: 'b.png', mimeType: '', buffer: Buffer.from('22') },
  ]);
  expect(await files('#files', page)).toBe(JSON.stringify([['a.bin', 'text/plain', 1], ['b.png', 'image/png', 2]]));
  const mixed = await fails(() => input.setInputFiles([
    path.resolve('fixtures/note.txt'),
    { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('x') },
  ]));
  expect(mixed).toContain('File paths cannot be mixed with buffers');
  const single = await fails(page.locator('#file1').setInputFiles([
    { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('1') },
    { name: 'b.txt', mimeType: 'text/plain', buffer: Buffer.from('2') },
  ]));
  expect(single).toContain('Non-multiple file input can only accept single file');
});
"#;

const REPLACE_FILE_SPEC: &str = r#"
import path from 'node:path';

test('setInputFiles replacing a selected file reads the new file at once', async ({ page }) => {
  await page.goto(B + '/page');
  const input = page.locator('#file1');
  const a = path.resolve('fixtures/a.txt');
  const b = path.resolve('fixtures/b.txt');
  for (let i = 0; i < 8; i++) {
    await input.setInputFiles(a);
    expect(await input.evaluate((el: HTMLInputElement) => el.files![0].name)).toBe('a.txt');
    await input.setInputFiles(b);
    expect(await input.evaluate((el: HTMLInputElement) => el.files![0].name)).toBe('b.txt');
    expect(await input.evaluate(async (el: HTMLInputElement) => el.files![0].text())).toBe('bbb');
    // The same path selected again keeps the file and returns.
    await input.setInputFiles(b);
    expect(await input.evaluate((el: HTMLInputElement) => el.files![0].name)).toBe('b.txt');
  }
});
"#;

const GENERIC_SPEC: &str = r#"
test('toContainEqual', async () => {
  expect([{ a: 1 }, { b: 2 }]).toContainEqual({ b: 2 });
  expect(new Set([{ a: 1 }])).toContainEqual({ a: 1 });
  expect('abc').toContainEqual('b');
  expect([{ a: 1, b: 2 }]).toContainEqual(expect.objectContaining({ a: 1 }));
  expect([{ a: 1 }]).not.toContainEqual({ a: 2 });
  const bad = await fails(() => expect([{ a: 1 }]).toContainEqual({ a: 2 }));
  expect(bad).toContain('toContainEqual(expected) // deep equality');
  expect(bad).toContain('Expected value: {"a":2}');
  const neg = await fails(() => expect([{ a: 1 }]).not.toContainEqual({ a: 1 }));
  expect(neg).toContain('not.toContainEqual');
  const nul = await fails(() => expect(null).toContainEqual(1));
  expect(nul).toContain('received value must not be null nor undefined');
  await expect.poll(() => [1, 2], { timeout: 500 }).toContainEqual(2);
});

test('toBeCloseTo', async () => {
  expect(0.1 + 0.2).toBeCloseTo(0.3);
  expect(0.31).toBeCloseTo(0.3, 1);
  expect(0.31).not.toBeCloseTo(0.3);
  expect(Infinity).toBeCloseTo(Infinity);
  expect(-Infinity).toBeCloseTo(-Infinity);
  expect(Infinity).not.toBeCloseTo(-Infinity);
  // Messages recorded from Playwright 1.65.2.
  expect(await fails(() => expect(0.31).toBeCloseTo(0.3))).toBe(
    'expect(received).toBeCloseTo(expected)\n\nExpected: 0.3\nReceived: 0.31\n\n' +
    'Expected precision:    2\nExpected difference: < 0.005\nReceived difference:   0.010000000000000009');
  expect(await fails(() => expect(0.31).toBeCloseTo(0.3, 3))).toContain(
    'expect(received).toBeCloseTo(expected, precision)\n\nExpected: 0.3\nReceived: 0.31\n\n' +
    'Expected precision:    3\nExpected difference: < 0.0005\n');
  expect(await fails(() => expect(0.301).not.toBeCloseTo(0.3))).toBe(
    'expect(received).not.toBeCloseTo(expected)\n\nExpected: not 0.3\nReceived:     0.301\n\n' +
    'Expected precision:        2\nExpected difference: not < 0.005\nReceived difference:       0.0010000000000000009');
  expect(await fails(() => expect(Infinity).not.toBeCloseTo(Infinity))).toBe(
    'expect(received).not.toBeCloseTo(expected)\n\nExpected: not Infinity\n');
  expect(await fails(() => expect(1.23e-20).not.toBeCloseTo(0, 2))).toContain(
    'Expected difference: not < 5e-3\nReceived difference:       1.23e-20');
  expect(await fails(() => expect('x').toBeCloseTo(1))).toBe(
    'expect(received).toBeCloseTo(expected)\n\nMatcher error: received value must be a number\n\n' +
    'Received has type:  string\nReceived has value: "x"');
  expect(await fails(() => expect(1).toBeCloseTo('1' as any))).toContain(
    'Matcher error: expected value must be a number\n\nExpected has type:  string\nExpected has value: "1"');
  let v = 0;
  await expect.poll(() => (v += 0.25), { timeout: 2000, intervals: [10] }).toBeCloseTo(1);
  expect.soft(0.1 + 0.2).toBeCloseTo(0.3);
  const custom = await fails(() => expect(0.31, 'ratio is off').toBeCloseTo(0.3));
  expect(custom.startsWith('ratio is off')).toBe(true);
  expect(custom).toContain('Expected difference: < 0.005');
});

test('asymmetric matchers', async () => {
  class Foo {}
  expect({ n: 1, s: 'x', f: () => 1, d: new Date(), o: null, foo: new Foo(), b: true, i: 1n })
    .toEqual({ n: expect.any(Number), s: expect.any(String), f: expect.any(Function), d: expect.any(Date),
      o: expect.any(Object), foo: expect.any(Foo), b: expect.any(Boolean), i: expect.any(BigInt) });
  expect(5).toEqual(expect.any(Number));
  expect(expect.any(Number)).toEqual(5);
  expect([1]).toEqual(expect.any(Object));
  expect({ a: 0 }).toEqual({ a: expect.anything() });
  expect({ a: 1, b: { c: 2, d: 3 } }).toEqual(expect.objectContaining({ b: expect.objectContaining({ c: 2 }) }));
  expect({ a: undefined }).toEqual(expect.objectContaining({ a: undefined }));
  expect([1, 2, 3]).toEqual(expect.arrayContaining([3, 1]));
  expect('x').toEqual(expect.arrayContaining([]));
  expect([{ a: 1, b: 2 }]).toEqual(expect.arrayContaining([expect.objectContaining({ b: 2 })]));
  expect({ s: 'hello world' }).toEqual({ s: expect.stringContaining('lo w') });
  expect('abc').toEqual(expect.stringMatching(/^a.c$/));
  expect('abc').toEqual(expect.stringMatching('b'));
  expect(0.1 + 0.2).toEqual(expect.closeTo(0.3));
  expect(0.31).toEqual(expect.closeTo(0.3, 1));
  expect(Infinity).toEqual(expect.closeTo(Infinity));
  expect({ a: 1 }).toEqual(expect.not.objectContaining({ a: 2 }));
  expect([1]).toEqual(expect.not.arrayContaining([2]));
  expect('abc').toEqual(expect.not.stringContaining('z'));
  expect(5).toEqual(expect.not.stringContaining('z'));
  expect('abc').toEqual(expect.not.stringMatching(/z/));
  expect(1).toEqual(expect.not.closeTo(2));
  expect({ a: 1, b: 'xyz', c: [1, 2] }).toMatchObject({ b: expect.stringMatching(/y/), c: expect.arrayContaining([2]) });
  expect({ a: 1 }).toStrictEqual({ a: expect.any(Number) });
  expect({ a: 1 }).not.toEqual({ a: expect.any(String) });
  // Failures, with matchers printed as Jest prints them.
  expect(await fails(() => expect({ n: '1' }).toEqual({ n: expect.any(Number) }))).toContain('Any<Number>');
  expect(await fails(() => expect({ a: null }).toEqual({ a: expect.anything() }))).toContain('Anything');
  await fails(() => expect({}).toEqual({ a: expect.anything() }));
  expect(await fails(() => expect({ a: 1 }).toEqual(expect.objectContaining({ a: 2 })))).toContain('ObjectContaining {"a":2}');
  await fails(() => expect({}).toEqual(expect.objectContaining({ a: undefined })));
  expect(await fails(() => expect([1, 2]).toEqual(expect.arrayContaining([4])))).toContain('ArrayContaining [4]');
  expect(await fails(() => expect('abc').toEqual(expect.stringContaining('z')))).toContain('StringContaining "z"');
  await fails(() => expect(123).toEqual(expect.stringContaining('2')));
  expect(await fails(() => expect(0.31).toEqual(expect.closeTo(0.3)))).toContain('NumberCloseTo 0.3 (2 digits)');
  expect(await fails(() => expect({ a: 1 }).toEqual(expect.not.objectContaining({ a: 1 })))).toContain('ObjectNotContaining');
  expect(await fails(() => expect({ a: 1 }).toMatchObject({ a: expect.any(String) }))).toContain('Any<String>');
  await fails(() => expect({ a: 1, b: undefined }).toStrictEqual({ a: expect.any(Number) }));
  expect(await fails(() => (expect as any).any())).toContain('any() expects to be passed a constructor function');
});

test('toPass reads its defaults from the config', async () => {
  const msg = await fails(expect(() => { throw new Error('never'); }).toPass());
  expect(msg).toContain('Timeout 300ms exceeded');
});

test('toPass', async () => {
  await expect(async () => { expect(1).toBe(1); }).toPass({ timeout: 500 });
  let n = 0;
  await expect(() => { n++; expect(n).toBe(3); }).toPass({ timeout: 2000, intervals: [10] });
  expect(n).toBe(3);
  // Without a timeout of its own it keeps trying (the test's timeout bounds it).
  let m = 0;
  await expect(async () => { m++; if (m < 3) throw new Error('not yet'); }).toPass({ intervals: [10] });
  const failed = await fails(expect(() => { expect(1).toBe(2); }).toPass({ timeout: 300, intervals: [50] }));
  expect(failed).toContain('Call Log:');
  expect(failed).toContain('Timeout 300ms exceeded while waiting on the predicate');
  await expect(() => { expect(1).toBe(2); }).not.toPass({ timeout: 300 });
  const neg = await fails(expect(() => {}).not.toPass({ timeout: 300 }));
  expect(neg).toBe('Timeout 300ms exceeded while waiting on the predicate');
});

test('toBeOK', async ({ page, request }) => {
  await expect(await request.get(B + '/json')).toBeOK();
  const gone = await request.get(B + '/gone');
  await expect(gone).not.toBeOK();
  const msg = await fails(expect(gone).toBeOK());
  expect(msg).toContain('expect(response).toBeOK() failed');
  expect(msg).toContain('404 Not Found');
  expect(msg).toContain(B + '/gone');
  expect(msg).toContain('Response text:\ngone away');
  const neg = await fails(expect(await request.get(B + '/json')).not.toBeOK());
  expect(neg).toContain('expect(response).not.toBeOK() failed');
  expect(neg).toContain('200 OK');
  // As in Playwright, only an APIResponse: a page's network Response is refused.
  const resp = await page.goto(B + '/page');
  expect(await fails(expect(resp).toBeOK())).toContain('toBeOK can be only used with APIResponse object');
  expect(await fails(expect({ ok: () => true }).toBeOK())).toContain('toBeOK can be only used with');
});
"#;

fn spec(body: &str, base: &str) -> String {
    format!("{PRELUDE}{body}").replace("__BASE__", base)
}

#[test]
fn test_v035_locator_assertions() {
    let base = start_server();
    let env = RunnerEnv::new("locator");
    env.write("tests/locator.spec.ts", &spec(LOCATOR_SPEC, &base));
    let report = env.test_json(&["tests/locator.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "toHaveId",
            "toBeEmpty",
            "toBeAttached",
            "toBeEditable",
            "toHaveValues",
            "toHaveAccessibleName",
            "toHaveAccessibleDescription",
        ],
    );
}

#[test]
fn test_v035_locator_actions() {
    let base = start_server();
    let env = RunnerEnv::new("actions");
    env.write("fixtures/data.json", "{\"a\":1}");
    env.write("fixtures/note.txt", "hello");
    env.write("tests/actions.spec.ts", &spec(ACTIONS_SPEC, &base));
    let report = env.test_json(&["tests/actions.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "setChecked",
            "check() on a list that replaces the checkbox after saving",
            "setInputFiles with paths and an empty list",
            "setInputFiles with in-memory files",
        ],
    );
}

#[test]
fn test_v035_set_input_files_replacing_a_file() {
    let base = start_server();
    let env = RunnerEnv::new("replace-file");
    env.write("fixtures/a.txt", "aaa");
    env.write("fixtures/b.txt", "bbb");
    env.write("tests/replace.spec.ts", &spec(REPLACE_FILE_SPEC, &base));
    let report = env.test_json(&["tests/replace.spec.ts"]);
    assert_all_passed(&report, &["setInputFiles replacing a selected file reads the new file at once"]);
}

#[test]
fn test_v035_generic_expect() {
    let base = start_server();
    let env = RunnerEnv::new("generic");
    env.write("tests/generic.spec.ts", &spec(GENERIC_SPEC, &base));
    let report = env.test_json(&["tests/generic.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "toContainEqual",
            "toBeCloseTo",
            "asymmetric matchers",
            "toPass reads its defaults from the config",
            "toPass",
            "toBeOK",
        ],
    );
}
