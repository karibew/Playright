//! Dual-engine integration tests for issue #32:
//! `JSHandle`, `ElementHandle`, `evaluateHandle`, `page.$` / `$$` / `$eval` / `$$eval` /
//! `waitForSelector`, `frame.*`, `locator.elementHandle(s)` / `evaluateHandle`, and passing
//! handles as arguments across both Chromium (CDP) and WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};

use serde_json::Value;

const PAGE_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Handles Test</title></head>
<body>
  <div id="container" data-role="wrapper">
    <h1 id="title">Hello <span>World</span></h1>
    <ul id="items">
      <li class="item" data-idx="0">Alpha</li>
      <li class="item" data-idx="1">Beta</li>
      <li class="item" data-idx="2">Gamma</li>
    </ul>
    <button id="btn">Click me</button>
    <button id="disabled-btn" disabled>Disabled</button>
    <input id="text-input" type="text" value="init" />
    <input id="check-input" type="checkbox" />
    <select id="select-input">
      <option value="one">One</option>
      <option value="two">Two</option>
      <option value="three">Three</option>
    </select>
    <input id="file-input" type="file" />
    <div id="hidden-box" style="display:none">Hidden</div>
    <div id="dynamic-slot"></div>
    <iframe id="child-frame" name="childFrame" src="/frame"></iframe>
  </div>
  <script>
    window.__clicks = 0;
    window.__dblclicks = 0;
    window.__hovered = false;
    window.__focused = false;
    window.__blurred = false;
    window.__lastKey = '';
    window.__sharedObj = { answer: 42, nested: { tag: 'ok' } };

    const btn = document.getElementById('btn');
    btn.addEventListener('click', () => { window.__clicks++; });
    btn.addEventListener('dblclick', () => { window.__dblclicks++; });
    btn.addEventListener('mouseenter', () => { window.__hovered = true; });

    const inp = document.getElementById('text-input');
    inp.addEventListener('focus', () => { window.__focused = true; });
    inp.addEventListener('blur', () => { window.__blurred = true; });
    inp.addEventListener('keydown', (e) => { window.__lastKey = e.key; });

    window.scheduleAppear = () => {
      setTimeout(() => {
        const el = document.createElement('div');
        el.id = 'late-node';
        el.textContent = 'Appeared';
        document.getElementById('dynamic-slot').appendChild(el);
      }, 80);
    };
    window.scheduleRemove = () => {
      setTimeout(() => {
        const el = document.getElementById('late-node');
        if (el) el.remove();
      }, 80);
    };
    window.scheduleEnable = () => {
      setTimeout(() => {
        document.getElementById('disabled-btn').disabled = false;
      }, 80);
    };
  </script>
</body>
</html>"#;

const FRAME_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Child Frame</title></head>
<body>
  <p id="frame-text">Inside Frame</p>
  <span class="fitem">F1</span>
  <span class="fitem">F2</span>
</body>
</html>"#;

fn start_server() -> String {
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
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, ctype, body) = match path.as_str() {
                    "/" => ("200 OK", "text/html; charset=utf-8", PAGE_HTML),
                    "/frame" => ("200 OK", "text/html; charset=utf-8", FRAME_HTML),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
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
    fn new(name: &str, engine: &str, base: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pr-handles-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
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
                 use: {{ engine: '{engine}', baseURL: '{base}' }},\n}});\n"
            ),
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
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
        cmd.output().expect("failed to execute playright")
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

const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('JSHandle evaluateHandle, properties, jsonValue, passing handles, and dispose', async ({ page }) => {
  await page.goto('/');

  const objHandle = await page.evaluateHandle(() => (window as any).__sharedObj);
  expect(objHandle.asElement()).toBeNull();
  expect(objHandle.toString()).toContain('JSHandle@');
  expect(await objHandle.jsonValue()).toEqual({ answer: 42, nested: { tag: 'ok' } });

  const answerProp = await objHandle.getProperty('answer');
  expect(await answerProp.jsonValue()).toBe(42);
  await answerProp.dispose();

  const props = await objHandle.getProperties();
  expect(props.has('answer')).toBe(true);
  expect(props.has('nested')).toBe(true);
  const nestedHandle = props.get('nested')!;
  const tagVal = await nestedHandle.evaluate((n: any, suffix: string) => `${n.tag}-${suffix}`, 'v1');
  expect(tagVal).toBe('ok-v1');

  const derived = await objHandle.evaluateHandle((o: any) => ({ doubled: o.answer * 2 }));
  expect(await derived.jsonValue()).toEqual({ doubled: 84 });

  // Passing JSHandle directly and nested in an array/object to page.evaluate
  const sameRef = await page.evaluate((h: any) => h === (window as any).__sharedObj, objHandle);
  expect(sameRef).toBe(true);
  const sum = await page.evaluate(
    ([a, b, extra]: [any, any, number]) => a.answer + b.doubled + extra,
    [objHandle, derived, 10]
  );
  expect(sum).toBe(136);

  await derived.dispose();
  await objHandle.dispose();
  expect(objHandle.toString()).toBe('JSHandle@disposed');

  let threw = false;
  try {
    await objHandle.jsonValue();
  } catch {
    threw = true;
  }
  expect(threw).toBe(true);
});

test('page.$, $$, $eval, $$eval, and waitForSelector', async ({ page }) => {
  await page.goto('/');

  const titleEl = await page.$('#title');
  expect(titleEl).not.toBeNull();
  expect(titleEl!.asElement()).toBe(titleEl);
  expect(await titleEl!.textContent()).toBe('Hello World');
  expect(await titleEl!.innerHTML()).toBe('Hello <span>World</span>');
  await titleEl!.dispose();

  expect(await page.$('#does-not-exist')).toBeNull();

  const items = await page.$$('li.item');
  expect(items.length).toBe(3);
  const texts = await Promise.all(items.map((el) => el.innerText()));
  expect(texts).toEqual(['Alpha', 'Beta', 'Gamma']);
  for (const el of items) await el.dispose();

  const role = await page.$eval('#container', (el, attr) => el.getAttribute(attr), 'data-role');
  expect(role).toBe('wrapper');

  const count = await page.$$eval('li.item', (els, mult) => els.length * mult, 10);
  expect(count).toBe(30);

  // waitForSelector attached / visible / detached
  await page.evaluate(() => (window as any).scheduleAppear());
  const late = await page.waitForSelector('#late-node', { state: 'visible', timeout: 3000 });
  expect(late).not.toBeNull();
  expect(await late!.textContent()).toBe('Appeared');
  await late!.dispose();

  await page.evaluate(() => (window as any).scheduleRemove());
  const detached = await page.waitForSelector('#late-node', { state: 'detached', timeout: 3000 });
  expect(detached).toBeNull();

  // Hidden element
  const hiddenRes = await page.waitForSelector('#hidden-box', { state: 'hidden', timeout: 2000 });
  expect(hiddenRes).toBeNull();
});

test('ElementHandle interactions, state queries, scoped queries, and locator handles', async ({ page }) => {
  await page.goto('/');

  const container = (await page.$('#container'))!;
  const scopedItem = await container.$('li.item');
  expect(await scopedItem!.textContent()).toBe('Alpha');
  const scopedAll = await container.$$('li.item');
  expect(scopedAll.length).toBe(3);
  expect(await container.$eval('#title', (el) => el.tagName)).toBe('H1');
  expect(await container.$$eval('li.item', (els) => els.map((e) => e.getAttribute('data-idx')))).toEqual(['0', '1', '2']);
  await scopedItem!.dispose();
  for (const el of scopedAll) await el.dispose();
  await container.dispose();

  const btn = (await page.$('#btn'))!;
  expect(await btn.isVisible()).toBe(true);
  expect(await btn.isHidden()).toBe(false);
  expect(await btn.isEnabled()).toBe(true);
  expect(await btn.isDisabled()).toBe(false);
  const box = await btn.boundingBox();
  expect(box).not.toBeNull();
  expect(box!.width).toBeGreaterThan(0);
  await btn.scrollIntoViewIfNeeded();
  await btn.hover();
  await btn.click();
  await btn.dblclick();
  const shot = await btn.screenshot();
  expect(shot.byteLength).toBeGreaterThan(0);
  expect(await page.evaluate(() => (window as any).__clicks)).toBeGreaterThanOrEqual(1);
  expect(await page.evaluate(() => (window as any).__dblclicks)).toBeGreaterThanOrEqual(1);
  expect(await page.evaluate(() => (window as any).__hovered)).toBe(true);
  await btn.dispose();

  const inp = (await page.$('#text-input'))!;
  expect(await inp.isEditable()).toBe(true);
  expect(await inp.inputValue()).toBe('init');
  await inp.fill('hello');
  expect(await inp.inputValue()).toBe('hello');
  await inp.focus();
  await inp.type('!');
  await inp.press('Enter');
  await inp.blur();
  expect(await inp.inputValue()).toBe('hello!');
  expect(await page.evaluate(() => (window as any).__focused)).toBe(true);
  expect(await page.evaluate(() => (window as any).__blurred)).toBe(true);
  expect(await page.evaluate(() => (window as any).__lastKey)).toBe('Enter');
  await inp.dispose();

  const chk = (await page.$('#check-input'))!;
  expect(await chk.isChecked()).toBe(false);
  await chk.check();
  expect(await chk.isChecked()).toBe(true);
  await chk.uncheck();
  expect(await chk.isChecked()).toBe(false);
  await chk.dispose();

  const sel = (await page.$('#select-input'))!;
  const chosen = await sel.selectOption('two');
  expect(chosen).toEqual(['two']);
  expect(await sel.inputValue()).toBe('two');
  await sel.dispose();

  const fileEl = (await page.$('#file-input'))!;
  await fileEl.setInputFiles({ name: 'note.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') });
  const fileName = await fileEl.evaluate((el: HTMLInputElement) => el.files?.[0]?.name ?? '');
  expect(fileName).toBe('note.txt');
  await fileEl.dispose();

  // waitForElementState
  const disBtn = (await page.$('#disabled-btn'))!;
  expect(await disBtn.isDisabled()).toBe(true);
  await page.evaluate(() => (window as any).scheduleEnable());
  await disBtn.waitForElementState('enabled', { timeout: 3000 });
  expect(await disBtn.isEnabled()).toBe(true);
  await disBtn.dispose();

  // Locator handle methods
  const locHandle = await page.locator('#title').elementHandle();
  expect(locHandle).not.toBeNull();
  expect(await locHandle!.textContent()).toBe('Hello World');
  await locHandle!.dispose();

  const locHandles = await page.locator('li.item').elementHandles();
  expect(locHandles.length).toBe(3);
  for (const h of locHandles) await h.dispose();

  const evalH = await page.locator('#title').evaluateHandle((el) => ({ tag: el.tagName }));
  expect(await evalH.jsonValue()).toEqual({ tag: 'H1' });
  await evalH.dispose();
});

test('Frame handle methods and ElementHandle.contentFrame / ownerFrame', async ({ page }) => {
  await page.goto('/');

  const iframeEl = (await page.$('#child-frame'))!;
  const owner = await iframeEl.ownerFrame();
  expect(owner).not.toBeNull();
  const child = await iframeEl.contentFrame();
  expect(child).not.toBeNull();
  await iframeEl.dispose();

  const pHandle = await child!.waitForSelector('#frame-text', { state: 'visible', timeout: 3000 });
  expect(pHandle).not.toBeNull();
  expect(await pHandle!.textContent()).toBe('Inside Frame');
  await pHandle!.dispose();

  const fitems = await child!.$$('.fitem');
  expect(fitems.length).toBe(2);
  for (const f of fitems) await f.dispose();

  expect(await child!.$eval('#frame-text', (el) => el.textContent)).toBe('Inside Frame');
  expect(await child!.$$eval('.fitem', (els) => els.map((e) => e.textContent))).toEqual(['F1', 'F2']);

  const fh = await child!.evaluateHandle(() => ({ inFrame: document.title }));
  expect(await fh.jsonValue()).toEqual({ inFrame: 'Child Frame' });
  await fh.dispose();
});
"#;

fn assert_all_passed(report: &Value) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in [
        "JSHandle evaluateHandle, properties, jsonValue, passing handles, and dispose",
        "page.$, $$, $eval, $$eval, and waitForSelector",
        "ElementHandle interactions, state queries, scoped queries, and locator handles",
        "Frame handle methods and ElementHandle.contentFrame / ownerFrame",
    ] {
        let r = tests
            .iter()
            .find(|t| t["title"] == title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(tests.len(), 4, "unexpected test count in {report:#}");
}

#[test]
fn test_handles_and_selectors_chromium() {
    let base = start_server();
    let env = RunnerEnv::new("chromium", "chromium", &base);
    env.write("tests/handles.spec.ts", SPEC);
    let report = env.test_json(&["tests/handles.spec.ts"]);
    assert_all_passed(&report);
}

#[cfg(target_os = "macos")]
#[test]
fn test_handles_and_selectors_webkit() {
    let base = start_server();
    let env = RunnerEnv::new("webkit", "webkit", &base);
    env.write("tests/handles.spec.ts", SPEC);
    let report = env.test_json(&["tests/handles.spec.ts"]);
    assert_all_passed(&report);
}
