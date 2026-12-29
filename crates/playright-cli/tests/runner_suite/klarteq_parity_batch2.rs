//! End-to-end parity regressions for Klarteq Batch 2 (points #21–#40 + strict unsupported-option rule).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::common::{playright_bin, RunnerEnv};

fn spawn_batch2_server() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let resp = if path.starts_with("/slow-api") {
                            thread::sleep(std::time::Duration::from_millis(300));
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"slow\":true}"
                        } else if path.starts_with("/api") {
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                        } else if path.starts_with("/redir-h0") {
                            "HTTP/1.1 302 Found\r\nLocation: /redir-h1\r\nSet-Cookie: h0=1; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        } else if path.starts_with("/redir-h1") {
                            "HTTP/1.1 302 Found\r\nLocation: /redir-h2\r\nSet-Cookie: h1=2; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        } else if path.starts_with("/redir-h2") {
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nSet-Cookie: h2=3; Path=/\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone"
                        } else if path.starts_with("/redir") {
                            "HTTP/1.1 302 Found\r\nLocation: /api\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        } else if path.starts_with("/500") {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnon"
                        } else if path.starts_with("/favicon.ico") {
                            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                        } else if path.starts_with("/dl-nfd") {
                            // UTF-8 percent-encoded NFD "cafe\u{0301}.txt" (e + COMBINING ACUTE ACCENT = %CC%81).
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"cafe.txt\"; filename*=UTF-8''cafe%CC%81.txt\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 67\r\nConnection: close\r\n\r\n<!doctype html><title>T</title><h1>Salut</h1><label>Nom<input></label>"
                        };
                        let _ = stream.write_all(resp.as_bytes());
                    });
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
fn klarteq_parity_full_68_kit_passes_under_bun_and_node() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq-b2", "kit68");
    let (port, stop) = spawn_batch2_server();
    let work = &env.project_dir;
    let kit_src = repo_root().join("bench/parity-kit");
    let port_str = port.to_string();

    for name in [
        "gaps.spec.ts",
        "param.spec.ts",
        "silent.spec.ts",
        "context.spec.ts",
        "scope.spec.ts",
        "playwright.config.ts",
    ] {
        let mut body = std::fs::read_to_string(kit_src.join(name))
            .unwrap()
            .replace("39978", &port_str);
        if name == "playwright.config.ts" {
            body = body.replace("workers: 1,", "workers: 4, fullyParallel: true,");
        }
        std::fs::write(work.join(name), body).unwrap();
    }

    // 1. All 68 tests under Bun (default when available) + verify Playwright JSON schema.
    let json_bun = work.join("out-bun-68.json");
    let out_bun = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("JSON_OUT", &json_bun)
        .args([
            "test",
            "--workers=4",
            "gaps.spec.ts",
            "param.spec.ts",
            "silent.spec.ts",
            "context.spec.ts",
            "scope.spec.ts",
        ])
        .output()
        .expect("run 68-test kit under bun");
    let bun_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_bun.stdout),
        String::from_utf8_lossy(&out_bun.stderr)
    );
    assert!(out_bun.status.success(), "68-test kit failed under Bun:\n{bun_text}");
    assert!(json_bun.is_file(), "JSON output file missing");
    let parsed_bun: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_bun).unwrap()).unwrap();
    assert!(parsed_bun.get("config").is_some(), "missing config key");
    assert!(parsed_bun.get("errors").is_some(), "missing errors key");
    assert!(parsed_bun.get("stats").is_some(), "missing stats key");
    let bun_suites = parsed_bun["suites"].as_array().expect("missing suites array");
    assert_eq!(bun_suites.len(), 5, "expected 5 file suites in JSON report");
    let bun_spec_count: usize = bun_suites
        .iter()
        .map(|s| s["specs"].as_array().map(|a| a.len()).unwrap_or(0))
        .sum();
    assert_eq!(bun_spec_count, 68, "expected 68 specs in Playwright JSON report");
    assert_eq!(parsed_bun["stats"]["expected"].as_u64(), Some(68), "{parsed_bun}");
    assert_eq!(parsed_bun["stats"]["unexpected"].as_u64(), Some(0), "{parsed_bun}");
    assert!(
        !work.join(".playright").exists(),
        "unexpected .playright/ directory created at project root"
    );

    // 2. All 68 tests under Node (`PLAYRIGHT_JS_RUNTIME=node`).
    let json_node = work.join("out-node-68.json");
    let out_node = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("PLAYRIGHT_JS_RUNTIME", "node")
        .env("JSON_OUT", &json_node)
        .args([
            "test",
            "--workers=4",
            "gaps.spec.ts",
            "param.spec.ts",
            "silent.spec.ts",
            "context.spec.ts",
            "scope.spec.ts",
        ])
        .output()
        .expect("run 68-test kit under node");
    let node_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_node.stdout),
        String::from_utf8_lossy(&out_node.stderr)
    );
    assert!(out_node.status.success(), "68-test kit failed under Node:\n{node_text}");
    let parsed_node: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_node).unwrap()).unwrap();
    assert_eq!(parsed_node["stats"]["expected"].as_u64(), Some(68), "{parsed_node}");
    assert_eq!(parsed_node["stats"]["unexpected"].as_u64(), Some(0), "{parsed_node}");
    assert!(
        !work.join(".playright").exists(),
        "unexpected .playright/ directory created at project root after Node run"
    );

    stop.store(true, Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
#[test]
fn klarteq_parity_full_68_kit_passes_on_webkit() {
    // The unmodified parity kit enforces `actionTimeout: 2000` on every `page.goto`.
    // Hold the exclusive guard and pre-warm `playright-webkit` + WebKit XPC services once so
    // cold helper startup and sibling test threads do not push test #1 past 2000ms on 3-vCPU CI.
    let _exclusive = crate::common::exclusive_test_guard();
    let env = RunnerEnv::with_shared_daemon("pr-klarteq-b2", "kit68-webkit");
    let _ = env.json_ok(&[
        "--engine",
        "webkit",
        "--session",
        "kit68-warm",
        "open",
        "about:blank",
    ]);
    let _ = env.run(&["sessions", "close", "kit68-warm"]);
    let (port, stop) = spawn_batch2_server();
    let work = &env.project_dir;
    let kit_src = repo_root().join("bench/parity-kit");
    let port_str = port.to_string();

    for name in [
        "gaps.spec.ts",
        "param.spec.ts",
        "silent.spec.ts",
        "context.spec.ts",
        "scope.spec.ts",
        "playwright.config.ts",
    ] {
        let mut body = std::fs::read_to_string(kit_src.join(name))
            .unwrap()
            .replace("39978", &port_str);
        if name == "playwright.config.ts" {
            // Cap at 2 workers on WebKit so 3-vCPU macOS CI runners (running with
            // --test-threads=2) do not starve initial newContext+goto past the
            // parity kit's 2000ms actionTimeout.
            body = body.replace("workers: 1,", "workers: 2, fullyParallel: true,");
        }
        std::fs::write(work.join(name), body).unwrap();
    }

    // Run the entire unmodified 68-test parity kit on WebKit (`--browser webkit` overrides
    // `channel: "chrome"` in `bench/parity-kit/playwright.config.ts`).
    let json_wk = work.join("out-webkit-68.json");
    let out_wk = env
        .command(&[
            "test",
            "--browser",
            "webkit",
            "--workers=2",
            "gaps.spec.ts",
            "param.spec.ts",
            "silent.spec.ts",
            "context.spec.ts",
            "scope.spec.ts",
        ])
        .env("JSON_OUT", &json_wk)
        .output()
        .expect("run 68-test kit under webkit");
    let wk_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_wk.stdout),
        String::from_utf8_lossy(&out_wk.stderr)
    );
    assert!(out_wk.status.success(), "68-test kit failed under WebKit:\n{wk_text}");
    let parsed_wk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_wk).unwrap()).unwrap();
    assert_eq!(parsed_wk["stats"]["expected"].as_u64(), Some(68), "{parsed_wk}");
    assert_eq!(parsed_wk["stats"]["unexpected"].as_u64(), Some(0), "{parsed_wk}");

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn klarteq_batch2_strict_options_expect_configure_failure_messages_and_doctor() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq-b2", "opts-msgs");
    let (port, stop) = spawn_batch2_server();
    let work = &env.project_dir;
    let base_url = format!("http://127.0.0.1:{port}");

    std::fs::write(
        work.join("playwright.config.ts"),
        format!(
            "import {{ defineConfig }} from '@playwright/test';\n\
             export default defineConfig({{\n\
               testDir: '.',\n\
               workers: 1,\n\
               use: {{ baseURL: '{base_url}', screenshot: 'off' }},\n\
             }});\n"
        ),
    )
    .unwrap();

    std::fs::write(
        work.join("batch2-extra.spec.ts"),
        r#"import { test, expect } from '@playwright/test';

test('strict unsupported-option rejection never ignores unknown options silently', async ({ browser, context, page }) => {
  await expect(browser.newContext({ unsupportedContextOpt: 1 } as any)).rejects.toThrow(/unsupportedContextOpt/);
  await expect(browser.newContext({ testIdAttribute: 'data-qa' } as any)).rejects.toThrow(/testIdAttribute/);
  await expect(context.clearCookies({ bogusFilter: 'x' } as any)).rejects.toThrow(/bogusFilter/);
  await expect(page.route('**/api', () => {}, { bogusRouteOpt: 1 } as any)).rejects.toThrow(/bogusRouteOpt/);
  expect(() => page.locator('div').filter({ bogusFilterOpt: true } as any)).toThrow(/bogusFilterOpt/);
  await page.setContent('<button>Go</button>');
  await expect(page.locator('button').click({ bogusClickOpt: true } as any)).rejects.toThrow(/bogusClickOpt/);
  await expect(page.locator('button').waitFor({ state: 'visible', bogusWaitOpt: true } as any)).rejects.toThrow(/bogusWaitOpt/);
  await expect(page.screenshot({ bogusShotOpt: true } as any)).rejects.toThrow(/bogusShotOpt/);
  await expect(expect(page.locator('button')).toBeVisible({ bogusAssertOpt: true } as any)).rejects.toThrow(/bogusAssertOpt/);
  await expect(expect(page).toHaveURL('/', { bogusUrlOpt: true } as any)).rejects.toThrow(/bogusUrlOpt/);
  expect(() => expect.configure({ bogusConfigureOpt: 1 } as any)).toThrow(/bogusConfigureOpt/);
});

test('review regressions: padding-box position, allHeaders isolation & no cookie fabrication, explicit favicon, string eval, ignoreCase toHaveURL', async ({ context, page }) => {
  // 1. click({ position }) uses padding box (offsets account for CSS borders).
  await page.setContent(`<div id="b" style="width:200px;height:100px;border:10px solid #000" onclick="window.p=[event.offsetX,event.offsetY]">x</div>`);
  await page.locator('#b').click({ position: { x: 11, y: 12 } });
  expect(await page.evaluate('window.p')).toEqual([11, 12]);

  // 2. String expression with object literal preserves key order, NaN, and Invalid Date.
  const strEval = await page.evaluate<any>('({ b: 1, a: 2, n: NaN, d: new Date(NaN) })');
  expect(Object.keys(strEval)).toEqual(['b', 'a', 'n', 'd']);
  expect(Number.isNaN(strEval.n)).toBe(true);
  expect(strEval.d instanceof Date && Number.isNaN(strEval.d.getTime())).toBe(true);

  // 3. Method shorthand in locator.evaluate works without syntax error.
  const helper = { tag(el: Element) { return el.tagName; } };
  expect(await page.locator('#b').evaluate(helper.tag)).toBe('DIV');

  // 4. toHaveURL({ ignoreCase: true }) works.
  await page.goto('/api');
  await expect(page).toHaveURL('/API', { ignoreCase: true });

  // 5. Repeated requests to the same URL keep distinct headers and credentials:'omit' does NOT fabricate cookies.
  await context.addCookies([{ name: 'sess', value: 'secret', url: page.url() }]);
  const reqs: any[] = [];
  page.on('request', (r) => {
    if (r.url().includes('/api')) reqs.push(r);
  });
  await page.goto('/');
  await page.evaluate(async () => {
    await fetch('/api', { headers: { 'x-id': '1' }, credentials: 'omit' });
    await fetch('/api', { headers: { 'x-id': '2' }, credentials: 'include' });
  });
  await expect.poll(() => reqs.length, { timeout: 3000 }).toBeGreaterThanOrEqual(2);
  const h1 = await reqs[0].allHeaders();
  const h2 = await reqs[1].allHeaders();
  expect(h1['x-id']).toBe('1');
  expect(h2['x-id']).toBe('2');
  expect(h1.cookie).toBeUndefined();
  expect(h2.cookie).toContain('sess=secret');
  expect(await reqs[1].headerValues('cookie')).toEqual([h2.cookie]);

  // 6. Explicit fetch('/favicon.ico') is still reported by page.on('request') while data: stays silent.
  const favReqs: string[] = [];
  page.on('request', (r) => favReqs.push(r.url()));
  await page.evaluate(async () => {
    await fetch('/favicon.ico');
  });
  await expect.poll(() => favReqs.some((u) => u.endsWith('/favicon.ico')), { timeout: 3000 }).toBe(true);
});

test('expect.configure supports message, timeout, and soft mode', async ({ page }) => {
  await page.setContent('<p id="p">hello</p>');
  const configured = expect.configure({ timeout: 250, message: 'cfg-prefix' });
  let err: Error | null = null;
  try {
    await configured(page.locator('#p')).toHaveText('nope');
  } catch (e) {
    err = e as Error;
  }
  expect(err).not.toBeNull();
  expect(err!.message).toContain('cfg-prefix');
  expect(err!.stack ?? '').toContain('cfg-prefix');

  // Verify custom message on sync expect also appears in message and stack (#37).
  let syncErr: Error | null = null;
  try {
    expect(1, 'custom-sync-label').toBe(2);
  } catch (e) {
    syncErr = e as Error;
  }
  expect(syncErr).not.toBeNull();
  expect(syncErr!.message).toContain('custom-sync-label');
  expect(syncErr!.stack ?? '').toContain('custom-sync-label');
});

test('#37 failure messages include locator, page URL, timeout, and Call log on disabled click', async ({ page }) => {
  await page.goto('/');
  await page.setContent('<div id="hid" style="display:none">x</div><button id="dis" disabled>Dis</button>');

  let visErr: Error | null = null;
  try {
    await expect(page.locator('#hid')).toBeVisible({ timeout: 250 });
  } catch (e) {
    visErr = e as Error;
  }
  expect(visErr).not.toBeNull();
  expect(visErr!.message).toContain('Locator:');
  expect(visErr!.message).toContain('#hid');
  expect(visErr!.message).toContain('Timeout:');

  let disErr: Error | null = null;
  try {
    await page.locator('#dis').click({ timeout: 250 });
  } catch (e) {
    disErr = e as Error;
  }
  expect(disErr).not.toBeNull();
  expect(disErr!.message).toContain('locator.click:');
  expect(disErr!.message).toContain('Call log:');
  expect(disErr!.message).toContain("waiting for locator('#dis')");
});

test('#35 locator.evaluate preserves special JS values and object key order', async ({ page }) => {
  await page.setContent('<div id="t" data-x="1">hi</div>');
  const res = await page.locator('#t').evaluate((el) => ({
    z: 1,
    a: 2,
    d: new Date(0),
    n: NaN,
    tag: el.tagName,
  }));
  expect(Object.keys(res)).toEqual(['z', 'a', 'd', 'n', 'tag']);
  expect(res.d instanceof Date).toBe(true);
  expect(Number.isNaN(res.n)).toBe(true);
  expect(res.tag).toBe('DIV');
});

test('#40 repeated context churn cleans up without error', async ({ browser }) => {
  for (let i = 0; i < 8; i++) {
    const c = await browser.newContext({ colorScheme: i % 2 === 0 ? 'dark' : 'light' });
    const p = await c.newPage();
    await p.goto('/');
    expect(await p.title()).toBe('T');
    await c.close();
  }
});
"#,
    )
    .unwrap();

    let out = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .args(["test", "--workers=1", "batch2-extra.spec.ts"])
        .output()
        .expect("run batch2-extra.spec.ts");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "batch2-extra.spec.ts failed:\n{text}");

    // #39: `playright doctor` must NEVER print `(HEALTHY)` when retention reports errors.
    let doc_rt = work.join("doctor-rt");
    let receipts_dir = doc_rt.join("retention-v1");
    std::fs::create_dir_all(&receipts_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&doc_rt, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&receipts_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Corrupt JSON receipt triggers report.errors > 0.
    std::fs::write(receipts_dir.join("corrupt.json"), "{not-json").unwrap();
    let doc_out = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &doc_rt)
        .args(["doctor"])
        .output()
        .expect("run playright doctor");
    let doc_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&doc_out.stdout),
        String::from_utf8_lossy(&doc_out.stderr)
    );
    assert!(
        !doc_text.contains("PlayRight Doctor (HEALTHY)\n"),
        "doctor must not claim HEALTHY when retention has errors:\n{doc_text}"
    );
    assert!(
        doc_text.contains("disk-retention") && doc_text.contains("HEALTHY WITH WARNINGS"),
        "expected disk-retention warning banner in doctor output:\n{doc_text}"
    );

    stop.store(true, Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
#[test]
fn klarteq_batch2_webkit_four_parity_fixes_and_dpr() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq-b2", "webkit36");
    let (port, stop) = spawn_batch2_server();
    let work = &env.project_dir;
    let base_url = format!("http://127.0.0.1:{port}");

    std::fs::write(
        work.join("playwright.config.ts"),
        format!(
            "import {{ defineConfig }} from '@playwright/test';\n\
             export default defineConfig({{\n\
               testDir: '.',\n\
               workers: 1,\n\
               use: {{ baseURL: '{base_url}', browserName: 'webkit', screenshot: 'off' }},\n\
             }});\n"
        ),
    )
    .unwrap();

    std::fs::write(
        work.join("webkit-b2.spec.ts"),
        r#"import { test, expect } from '@playwright/test';

test('#36.1 waitForResponse resolves after 302 redirect on WebKit', async ({ page, browserName }) => {
  expect(browserName).toBe('webkit');
  await page.goto('/');
  const [resp] = await Promise.all([
    page.waitForResponse('**/api', { timeout: 5000 }),
    page.evaluate(() => fetch('/redir').then((r) => r.status)),
  ]);
  expect(resp.status()).toBe(200);
  expect(resp.url()).toContain('/api');
});

test('#36.2 ControlOrMeta+a selects all text in input on WebKit', async ({ page }) => {
  await page.setContent('<input id="i" value="old-value">');
  const inp = page.locator('#i');
  await inp.click();
  await page.keyboard.press('ControlOrMeta+a');
  await page.keyboard.type('fresh');
  await expect(inp).toHaveValue('fresh');
});

test('#36.3 downloaded NFD filename is normalized to NFC on WebKit', async ({ page }) => {
  await page.goto('/');
  const [dl] = await Promise.all([
    page.waitForEvent('download', { timeout: 5000 }),
    page.evaluate(() => {
      const a = document.createElement('a');
      a.href = '/dl-nfd';
      a.download = 'cafe\u0301.txt';
      document.body.append(a);
      a.click();
    }),
  ]);
  const name = dl.suggestedFilename();
  expect(name).toBe(name.normalize('NFC'));
  expect(name).toBe('caf\u00e9.txt');
});

test('#36.4 requestfailed reports net::ERR_BLOCKED_BY_CLIENT on WebKit', async ({ page }) => {
  await page.route('**/api', (r) => r.abort('blockedbyclient'));
  let errText = '';
  page.on('requestfailed', (req) => {
    if (req.url().includes('/api')) {
      errText = req.failure()?.errorText ?? '';
    }
  });
  await page.goto('/');
  await page.evaluate(() => fetch('/api').catch(() => 'aborted'));
  await expect.poll(() => errText, { timeout: 3000 }).toBe('net::ERR_BLOCKED_BY_CLIENT');
});

test('#26 deviceScaleFactor on WebKit newContext + atomic clearCookies filter', async ({ browser }) => {
  const c = await browser.newContext({ deviceScaleFactor: 2 });
  await c.addCookies([
    { name: 'keep', value: '1', url: 'http://127.0.0.1:1/' },
    { name: 'drop', value: '2', url: 'http://127.0.0.1:1/' },
  ]);
  await c.clearCookies({ name: 'drop' });
  const remaining = (await c.cookies()).map((x) => x.name);
  expect(remaining).toEqual(['keep']);
  const p = await c.newPage();
  await p.goto('/');
  const dpr = await p.evaluate(() => window.devicePixelRatio);
  await p.setViewportSize({ width: 640, height: 480 });
  await c.close();
  expect(dpr).toBe(2);
});
"#,
    )
    .unwrap();

    let out = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .args(["test", "--browser", "webkit", "--workers=1", "webkit-b2.spec.ts"])
        .output()
        .expect("run webkit-b2.spec.ts");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "webkit-b2.spec.ts failed:\n{text}");

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn klarteq_point30_all_headers_cookie_50x_warm_daemon_bun_and_node() {
    let env = RunnerEnv::with_shared_daemon("pr-klarteq-p30", "cookie50x");
    let (port, stop) = spawn_batch2_server();
    let work = &env.project_dir;
    let base_url = format!("http://127.0.0.1:{port}");

    std::fs::write(
        work.join("playwright.config.ts"),
        format!(
            "import {{ defineConfig }} from '@playwright/test';\n\
             export default defineConfig({{\n\
               testDir: '.',\n\
               fullyParallel: true,\n\
               workers: 4,\n\
               use: {{ baseURL: '{base_url}', screenshot: 'off' }},\n\
             }});\n"
        ),
    )
    .unwrap();

    // 50 concurrent tests on the SAME warm daemon (10x under Node to cover Node IPC cleanly),
    // matching `scope.spec.ts` "request headers carry the cookie" plus response allHeaders /
    // headersArray / headerValue / headerValues and non-extra-info (route.fulfill) fast path.
    std::fs::write(
        work.join("point30-50x.spec.ts"),
        format!(
            r#"import {{ test, expect }} from '@playwright/test';
const u = '{base_url}';
const count = Number(process.env.POINT30_COUNT ?? '50');
const fill = (c: any) => c.addCookies([
  {{ name: 'a', value: '1', url: u }},
  {{ name: 'b', value: '2', url: u }},
  {{ name: 'p', value: '3', domain: '127.0.0.1', path: '/api' }},
  {{ name: 'o', value: '4', domain: 'example.com', path: '/' }},
]);

for (let i = 1; i <= count; i++) {{
  test(`request headers carry the cookie #${{i}}`, async ({{ context }}) => {{
    await fill(context);
    const p = await context.newPage();
    const [r, resp] = await Promise.all([p.waitForRequest(u + '/'), p.goto(u)]);
    const hdrs = await r.allHeaders();
    expect(hdrs.cookie).toBe('a=1; b=2');
    expect(await r.headerValue('cookie')).toBe('a=1; b=2');
    expect(await r.headerValues('cookie')).toEqual(['a=1; b=2']);
    expect((await r.headersArray()).some((h) => h.name.toLowerCase() === 'cookie' && h.value === 'a=1; b=2')).toBe(true);
    expect(resp).not.toBeNull();
    const resHdrs = await resp!.allHeaders();
    expect(resHdrs['content-type']).toContain('text/html');
    expect(await resp!.headerValue('content-type')).toContain('text/html');
    expect((await resp!.headerValues('content-type')).length).toBeGreaterThanOrEqual(1);
    expect((await resp!.headersArray()).some((h) => h.name.toLowerCase() === 'content-type')).toBe(true);
  }});
}}

test('route.fulfill and credentials:omit never stall allHeaders and never fabricate cookies', async ({{ context, page }}) => {{
  await fill(context);
  await page.route('**/mocked', (route) => route.fulfill({{ status: 200, headers: {{ 'x-mock': 'yes' }}, body: 'ok' }}));
  await page.goto(u);

  const t0 = Date.now();
  const [mockReq, mockRes] = await Promise.all([
    page.waitForRequest('**/mocked'),
    page.waitForResponse('**/mocked'),
    page.evaluate(() => fetch('/mocked').then((r) => r.text())),
  ]);
  const mockReqHdrs = await mockReq.allHeaders();
  const mockResHdrs = await mockRes.allHeaders();
  expect(Date.now() - t0).toBeLessThan(3000);
  expect(mockReqHdrs).toBeTruthy();
  expect(mockResHdrs['x-mock']).toBe('yes');

  const [omitReq] = await Promise.all([
    page.waitForRequest('**/api'),
    page.evaluate(() => fetch('/api', {{ credentials: 'omit' }}).then((r) => r.text())),
  ]);
  expect((await omitReq.allHeaders()).cookie).toBeUndefined();

  // Calling goto().request().allHeaders() without waitForRequest/on('request') also works.
  const docResp = await page.goto(u);
  expect(docResp).not.toBeNull();
  expect((await docResp!.request().allHeaders()).cookie).toBe('a=1; b=2');
  expect((await docResp!.allHeaders())['content-type']).toContain('text/html');

  // Fragment URL (`#hash`) on a real navigation still matches CDP telemetry without stalling.
  const tHash = Date.now();
  const hashResp = await page.goto(u + '/api#section');
  expect(hashResp).not.toBeNull();
  expect((await hashResp!.allHeaders())['content-type']).toContain('application/json');
  expect((await hashResp!.request().allHeaders()).cookie).toContain('a=1');
  expect(Date.now() - tHash).toBeLessThan(2000);

  // Security & parity: waitForRequest(u)+goto(u) -> clearCookies() -> goto(u) / reload() must NEVER leak Nav 1's cookie!
  await Promise.all([page.waitForRequest(u + '/'), page.goto(u)]);
  await context.clearCookies();
  const nav2Resp = await page.goto(u);
  expect((await nav2Resp!.request().allHeaders()).cookie).toBeUndefined();
  const reloadResp = await page.reload();
  expect((await reloadResp!.request().allHeaders()).cookie).toBeUndefined();

  // route.request().allHeaders() inside page.route() must NOT stall 500ms.
  let routeHdrMs = -1;
  await page.route('**/route-fast', async (route) => {{
    const t0 = Date.now();
    await route.request().allHeaders();
    routeHdrMs = Date.now() - t0;
    await route.fulfill({{ status: 200, body: 'fast' }});
  }});
  await page.evaluate(() => fetch('/route-fast').then((r) => r.text()));
  expect(routeHdrMs).toBeGreaterThanOrEqual(0);
  expect(routeHdrMs).toBeLessThan(250);

  // Slow (300ms) server: request.allHeaders() returns cookie immediately once requestWillBeSentExtraInfo arrives.
  await fill(context);
  const slowFetch = page.evaluate(() => fetch('/slow-api').then((r) => r.text()));
  const slowReq = await page.waitForRequest('**/slow-api');
  const tSlow = Date.now();
  const slowHdrs = await slowReq.allHeaders();
  expect(Date.now() - tSlow).toBeLessThan(250);
  expect(slowHdrs.cookie).toBe('a=1; b=2');
  await slowFetch;

  // B1: 2-hop HTTP redirect (302 -> 302 -> 200) keeps cookies & set-cookie on destination without stalling.
  const redirResp = await page.goto(u + '/redir-h0');
  expect(redirResp).not.toBeNull();
  const redirReqHdrs = await redirResp!.request().allHeaders();
  const redirResHdrs = await redirResp!.allHeaders();
  expect(redirReqHdrs.cookie).toContain('h0=1');
  expect(redirReqHdrs.cookie).toContain('h1=2');
  expect(redirResHdrs['set-cookie']).toContain('h2=3');

  // B2: route.fulfill({{ status: 302 }}) (`redirectHasExtraInfo: false`) keeps destination cookie & response headers.
  await page.route('**/fulfill-302', (route) =>
    route.fulfill({{ status: 302, headers: {{ location: u + '/api' }} }})
  );
  const fulfillRedirResp = await page.goto(u + '/fulfill-302');
  expect(fulfillRedirResp).not.toBeNull();
  expect((await fulfillRedirResp!.request().allHeaders()).cookie).toContain('a=1');
  expect((await fulfillRedirResp!.allHeaders())['content-type']).toContain('application/json');

  // S1a: route.abort('aborted') settles headers immediately so repeated calls do not stall 500ms each.
  await page.goto(u);
  await page.route('**/abort-route', (route) => route.abort('aborted'));
  const [abortedRouteReq] = await Promise.all([
    page.waitForRequest('**/abort-route'),
    page.evaluate(() => fetch('/abort-route').catch(() => {{}})),
  ]);
  const tAbortRoute = Date.now();
  await abortedRouteReq.allHeaders();
  await abortedRouteReq.headerValue('user-agent');
  await abortedRouteReq.headersArray();
  expect(Date.now() - tAbortRoute).toBeLessThan(350);

  // S1b: AbortController.abort() settles headers immediately without 500ms-per-call stall.
  const [abortedCtrlReq] = await Promise.all([
    page.waitForRequest('**/slow-api?abort=1'),
    page.evaluate(() => {{
      const c = new AbortController();
      const p = fetch('/slow-api?abort=1', {{ signal: c.signal }}).catch(() => {{}});
      c.abort();
      return p;
    }}),
  ]);
  const tAbortCtrl = Date.now();
  await abortedCtrlReq.allHeaders();
  await abortedCtrlReq.headerValue('cookie');
  await abortedCtrlReq.headersArray();
  expect(Date.now() - tAbortCtrl).toBeLessThan(350);

  // Pass-through page.route(..., r => r.continue()) keeps browser-attached cookie on goto().request().allHeaders().
  await page.route('**/passthrough-doc', (route) => route.continue());
  const passResp = await page.goto(u + '/passthrough-doc');
  expect(passResp).not.toBeNull();
  const passReqHdrs = await passResp!.request().allHeaders();
  expect(passReqHdrs.cookie).toContain('a=1');
  expect(passReqHdrs.cookie).toContain('b=2');
  expect(await passResp!.request().headerValue('cookie')).toContain('a=1');
}});
"#
        ),
    )
    .unwrap();

    // 1. Run 50x under Bun on the warm shared daemon with 4 concurrent workers.
    let out_bun = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("POINT30_COUNT", "50")
        .args(["test", "--workers=4", "point30-50x.spec.ts"])
        .output()
        .expect("run point30-50x under bun");
    let bun_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_bun.stdout),
        String::from_utf8_lossy(&out_bun.stderr)
    );
    assert!(out_bun.status.success(), "point30-50x failed under Bun:\n{bun_text}");

    // 2. Run 10x under Node on the SAME warm shared daemon with 4 concurrent workers.
    let out_node = Command::new(playright_bin())
        .current_dir(work)
        .env("PLAYRIGHT_RUNTIME_DIR", &env.runtime_dir)
        .env("PLAYRIGHT_TEST_PKG_DIR", sdk_dir())
        .env("PLAYRIGHT_JS_RUNTIME", "node")
        .env("POINT30_COUNT", "10")
        .args(["test", "--workers=4", "point30-50x.spec.ts"])
        .output()
        .expect("run point30-50x under node");
    let node_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_node.stdout),
        String::from_utf8_lossy(&out_node.stderr)
    );
    assert!(out_node.status.success(), "point30-50x failed under Node:\n{node_text}");

    stop.store(true, Ordering::Relaxed);
}
