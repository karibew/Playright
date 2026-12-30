//! Cross-platform WebKit smoke test (macOS WKWebView & Linux Playwright WPE WebKit).
//! Runs whenever `PLAYRIGHT_TEST_PROJECTS` enables `webkit` (default on macOS; explicit opt-in on Linux).

use crate::common::{respond, start_http_server, RunnerEnv};

const SMOKE_HTML: &str = r#"<!doctype html>
<html>
<head><title>WebKit Smoke</title></head>
<body>
  <h1 id="heading">Hello WebKit</h1>
  <input id="name" type="text" placeholder="Your name" />
  <button id="greet" onclick="document.getElementById('out').textContent = 'Hi ' + document.getElementById('name').value">Greet</button>
  <div id="out">waiting</div>
</body>
</html>"#;

const SMOKE_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('webkit smoke: navigation, interaction, eval, screenshot, and route fulfill', async ({ page }) => {
  await page.route('**/api/status', async (route) => {
    await route.fulfill({
      status: 200,
      contentType: 'application/json',
      body: JSON.stringify({ engine: 'webkit', ok: true }),
    });
  });

  await page.goto('/');
  await expect(page).toHaveTitle('WebKit Smoke');
  await expect(page.locator('#heading')).toBeVisible();

  await page.locator('#name').fill('PlayRight');
  await page.locator('#greet').click();
  await expect(page.locator('#out')).toHaveText('Hi PlayRight');

  const api = await page.evaluate(async () => {
    const res = await fetch('/api/status');
    return res.json();
  });
  expect(api).toEqual({ engine: 'webkit', ok: true });

  const shot = await page.screenshot();
  expect(shot.length).toBeGreaterThan(100);
  // PNG magic header: 89 50 4E 47
  expect(shot[0]).toBe(0x89);
  expect(shot[1]).toBe(0x50);
  expect(shot[2]).toBe(0x4e);
  expect(shot[3]).toBe(0x47);
});
"#;

#[test]
fn test_webkit_core_smoke() {
    if !crate::common::engines().contains(&"webkit") {
        return;
    }
    let base = start_http_server(|socket, req| match req.path.as_str() {
        "/" => respond(socket, "200 OK", "text/html; charset=utf-8", SMOKE_HTML),
        "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
        _ => respond(socket, "404 Not Found", "text/plain", "not found"),
    });
    let env = RunnerEnv::with_shared_single_engine("pr-wksmk", "smoke", "webkit", Some(&base));
    env.write("tests/webkit-smoke.spec.ts", SMOKE_SPEC);
    let report = env.test_json(&["tests/webkit-smoke.spec.ts"]);
    let tests = report["tests"].as_array().expect("tests array");
    assert_eq!(tests.len(), 1, "expected 1 test result in {report:#}");
    assert_eq!(
        tests[0]["status"], "passed",
        "webkit smoke failed: {report:#}"
    );
}
