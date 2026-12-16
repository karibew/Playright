//! v0.3.3 test-runner / SDK regressions, from a field review that ran the same specs under
//! Playwright as a control: response bodies, `goto` status, locale, test timeouts, missing
//! screenshot baselines, on-demand fixtures, failure reporting, secret-free `export-test`, and
//! the Playwright APIs a real suite needed (`emulateMedia`, `waitForLoadState`, `toBeInViewport`,
//! `toHaveCSS`, `evaluateAll`, `toMatchObject`, `globalSetup`, project `testMatch` /
//! `testIgnore` / `dependencies`, `outputDir`).
//!
//! Every test runs its own daemon inside an isolated `PLAYRIGHT_RUNTIME_DIR` against a local
//! HTTP server.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser, and
//! the timing assertions assume they are not competing with each other. Inside a generated
//! spec, sub-tests that share page or module state (`test.describe.serial`, counters such as
//! the fixture layering log) rely on their declaration order; keep it when adding cases.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const PAGE: &str = r#"<!doctype html><html><head><title>Fixture</title>
<style>
  #name { width: 120px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  #below { margin-top: 3000px; }
  body { font-family: sans-serif; padding: 24px; background: rgb(255, 255, 255); }
  @media (prefers-color-scheme: dark) { body { background: rgb(0, 0, 0); } }
  @media (prefers-reduced-motion: reduce) { #name { color: rgb(1, 2, 3); } }
  @media (prefers-contrast: more) { #h { color: rgb(4, 5, 6); } }
  @media (forced-colors: active) { #below { color: rgb(7, 8, 9); } }
  @media print { #name { color: rgb(9, 9, 9); } }
</style></head>
<body>
  <h1 id="h">Fixture</h1>
  <button id="go" onclick="fetch('/api/ok').then(r=>r.json()).then(j=>document.title=j.name)">Load</button>
  <button id="big" onclick="fetch('/api/big').then(r=>r.text()).then(t=>document.title='big'+t.length)">Big</button>
  <button id="bad" onclick="fetch('/api/422').then(()=>document.title='bad')">Bad</button>
  <button id="slow" onclick="fetch('/api/slow').then(()=>document.title='slow-done')">Slow</button>
  <button>Save draft</button> <button>Save and close</button>
  <div id="name">A very long project name that must be cut</div>
  <ul><li class="row">one</li><li class="row">two</li><li class="row">three</li></ul>
  <div id="lang"></div>
  <div id="below">Far below</div>
  <script>
    document.getElementById('lang').textContent =
      navigator.language + '|' + new Intl.NumberFormat().resolvedOptions().locale;
  </script>
</body></html>"#;

const PAGE_LOGIN: &str = r#"<!doctype html><html><head><title>Login</title></head>
<body style="font-family:sans-serif;padding:24px">
  <input id="user" placeholder="Email">
  <input id="pw" type="password" placeholder="Password">
  <input id="shown" type="text" autocomplete="current-password" placeholder="Shown secret">
  <input id="otp" autocomplete="one-time-code" placeholder="Code">
  <!-- Fields that defeat a focus-based or hint-only check -->
  <input id="card" autocomplete="cc-number" placeholder="Card"
         oninput="if (this.value.length >= 16) document.getElementById('holder').focus()">
  <input id="holder" placeholder="Holder">
  <input id="exp" autocomplete="cc-exp-month" placeholder="MM">
  <input name="cvv" placeholder="Verification">
  <input id="masked" placeholder="Masked" style="-webkit-text-security: disc">
  <input id="pin" placeholder="Digits">
  <textarea id="recovery-secret" placeholder="Recovery"></textarea>
  <!-- A password field with no other hint, revealed before anything is typed in it -->
  <input id="f1" type="password" placeholder="Hidden entry">
  <button id="reveal" onclick="document.getElementById('f1').type='text'">Reveal</button>
  <input name="newPassword" placeholder="Fresh entry">
  <input id="f2" autocomplete="section-pay cc-csc" placeholder="Reverse side">
  <select id="f3" aria-label="Year" autocomplete="cc-exp-year"><option value="">-</option><option value="2031">2031</option><option value="123456">other</option></select>
  <a id="forgot-password" href="/login" onclick="return false">Forgot?</a>
  <select id="f4" aria-label="Colour"><option value="">-</option><option value="teal">Teal</option></select>
  <div id="secret-note" contenteditable="true" style="min-height:20px;border:1px solid #999"></div>
  <div><input id="plain-box" placeholder="Plain box"></div>
  <div id="shadow-login"></div>
  <div id="dyn-shadow-mount"></div>
  <button id="mount-dyn-shadow" type="button">Mount dynamic shadow</button>
  <closed-vault id="closed-vault" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999">Closed vault</closed-vault>
  <script>
    (() => {
      const host = document.getElementById('shadow-login');
      const sr = host.attachShadow({ mode: 'open' });
      sr.innerHTML = `
        <div><input id="spw" type="password" placeholder="Shadow secret"></div>
        <div><input id="sf1" type="password" placeholder="Shadow hidden"></div>
        <button id="sreveal" type="button">Shadow reveal</button>
        <div><input id="s-early" type="password" placeholder="Shadow pre-revealed"></div>
        <div class="anon-wrap"><input type="password"></div>
      `;
      // Revealed synchronously during initial load before any PlayRight RPC runs (B2).
      sr.getElementById('s-early').type = 'text';
      sr.getElementById('sreveal').addEventListener('click', () => {
        sr.getElementById('sf1').type = 'text';
      });
      document.getElementById('mount-dyn-shadow').addEventListener('click', () => {
        const dhost = document.getElementById('dyn-shadow-mount');
        if (!dhost.shadowRoot) {
          const dsr = dhost.attachShadow({ mode: 'open' });
          dsr.innerHTML = `<input id="dyn-spw" type="password" placeholder="Dynamic shadow">`;
          dsr.getElementById('dyn-spw').setAttribute('type', 'text');
        }
      });
      const closedHost = document.getElementById('closed-vault');
      const csr = closedHost.attachShadow({ mode: 'closed' });
      csr.innerHTML = `<input type="password" placeholder="Closed inner">`;
      closedHost.addEventListener('focus', () => csr.querySelector('input').focus());
    })();
  </script>
  <button onclick="document.title='signed-in'">Sign in</button>
</body></html>"#;

/// Closed shadow roots the page script never attaches (declarative shadow DOM), a
/// same-origin frame holding a closed root and a revealed password field, auto-advancing
/// PIN/OTP widgets (S-82-1), S-82-3 named/labeled/value-shaped fields, and a secret toast (#82).
const PAGE_SECRETS2: &str = r#"<!doctype html><html><body>
  <div id="decl-host"><template shadowrootmode="closed" shadowrootdelegatesfocus><input type="password" placeholder="Declarative inner"></template></div>
  <div id="decl-tabindex" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999"><template shadowrootmode="closed" shadowrootdelegatesfocus><input type="password" placeholder="Decl tabindex inner"></template></div>
  <div id="plain-tabindex" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999">Plain widget</div>
  <iframe id="fr" src="/secrets2-frame" width="320" height="120"></iframe>
  <button id="focus-frame-vault" onclick="document.getElementById('fr').contentDocument.getElementById('fvault').focus()">Focus frame vault</button>
  <button id="focus-frame-div" onclick="document.getElementById('fr').contentDocument.getElementById('fdiv').focus()">Focus frame div</button>
  <button id="focus-frame-pw" onclick="const d = document.getElementById('fr').contentDocument; d.getElementById('fpw').focus()">Focus frame field</button>
  <pin-pad id="pin-pad" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999">Pin pad</pin-pad>
  <otp-input id="otp-input" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999">OTP</otp-input>
  <input id="api_token" placeholder="Token">
  <input id="apiKey" placeholder="Key">
  <input id="pinCode" placeholder="PIN">
  <label for="lbl-tok">API key</label><input id="lbl-tok">
  <input id="postal_code" placeholder="Postal">
  <label for="code">Promo code</label><input id="code">
  <label for="vcode">Verification code</label><input id="vcode">
  <input id="plain-box" placeholder="Plain box">
  <div role="status" id="toast">API key created: sk_live_51MowQVLkdIwHu7ix</div>
  <script>
    (() => {
      const pp = document.getElementById('pin-pad');
      const psr = pp.attachShadow({ mode: 'closed' });
      psr.innerHTML = `<input type="password" placeholder="Pin inner">`;
      const pinIn = psr.querySelector('input');
      pp.addEventListener('focus', () => pinIn.focus());
      pinIn.addEventListener('input', () => {
        if (pinIn.value.length >= 4) document.getElementById('plain-box').focus();
      });
      const oi = document.getElementById('otp-input');
      const osr = oi.attachShadow({ mode: 'open' });
      osr.innerHTML = `<input autocomplete="one-time-code" placeholder="OTP inner">`;
      const otpIn = osr.querySelector('input');
      oi.addEventListener('focus', () => otpIn.focus());
      otpIn.addEventListener('input', () => {
        if (otpIn.value.length >= 4) document.getElementById('plain-box').focus();
      });
    })();
  </script>
</body></html>"#;

const PAGE_SECRETS2_FRAME: &str = r#"<!doctype html><html><body>
  <closed-vault id="fvault" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999">Frame vault</closed-vault>
  <div id="fdiv" tabindex="0" style="display:inline-block;padding:4px;border:1px solid #999">Frame div host</div>
  <input id="fpw" type="password" placeholder="Frame hidden">
  <script>
    (() => {
      // Revealed during load, before any PlayRight call can look at it as a password input.
      document.getElementById('fpw').type = 'text';
      const host = document.getElementById('fvault');
      const csr = host.attachShadow({ mode: 'closed' });
      csr.innerHTML = `<input type="password" placeholder="Frame closed inner">`;
      host.addEventListener('focus', () => csr.querySelector('input').focus());
      const fdiv = document.getElementById('fdiv');
      const dsr = fdiv.attachShadow({ mode: 'closed' });
      dsr.innerHTML = `<input type="password" placeholder="Frame div inner">`;
      fdiv.addEventListener('focus', () => dsr.querySelector('input').focus());
    })();
  </script>
</body></html>"#;

const AUTOFILL_SCRIPT: &str = r#"<script>
  setTimeout(() => {
    const set = (sel, v) => { const el = document.querySelector(sel); el.focus(); el.value = v;
      el.dispatchEvent(new Event('input', { bubbles: true })); el.dispatchEvent(new Event('change', { bubbles: true })); };
    set('#user', 'demo@example.test');
    document.getElementById('reveal').click();
    set('#f1', 'revealed-S3cret!');
    set('#pw', 'hunter2-S3cret!');
    set('input[name=cvv]', '737-S3cret');
    set('#f3', '2031');
    set('#f4', 'teal');
    document.title = 'typed';
    fetch('/typed-done');
  }, 400);
</script></body>"#;

/// Set by the `/login-typed` page once its script has finished typing.
static TYPED_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn respond(socket: &mut std::net::TcpStream, status: &str, content_type: &str, extra: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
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
                    "/page" => respond(&mut socket, "200 OK", html, "", PAGE),
                    "/login" => respond(&mut socket, "200 OK", html, "", PAGE_LOGIN),
                    "/secrets2" => respond(&mut socket, "200 OK", html, "", PAGE_SECRETS2),
                    "/secrets2-frame" => respond(&mut socket, "200 OK", html, "", PAGE_SECRETS2_FRAME),
                    // The login page, filled in by a script the way a person would.
                    "/login-typed" => {
                        let body = PAGE_LOGIN.replace("</body>", AUTOFILL_SCRIPT);
                        respond(&mut socket, "200 OK", html, "", &body)
                    }
                    "/redir" => respond(&mut socket, "302 Found", html, "Location: /page\r\n", ""),
                    "/api/ok" => respond(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        "",
                        r#"{"name":"alpha","n":42,"nested":{"ok":true,"list":[1,2,3]}}"#,
                    ),
                    "/api/big" => {
                        // Far beyond the 512-character telemetry preview.
                        let items: Vec<String> = (0..400).map(|i| format!("\"item-{i:04}-{}\"", "x".repeat(40))).collect();
                        respond(&mut socket, "200 OK", "application/json", "", &format!("{{\"items\":[{}]}}", items.join(",")));
                    }
                    "/api/422" => respond(
                        &mut socket,
                        "422 Unprocessable Entity",
                        "application/json",
                        "",
                        r#"{"error":"invalid"}"#,
                    ),
                    "/api/slow" => {
                        std::thread::sleep(Duration::from_millis(900));
                        respond(&mut socket, "200 OK", "text/plain", "", "slow");
                    }
                    "/typed-done" => {
                        TYPED_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
                        respond(&mut socket, "204 No Content", "text/plain", "", "");
                    }
                    "/api/lang" => {
                        let lang = req
                            .lines()
                            .find_map(|l| {
                                let (name, value) = l.split_once(':')?;
                                name.eq_ignore_ascii_case("accept-language").then(|| value.trim().to_string())
                            })
                            .unwrap_or_default();
                        respond(&mut socket, "200 OK", "text/plain", "", &lang);
                    }
                    "/favicon.ico" => respond(&mut socket, "204 No Content", "image/x-icon", "", ""),
                    _ => respond(&mut socket, "404 Not Found", html, "", "<!doctype html><title>404</title><h1>Not Found</h1>"),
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
        let base = std::env::temp_dir().join(format!("pr-v033r-{name}-{}-{id}", std::process::id()));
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

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env_remove("PLAYRIGHT_SECRET");
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this whole file on Node
        // (the built `dist/`), the runtime npm users get, instead of Bun.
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

    /// Runs `playright test … --json` and returns the parsed report (whatever the exit code).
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

fn result<'a>(report: &'a Value, title: &str) -> &'a Value {
    report["tests"]
        .as_array()
        .and_then(|tests| tests.iter().find(|t| t["title"] == title))
        .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"))
}

fn assert_passed(report: &Value, title: &str) {
    let r = result(report, title);
    assert_eq!(r["status"], "passed", "{title}: {r:#}");
}

/// Review bugs 2, 3, 4 and 7, plus the Playwright APIs the reviewed suite uses.
#[test]
fn test_sdk_matches_playwright_on_responses_status_locale_fixtures_and_apis() {
    let base = start_server();
    let env = RunnerEnv::new("compat");
    env.write(
        "tests/compat.spec.ts",
        &format!(
            r#"import {{ test as base, expect }} from '@crewkit/playright';
const B = '{base}';
let unusedRuns = 0;
let autoRuns = 0;
const order: string[] = [];
const test = base.extend<{{ unused: string; used: string; db: string; user: string; auto: void; flavor: string }}>({{
  unused: async ({{}}, use) => {{ unusedRuns++; await use('u'); }},
  used: async ({{}}, use) => {{ await use('ok'); }},
  db: async ({{}}, use) => {{ order.push('db:up'); await use('db'); order.push('db:down'); }},
  user: async ({{ db }}, use) => {{ order.push('user:up:' + db); await use('user'); order.push('user:down'); }},
  auto: [async ({{}}, use) => {{ autoRuns++; await use(); }}, {{ auto: true }}],
  flavor: ['vanilla', {{ option: true }}],
}});

test('200 response exposes its body', async ({{ page }}) => {{
  await page.goto(B + '/page');
  const [res] = await Promise.all([page.waitForResponse('**/api/ok'), page.locator('#go').click()]);
  expect(res.status()).toBe(200);
  expect(res.ok()).toBe(true);
  expect(await res.text()).toBe('{{"name":"alpha","n":42,"nested":{{"ok":true,"list":[1,2,3]}}}}');
  expect(await res.json()).toMatchObject({{ n: 42, nested: {{ list: [1, 2, 3] }} }});
  expect((await res.body()).length).toBe(59);
}});

test('large response body is complete', async ({{ page }}) => {{
  await page.goto(B + '/page');
  const [res] = await Promise.all([page.waitForResponse('**/api/big'), page.locator('#big').click()]);
  const json = (await res.json()) as {{ items: string[] }};
  expect(json.items.length).toBe(400);
  expect(json.items[399]).toMatch(/^item-0399-x+$/);
}});

test('error response body still reads', async ({{ page }}) => {{
  await page.goto(B + '/page');
  const [res] = await Promise.all([page.waitForResponse('**/api/422'), page.locator('#bad').click()]);
  expect(res.status()).toBe(422);
  expect(res.ok()).toBe(false);
  expect(await res.json()).toEqual({{ error: 'invalid' }});
}});

test('goto reports the real document status', async ({{ page }}) => {{
  const missing = await page.goto(B + '/nope');
  expect(missing!.status()).toBe(404);
  expect(missing!.ok()).toBe(false);
  const redirected = await page.goto(B + '/redir');
  expect(redirected!.status()).toBe(200);
  expect(redirected!.url()).toBe(B + '/page');
  const reloaded = await page.reload();
  expect(reloaded!.status()).toBe(200);
  expect(await page.goto('data:text/html,<p>inline</p>')).toBeNull();
  const loaded = await page.goto(B + '/page', {{ waitUntil: 'load' }});
  expect(loaded!.status()).toBe(200);
  expect(await page.evaluate(() => document.readyState)).toBe('complete');
  expect((await page.goto(B + '/page', {{ waitUntil: 'domcontentloaded' }}))!.ok()).toBe(true);
}});

test.describe('locale', () => {{
  test.use({{ locale: 'fr-FR' }});
  test('locale reaches navigator, Intl and Accept-Language', async ({{ page, browser }}) => {{
    await page.goto(B + '/page');
    await expect(page.locator('#lang')).toHaveText('fr-FR|fr-FR');
    expect(await page.evaluate(() => (1234.5).toLocaleString())).toMatch(/^1\s234,5$/);
    expect(await page.evaluate(() => fetch('/api/lang').then((r) => r.text()))).toContain('fr-FR');
    // Emulating the locale must preserve the browser's vendor brand and platformVersion (#84).
    const derivedHints = await page.evaluate(async () => {{
      const d = (navigator as any).userAgentData;
      if (!d || !d.getHighEntropyValues) return null;
      const h = await d.getHighEntropyValues(['platformVersion', 'fullVersionList']);
      return {{ brands: d.brands ?? [], fullVersionList: h.fullVersionList ?? [], platformVersion: h.platformVersion ?? '' }};
    }});
    expect(derivedHints).not.toBeNull();
    expect(derivedHints.platformVersion).toMatch(/^\d+\.\d+\.\d+$/);
    // The browser's real hints, read from a context without locale emulation: `newContext`
    // starts from this describe's `use` options, so the locale is cleared explicitly.
    const plainContext = await browser.newContext({{ locale: undefined }});
    const plainPage = await plainContext.newPage();
    await plainPage.goto(B + '/page');
    if (!Intl.DateTimeFormat().resolvedOptions().locale.startsWith('fr')) {{
      expect(await plainPage.evaluate(() => navigator.language)).not.toBe('fr-FR');
    }}
    const nativeHints = await plainPage.evaluate(async () => {{
      const d = (navigator as any).userAgentData;
      if (!d || !d.getHighEntropyValues) return null;
      const h = await d.getHighEntropyValues(['platformVersion', 'fullVersionList']);
      return {{ brands: d.brands ?? [], fullVersionList: h.fullVersionList ?? [], platformVersion: h.platformVersion ?? '' }};
    }});
    await plainContext.close();
    expect(nativeHints).not.toBeNull();
    // Linux headless shells can omit the native hint. The about:blank fallback then
    // supplies the host kernel version, as required by the CDP metadata contract.
    const expectedVersion = process.platform === 'linux' && !nativeHints.platformVersion
      ? (await import('node:os')).release().match(/^\d+\.\d+\.\d+/)?.[0]
      : nativeHints.platformVersion;
    expect(derivedHints.platformVersion).toBe(expectedVersion);
    const nonGrease = (list: Array<{{ brand: string }}>) =>
      list.map((b) => b.brand).filter((b) => !/not.*brand/i.test(b)).sort();
    expect(nonGrease(derivedHints.brands)).toEqual(nonGrease(nativeHints.brands));
    expect(nonGrease(derivedHints.fullVersionList)).toEqual(nonGrease(nativeHints.fullVersionList));
  }});
  test('locale also applies to other pages of the context', async ({{ context }}) => {{
    const second = await context.newPage();
    await second.goto(B + '/page');
    await expect(second.locator('#lang')).toHaveText('fr-FR|fr-FR');
  }});
}});

// (Nothing to check on a host that is itself in French: the default is legitimately fr-FR.)
test('default locale is untouched', async ({{ page }}) => {{
  if (Intl.DateTimeFormat().resolvedOptions().locale.startsWith('fr')) return;
  await page.goto(B + '/page');
  expect(await page.evaluate(() => navigator.language)).not.toBe('fr-FR');
}});

test('fixtures run only when requested', async ({{ page, used }}) => {{
  expect(used).toBe('ok');
  expect(unusedRuns).toBe(0);
  expect(order).toEqual([]);
}});

test('fixture dependencies are set up first and torn down last', async ({{ user }}) => {{
  expect(user).toBe('user');
  expect(order).toEqual(['db:up', 'user:up:db']);
}});

test('teardown ran, auto fixtures always run, options are overridable', async ({{ flavor }}) => {{
  expect(order).toEqual(['db:up', 'user:up:db', 'user:down', 'db:down']);
  expect(unusedRuns).toBe(0);
  expect(autoRuns).toBeGreaterThanOrEqual(9);
  expect(flavor).toBe('vanilla');
}});

test.describe('option override', () => {{
  test.use({{ flavor: 'pistachio' }});
  test('test.use overrides an option fixture', async ({{ flavor }}) => {{
    expect(flavor).toBe('pistachio');
  }});
}});

test('emulateMedia switches colour scheme, motion and media type', async ({{ page }}) => {{
  await page.goto(B + '/page');
  const bg = () => page.evaluate(() => getComputedStyle(document.body).backgroundColor);
  await page.emulateMedia({{ colorScheme: 'light' }});
  expect(await bg()).toBe('rgb(255, 255, 255)');
  await page.emulateMedia({{ colorScheme: 'dark' }});
  expect(await bg()).toBe('rgb(0, 0, 0)');
  await page.emulateMedia({{ reducedMotion: 'reduce' }});
  expect(await bg()).toBe('rgb(0, 0, 0)');
  await expect(page.locator('#name')).toHaveCSS('color', 'rgb(1, 2, 3)');
  await page.emulateMedia({{ contrast: 'more' }});
  expect(await bg()).toBe('rgb(0, 0, 0)');
  await expect(page.locator('#h')).toHaveCSS('color', 'rgb(4, 5, 6)');
  expect(await page.evaluate(() => matchMedia('(prefers-contrast: more)').matches)).toBe(true);
  await page.emulateMedia({{ media: 'print' }});
  await expect(page.locator('#name')).toHaveCSS('color', 'rgb(9, 9, 9)');
  await expect(page.locator('#h')).toHaveCSS('color', 'rgb(4, 5, 6)');
  await page.emulateMedia({{ contrast: 'no-preference' }});
  expect(await page.evaluate(() => matchMedia('(prefers-contrast: more)').matches)).toBe(false);
  expect(await page.evaluate(() => matchMedia('(prefers-contrast: no-preference)').matches)).toBe(true);
  await expect(page.locator('#h')).not.toHaveCSS('color', 'rgb(4, 5, 6)');
  // `null` goes back to the system's own preference, which a CI machine may set to "reduce":
  // the preference is named here so the assertion does not depend on the host.
  await page.emulateMedia({{ media: null, colorScheme: 'light', reducedMotion: 'no-preference', contrast: null }});
  expect(await bg()).toBe('rgb(255, 255, 255)');
  await expect(page.locator('#name')).not.toHaveCSS('color', 'rgb(9, 9, 9)');
  await expect(page.locator('#name')).not.toHaveCSS('color', 'rgb(1, 2, 3)');
  await page.emulateMedia({{ reducedMotion: null }});
}});

test('waitForLoadState waits for the network to go idle', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await page.waitForLoadState();
  await page.waitForLoadState('domcontentloaded');
  await page.locator('#slow').click();
  await page.waitForLoadState('networkidle');
  expect(await page.title()).toBe('slow-done');
}});

test('toBeInViewport, toHaveCSS and evaluateAll', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await expect(page.locator('#h')).toBeInViewport();
  await expect(page.locator('#h')).toBeInViewport({{ ratio: 1 }});
  await expect(page.locator('#below')).not.toBeInViewport();
  await page.locator('#below').scrollIntoViewIfNeeded();
  await expect(page.locator('#below')).toBeInViewport({{ ratio: 1 }});
  await expect(page.locator('#name')).toHaveCSS('text-overflow', 'ellipsis');
  await expect(page.locator('#name')).toHaveCSS('width', /^120px$/);
  await expect(page.locator('#name')).not.toHaveCSS('text-overflow', 'clip');
  const sizes = await page
    .locator('.row')
    .evaluateAll((els) => els.map((e) => e.textContent));
  expect(sizes).toEqual(['one', 'two', 'three']);
  expect(await page.locator('.nope').evaluateAll((els) => els.length)).toBe(0);
  expect(await page.locator('#name').evaluate((el, suffix) => el.id + suffix, '!')).toBe('name!');
  expect(await page.locator('#name').evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
}});

test.describe('playwright surface used by real suites', () => {{
  test.use({{ baseURL: B }});
  const wrapped = test.extend({{
    page: async ({{ page, baseURL }}, use) => {{
      await page.addInitScript((origin) => {{ (window as any).__seeded = origin; }}, baseURL);
      await use(page);
    }},
  }});
  wrapped('a built-in fixture can be overridden and receives the original', async ({{ page, baseURL }}) => {{
    expect(baseURL).toBe(B);
    await page.goto('/page');
    expect(await page.evaluate(() => (window as any).__seeded)).toBe(B);
  }});
  test('expect message, toHaveURL predicate, page.fill, context.request, maxRedirects', async ({{ page, context, request }}) => {{
    await page.goto('/login');
    await page.fill('#user', 'typed');
    await expect(page.locator('#user')).toHaveValue('typed');
    await expect(page).toHaveURL((url) => url.pathname === '/login');
    await expect(page).not.toHaveURL((url) => url.pathname === '/nope');
    // As in Playwright: an element that is not on the page is not in the viewport (holds at
    // once), but any other negated assertion on it fails — a mistyped selector stays red.
    const before = Date.now();
    await expect(page.locator('#not-on-this-page')).not.toBeInViewport();
    expect(Date.now() - before).toBeLessThan(2000);
    let missing = '';
    try {{ await expect(page.locator('#not-on-this-page')).not.toHaveCSS('color', 'rgb(0, 0, 0)', {{ timeout: 300 }}); }}
    catch (e) {{ missing = (e as Error).message; }}
    expect(missing).toContain('not.toHaveCSS');
    expect(Object.is(0, -0)).toBe(false);
    expect(() => expect(0).toEqual(-0)).toThrow();
    let message = '';
    try {{ expect(1, 'the answer must be two').toBe(2); }} catch (e) {{ message = (e as Error).message; }}
    expect(message.startsWith('the answer must be two')).toBe(true);
    expect(message).toContain('Expected: 2');
    message = '';
    try {{ await expect(page.locator('#user'), {{ message: 'user field' }}).toHaveValue('x', {{ timeout: 200 }}); }} catch (e) {{ message = (e as Error).message; }}
    expect(message.startsWith('user field')).toBe(true);
    const viaContext = await context.request.get('/api/ok');
    expect((await viaContext.json()).name).toBe('alpha');
    const followed = await request.get('/redir');
    expect(followed.status()).toBe(200);
    const raw = await request.get('/redir', {{ maxRedirects: 0 }});
    expect(raw.status()).toBe(302);
  }});
}});

test('page.on console and pageerror deliver what the page logs', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await page.evaluate(() => console.error('logged before listening'));
  const seen: string[] = [];
  const errors: string[] = [];
  page.on('console', (msg) => seen.push(msg.type() + ':' + msg.text()));
  page.on('pageerror', (err) => errors.push(err.message));
  await page.evaluate(() => {{
    console.log('plain line');
    console.warn('careful');
    console.error('broken thing');
  }});
  // Available on the very next line, with no extra wait.
  expect(seen).toContain('error:broken thing');
  expect(seen).toContain('warning:careful');
  expect(seen.some((s) => s.endsWith(':plain line'))).toBe(true);
  expect(seen.some((s) => s.includes('logged before listening'))).toBe(false);
  // Logged by the page on its own, with no command in between.
  await page.evaluate(() => {{
    setTimeout(() => console.error('late one'), 150);
    setTimeout(() => {{ throw new Error('uncaught late'); }}, 150);
  }});
  await expect.poll(() => seen.includes('error:late one'), {{ timeout: 3000 }}).toBe(true);
  // The message is the page's own, without the error name or the stack.
  await expect.poll(() => errors.includes('uncaught late'), {{ timeout: 3000 }}).toBe(true);
}});

// A test that only asks for `page` still gets what an overridden `context` set up.
const withCookie = test.extend({{
  context: async ({{ context }}, use) => {{
    await context.addCookies([{{ name: 'seeded', value: 'by-context', url: B }}]);
    await use(context);
  }},
}});
withCookie('an overridden context applies to tests that only use page', async ({{ page }}) => {{
  await page.goto(B + '/page');
  expect(await page.evaluate(() => document.cookie)).toContain('seeded=by-context');
}});

test('test.info and test.slow', async ({{ page }}) => {{
  expect(test.info().title).toBe('test.info and test.slow');
  const before = test.info().timeout;
  test.slow();
  test.slow();
  expect(test.info().timeout).toBe(before * 3);
}});
test.describe('layered fixtures', () => {{
  const layer1 = test.extend<{{ todo: string[] }}>({{
    page: async ({{ page }}, use) => {{
      await page.addInitScript(() => {{ (window as any).__layers = ((window as any).__layers || '') + 'a'; }});
      await use(page);
    }},
    todo: async ({{}}, use) => {{ await use(['first']); }},
  }});
  const layer2 = layer1.extend({{
    page: async ({{ page }}, use) => {{
      await page.addInitScript(() => {{ (window as any).__layers = ((window as any).__layers || '') + 'b'; }});
      await use(page);
    }},
    todo: async ({{ todo }}, use) => {{ await use([...todo, 'second']); }},
  }});
  layer2('a second override chains to the first instead of replacing it', async ({{ page, todo }}) => {{
    await page.goto(B + '/page');
    expect(await page.evaluate(() => (window as any).__layers)).toBe('ab');
    expect(todo).toEqual(['first', 'second']);
  }});
}});
test('toEqual does not coerce, ignores undefined properties; toMatchObject compares RegExp as values', async () => {{
  expect(() => expect(1).toEqual('1')).toThrow();
  expect(() => expect([1]).toEqual(['1'])).toThrow();
  expect({{ a: 1, b: undefined }}).toEqual({{ a: 1 }});
  expect({{ a: [1, {{ c: null }}], d: new Date(5) }}).toEqual({{ a: [1, {{ c: null }}], d: new Date(5) }});
  expect(NaN).toEqual(NaN);
  expect(() => expect({{ a: 'xyz' }}).toMatchObject({{ a: /x/ }})).toThrow();
  expect({{ a: /x/g, b: 2 }}).toMatchObject({{ a: /x/g }});
}});
test.describe('slow at both levels', () => {{
  test.slow();
  test.setTimeout(2000);
  test('slow declared on the describe and in the test triples once', async () => {{
    test.slow();
    expect(test.info().timeout).toBe(6000);
  }});
}});
test('a soft assertion keeps its custom message', async ({{ page }}) => {{
  await page.goto(B + '/page');
  expect.soft(1, 'cart total is wrong').toBe(2);
  await expect.soft(page.locator('#h'), 'heading text is wrong').toHaveText('Nope', {{ timeout: 200 }});
}});
test('maxRedirects follows up to the limit', async ({{ request }}) => {{
  const ok = await request.get(B + '/redir', {{ maxRedirects: 1 }});
  expect(ok.status()).toBe(200);
  expect(ok.url()).toBe(B + '/page');
}});
test.describe('scripts disabled', () => {{
  test.use({{ javaScriptEnabled: false }});
  test('javaScriptEnabled false blocks inline scripts while DOM assertions pass', async ({{ page }}) => {{
    await page.goto(B + '/page');
    await expect(page.locator('#h')).toBeVisible();
    await expect(page.locator('#h')).toHaveText('Fixture');
    await expect(page.locator('#lang')).toHaveText('');
  }});
}});
test('javaScriptEnabled resets to true for subsequent tests', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await expect(page.locator('#lang')).not.toHaveText('');
}});
test('browser.newContext supports javaScriptEnabled false', async ({{ browser }}) => {{
  const ctx = await browser.newContext({{ javaScriptEnabled: false }});
  const p = await ctx.newPage();
  await p.goto(B + '/page');
  await expect(p.locator('#h')).toBeVisible();
  await expect(p.locator('#h')).toHaveText('Fixture');
  await expect(p.locator('#lang')).toHaveText('');
  await ctx.close();
}});
test.describe('slow scope', () => {{
  test.slow();
  test.setTimeout(2000);
  test('describe-level test.slow triples the scope timeout', async () => {{
    expect(test.info().timeout).toBe(6000);
  }});
}});
"#
        ),
    );

    let report = env.test_json(&["tests/compat.spec.ts"]);
    for title in [
        "200 response exposes its body",
        "large response body is complete",
        "error response body still reads",
        "goto reports the real document status",
        "locale reaches navigator, Intl and Accept-Language",
        "locale also applies to other pages of the context",
        "default locale is untouched",
        "fixtures run only when requested",
        "fixture dependencies are set up first and torn down last",
        "teardown ran, auto fixtures always run, options are overridable",
        "test.use overrides an option fixture",
        "emulateMedia switches colour scheme, motion and media type",
        "waitForLoadState waits for the network to go idle",
        "toBeInViewport, toHaveCSS and evaluateAll",
        "a built-in fixture can be overridden and receives the original",
        "expect message, toHaveURL predicate, page.fill, context.request, maxRedirects",
        "page.on console and pageerror deliver what the page logs",
        "an overridden context applies to tests that only use page",
        "test.info and test.slow",
        "describe-level test.slow triples the scope timeout",
        "a second override chains to the first instead of replacing it",
        "toEqual does not coerce, ignores undefined properties; toMatchObject compares RegExp as values",
        "slow declared on the describe and in the test triples once",
        "maxRedirects follows up to the limit",
        "javaScriptEnabled false blocks inline scripts while DOM assertions pass",
        "javaScriptEnabled resets to true for subsequent tests",
        "browser.newContext supports javaScriptEnabled false",
    ] {
        assert_passed(&report, title);
    }
    // Soft failures are reported with the message given to `expect`.
    let soft = result(&report, "a soft assertion keeps its custom message");
    assert_eq!(soft["status"], "failed", "{soft:#}");
    let soft_msg = soft["errorMessage"].as_str().unwrap();
    assert!(soft_msg.contains("cart total is wrong") && soft_msg.contains("heading text is wrong"), "{soft_msg}");
    assert_eq!(report["stats"]["failed"], 1, "{report:#}");
}

/// Review bug 5: a timed-out test was reported at 1.5s but its 20s wait ran to the end.
#[test]
fn test_timeout_stops_the_test_body_and_spares_the_rest_of_the_file() {
    let base = start_server();
    let env = RunnerEnv::new("timeout");
    env.write(
        "tests/timeout.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
import fs from 'node:fs';
const B = '{base}';
test('local wait is cut short', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  await page.waitForTimeout(20000);
}});
test('daemon-side wait is cut short', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  await expect(page.locator('#never')).toBeVisible({{ timeout: 20000 }});
}});
test('polling wait is cut short', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  await expect.poll(() => page.title(), {{ timeout: 20000 }}).toBe('never');
}});
test('a swallowed timeout cannot keep driving the page', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  const started = Date.now();
  for (;;) {{
    try {{
      await page.waitForTimeout(300);
      await page.title();
      // Reaching the daemon long after the timeout means this stopped body drives a page again.
      if (Date.now() - started > 2500) fs.appendFileSync('zombie.log', 'call went through\n');
    }} catch {{ /* keeps looping */ }}
  }}
}});
test('page.evaluate that never settles is cut short', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  await page.evaluate(() => new Promise(() => {{}}));
}});
test('locator.evaluate that never settles is cut short', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  await page.locator('#h').evaluate(() => new Promise(() => {{}}));
}});
test('waiting for an event that never comes is cut short', async ({{ page }}) => {{
  test.setTimeout(1200);
  await page.goto(B + '/page');
  await page.waitForEvent('popup', {{ timeout: 20000 }});
}});
test('next test runs normally', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await expect(page.locator('#h')).toHaveText('Fixture');
}});
"#
        ),
    );

    env.write(
        "tests/teardown.spec.ts",
        &format!(
            r#"import {{ test as base, expect }} from '@crewkit/playright';
import fs from 'node:fs';
const B = '{base}';
const log = (s: string) => fs.appendFileSync('teardown.log', s + '\n');
const test = base.extend<{{ res: string; slow: string; seeded: string; slower: string }}>({{
  seeded: async ({{ page }}, use) => {{ await page.goto(B + '/page'); await use('x'); log('seeded:down:' + (await page.title())); }},
  slower: async ({{}}, use) => {{ await new Promise((r) => setTimeout(r, 4500)); log('slower:up'); await use('s'); log('slower:down'); }},
  res: async ({{}}, use) => {{ log('res:up'); await use('r'); log('res:down'); }},
  slow: async ({{}}, use) => {{ await new Promise((r) => setTimeout(r, 1500)); log('slow:up'); await use('s'); log('slow:down'); }},
}});
// The browser starts (and the page loads once) before the cases below: their timeouts are
// short, and on a slow runner a cold start alone can outlast them.
test.describe('warm up', () => {{
  test('loads the page once', async ({{ page }}) => {{
    await page.goto(B + '/page');
  }});
}});
test.describe('first', () => {{
  test.afterEach(async ({{ page }}) => {{ log('afterEach:' + (await page.title())); }});
  test('times out in its body', async ({{ page, res }}) => {{
    test.setTimeout(1200);
    await page.goto(B + '/page');
    await page.waitForTimeout(20000);
  }});
}});
test.describe('slow setup', () => {{
  test.setTimeout(700);
  test('times out during fixture setup', async ({{ slow }}) => {{
    log('body-must-not-run');
  }});
}});
test.describe('slow setup after a page fixture', () => {{
  test.setTimeout(3000);
  test('times out while a later fixture sets up', async ({{ seeded, slower }}) => {{
    log('body-must-not-run');
  }});
}});
test.describe('second', () => {{
  let polls = 0;
  test.beforeAll(async () => {{
    await expect.poll(() => ++polls, {{ timeout: 3000 }}).toBe(3);
    log('beforeAll:ok');
  }});
  test.afterAll(async () => {{
    let n = 0;
    await expect.poll(() => ++n, {{ timeout: 3000 }}).toBe(2);
    log('afterAll:ok');
  }});
  test('runs after the timeouts', async ({{ page }}) => {{
    await page.goto(B + '/page');
    await page.waitForTimeout(20);
    log('second:ran');
  }});
}});
"#
        ),
    );
    let teardown = env.test_json(&["tests/teardown.spec.ts", "--workers", "1"]);
    assert_eq!(result(&teardown, "times out in its body")["status"], "failed", "{teardown:#}");
    assert_eq!(
        result(&teardown, "times out during fixture setup")["errorMessage"],
        "Test timeout of 700ms exceeded.",
        "{teardown:#}"
    );
    assert_passed(&teardown, "runs after the timeouts");
    let log = std::fs::read_to_string(env.project_dir.join("teardown.log")).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        [
            // Teardown of a timed-out test still runs, can use the page, and is awaited.
            "res:up",
            "afterEach:Fixture",
            "res:down",
            // A fixture that finishes setting up after the timeout tears down without ever
            // starting the body, before the next test begins.
            "slow:up",
            "slow:down",
            // The fixtures set up before the timeout can still use the page to tear down.
            "slower:up",
            "slower:down",
            "seeded:down:Fixture",
            // Hooks of the following scope are not poisoned by the earlier abort.
            "beforeAll:ok",
            "second:ran",
            "afterAll:ok",
        ],
        "{teardown:#}"
    );

    let started = Instant::now();
    let report = env.test_json(&["tests/timeout.spec.ts", "--workers", "1"]);
    let wall = started.elapsed();

    // Each timeout names the call it interrupted. The swallowed one may be in either of its
    // two calls when the time runs out.
    for (title, call) in [
        ("local wait is cut short", "page.waitForTimeout: "),
        ("daemon-side wait is cut short", "expect.toBeVisible: "),
        ("polling wait is cut short", "expect.poll.toBe: "),
        ("a swallowed timeout cannot keep driving the page", "page."),
        ("page.evaluate that never settles is cut short", "page.evaluate: "),
        ("locator.evaluate that never settles is cut short", "locator.evaluate: "),
        ("waiting for an event that never comes is cut short", "page.waitForEvent: "),
    ] {
        let r = result(&report, title);
        assert_eq!(r["status"], "failed", "{r:#}");
        let msg = r["errorMessage"].as_str().unwrap();
        assert!(msg.starts_with(call), "{title}: {r:#}");
        assert!(msg.contains("Test timeout of 1200ms exceeded."), "{title}: {r:#}");
        let ms = r["durationMs"].as_u64().unwrap();
        assert!((1200..3500).contains(&ms), "{title} took {ms}ms");
    }
    assert_passed(&report, "next test runs normally");
    // The test after a hung page-side promise starts promptly: releasing the context must
    // not wait behind the abandoned daemon call.
    let next = result(&report, "next test runs normally")["durationMs"].as_u64().unwrap();
    assert!(next < 3000, "next test took {next}ms");
    // Later tests time out and stop cleanly; that must not let the body that never stopped
    // reach the daemon again.
    assert!(
        !env.project_dir.join("zombie.log").exists(),
        "a test body that outlived its timeout was allowed to drive a page again"
    );
    // Six 20s waits used to cost 120s of wall time; they now cost their timeouts (each at
    // most 3.5s, checked above) plus start-up.
    assert!(wall < Duration::from_secs(40), "run took {wall:?}");
}

/// Issue #16: a test timeout names the call it was waiting on, its locator and its line.
#[test]
fn test_timeout_names_the_pending_call_its_locator_and_line() {
    let base = start_server();
    let env = RunnerEnv::new("timeout-step");
    env.write(
        "tests/step.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
const B = '{base}';
// Starts the browser before the 1.5 s budgets below, so a cold launch on a slow runner isn't
// charged to `page.goto` in the first of them.
test('warm up', async ({{ page }}) => {{
  await page.goto(B + '/page');
}});
test('a pending click', async ({{ page }}) => {{
  test.setTimeout(1500);
  await page.goto(B + '/page');
  await expect(page.locator('#h')).toHaveText('Fixture');
  await page.getByRole('button', {{ name: 'Never rendered' }}).click({{ timeout: 20000 }});
}});
test('a pending assertion', async ({{ page }}) => {{
  test.setTimeout(1500);
  await page.goto(B + '/page');
  await expect(page.locator('#never')).not.toBeHidden({{ timeout: 20000 }});
}});
test('the latest of two pending calls', async ({{ page }}) => {{
  test.setTimeout(1500);
  await page.goto(B + '/page');
  const popup = page.waitForEvent('popup', {{ timeout: 20000 }});
  await page.locator('#never').fill('x', {{ timeout: 20000 }});
  await popup;
}});
test('a page call that uses a locator inside', async ({{ page }}) => {{
  test.setTimeout(1500);
  await page.goto(B + '/page');
  await page.fill('#never', 'x', {{ timeout: 20000 }});
}});
test('nothing pending', async () => {{
  test.setTimeout(1000);
  const end = Date.now() + 20000;
  while (Date.now() < end) await new Promise((r) => setTimeout(r, 50));
}});
"#
        ),
    );
    let spec = "tests/step.spec.ts";
    let report = env.test_json(&[spec, "--workers", "1"]);

    let click = result(&report, "a pending click");
    assert_eq!(
        click["errorMessage"],
        "locator.click: Test timeout of 1500ms exceeded.\nCall log:\n  - waiting for getByRole(\"button\", { name: \"Never rendered\" })",
        "{click:#}"
    );
    assert!(click["errorLocation"].as_str().unwrap().contains("step.spec.ts:12:"), "{click:#}");
    assert_eq!(click["locator"], r#"getByRole("button", { name: "Never rendered" })"#, "{click:#}");

    let assertion = result(&report, "a pending assertion");
    let msg = assertion["errorMessage"].as_str().unwrap();
    assert!(msg.starts_with("expect.not.toBeHidden: Test timeout of 1500ms exceeded."), "{assertion:#}");
    assert!(msg.contains(r##"waiting for locator("#never")"##), "{assertion:#}");
    assert!(assertion["errorLocation"].as_str().unwrap().contains("step.spec.ts:17:"), "{assertion:#}");

    let latest = result(&report, "the latest of two pending calls");
    assert!(
        latest["errorMessage"].as_str().unwrap().starts_with("locator.fill: Test timeout"),
        "{latest:#}"
    );
    assert!(latest["errorLocation"].as_str().unwrap().contains("step.spec.ts:23:"), "{latest:#}");

    let nested = result(&report, "a page call that uses a locator inside");
    assert!(
        nested["errorMessage"].as_str().unwrap().starts_with("page.fill: Test timeout"),
        "{nested:#}"
    );
    assert!(nested["errorLocation"].as_str().unwrap().contains("step.spec.ts:29:"), "{nested:#}");

    let idle = result(&report, "nothing pending");
    assert_eq!(idle["errorMessage"], "Test timeout of 1000ms exceeded.", "{idle:#}");
    assert!(idle["locator"].is_null(), "{idle:#}");

    // The default reporter shows the call, its locator and the line of the call.
    let text = RunnerEnv::text(&env.run(&["test", spec, "--workers", "1", "--grep", "warm up|a pending click"]));
    assert!(text.contains(&format!("{spec}:12:")), "{text}");
    assert!(text.contains("locator.click: Test timeout of 1500ms exceeded."), "{text}");
    assert!(
        text.contains(r#"waiting for getByRole("button", { name: "Never rendered" })"#),
        "{text}"
    );
}

/// Review bug 6: a missing baseline was written and the test went green.
#[test]
fn test_missing_screenshot_baseline_fails_first_run_then_compares() {
    let base = start_server();
    let env = RunnerEnv::new("baseline");
    env.write(
        "tests/visual.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
test('heading looks right', async ({{ page }}) => {{
  await page.goto('{base}/page');
  await expect(page.locator('#h')).toHaveScreenshot('heading.png');
}});
test('heading with a message', async ({{ page }}) => {{
  await page.goto('{base}/page');
  await expect(page.locator('#h'), 'home heading').toHaveScreenshot('labelled.png');
}});
"#
        ),
    );
    let baseline = env
        .project_dir
        .join("tests/__screenshots__/visual.spec.ts/chromium-heading.webp");

    // Retries must not turn the first run green by comparing against the baseline that the
    // first attempt has just written.
    let first = env.test_json(&["tests/visual.spec.ts", "--retries", "2"]);
    let r = result(&first, "heading looks right");
    assert_eq!(r["status"], "failed", "first run must not pass: {r:#}");
    let msg = r["errorMessage"].as_str().unwrap();
    assert!(msg.contains("A snapshot doesn't exist at") && msg.contains("writing actual"), "{msg}");
    assert!(baseline.exists(), "baseline should have been written for review");
    // Same with a custom message in front of the error: still no retry against itself.
    let labelled = result(&first, "heading with a message");
    assert_eq!(labelled["status"], "failed", "{labelled:#}");
    assert!(labelled["errorMessage"].as_str().unwrap().starts_with("home heading"), "{labelled:#}");

    let second = env.test_json(&["tests/visual.spec.ts"]);
    assert_passed(&second, "heading looks right");

    // --update-snapshots still creates baselines without failing.
    std::fs::remove_file(&baseline).unwrap();
    let updated = env.test_json(&["tests/visual.spec.ts", "-u"]);
    assert_passed(&updated, "heading looks right");
    assert!(baseline.exists());
}

/// Review "smaller" items: the default reporter must show where a test failed, on which
/// locator, with expected and received values, and near matches must be relevant.
#[test]
fn test_default_reporter_names_location_locator_values_and_relevant_near_matches() {
    let base = start_server();
    let env = RunnerEnv::new("reporter");
    env.write(
        "tests/fail.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
const B = '{base}';
test('missing element', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await page.getByRole('button', {{ name: 'Save changes' }}).click({{ timeout: 400 }});
}});
test('wrong text', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await expect(page.locator('#h')).toHaveText('Wrong', {{ timeout: 400 }});
}});
test('wrong value', async ({{ page }}) => {{
  await page.goto(B + '/page');
  expect(await page.title()).toBe('Other');
}});
test('unrelated locator', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await page.getByText('Zebra crossing').click({{ timeout: 400 }});
}});
"#
        ),
    );

    let out = env.run(&["test", "tests/fail.spec.ts", "--workers", "1"]);
    assert!(!out.status.success());
    let text = RunnerEnv::text(&out);
    let spec = "tests/fail.spec.ts";

    // Missing element: failing line (not just the test's), the locator, relevant suggestions.
    assert!(text.contains(&format!("{spec}:5:")), "missing failing line 5:\n{text}");
    assert!(
        text.contains(r#"locator matched 0 elements: getByRole("button", { name: "Save changes" })"#),
        "{text}"
    );
    assert!(
        text.contains(r#"Near matches: [button] "Save draft", [button] "Save and close""#),
        "{text}"
    );
    // Wrong text / wrong value: expected and received.
    assert!(text.contains(&format!("{spec}:9:")), "{text}");
    assert!(text.contains(r##"Locator:  locator("#h")"##), "{text}");
    assert!(text.contains("Expected: Wrong") && text.contains("Received: Fixture"), "{text}");
    assert!(text.contains(&format!("{spec}:13:")), "{text}");
    assert!(text.contains(r#"Expected: "Other""#) && text.contains(r#"Received: "Fixture""#), "{text}");

    // Nothing on the page resembles "Zebra crossing": no filler suggestions.
    let report = env.test_json(&["tests/fail.spec.ts", "--workers", "1"]);
    let unrelated = result(&report, "unrelated locator");
    assert!(unrelated["nearMatches"].is_null(), "{unrelated:#}");
    assert!(
        unrelated["errorMessage"].as_str().unwrap().contains(r#"getByText("Zebra crossing")"#),
        "{unrelated:#}"
    );
    let missing = result(&report, "missing element");
    assert_eq!(missing["locator"], r#"getByRole("button", { name: "Save changes" })"#, "{missing:#}");
    assert!(missing["errorLocation"].as_str().unwrap().contains("fail.spec.ts:5:"), "{missing:#}");
}

/// Review "smaller" item: `export-test` wrote the typed password into the spec in clear.
#[test]
fn test_export_test_never_writes_secrets_and_the_spec_runs_from_env() {
    let base = start_server();
    let env = RunnerEnv::new("secrets");
    let json_ok = |args: &[&str]| {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = env.run(&full);
        let v: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}\n{}", RunnerEnv::text(&out)));
        assert_eq!(v["status"], "ok", "{args:?}: {v:#}");
        v
    };
    // A secret must not come back in the command's own response either (capsule element
    // values, near matches): that output lands in agent transcripts and CI logs.
    let secret_ok = |args: &[&str], secret: &str| {
        let v = json_ok(args);
        assert!(!v.to_string().contains(secret), "{args:?} echoed its secret: {v:#}");
        let human = RunnerEnv::text(&env.run(&["snap"]));
        assert!(!human.contains(secret), "snap shows the secret typed by {args:?}:\n{human}");
    };
    json_ok(&["open", &format!("{base}/login")]);
    json_ok(&["fill", "#user", "demo@example.test"]);
    secret_ok(&["fill", "#pw", "hunter2-S3cret!"], "hunter2-S3cret!");
    secret_ok(&["fill", "#shown", "visible-S3cret!"], "visible-S3cret!");
    secret_ok(&["type", "#otp", "246810"], "246810");
    // The page moves focus away while the card number is typed: the verdict must come from
    // the field that was targeted, not from whatever is focused afterwards.
    secret_ok(&["fill", "#card", "4111111111111111"], "4111111111111111");
    secret_ok(&["type", "#card", "4000056655665556"], "4000056655665556");
    secret_ok(&["fill", "#exp", "11-S3cret"], "11-S3cret");
    // No autocomplete hint at all: recognised by name, by CSS masking, by id.
    secret_ok(&["fill", "input[name=cvv]", "737-S3cret"], "737-S3cret");
    secret_ok(&["fill", "#masked", "masked-S3cret!"], "masked-S3cret!");
    secret_ok(&["fill", "#recovery-secret", "words-S3cret!"], "words-S3cret!");
    // Entered key by key (including Shift++ and Numpad keys).
    for digit in ["9", "8", "7", "6"] {
        json_ok(&["press", digit, "--target", "#pin"]);
    }
    json_ok(&["press", "Shift+A", "--target", "#pin"]);
    json_ok(&["press", "Shift++", "--target", "#pin"]);
    json_ok(&["press", "Numpad4", "--target", "#pin"]);
    // Revealed ("show password") before the first keystroke, with no name / id hint.
    json_ok(&["click", "#reveal"]);
    secret_ok(&["fill", "#f1", "revealed-S3cret!"], "revealed-S3cret!");
    secret_ok(&["fill", "input[name=newPassword]", "camel-S3cret!"], "camel-S3cret!");
    secret_ok(&["fill", "#f2", "multi-S3cret!"], "multi-S3cret!");
    json_ok(&["select", "#f3", "2031"]);
    // Ordinary controls keep their literal values: masking must not swallow everything.
    json_ok(&["select", "#f4", "teal"]);
    json_ok(&["press", "x", "--target", "#forgot-password"]);
    // An editable region is named by its content: that name must not echo a secret one.
    secret_ok(&["type", "#secret-note", "note-S3cret!"], "note-S3cret!");
    // Password fields inside an open shadow DOM: direct, revealed after load, revealed during
    // initial page load (`#s-early`), truly attribute-less anonymous `<input type="password">`
    // filled via its `@N` ref, dynamic shadow root mounted + revealed + filled inside a single
    // `do` batch, and a closed shadow-root custom element focused before `press` (#82).
    secret_ok(&["fill", "#spw", "shadow-S3cret!"], "shadow-S3cret!");
    json_ok(&["click", "#sreveal"]);
    secret_ok(&["fill", "#sf1", "srevealed-S3cret!"], "srevealed-S3cret!");
    secret_ok(&["fill", "#s-early", "searly-S3cret!"], "searly-S3cret!");
    let snap = json_ok(&["snap", "--full"]);
    let anon_ref = snap["data"]["payload"]["refs"]
        .as_array()
        .unwrap_or_else(|| panic!("missing refs in snap: {snap:#}"))
        .iter()
        .rfind(|el| el["role"] == "textbox" && el["name"] == "")
        .and_then(|el| el["ref_id"].as_u64())
        .map(|id| format!("@{id}"))
        .unwrap_or_else(|| panic!("missing anonymous shadow password ref in snap: {snap:#}"));
    secret_ok(&["fill", &anon_ref, "sanon-S3cret!"], "sanon-S3cret!");
    // Untargeted key while focus sits inside an open shadow root (`:focus` matches host + input).
    json_ok(&["press", "z"]);
    // Closed shadow-root custom element: fail-closed redaction on untargeted `press`.
    json_ok(&["click", "#closed-vault"]);
    json_ok(&["press", "q"]);
    // Batched steps go through a different recording path.
    json_ok(&[
        "do",
        "click #mount-dyn-shadow",
        "fill #dyn-spw dynshadow-S3cret!",
        "fill #pw batch-S3cret!",
        "fill #card 5555555555554444",
        "press 5 --target #pin",
        "click \"text=Sign in\"",
    ]);

    let spec_path = env.project_dir.join("tests/login.spec.ts");
    json_ok(&["export-test", spec_path.to_str().unwrap(), "--name", "login flow"]);
    let code = std::fs::read_to_string(&spec_path).unwrap();
    assert!(!code.contains("left out"), "a genuine action was dropped from the spec:\n{code}");

    for secret in [
        "hunter2-S3cret!",
        "visible-S3cret!",
        "batch-S3cret!",
        "246810",
        "4111111111111111",
        "4000056655665556",
        "5555555555554444",
        "11-S3cret",
        "737-S3cret",
        "masked-S3cret!",
        "words-S3cret!",
        "revealed-S3cret!",
        "camel-S3cret!",
        "multi-S3cret!",
        "shadow-S3cret!",
        "srevealed-S3cret!",
        "searly-S3cret!",
        "sanon-S3cret!",
        "dynshadow-S3cret!",
        "selectOption(\"2031\")",
        "Shift+A",
        "Shift++",
        "Numpad4",
        ".press(\"z\")",
        ".press(\"q\")",
    ] {
        assert!(!code.contains(secret), "secret {secret:?} leaked into the spec:\n{code}");
    }
    // The PIN digits were pressed one by one: no `.press("9")` etc., one secret entry instead.
    for digit in ["9", "8", "7", "6", "5"] {
        assert!(!code.contains(&format!(".press(\"{digit}\")")), "PIN digit {digit} leaked:\n{code}");
    }
    assert_eq!(code.matches("{ name: \"Digits\" }).pressSequentially(secret(").count(), 2, "{code}");
    assert!(code.contains(r#".fill("demo@example.test")"#), "{code}");
    assert!(code.contains(r#".selectOption("teal")"#), "a plain select lost its value:\n{code}");
    assert!(code.contains(r#".press("x")"#), "a key pressed on a link was treated as a secret:\n{code}");
    assert!(!code.contains("note-S3cret!"), "{code}");
    assert!(code.contains(r#"secret("PLAYRIGHT_SECRET")"#), "{code}");
    assert!(code.contains(r#"secret("PLAYRIGHT_SECRET_2")"#), "{code}");
    assert!(code.contains(r#"secret("PLAYRIGHT_SECRET_3")"#), "{code}");

    // The human rendering of the same export must not show them either.
    let human = RunnerEnv::text(&env.run(&["export-test"]));
    assert!(!human.contains("S3cret") && !human.contains("246810"), "{human}");

    // Without the variables the spec refuses to run and says why; with them it passes.
    let refused = env.test_json(&["tests/login.spec.ts"]);
    let r = result(&refused, "login flow");
    assert_eq!(r["status"], "failed", "{r:#}");
    assert!(r["errorMessage"].as_str().unwrap().contains("Set PLAYRIGHT_SECRET"), "{r:#}");

    let mut cmd = env.command(&["test", "tests/login.spec.ts", "--json"]);
    cmd.env("PLAYRIGHT_SECRET", "123456");
    for n in 2..=35 {
        cmd.env(format!("PLAYRIGHT_SECRET_{n}"), "123456");
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}\nExported spec:\n{code}", RunnerEnv::text(&out));

    // WebKit end-to-end parity (#82): pre-revealed shadow input, anonymous shadow input via `@N`
    // ref, and dynamic shadow mount must redact and replay cleanly on WebKit too.
    #[cfg(target_os = "macos")]
    {
        let wk_ok = |args: &[&str]| {
            let mut full = vec!["--session", "wk-sec", "--engine", "webkit", "--json"];
            full.extend_from_slice(args);
            let out = env.run(&full);
            let v: Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|e| panic!("wk {args:?}: {e}\n{}", RunnerEnv::text(&out)));
            assert_eq!(v["status"], "ok", "wk {args:?}: {v:#}");
            v
        };
        wk_ok(&["open", &format!("{base}/login")]);
        wk_ok(&["fill", "#user", "wk@example.test"]);
        let v1 = wk_ok(&["fill", "#s-early", "wkearly-S3cret!"]);
        assert!(!v1.to_string().contains("wkearly-S3cret!"), "{v1:#}");
        let wk_snap = wk_ok(&["snap", "--full"]);
        let wk_anon = wk_snap["data"]["payload"]["refs"]
            .as_array()
            .unwrap_or_else(|| panic!("missing refs in wk snap: {wk_snap:#}"))
            .iter()
            .rfind(|el| el["role"] == "textbox" && el["name"] == "")
            .and_then(|el| el["ref_id"].as_u64())
            .map(|id| format!("@{id}"))
            .unwrap();
        let v2 = wk_ok(&["fill", &wk_anon, "wkanon-S3cret!"]);
        assert!(!v2.to_string().contains("wkanon-S3cret!"), "{v2:#}");
        wk_ok(&["do", "click #mount-dyn-shadow", "fill #dyn-spw wkdyn-S3cret!", "click \"text=Sign in\""]);
        let wk_spec = env.project_dir.join("tests/wk-login.spec.ts");
        wk_ok(&["export-test", wk_spec.to_str().unwrap(), "--name", "wk login flow"]);
        let wk_code = std::fs::read_to_string(&wk_spec).unwrap();
        for leaked in ["wkearly-S3cret!", "wkanon-S3cret!", "wkdyn-S3cret!"] {
            assert!(!wk_code.contains(leaked), "WebKit leaked {leaked:?}:\n{wk_code}");
        }
        let mut wk_cmd = env.command(&["test", "tests/wk-login.spec.ts", "--engine", "webkit", "--json"]);
        wk_cmd.env("PLAYRIGHT_SECRET", "123456");
        for n in 2..=10 {
            wk_cmd.env(format!("PLAYRIGHT_SECRET_{n}"), "123456");
        }
        let wk_out = wk_cmd.output().unwrap();
        assert!(wk_out.status.success(), "{}\nWebKit spec:\n{wk_code}", RunnerEnv::text(&wk_out));
    }

    // Comma-separated CSS selectors across shadow hosts and deep descendant chains must match
    // Playwright parity without cross-branch false matches or exponential traversal.
    env.write(
        "tests/shadow-css.spec.ts",
        &format!(
            "import {{ test, expect }} from '@crewkit/playright';\ntest('comma and deep css parity', async ({{ page }}) => {{\n  await page.goto('{base}/login');\n  await expect(page.locator('#shadow-login, #nonexistent-host input')).toHaveCount(1);\n  await expect(page.locator('html body div.a main section div.b form div.c div.d span a.missing')).toHaveCount(0);\n}});\n"
        ),
    );
    let css_report = env.test_json(&["tests/shadow-css.spec.ts"]);
    assert_passed(&css_report, "comma and deep css parity");
}

/// Review of #82: a closed shadow root the page script never attached (declarative shadow
/// DOM), a closed root inside a same-origin frame and a revealed password field inside a frame
/// must all stay out of the exported spec, as must content-derived locators, Alt chords and
/// `Intl*` keys typed into secret fields.
#[test]
fn test_export_test_keeps_closed_hosts_frames_and_chords_out_of_the_spec() {
    let base = start_server();
    let env = RunnerEnv::new("secrets2");
    let run_engine = |engine: &str| {
        let session = format!("sec2-{engine}");
        let json_ok = |args: &[&str]| {
            let mut full = vec!["--session", &session, "--engine", engine, "--json"];
            full.extend_from_slice(args);
            let out = env.run(&full);
            let v: Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|e| panic!("{engine} {args:?}: {e}\n{}", RunnerEnv::text(&out)));
            assert_eq!(v["status"], "ok", "{engine} {args:?}: {v:#}");
            v
        };
        json_ok(&["open", &format!("{base}/secrets2")]);
        // (a) declarative closed shadow root, text typed into the host.
        json_ok(&["type", "#decl-host", "declpw-S3cret!"]);
        // S-82-2: declarative closed shadow root on a div[tabindex=0], typed and pressed.
        json_ok(&["type", "#decl-tabindex", "decltab-S3cret!"]);
        json_ok(&["click", "#decl-tabindex"]);
        json_ok(&["press", "w"]);
        // S-82-2: div[tabindex=0] host with script-attached closed root inside a same-origin frame.
        json_ok(&["click", "#focus-frame-div"]);
        json_ok(&["press", "y"]);
        // S-82-2 negative control / engine contrast: ordinary div[tabindex=0] with NO closed
        // shadow root stays literal on Chromium (CDP pierce) and fails closed on WebKit.
        json_ok(&["click", "#plain-tabindex"]);
        json_ok(&["press", "k"]);
        // (b) closed root inside a same-origin frame, then an untargeted key.
        json_ok(&["click", "#focus-frame-vault"]);
        json_ok(&["press", "q"]);
        // (c) password field revealed as text inside a frame, then an untargeted key.
        json_ok(&["click", "#focus-frame-pw"]);
        json_ok(&["press", "r"]);
        // S-82-1: auto-advancing closed-root <pin-pad> and open-root <otp-input> move focus
        // to #plain-box after 4 chars — before-type focus check must still redact both.
        json_ok(&["type", "#pin-pad", "4821"]);
        json_ok(&["type", "#otp-input", "9182"]);
        // S-82-3: extended name/id vocabulary, label text, and value-shape redaction;
        // negative control: #postal_code stays literal.
        let v_tok = json_ok(&["fill", "#api_token", "ghp_1234567890abcdefghij"]);
        assert!(!v_tok.to_string().contains("ghp_1234567890abcdefghij"), "{engine}: {v_tok:#}");
        let v_key = json_ok(&["fill", "#apiKey", "sk_live_51MowQVLkdIwHu7ix"]);
        assert!(!v_key.to_string().contains("sk_live_51MowQVLkdIwHu7ix"), "{engine}: {v_key:#}");
        let v_pin = json_ok(&["fill", "#pinCode", "1234"]);
        assert!(!v_pin.to_string().contains("\"1234\""), "{engine}: {v_pin:#}");
        let v_lbl = json_ok(&["fill", "#lbl-tok", "lbl-S3cret!"]);
        assert!(!v_lbl.to_string().contains("lbl-S3cret!"), "{engine}: {v_lbl:#}");
        json_ok(&["press", "x", "--target", "#plain-box"]);
        let v_val = json_ok(&["fill", "#plain-box", "sk_live_9999999999999999"]);
        assert!(!v_val.to_string().contains("sk_live_9999999999999999"), "{engine}: {v_val:#}");
        json_ok(&["fill", "#postal_code", "94107"]);
        json_ok(&["fill", "#code", "SAVE20"]);
        let v_vcode = json_ok(&["fill", "#vcode", "774199"]);
        assert!(!v_vcode.to_string().contains("774199"), "{engine}: {v_vcode:#}");

        let spec_toast = env.project_dir.join(format!("tests/closed-toast-{engine}.spec.ts"));
        json_ok(&["export-test", spec_toast.to_str().unwrap(), "--name", "toast flow"]);
        let toast_code = std::fs::read_to_string(&spec_toast).unwrap();
        // S-82-9: role=status toast containing a secret token must be omitted from export.
        assert!(!toast_code.contains("sk_live_51MowQVLkdIwHu7ix"), "{engine}: toast leaked:\n{toast_code}");

        json_ok(&["open", &format!("{base}/login")]);
        // A contenteditable named secret: its content must not become the locator.
        json_ok(&["type", "#secret-note", "note2-S3cret!"]);
        json_ok(&["press", "Enter", "--target", "#secret-note"]);
        // Alt chords, Left/Right modifiers, unknown modifiers, AltGr, and international keys
        // typed into a secret field (S-82-6, R-sec-3, R-sec-7).
        json_ok(&["press", "Alt+3", "--target", "#pin"]);
        json_ok(&["press", "Alt+KeyA", "--target", "#pin"]);
        json_ok(&["press", "ShiftLeft+a", "--target", "#pin"]);
        json_ok(&["press", "AltLeft+3", "--target", "#pin"]);
        json_ok(&["press", "Foo+3", "--target", "#pin"]);
        json_ok(&["press", "Control+Alt+2", "--target", "#pin"]);
        json_ok(&["press", "IntlBackslash", "--target", "#pin"]);
        json_ok(&["press", "ArrowLeft", "--target", "#pin"]);
        json_ok(&["press", "enter", "--target", "#pin"]);
        json_ok(&["press", "NumpadEnter", "--target", "#pin"]);

        let spec_path = env.project_dir.join(format!("tests/closed-{engine}.spec.ts"));
        json_ok(&["export-test", spec_path.to_str().unwrap(), "--name", "closed flow"]);
        let code = std::fs::read_to_string(&spec_path).unwrap();
        for leaked in [
            "declpw-S3cret!",
            "decltab-S3cret!",
            ".press(\"w\")",
            ".press(\"y\")",
            ".press(\"q\")",
            ".press(\"r\")",
            "4821",
            "9182",
            "ghp_1234567890abcdefghij",
            "sk_live_51MowQVLkdIwHu7ix",
            "\"1234\"",
            "lbl-S3cret!",
            "sk_live_9999999999999999",
            "774199",
            "note2-S3cret!",
            "Alt+3",
            "Alt+KeyA",
            "ShiftLeft+a",
            "AltLeft+3",
            "Foo+3",
            "Control+Alt+2",
            "IntlBackslash",
        ] {
            assert!(!code.contains(leaked), "{engine}: {leaked:?} leaked into the spec:\n{code}");
        }
        assert!(code.contains("\"94107\""), "{engine}: postal_code was over-redacted:\n{code}");
        assert!(code.contains("\"SAVE20\""), "{engine}: promo code was over-redacted:\n{code}");
        assert!(code.contains(r#".press("x")"#), "{engine}: a plain key lost its value:\n{code}");
        if engine == "chromium" {
            assert!(
                code.contains(r#".press("k")"#),
                "chromium: ordinary div[tabindex=0] should not be over-redacted:\n{code}"
            );
        } else {
            assert!(
                !code.contains(r#".press("k")"#),
                "webkit: div[tabindex=0] should fail closed:\n{code}"
            );
        }
        assert!(code.contains("ArrowLeft"), "{engine}: a navigation key in a secret field should stay:\n{code}");
        assert!(code.contains(r#".press("enter")"#), "{engine}: lower-case enter submit should stay:\n{code}");
        assert!(code.contains(r#".press("NumpadEnter")"#), "{engine}: NumpadEnter submit should stay:\n{code}");
    };
    run_engine("chromium");
    #[cfg(target_os = "macos")]
    run_engine("webkit");
}

/// The headed recorder injects its own script into the page. Assemble it the way `record`
/// does and feed it the same attack inputs: nothing typed into a credential field may be kept.
#[test]
fn test_headed_recorder_script_never_keeps_secret_values() {
    let body = include_str!("../src/recorder_init.js");
    assert!(body.contains("__PR_SECRET_FIELD_FN__"), "placeholder missing from the recorder script");
    let script = body.replace("__PR_SECRET_FIELD_FN__", playright_engine::dom_js::SECRET_FIELD_FN_JS);
    let probe = format!(
        "{script}\n;(() => {{\n  const setEl = (el, v) => {{ el.focus(); el.value = v; el.dispatchEvent(new Event('input', {{ bubbles: true }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); }};\n  const set = (sel, v) => setEl(document.querySelector(sel), v);\n  const sr = document.querySelector('#shadow-login').shadowRoot;\n  set('#user', 'demo@example.test');\n  document.querySelector('#f1').type = 'text';\n  set('#f1', 'revealed-S3cret!');\n  set('#pw', 'hunter2-S3cret!');\n  document.querySelector('#pw').type = 'text';\n  set('#pw', 'hunter2-S3cret!!');\n  setEl(sr.querySelector('#spw'), 'shadow-S3cret!');\n  sr.querySelector('#sf1').type = 'text';\n  setEl(sr.querySelector('#sf1'), 'srevealed-S3cret!');\n  setEl(sr.querySelector('.anon-wrap input'), 'sanon-S3cret!');\n  document.querySelector('#mount-dyn-shadow').click();\n  setEl(document.querySelector('#dyn-shadow-mount').shadowRoot.querySelector('#dyn-spw'), 'dyn-S3cret!');\n  set('input[name=cvv]', '737-S3cret');\n  set('input[name=newPassword]', 'camel-S3cret!');\n  set('#f2', 'multi-S3cret!');\n  set('#f3', '2031');\n  set('#f4', 'teal');\n  const note = document.querySelector('#secret-note');\n  note.innerHTML = '<button type=\"button\">child-S3cret!</button>';\n  note.querySelector('button').click();\n  return JSON.stringify(window.__prDrainRecEvents());\n}})()"
    );
    let base = start_server();
    let env = RunnerEnv::new("recorder");
    let run = |engine: &str| {
        let session = format!("rec-{engine}");
        let opened = env.run(&["--session", &session, "--engine", engine, "open", &format!("{base}/login")]);
        assert!(opened.status.success(), "{}", RunnerEnv::text(&opened));
        // Evaluated through `eval(...)` so both engines return the completion value.
        let wrapped = format!("(0, eval)({})", serde_json::to_string(&probe).unwrap());
        let out = env.run(&["--session", &session, "--json", "eval", &wrapped]);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}\n{}", RunnerEnv::text(&out)));
        let events = v["data"]["payload"].as_str().unwrap_or_else(|| panic!("{engine}: {v:#}")).to_string();
        assert!(!events.contains("S3cret"), "{engine}: the recorder kept a secret value: {events}");
        assert!(!events.contains("\"value\":\"2031\""), "{engine}: card expiry kept: {events}");
        assert!(events.contains("demo@example.test"), "{engine}: plain value lost: {events}");
        assert!(events.contains("\"value\":\"teal\""), "{engine}: plain select lost: {events}");
        assert!(events.matches("\"secret\":true").count() >= 7, "{engine}: {events}");
    };
    run("chromium");
    #[cfg(target_os = "macos")]
    run("webkit");
}

/// The real `playright record` command, end to end (its headless switch stands in for the
/// window): the spec it writes must hold the ordinary values and none of the credentials.
#[test]
fn test_record_command_writes_a_spec_without_secret_values() {
    use std::process::Stdio;
    let base = start_server();
    let env = RunnerEnv::new("record");
    let mut cmd = env.command(&[
        "record",
        &format!("{base}/login-typed"),
        "-o",
        "tests/recorded.spec.ts",
        "--name",
        "recorded login",
        "--headless-test",
    ]);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright record");
    let mut stdin = child.stdin.take().unwrap();
    // Wait for the page to report that it finished typing, then leave the recorder (which
    // drains every 200 ms) a few cycles to collect the events.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !TYPED_DONE.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the recorded page never finished typing");
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(1000));
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    // `record` must exit by itself once ENTER is read; a hang fails the test instead of CI.
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("`playright record` did not exit after ENTER");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    let code = std::fs::read_to_string(env.project_dir.join("tests/recorded.spec.ts")).unwrap();
    assert!(code.contains(r#".fill("demo@example.test")"#), "plain value lost:\n{code}");
    assert!(!code.contains("left out"), "a genuine action was dropped from the spec:\n{code}");
    assert!(code.contains(r#".selectOption("teal")"#), "plain select lost:\n{code}");
    assert!(!code.contains("S3cret"), "a secret reached the recorded spec:\n{code}");
    assert!(!code.contains(r#"selectOption("2031")"#), "card expiry reached the spec:\n{code}");
    assert!(code.matches("secret(\"PLAYRIGHT_SECRET").count() >= 4, "{code}");
    assert!(!RunnerEnv::text(&out).contains("S3cret"), "record printed a secret");
}

/// A credential typed before the session goes cold must not be written to the hibernation
/// file, also when the field was switched to plain text afterwards; ordinary drafts survive.
#[test]
fn test_hibernation_drops_secret_drafts_and_restores_plain_ones() {
    let base = start_server();
    let check = |engine: &str| {
        let env = RunnerEnv::new(&format!("hib-{engine}"));
        let run = |args: &[&str]| {
            let mut full = vec!["--session", "h", "--engine", engine];
            full.extend_from_slice(args);
            let mut cmd = env.command(&full);
            cmd.env("PLAYRIGHT_FREEZE_SECS", "1").env("PLAYRIGHT_HIBERNATE_SECS", "2");
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{engine} {args:?}: {}", RunnerEnv::text(&out));
            RunnerEnv::text(&out)
        };
        run(&["open", &format!("{base}/login")]);
        run(&["fill", "#f1", "hib-S3cret!"]);
        run(&["click", "#reveal"]);
        run(&["fill", "#user", "plain-draft-value"]);
        let dir = env.runtime_dir.join("hibernated");
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        let stored = loop {
            // Only the finished state file: the daemon writes a `.tmp` first, then renames it.
            let files: Vec<_> = std::fs::read_dir(&dir)
                .map(|d| d.flatten().filter(|f| f.path().extension().is_some_and(|e| e == "msgpack")).collect())
                .unwrap_or_default();
            if let Some(f) = files.first() {
                break std::fs::read(f.path()).unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "{engine}: session never hibernated");
            std::thread::sleep(Duration::from_millis(250));
        };
        let needle = |n: &str| stored.windows(n.len()).any(|w| w == n.as_bytes());
        assert!(needle("plain-draft-value"), "{engine}: the plain draft is not in the hibernation file");
        assert!(!needle("hib-S3cret!"), "{engine}: a secret draft was written to the hibernation file");
        // Waking the session restores the ordinary draft and leaves the credential empty.
        let user = run(&["eval", "document.querySelector('#user').value"]);
        assert!(user.contains("plain-draft-value"), "{engine}: {user}");
        let secret = run(&["eval", "'[' + document.querySelector('#f1').value + ']'"]);
        assert!(secret.contains("[]"), "{engine}: {secret}");
    };
    check("chromium");
    #[cfg(target_os = "macos")]
    check("webkit");
}

/// Config surface of the reviewed suite: `globalSetup` / `globalTeardown`, `outputDir`,
/// per-project `testMatch` / `testIgnore`, and project `dependencies`.
#[test]
fn test_global_setup_teardown_project_matching_and_dependencies() {
    let base = start_server();
    let env = RunnerEnv::new("config");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './e2e',
  globalSetup: './e2e/helpers/global.setup.ts',
  globalTeardown: './e2e/helpers/global.teardown.ts',
  outputDir: 'artifacts',
  workers: 1,
  use: { trace: 'on-first-retry', video: 'on-first-retry', screenshot: 'only-on-failure' },
  projects: [
    { name: 'app', dependencies: ['setup'], testIgnore: [/.*\.noauth\.spec\.ts/, /.*\.setup\.ts/] },
    { name: 'setup', testMatch: '**/*.setup.[jt]s' },
    { name: 'no-auth', testMatch: './e2e/**/*.noauth.@(spec|test).?(c|m)ts', use: { flavor: 'pistachio' } },
    { name: 'empty', testMatch: '**/*.nothing.ts' },
  ],
});
"#,
    );
    env.write(
        "e2e/helpers/global.setup.ts",
        r#"import fs from 'node:fs';
import path from 'node:path';
export default async function globalSetup() {
  fs.writeFileSync(path.join(process.cwd(), 'order.log'), 'global-setup\n');
  process.env.SEEDED_TOKEN = 'tok-from-global-setup';
  return async () => {
    fs.appendFileSync(path.join(process.cwd(), 'order.log'), 'returned-teardown\n');
  };
}
"#,
    );
    env.write(
        "e2e/helpers/global.teardown.ts",
        r#"import fs from 'node:fs';
import path from 'node:path';
export default async function globalTeardown() {
  fs.appendFileSync(path.join(process.cwd(), 'order.log'), 'global-teardown\n');
}
"#,
    );
    let log = "import fs from 'node:fs';\nimport path from 'node:path';\nconst log = (s: string) => fs.appendFileSync(path.join(process.cwd(), 'order.log'), s + '\\n');\n";
    env.write(
        "e2e/auth.setup.ts",
        &format!(
            "import {{ test as setup, expect }} from '@crewkit/playright';\n{log}\
             setup('authenticate', async ({{ page }}) => {{\n  log('setup-project');\n  \
             expect(process.env.SEEDED_TOKEN).toBe('tok-from-global-setup');\n  await page.goto('{base}/page');\n}});\n"
        ),
    );
    env.write(
        "e2e/dashboard.spec.ts",
        &format!(
            "import {{ test, expect }} from '@crewkit/playright';\n{log}\
             test('dashboard', async ({{ page }}, testInfo) => {{\n  log('app:' + testInfo.project.name);\n  \
             expect(process.env.SEEDED_TOKEN).toBe('tok-from-global-setup');\n  await page.goto('{base}/page');\n  \
             await expect(page.locator('#h')).toHaveText('Nope', {{ timeout: 300 }});\n}});\n"
        ),
    );
    env.write(
        "e2e/public.noauth.spec.ts",
        &format!(
            "import {{ test as base, expect }} from '@crewkit/playright';\n{log}\
             const test = base.extend<{{ flavor: string }}>({{ flavor: ['vanilla', {{ option: true }}] }});\n\
             test('public', async ({{ page, // the page under test, flavor comes from the project\n flavor }}, testInfo) => {{\n  log('noauth:' + testInfo.project.name + ':' + flavor);\n  \
             await page.goto('{base}/page');\n  await expect(page.locator('#h')).toHaveText('Fixture');\n}});\n"
        ),
    );

    let report = env.test_json(&[]);
    let order = std::fs::read_to_string(env.project_dir.join("order.log")).unwrap();
    assert_eq!(
        order.lines().collect::<Vec<_>>(),
        [
            "global-setup",
            "setup-project",
            "app:app",
            "noauth:no-auth:pistachio",
            "returned-teardown",
            "global-teardown"
        ],
        "{report:#}"
    );
    let tests = report["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 3, "each file must run in exactly one project: {report:#}");
    assert_eq!(result(&report, "authenticate")["projectName"], "setup");
    assert_eq!(result(&report, "public")["projectName"], "no-auth");
    let dashboard = result(&report, "dashboard");
    assert_eq!(dashboard["projectName"], "app");
    assert_eq!(dashboard["status"], "failed");
    // Failure artifacts land in the configured outputDir.
    let som = dashboard["failureSomPath"].as_str().unwrap();
    assert!(som.contains("/artifacts/") && PathBuf::from(som).exists(), "{som}");
    assert!(!env.project_dir.join("test-results").exists());

    // A project whose matcher selects nothing says so instead of silently not running.
    let out = env.run(&["test", "--project", "empty"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("project 'empty' matched no test files"), "{text}");

    // Running a single file (or --grep) still runs, whole, the project it depends on:
    // skipping the authentication setup would fail the test for an unrelated-looking reason.
    for args in [vec!["test", "e2e/dashboard.spec.ts"], vec!["test", "--grep", "dashboard"]] {
        std::fs::remove_file(env.project_dir.join("order.log")).unwrap();
        let out = env.run(&args);
        let order = std::fs::read_to_string(env.project_dir.join("order.log")).unwrap();
        let lines: Vec<&str> = order.lines().collect();
        assert!(
            lines.contains(&"setup-project") && lines.contains(&"app:app"),
            "{args:?} must run the setup project before the dashboard:\n{order}\n{}",
            RunnerEnv::text(&out)
        );
        assert!(!lines.iter().any(|l| l.starts_with("noauth:")), "{args:?} ran an unrelated test:\n{order}");
    }

    // A project name that does not exist is an error, not a silent run of something else.
    let out = env.run(&["test", "--project", "nope"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("project 'nope' not found") && text.contains("no-auth"), "{text}");

    // A failing dependency skips the projects that need it, and the run fails.
    env.write(
        "e2e/auth.setup.ts",
        "import { test as setup, expect } from '@crewkit/playright';\nsetup('authenticate', async () => {\n  expect(1).toBe(2);\n});\n",
    );
    let out = env.run(&["test", "--project", "app"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("Project 'app' skipped: its dependency 'setup' failed."), "{text}");
    // The skipped file is named, and nothing of it ran.
    assert!(text.contains("dashboard.spec.ts: project skipped"), "{text}");
    assert!(!text.contains("app:app") && !text.contains("PASS"), "dependent project must not have run:\n{text}");
    // The JSON report says so too: a reader of the report alone must see the files did not run.
    let out = env.run(&["test", "--project", "app", "--json"]);
    let report: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}\n{}", RunnerEnv::text(&out)));
    let skipped: Vec<&Value> = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["projectName"] == "app" && r["status"] == "skipped")
        .collect();
    assert!(!skipped.is_empty(), "{report:#}");
    assert!(skipped[0]["title"].as_str().unwrap().contains("dependency 'setup' failed"), "{report:#}");
    assert!(report["stats"]["skipped"].as_u64().unwrap() >= 1, "{report:#}");

    // A broken globalSetup stops the run before any test.
    env.write(
        "e2e/helpers/global.setup.ts",
        "export default async function globalSetup() {\n  throw new Error('seed failed');\n}\n",
    );
    let out = env.run(&["test"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("seed failed") && text.contains("globalSetup failed"), "{text}");
    assert!(!text.contains("PASS") && !text.contains("FAIL  "), "no test may run:\n{text}");
}

/// Runner guards: a setup that leaves stdout unterminated, a failing teardown, absolute and
/// escaped globs, and configurations that must be refused with a clear message.
#[test]
fn test_runner_survives_odd_setups_and_refuses_broken_configs() {
    let base = start_server();
    let env = RunnerEnv::new("guards");
    let spec = format!(
        "import {{ test, expect }} from '@crewkit/playright';\ntest('one', async ({{ page }}) => {{\n  await page.goto('{base}/page');\n  await expect(page.locator('#h')).toHaveText('Fixture');\n}});\n"
    );
    env.write("e2e/one.spec.ts", &spec);
    env.write("e2e/[draft].spec.ts", &spec.replace("'one'", "'draft'"));
    env.write("e2e/other.check.ts", &spec.replace("'one'", "'other'"));
    env.write("e2e/Xne.spec.ts", &spec.replace("'one'", "'upper'"));
    env.write("e2e/]a.spec.ts", &spec.replace("'one'", "'bracket'"));
    env.write(
        "e2e/setup.ts",
        "export default async function globalSetup() {\n  process.stdout.write('seeding without a newline');\n  process.env.SEED = 'done';\n}\n",
    );
    env.write(
        "e2e/teardown.ts",
        "export default async function globalTeardown() {\n  console.log('teardown-output-line');\n  throw new Error('cleanup failed');\n}\n",
    );
    let config = |match_expr: &str, extra: &str| {
        format!(
            "import {{ defineConfig }} from '@crewkit/playright';\nexport default defineConfig({{\n  testDir: './e2e',\n  workers: 1,\n  globalSetup: './e2e/setup.ts',\n  testMatch: {match_expr},\n{extra}}});\n"
        )
    };

    // An absolute glob (the temp dir is a symlinked path on macOS), plus an escaped bracket.
    env.write(
        "playright.config.ts",
        &config("[process.cwd() + '/e2e/one.spec.ts', '**/\\\\[draft\\\\].spec.ts', '**/*.[[:alpha:]]heck.ts', '**/[!a-z]ne.spec.ts', '**/[]b]a.spec.ts']", ""),
    );
    let started = Instant::now();
    let report = env.test_json(&[]);
    // The unterminated line from the setup must not hide its end marker (that used to hang
    // the run for ten minutes).
    assert!(started.elapsed() < Duration::from_secs(60), "run took {:?}", started.elapsed());
    // "upper" is only reachable through the negated class, "bracket" through `[]b]`.
    for title in ["one", "draft", "other", "upper", "bracket"] {
        assert_passed(&report, title);
    }
    assert_eq!(report["tests"].as_array().unwrap().len(), 5, "{report:#}");
    // What the setup printed without a newline is shown, with no stray blank line after it.
    let out = env.run(&["test"]);
    let text = RunnerEnv::text(&out);
    assert!(text.contains("seeding without a newline"), "{text}");
    assert!(!text.contains("seeding without a newline\n\n"), "{text}");

    // A failing globalTeardown fails the run, and what it printed is not lost.
    env.write(
        "playright.config.ts",
        &config("'**/one.spec.ts'", "  globalTeardown: './e2e/teardown.ts',\n"),
    );
    let out = env.run(&["test"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success(), "a failing globalTeardown must fail the run:\n{text}");
    assert!(text.contains("globalTeardown failed") && text.contains("teardown-output-line"), "{text}");

    // Two projects with one name, an unknown dependency, a cycle, an unbalanced glob.
    for (extra, expected) in [
        ("  projects: [{ name: 'a' }, { name: 'a' }],\n", "project names must be unique"),
        ("  projects: [{ name: 'a', dependencies: ['ghost'] }],\n", "unknown project 'ghost'"),
        (
            "  projects: [{ name: 'a', dependencies: ['b'] }, { name: 'b', dependencies: ['a'] }],\n",
            "dependency cycle",
        ),
    ] {
        env.write("playright.config.ts", &config("'**/one.spec.ts'", extra));
        let out = env.run(&["test"]);
        let text = RunnerEnv::text(&out);
        assert!(!out.status.success() && text.contains(expected), "expected {expected:?}:\n{text}");
    }
    env.write("playright.config.ts", &config("'**/*.{spec,test.ts'", ""));
    let out = env.run(&["test"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success() && text.contains("unbalanced"), "{text}");

    // A negated class never spans a path separator: `e2e[!x]one` is not `e2e/one`.
    env.write("playright.config.ts", &config("'**/e2e[!x]one.spec.ts'", ""));
    let out = env.run(&["test"]);
    let text = RunnerEnv::text(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.to_lowercase().contains("no test"), "the pattern must match no file:\n{text}");

    // `--reporter null` prints no report at all.
    env.write("playright.config.ts", &config("'**/one.spec.ts'", ""));
    let out = env.run(&["test", "--reporter", "null"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PASS"), "{}", RunnerEnv::text(&out));
}

/// Issue #17: a `json` / `junit` reporter with `outputFile` writes its report to that file
/// (relative to the config) and keeps stdout for the terminal reporter, as Playwright does.
/// Without `outputFile`, `PLAYWRIGHT_JSON_OUTPUT_NAME` / `PLAYWRIGHT_JUNIT_OUTPUT_NAME` name
/// the file (relative to the working directory).
#[test]
fn test_machine_reporters_write_to_their_output_file() {
    let env = RunnerEnv::new("outfile");
    env.write(
        "e2e/one.spec.ts",
        "import { test, expect } from '@crewkit/playright';\ntest('first case', async () => {\n  expect(1).toBe(1);\n});\n",
    );
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\nexport default defineConfig({\n  testDir: './e2e',\n  reporter: [['list'], ['json', { outputFile: 'reports/crash-results.json' }], ['junit', { outputFile: 'junit.xml' }]],\n});\n",
    );
    let out = env.run(&["test"]);
    let text = RunnerEnv::text(&out);
    assert!(out.status.success(), "{text}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("\"stats\"") && !stdout.contains("<testsuite"), "reports leaked to stdout:\n{stdout}");
    assert!(stdout.contains("first case"), "stdout must carry the terminal report:\n{text}");
    let raw = std::fs::read_to_string(env.project_dir.join("reports/crash-results.json"))
        .unwrap_or_else(|e| panic!("no JSON report file ({e}):\n{text}"));
    let report: Value = serde_json::from_str(&raw).unwrap();
    assert_passed(&report, "first case");
    let xml = std::fs::read_to_string(env.project_dir.join("junit.xml"))
        .unwrap_or_else(|e| panic!("no JUnit report file ({e}):\n{text}"));
    assert!(xml.contains("<testsuite tests=\"1\""), "{xml}");

    // The environment variable names the file when the reporter has no `outputFile`.
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\nexport default defineConfig({ testDir: './e2e', reporter: 'json' });\n",
    );
    let out = env.command(&["test"]).env("PLAYWRIGHT_JSON_OUTPUT_NAME", "from-env.json").output().unwrap();
    let text = RunnerEnv::text(&out);
    assert!(out.status.success(), "{text}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("\"stats\""), "{text}");
    let raw = std::fs::read_to_string(env.project_dir.join("from-env.json"))
        .unwrap_or_else(|e| panic!("no JSON report file from the env var ({e}):\n{text}"));
    assert_passed(&serde_json::from_str(&raw).unwrap(), "first case");

    // With neither, the report still goes to stdout.
    let report = env.test_json(&[]);
    assert_passed(&report, "first case");

    // `--json` asks for the report on stdout, whatever the environment says.
    std::fs::remove_file(env.project_dir.join("from-env.json")).unwrap();
    let out = env.command(&["test", "--json"]).env("PLAYWRIGHT_JSON_OUTPUT_NAME", "from-env.json").output().unwrap();
    let text = RunnerEnv::text(&out);
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("\"stats\""), "{text}");
    assert!(!env.project_dir.join("from-env.json").exists(), "{text}");
}

/// The engine-agnostic parts of the above must hold on WebKit too.
#[cfg(target_os = "macos")]
#[test]
fn test_webkit_reports_document_status_and_evaluates_on_locators() {
    let base = start_server();
    let env = RunnerEnv::new("webkit");
    env.write(
        "tests/wk.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
const B = '{base}';
test.use({{ engine: 'webkit' }});
test('webkit document status', async ({{ page }}) => {{
  expect((await page.goto(B + '/nope'))!.status()).toBe(404);
  const ok = await page.goto(B + '/redir');
  expect(ok!.status()).toBe(200);
  expect(ok!.url()).toBe(B + '/page');
}});
test('webkit locator evaluation and viewport', async ({{ page }}) => {{
  await page.goto(B + '/page');
  expect(await page.locator('.row').evaluateAll((els) => els.length)).toBe(3);
  // The function runs in the page's own world (it sees page globals), and only once.
  await page.evaluate(() => {{ (window as any).__appState = 'ready'; (window as any).__calls = 0; }});
  expect(await page.locator('#h').evaluate((el) => (window as any).__appState + ':' + el.id)).toBe('ready:h');
  await page.locator('#h').evaluate(() => {{ (window as any).__calls++; }});
  expect(await page.evaluate(() => (window as any).__calls)).toBe(1);
  await expect(page.locator('#name')).toHaveCSS('text-overflow', 'ellipsis');
  await expect(page.locator('#h')).toBeInViewport({{ ratio: 1 }});
  await expect(page.locator('#below')).not.toBeInViewport();
  await page.waitForLoadState('networkidle');
}});
test('webkit console listeners', async ({{ page }}) => {{
  await page.goto(B + '/page');
  const seen: string[] = [];
  const errors: string[] = [];
  page.on('console', (msg) => seen.push(msg.type() + ':' + msg.text()));
  page.on('pageerror', (err) => errors.push(err.message));
  await page.evaluate(() => {{ console.error('wk broken'); setTimeout(() => {{ throw new Error('wk uncaught'); }}, 50); }});
  expect(seen).toContain('error:wk broken');
  await expect.poll(() => errors.length, {{ timeout: 3000 }}).toBeGreaterThan(0);
}});
test('webkit colour scheme emulation', async ({{ page }}) => {{
  await page.goto(B + '/page');
  const bg = () => page.evaluate(() => getComputedStyle(document.body).backgroundColor);
  await page.emulateMedia({{ colorScheme: 'light' }});
  await expect.poll(bg).toBe('rgb(255, 255, 255)');
  await page.emulateMedia({{ colorScheme: 'dark' }});
  await expect.poll(bg).toBe('rgb(0, 0, 0)');
  await page.emulateMedia({{ reducedMotion: 'reduce' }});
  await expect(page.locator('#name')).toHaveCSS('color', 'rgb(1, 2, 3)');
  expect(await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches)).toBe(true);
  await page.emulateMedia({{ forcedColors: 'active' }});
  await expect(page.locator('#below')).toHaveCSS('color', 'rgb(7, 8, 9)');
  expect(await page.evaluate(() => matchMedia('(forced-colors: active)').matches)).toBe(true);
  await page.emulateMedia({{ contrast: 'more' }});
  await expect(page.locator('#h')).toHaveCSS('color', 'rgb(4, 5, 6)');
  expect(await page.evaluate(() => matchMedia('(prefers-contrast: more)').matches)).toBe(true);
  await page.emulateMedia({{ media: 'print' }});
  await expect(page.locator('#name')).toHaveCSS('color', 'rgb(9, 9, 9)');
  expect(await page.evaluate(() => matchMedia('print').matches)).toBe(true);
  // `null` resets each dimension back to the system default.
  await page.emulateMedia({{ media: null, colorScheme: null, reducedMotion: 'no-preference', forcedColors: 'none', contrast: 'no-preference' }});
  expect(['rgb(255, 255, 255)', 'rgb(0, 0, 0)']).toContain(await bg());
  await expect(page.locator('#name')).not.toHaveCSS('color', 'rgb(9, 9, 9)');
  await expect(page.locator('#name')).not.toHaveCSS('color', 'rgb(1, 2, 3)');
  await expect(page.locator('#below')).not.toHaveCSS('color', 'rgb(7, 8, 9)');
  await expect(page.locator('#h')).not.toHaveCSS('color', 'rgb(4, 5, 6)');
  await page.emulateMedia({{ reducedMotion: null, forcedColors: null, contrast: null }});
}});
"#
        ),
    );
    let report = env.test_json(&["tests/wk.spec.ts", "--workers", "1"]);
    for title in [
        "webkit document status",
        "webkit locator evaluation and viewport",
        "webkit console listeners",
        "webkit colour scheme emulation",
    ] {
        assert_passed(&report, title);
    }
}

/// Issue #72: a test stuck in a synchronous infinite loop (`while (true) {}`) blocks the JS event
/// loop so its in-process timer never fires. The runner's watchdog must kill the wedged worker,
/// report the test as timed out, and respawn a fresh worker for the remaining tests.
#[test]
fn test_sync_loop_hits_test_timeout_and_respawns_worker() {
    let base = start_server();
    let env = RunnerEnv::new("syncloop");
    env.write(
        "tests/sync_loop.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';
const B = '{base}';

test('before sync loop passes', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await expect(page.locator('#h')).toHaveText('Fixture');
}});

test('stuck in a synchronous infinite loop', async ({{ page }}) => {{
  test.setTimeout(800);
  await page.goto(B + '/page');
  for (;;) {{}}
}});

test('after sync loop runs in respawned worker', async ({{ page }}) => {{
  await page.goto(B + '/page');
  await expect(page.locator('#h')).toHaveText('Fixture');
}});
"#
        ),
    );
    let started = Instant::now();
    let report = env.test_json(&["tests/sync_loop.spec.ts", "--workers", "1"]);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(20), "sync-loop run took {elapsed:?}:\n{report:#}");
    assert_passed(&report, "before sync loop passes");
    let stuck = result(&report, "stuck in a synchronous infinite loop");
    assert_eq!(stuck["status"], "failed", "{stuck:#}");
    assert_eq!(
        stuck["errorMessage"],
        "Test timeout of 800ms exceeded.",
        "{stuck:#}"
    );
    assert_passed(&report, "after sync loop runs in respawned worker");
    assert_eq!(report["stats"]["passed"], 2, "{report:#}");
    assert_eq!(report["stats"]["failed"], 1, "{report:#}");
}
