//! `keyboard.press` sends the key codes Chromium acts on (issue #21): `Shift+F10` and the
//! `ContextMenu` key open the page's context menu (`contextmenu` event), as in Playwright.
//!
//! Chromium only, and not on macOS: Blink ignores Shift+F10 there
//! (`WebFrameWidgetImpl::HandleKeyEvent`), so Playwright fires no `contextmenu` for it either.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{respond, start_http_server, RunnerEnv};

const PAGE: &str = r#"<!doctype html><input type="checkbox" id="c"><pre id="log"></pre>
<script>
  const log = [];
  const w = (s) => { log.push(s); document.getElementById("log").textContent = log.join(","); };
  document.addEventListener("keydown", (e) => w("keydown:" + e.key + (e.shiftKey ? "+shift" : "")), true);
  document.addEventListener("contextmenu", (e) => { w("contextmenu"); e.preventDefault(); }, true);
</script>"#;

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.raw_path.as_str() {
            "/" => ("200 OK", "text/html; charset=utf-8", PAGE),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_single_engine_parallel("pr-v037kb", name, "chromium", Some(base))
}

const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

const readLog = async (page: any) => ((await page.locator('#log').textContent()) ?? '').split(',');

// The reproduction of issue #21. Playwright also logs a `keydown:Shift` first: `press` does not
// send the modifier keys of a chord as their own events yet, a separate parity gap.
test('Shift+F10 and the ContextMenu key fire contextmenu', async ({ page }) => {
  await page.goto('/');
  await page.locator('#c').focus();
  await page.keyboard.press('Shift+F10');
  await page.keyboard.press('ContextMenu');
  expect(await readLog(page)).toEqual(['keydown:F10+shift', 'contextmenu', 'keydown:ContextMenu', 'contextmenu']);
});

test('locator.press opens the context menu too', async ({ page }) => {
  await page.goto('/');
  await page.locator('#c').press('Shift+F10');
  expect((await readLog(page)).filter((e) => e === 'contextmenu')).toHaveLength(1);
});

// Only the exact chords open the menu, as with a real keyboard.
test('F10 alone and Control+ContextMenu do not', async ({ page }) => {
  await page.goto('/');
  await page.locator('#c').focus();
  await page.keyboard.press('F10');
  await page.keyboard.press('Control+ContextMenu');
  expect(await readLog(page)).toEqual(['keydown:F10', 'keydown:ContextMenu']);
});
"#;

#[test]
fn test_v037_keyboard_context_menu() {
    let base = start_server();
    let env = new_env("ctxmenu", &base);
    env.write("tests/contextmenu.spec.ts", SPEC);
    let report = env.test_json(&["tests/contextmenu.spec.ts"]);
    let tests = report["tests"].as_array().expect("tests array");
    for title in [
        "Shift+F10 and the ContextMenu key fire contextmenu",
        "locator.press opens the context menu too",
        "F10 alone and Control+ContextMenu do not",
    ] {
        let r = tests
            .iter()
            .find(|t| t["title"] == title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(tests.len(), 3, "unexpected test count in {report:#}");
}
