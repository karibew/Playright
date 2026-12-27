//! A navigation the page starts itself (issue #4): `location.replace` / `location.assign` once a
//! fetch resolves, during `page.goto` or after a `click`. The action must return once the new
//! page is ready, not when its timeout (15 s navigation, 5 s action) runs out, whatever the
//! `settleMode`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact, respond, start_http_server, RunnerEnv,
};

const PLAIN_PAGE: &str = "<!doctype html><title>plain</title><h1>Plain</h1>";
const JS_REDIRECT_PAGE: &str = r#"<!doctype html><title>redirecting</title><h1>Redirecting</h1>
<script>fetch("/api").then(() => location.replace("/plain"))</script>"#;
const CLICK_REDIRECT_PAGE: &str = r#"<!doctype html><title>click</title><button id="go">Go</button>
<script>go.onclick = () => fetch("/api").then(() => location.assign("/plain"))</script>"#;
const CLICK_RELOAD_PAGE: &str = r#"<!doctype html><title>reload</title><button id="out">Sign out</button>
<script>out.onclick = () => fetch("/api", { method: "POST" }).then(() => location.reload())</script>"#;

fn start_server() -> String {
    start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/api" => respond(socket, "200 OK", "application/json", "{}"),
            "/plain" => respond(socket, "200 OK", html, PLAIN_PAGE),
            "/js-redirect" => respond(socket, "200 OK", html, JS_REDIRECT_PAGE),
            "/click-redirect" => respond(socket, "200 OK", html, CLICK_REDIRECT_PAGE),
            "/click-reload" => respond(socket, "200 OK", html, CLICK_RELOAD_PAGE),
            _ => respond(socket, "200 OK", html, "<!doctype html><title>404</title>"),
        }
    })
}

fn new_env(name: &str) -> RunnerEnv {
    RunnerEnv::with_engines("pr-scriptnav", name, None).with_max_hot_tabs("4")
}

/// Each action must return well before its timeout (navigation 15 s, action 5 s): the page is
/// ready in milliseconds, so 2 s leaves plenty of headroom on a loaded CI host.
const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

async function timed(action: () => Promise<unknown>): Promise<number> {
  const start = Date.now();
  await action();
  return Date.now() - start;
}

for (const settleMode of ['smart', 'load'] as const) {
  test.describe(settleMode, () => {
    test.use({ settleMode });

    test(`${settleMode} goto a page that redirects with location.replace after a fetch`, async ({ page }) => {
      const ms = await timed(() => page.goto(B + '/js-redirect'));
      await expect(page).toHaveURL(/\/plain$/);
      expect(ms).toBeLessThan(3000);
    });

    test(`${settleMode} click a button that redirects with location.assign after a fetch`, async ({ page }) => {
      await page.goto(B + '/click-redirect');
      const ms = await timed(() => page.getByRole('button', { name: 'Go' }).click());
      await expect(page).toHaveURL(/\/plain$/);
      await expect(page.locator('h1')).toHaveText('Plain');
      expect(ms).toBeLessThan(3000);
    });

    test(`${settleMode} click a button that posts then reloads`, async ({ page }) => {
      await page.goto(B + '/click-reload');
      await page.evaluate(() => { (window as any).beforeReload = true; });
      const ms = await timed(() => page.getByRole('button', { name: 'Sign out' }).click());
      await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
      expect(await page.evaluate(() => (window as any).beforeReload ?? null)).toBeNull();
      expect(ms).toBeLessThan(3000);
    });
  });
}
"#;

#[test]
fn test_script_started_navigation_does_not_wait_out_the_timeout() {
    let base = start_server();
    let env = new_env("redirect");
    env.write("tests/redirect.spec.ts", &SPEC.replace("__BASE__", &base));
    let report = env.test_json(&[]);
    let titles: Vec<String> = ["smart", "load"]
        .iter()
        .flat_map(|m| {
            [
                format!("{m} goto a page that redirects with location.replace after a fetch"),
                format!("{m} click a button that redirects with location.assign after a fetch"),
                format!("{m} click a button that posts then reloads"),
            ]
        })
        .collect();
    let title_refs: Vec<&str> = titles.iter().map(String::as_str).collect();
    assert_passed_on_all_engines_exact(&report, &title_refs);
}
