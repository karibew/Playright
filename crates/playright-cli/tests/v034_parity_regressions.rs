//! v0.3.4 Playwright parity regressions, from running Playwright's own TodoMVC example suite
//! migrated by the codemod (docs/specs/v0.3.4-playwright-parity.md):
//!
//! 1. an `opacity: 0` control is visible and clickable;
//! 2. role queries skip elements outside the accessibility tree unless `includeHidden`, while
//!    text, label and placeholder queries still match them;
//! 3. accessible names include CSS `::before` / `::after` content;
//! 4. `toMatchAriaSnapshot` and `locator.ariaSnapshot()`, checked against output and verdicts
//!    recorded from Playwright 1.65.2 on the same markup;
//! 5. the codemod leaves no `@playright/test` alias in a project's `node_modules`, the alias
//!    that made the next `npm install` prune `node_modules/.bin/playright`.
//!
//! Later Playwright-parity field reports:
//!
//! - issue #11: a selector starting with `..` is XPath, so `locator("..")` selects the parent.
//!
//! The page is a local copy of the TodoMVC markup the suite drives (`fixtures/v034_todomvc.html`);
//! nothing here depends on the public demo site, animation frames or the host's motion setting.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const TODOMVC: &str = include_str!("fixtures/v034_todomvc.html");
const BLANK: &str = "<!doctype html><html><head><title>blank</title></head><body></body></html>";
const PARENT: &str = r#"<!doctype html><html><head><title>parent</title></head><body>
<div id="wrap"><input type="search" aria-label="Filter"></div>
<section id="outer"><p id="inner"><span id="leaf">Leaf</span><em>Sibling</em></p></section>
</body></html>"#;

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
                    "/todomvc" => respond(&mut socket, "200 OK", html, TODOMVC),
                    "/blank" => respond(&mut socket, "200 OK", html, BLANK),
                    "/parent" => respond(&mut socket, "200 OK", html, PARENT),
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
        let base = std::env::temp_dir().join(format!("pr-v034-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self { runtime_dir, project_dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// `with_sdk_env`: point the runner at the repository SDK. Off for the codemod test, which
    /// must find the package a package manager installed in the project.
    fn command(&self, args: &[&str], with_sdk_env: bool) -> StdCommand {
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
            .env_remove("PLAYRIGHT_HEADED");
        if with_sdk_env {
            cmd.env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        } else {
            cmd.env_remove("PLAYRIGHT_TEST_PKG_DIR");
        }
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this file on Node (the built
        // `dist/`), the runtime npm users get, instead of Bun.
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args, true).output().expect("failed to execute playright")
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

fn assert_all_passed(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        let r = tests
            .iter()
            .find(|t| t["title"] == *title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(tests.len(), titles.len(), "unexpected test count in {report:#}");
}

const LOCATOR_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

async function add(page, ...titles: string[]) {
  const input = page.getByRole('textbox', { name: 'What needs to be done?' });
  for (const t of titles) { await input.fill(t); await input.press('Enter'); }
}

test('d1 an opacity 0 checkbox is visible and clickable', async ({ page }) => {
  await page.goto(B + '/todomvc');
  await add(page, 'Buy groceries', 'Walk the dog');
  const toggle = page.getByRole('listitem').filter({ hasText: 'Buy groceries' }).getByRole('checkbox', { name: 'Toggle Todo' });
  await expect(toggle).toBeVisible();
  expect(await toggle.isVisible()).toBe(true);
  await toggle.click();
  await expect(toggle).toBeChecked();
  await expect(page.getByText('1 item left')).toBeVisible();
  await page.getByRole('listitem').filter({ hasText: 'Buy groceries' }).getByLabel('Toggle Todo').click();
  await expect(page.getByText('2 items left')).toBeVisible();
  // visibility: hidden still counts as hidden.
  await page.evaluate(() => { (document.querySelector('.toggle') as HTMLElement).style.visibility = 'hidden'; });
  await expect(page.locator('.toggle').first()).toBeHidden();
});

test('d2 role queries skip hidden elements unless includeHidden', async ({ page }) => {
  await page.goto(B + '/todomvc');
  await add(page, 'Task 1', 'Task 2', 'Task 3');
  // No row may be hovered (the delete buttons only render on `li:hover`).
  await page.mouse.move(0, 0);
  await expect(page.getByRole('button', { name: 'Delete' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Delete', includeHidden: true })).toHaveCount(3);
  await expect(page.getByRole('textbox', { name: 'Edit' })).toHaveCount(0);
  await expect(page.getByRole('textbox', { name: 'Edit', includeHidden: true })).toHaveCount(3);
  // Label, text and placeholder queries match hidden elements, as in Playwright.
  await expect(page.getByLabel('Delete')).toHaveCount(3);
  await expect(page.getByLabel('Edit')).toHaveCount(3);
  await page.evaluate(() => {
    document.body.insertAdjacentHTML('beforeend',
      '<span style="display:none">Hidden note</span><input style="display:none" placeholder="Hidden field">' +
      '<button aria-hidden="true">Muted</button><button style="visibility:hidden">Ghost</button>');
  });
  await expect(page.getByText('Hidden note')).toHaveCount(1);
  await expect(page.getByText('Hidden note')).toBeHidden();
  await expect(page.getByPlaceholder('Hidden field')).toHaveCount(1);
  await expect(page.getByRole('button', { name: 'Muted' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Ghost' })).toHaveCount(0);
  await expect(page.getByRole('button', { name: 'Muted', includeHidden: true })).toHaveCount(1);
  // Hovering a row renders its delete button; that one is the only match.
  await page.getByRole('listitem').filter({ hasText: 'Task 2' }).hover();
  await expect(page.getByRole('button', { name: 'Delete' })).toHaveCount(1);
  await page.getByRole('button', { name: 'Delete' }).click();
  await expect(page.getByText('2 items left')).toBeVisible();
  await expect(page.getByText('Task 2')).toHaveCount(0);
});

test('d3 the accessible name includes pseudo-element content', async ({ page }) => {
  await page.goto(B + '/todomvc');
  await add(page, 'Task 1', 'Task 2');
  const all = page.getByRole('checkbox', { name: '❯Mark all as complete', exact: true });
  await expect(all).toHaveCount(1);
  await all.click();
  await expect(page.getByText('0 items left')).toBeVisible();
  await expect(all).toBeChecked();
  // Non-exact names are substring matches, so the bare label text still finds it.
  await expect(page.getByRole('checkbox', { name: 'Mark all as complete' })).toHaveCount(1);
  await expect(page.getByRole('checkbox', { name: 'Mark all as complete', exact: true })).toHaveCount(0);
  await page.getByRole('checkbox', { name: '❯Mark all as complete' }).click();
  await expect(page.getByText('2 items left')).toBeVisible();
  await page.evaluate(() => {
    document.body.insertAdjacentHTML('beforeend',
      '<style>.after::after{content:" (new)"} .blk::before{content:"*";display:block}</style>' +
      '<button class="after">Save</button><button class="blk">Star</button>');
  });
  await expect(page.getByRole('button', { name: 'Save (new)', exact: true })).toHaveCount(1);
  await expect(page.getByRole('button', { name: '* Star', exact: true })).toHaveCount(1);
  // A regex keeps its own flags: no implicit case folding.
  await expect(page.getByRole('button', { name: /^save/ })).toHaveCount(0);
  await expect(page.getByRole('button', { name: /^save/i })).toHaveCount(1);
  await expect(page.getByText(/^save$/)).toHaveCount(0);
  // An explicit `ignoreCase` on a text assertion still applies to a regex.
  await expect(page.getByRole('button', { name: 'Save (new)' })).toHaveText(/^save$/, { ignoreCase: true });
  await expect(page.getByRole('button', { name: 'Save (new)' })).not.toHaveText(/^save$/, { timeout: 200 });
});

test('d2 role state options and fieldset-disabled controls', async ({ page }) => {
  await page.goto(B + '/todomvc');
  await page.evaluate(() => {
    document.body.insertAdjacentHTML('beforeend',
      '<button aria-pressed="true">Bold</button><button aria-pressed="false">Italic</button>' +
      '<button aria-expanded="true">Menu</button><div role="tab" aria-selected="true">T1</div><div role="tab">T2</div>' +
      '<fieldset disabled><button>Inside</button></fieldset>');
  });
  await expect(page.getByRole('button', { pressed: true })).toHaveCount(1);
  await expect(page.getByRole('button', { pressed: false, name: 'Italic' })).toHaveCount(1);
  await expect(page.getByRole('button', { expanded: true })).toHaveText('Menu');
  await expect(page.getByRole('tab', { selected: true })).toHaveText('T1');
  await expect(page.getByRole('button', { name: 'Inside', disabled: true })).toHaveCount(1);
  await expect(page.getByRole('button', { name: 'Inside' })).toBeDisabled();
});
"#;

/// Defects 1, 2 and 3 on the TodoMVC markup.
#[test]
fn test_visibility_hidden_filtering_and_pseudo_names_match_playwright() {
    let base = start_server();
    let env = RunnerEnv::new("locators");
    env.write("tests/locators.spec.ts", &LOCATOR_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/locators.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "d1 an opacity 0 checkbox is visible and clickable",
            "d2 role queries skip hidden elements unless includeHidden",
            "d3 the accessible name includes pseudo-element content",
            "d2 role state options and fieldset-disabled controls",
        ],
    );
}

const ARIA_SPEC: &str = r##"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

async function add(page, ...titles: string[]) {
  const input = page.getByRole('textbox', { name: 'What needs to be done?' });
  for (const t of titles) { await input.fill(t); await input.press('Enter'); }
}

// Recorded from Playwright 1.65.2: `await page.locator('body').ariaSnapshot()` on the same page.
const TODO_BODY = `- text: This is a local fixture, not the
- link "real TodoMVC app.":
  - /url: https://todomvc.com/
- heading "todos" [level=1]
- textbox "What needs to be done?"
- checkbox "❯Mark all as complete"
- text: ❯Mark all as complete
- list:
  - listitem:
    - checkbox "Toggle Todo"
    - text: Task 1
  - listitem:
    - checkbox "Toggle Todo"
    - text: Task 2
  - listitem:
    - checkbox "Toggle Todo"
    - text: Task 3
- strong: "3"
- text: items left
- list:
  - listitem:
    - link "All":
      - /url: "#/"
  - listitem:
    - link "Active":
      - /url: "#/active"
  - listitem:
    - link "Completed":
      - /url: "#/completed"
- contentinfo:
  - paragraph: Double-click to edit a todo
  - paragraph:
    - text: Part of
    - link "TodoMVC":
      - /url: http://todomvc.com`;

const FORMS = `<fieldset><legend>Choice</legend><input type="radio" name="r" checked aria-label="R1"><input type="radio" name="r" aria-label="R2"></fieldset>
  <input type="range" aria-label="Vol" value="3" min="0" max="10"><input type="number" aria-label="Qty" value="2">
  <div role="checkbox" aria-checked="true" tabindex="0">Custom</div><div role="tab" aria-selected="true">T1</div>
  <button aria-expanded="true">Menu</button><input aria-invalid="true" aria-label="Bad" value="x">
  <table><tr><th>H1</th><th>H2</th></tr><tr><td>c1</td><td>c2</td></tr></table>`;

const FORMS_SNAPSHOT = `- group "Choice":
  - text: Choice
  - radio "R1" [checked]
  - radio "R2"
- slider "Vol": "3"
- spinbutton "Qty": "2"
- checkbox "Custom" [checked]
- tab "T1" [selected]
- button "Menu" [expanded]
- textbox "Bad" [invalid]: x
- table:
  - rowgroup:
    - row "H1 H2":
      - columnheader "H1"
      - columnheader "H2"
    - row "c1 c2":
      - cell "c1"
      - cell "c2"`;

const BASICS = `<h1>Title</h1><h3 aria-level="5">Sub</h3><p>Some <b>bold</b> and <i>it</i> text.</p>
  <ul><li>One</li><li><a href="/x">Two</a> tail</li><li hidden>Gone</li></ul>
  <button aria-pressed="true">Bold</button><button disabled>Off</button>
  <label for="n">Name</label><input id="n" value="Bob">
  <select aria-label="Color"><option>Red</option><option selected>Blue</option></select>
  <span style="display:none">gone</span><button style="opacity:0">Faded</button>`;

// [template, verdict under Playwright 1.65.2] on BASICS.
const CASES: [string, boolean][] = [
  ['- list:\n  - listitem: One\n  - listitem:\n    - link "Two"', true],
  ['- listitem: "On"', false],
  ['- link /Tw/', true],
  ['- heading "Title" [level=1]', true],
  ['- heading "Title" [level=2]', false],
  ['- heading "Sub" [level=5]', false],
  ['- button "Bold" [pressed]', true],
  ['- button "Bold" [pressed=false]', false],
  ['- button "Off" [disabled]', true],
  ['- textbox "Name": Bob', true],
  ['- paragraph: Some bold and it text.', true],
  ['- link "Two":\n  - /url: /x', true],
  ['- link "Two":\n  - /url: /y', false],
  ['- heading "Title"\n- button "Bold"\n- combobox "Color"', true],
  ['- button "Bold"\n- heading "Title"', false],
  ['- list:\n  - /children: equal\n  - listitem: One', false],
  ['- list:\n  - /children: equal\n  - listitem: One\n  - listitem:\n    - link "Two"\n    - text: tail', true],
  ['- list:\n  - /children: deep-equal\n  - listitem: One\n  - listitem:\n    - link "Two"', false],
  ['- combobox "Color":\n  - option "Red"\n  - option "Blue" [selected]', true],
  ['- text: /gone/', false],
  ['- button "Faded"', true],
];

test('d4 the TodoMVC template from the suite passes', async ({ page }) => {
  await page.goto(B + '/todomvc');
  await add(page, 'Task 1', 'Task 2', 'Task 3');
  await expect(page.locator('body')).toMatchAriaSnapshot(`
    - list:
      - listitem: "Task 1"
      - listitem: "Task 2"
      - listitem: "Task 3"
  `);
  await expect(page).toMatchAriaSnapshot(`
    - heading "todos" [level=1]
    - checkbox "❯Mark all as complete"
  `);
  await expect(page.locator('body')).not.toMatchAriaSnapshot(`
    - list:
      - listitem: "Task 4"
  `, { timeout: 300 });
  // The assertion retries until the page catches up.
  await page.evaluate(() => {
    setTimeout(() => {
      const input = document.querySelector('.new-todo') as HTMLInputElement;
      input.value = 'Late';
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    }, 400);
  });
  await expect(page.locator('.todo-list')).toMatchAriaSnapshot('- listitem: Late');
});

test('d4 ariaSnapshot prints the tree as Playwright does', async ({ page }) => {
  await page.goto(B + '/todomvc');
  await add(page, 'Task 1', 'Task 2', 'Task 3');
  expect(await page.locator('body').ariaSnapshot()).toBe(TODO_BODY);
  await page.goto(B + '/blank');
  await page.evaluate((h) => { document.body.innerHTML = h; }, FORMS);
  expect(await page.locator('body').ariaSnapshot()).toBe(FORMS_SNAPSHOT);
});

test('d4 template verdicts match Playwright', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.evaluate((h) => { document.body.innerHTML = h; }, BASICS);
  const got: [string, boolean][] = [];
  for (const [tpl] of CASES) {
    let ok = true;
    try {
      await expect(page.locator('body')).toMatchAriaSnapshot(tpl, { timeout: 200 });
    } catch {
      ok = false;
    }
    got.push([tpl, ok]);
  }
  expect(got).toEqual(CASES);
});

test('d4 a failure shows the template and the received tree', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.evaluate((h) => { document.body.innerHTML = h; }, BASICS);
  let message = '';
  try {
    await expect(page.locator('body')).toMatchAriaSnapshot('- heading "Nope"', { timeout: 200 });
  } catch (e) {
    message = String((e as Error).message);
  }
  expect(message).toContain('toMatchAriaSnapshot');
  expect(message).toContain('- heading "Nope"');
  expect(message).toContain('- heading "Title" [level=1]');
  let invalid = '';
  try {
    await expect(page.locator('body')).toMatchAriaSnapshot('- button [foo]', { timeout: 200 });
  } catch (e) {
    invalid = String((e as Error).message);
  }
  expect(invalid).toContain('Unsupported attribute [foo]');
});
"##;

/// Defect 4: `toMatchAriaSnapshot` and `ariaSnapshot()`.
#[test]
fn test_aria_snapshot_matches_playwright() {
    let base = start_server();
    let env = RunnerEnv::new("aria");
    env.write("tests/aria.spec.ts", &ARIA_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/aria.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "d4 the TodoMVC template from the suite passes",
            "d4 ariaSnapshot prints the tree as Playwright does",
            "d4 template verdicts match Playwright",
            "d4 a failure shows the template and the received tree",
        ],
    );
}

const PARENT_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('i11 locator("..") selects the parent element', async ({ page }) => {
  await page.goto(B + '/parent');
  const parent = page.getByRole('searchbox').locator('..');
  await expect(parent).toHaveAttribute('id', 'wrap');
  expect(await parent.boundingBox()).not.toBeNull();
});

test('i11 a selector starting with ".." is XPath relative to the element', async ({ page }) => {
  await page.goto(B + '/parent');
  const leaf = page.locator('#leaf');
  await expect(leaf.locator('../..')).toHaveAttribute('id', 'outer');
  await expect(leaf.locator('../em')).toHaveText('Sibling');
  await expect(leaf.locator('..').locator('..')).toHaveAttribute('id', 'outer');
  await expect(leaf.locator('xpath=..')).toHaveAttribute('id', 'inner');
  await expect(page.locator('#inner').locator('..').locator('span')).toHaveText('Leaf');
});
"#;

/// Issue #11: `locator("..")` is XPath shorthand for the parent element, as in Playwright.
#[test]
fn test_dot_dot_selector_selects_parent() {
    let base = start_server();
    let env = RunnerEnv::new("parent");
    env.write("tests/parent.spec.ts", &PARENT_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/parent.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "i11 locator(\"..\") selects the parent element",
            "i11 a selector starting with \"..\" is XPath relative to the element",
        ],
    );
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false)
}

/// Defect 5: after the codemod, a project's `node_modules` holds only what the package manager
/// put there (plus `@crewkit/playright` when nothing installed it), so the next `npm install`
/// has no extraneous package to prune along with `node_modules/.bin/playright`.
#[test]
fn test_codemod_leaves_no_legacy_alias_in_node_modules() {
    let env = RunnerEnv::new("codemod");
    env.write(
        "playwright.config.ts",
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './tests' });\n",
    );
    env.write(
        "tests/a.spec.ts",
        "import { test, expect } from '@playwright/test';\ntest('a', async () => { expect(1).toBe(1); });\n",
    );
    env.write("package.json", "{\n  \"name\": \"trial\",\n  \"version\": \"1.0.0\"\n}\n");
    // The package as npm installs it: a real directory declaring the `playright` bin.
    env.write(
        "node_modules/@crewkit/playright/package.json",
        "{\n  \"name\": \"@crewkit/playright\",\n  \"version\": \"0.3.4\",\n  \"bin\": { \"playright\": \"bin/playright.mjs\" }\n}\n",
    );
    env.write("node_modules/@crewkit/playright/bin/playright.mjs", "#!/usr/bin/env node\n");
    let nm = env.project_dir.join("node_modules");
    // The alias an earlier codemod left behind.
    std::fs::create_dir_all(nm.join("@playright")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(nm.join("@crewkit/playright"), nm.join("@playright/test")).unwrap();

    let dir = env.project_dir.to_str().unwrap().to_string();
    let out = env
        .command(&["codemod", &dir, "--json"], false)
        .output()
        .expect("failed to execute playright");
    assert!(out.status.success(), "codemod failed:\n{}", RunnerEnv::text(&out));

    assert!(
        std::fs::symlink_metadata(nm.join("@playright/test")).is_err(),
        "the stale @playright/test alias must be removed"
    );
    assert!(!nm.join("@playright").exists(), "the emptied @playright scope must be removed");
    let installed = nm.join("@crewkit/playright");
    // Links a package manager wrote (relative, as pnpm and `file:` dependencies do) stay.
    std::fs::create_dir_all(nm.join("@playright")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../@crewkit/playright", nm.join("@playright/test")).unwrap();
    let out = env
        .command(&["codemod", &dir, "--json"], false)
        .output()
        .expect("failed to execute playright");
    assert!(out.status.success(), "codemod failed:\n{}", RunnerEnv::text(&out));
    assert!(is_symlink(&nm.join("@playright/test")), "a relative link is the package manager's");
    std::fs::remove_file(nm.join("@playright/test")).unwrap();
    std::fs::remove_dir(nm.join("@playright")).unwrap();
    assert!(
        installed.join("package.json").is_file() && !is_symlink(&installed),
        "the installed package must stay untouched"
    );

    // A project where nothing installed the SDK: the codemod links @crewkit/playright only,
    // and leaves a package it did not create alone.
    let env2 = RunnerEnv::new("codemod-fresh");
    env2.write(
        "playwright.config.ts",
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './tests' });\n",
    );
    env2.write("package.json", "{\n  \"name\": \"trial\",\n  \"version\": \"1.0.0\"\n}\n");
    env2.write(
        "node_modules/@playright/other/package.json",
        "{\n  \"name\": \"@playright/other\",\n  \"version\": \"1.0.0\"\n}\n",
    );
    let dir2 = env2.project_dir.to_str().unwrap().to_string();
    let out2 = env2
        .command(&["codemod", &dir2, "--json"], true)
        .output()
        .expect("failed to execute playright");
    assert!(out2.status.success(), "codemod failed:\n{}", RunnerEnv::text(&out2));
    let nm2 = env2.project_dir.join("node_modules");
    assert!(is_symlink(&nm2.join("@crewkit/playright")), "the SDK must be linked for imports");
    assert!(
        std::fs::symlink_metadata(nm2.join("@playright/test")).is_err(),
        "no @playright/test alias may be created in a project"
    );
    assert!(nm2.join("@playright/other/package.json").is_file());
}

/// Issue #168: keyboard activation should leave a visible link's scroll container in place.
#[test]
fn press_uses_keyboard_focus_without_pointer_actions() {
    let env = RunnerEnv::new("press-scroll");
    env.write(
        "tests/scroll.spec.ts",
        r##"
import { test, expect } from '@crewkit/playright';

test('Enter activates a visible link without scrolling', async ({ page }) => {
  await page.setContent(`<div id="list" style="height:200px;overflow:auto">
    <div style="height:50px"></div>
    <a href="#" onclick="event.preventDefault(); this.textContent += '!'">Open</a>
    <div style="height:500px"></div>
  </div>`);
  const list = page.locator('#list');
  await list.evaluate(el => el.scrollTop = 24);
  const link = page.getByRole('link');
  await link.press('Enter');
  expect(await list.evaluate(el => el.scrollTop)).toBe(24);
  await expect(link).toHaveText('Open!');
});

test('press never types into the previous input when focus fails', async ({ page }) => {
  await page.setContent('<input><div>Unfocusable</div>');
  const input = page.locator('input');
  await input.focus();
  const rejected = await page.locator('div').press('x').then(() => false, () => true);
  expect(await input.inputValue()).toBe('');
  expect(rejected).toBe(true);
});
"##,
    );
    let report = env.test_json(&["tests/scroll.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "Enter activates a visible link without scrolling",
            "press never types into the previous input when focus fails",
        ],
    );
}
