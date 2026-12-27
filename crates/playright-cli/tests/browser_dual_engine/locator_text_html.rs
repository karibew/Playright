//! Acceptance tests for `locator.allTextContents()`, `locator.allInnerTexts()`, and
//! `locator.innerHTML()` (issue #30) across Chromium and WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_passed_on_all_engines, respond, start_http_server,
    RunnerEnv,
};

const PAGE: &str = r##"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Locator Text & HTML</title></head>
<body>
  <ul id="items">
    <li class="item">Alpha <span style="display:none">hidden</span></li>
    <li class="item" style="text-transform:uppercase">beta</li>
    <li class="item"></li>
  </ul>

  <div id="rich"><span class="a">Hello</span> <b>world</b></div>
  <div id="empty"></div>
  <div id="hidden-rich" style="display:none"><em>secret</em></div>

  <svg id="icon"><title>vec</title></svg>

  <div class="dup"><span>one</span></div>
  <div class="dup"><span>two</span></div>

  <div id="stage"></div>
  <button id="btn-appear">Appear</button>

  <iframe id="child" src="/frame"></iframe>

  <script>
    document.getElementById('btn-appear').addEventListener('click', () => {
      setTimeout(() => {
        const el = document.createElement('div');
        el.id = 'delayed-html';
        el.innerHTML = '<i>arrived</i>';
        document.getElementById('stage').appendChild(el);
      }, 100);
    });
  </script>
</body>
</html>"##;

const FRAME_PAGE: &str = r##"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Child Frame</title></head>
<body>
  <p class="f-item">Frame 1<span style="display:none"> hid</span></p>
  <p class="f-item">Frame 2</p>
  <div id="f-rich"><strong>inside</strong></div>
</body>
</html>"##;

fn start_server() -> String {
    start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/" => respond(socket, "200 OK", html, PAGE),
            "/frame" => respond(socket, "200 OK", html, FRAME_PAGE),
            "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_engines("pr-loc30", name, Some(base)).with_max_hot_tabs("4")
}

const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

async function expectRejects(promise: Promise<unknown>, pattern?: RegExp): Promise<void> {
  let caught: unknown = undefined;
  try {
    await promise;
  } catch (err) {
    caught = err;
  }
  if (!caught) {
    throw new Error(`expected promise to reject${pattern ? ` matching ${pattern}` : ''}, but it resolved`);
  }
  if (pattern) {
    const msg = caught instanceof Error ? caught.message : String(caught);
    if (!pattern.test(msg)) {
      throw new Error(`expected rejection message matching ${pattern}, got: ${msg}`);
    }
  }
}

test('allTextContents returns textContent of all matches without waiting or strict mode', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#items li.item').allTextContents()).toEqual([
    'Alpha hidden',
    'beta',
    '',
  ]);

  // No matches -> returns [] immediately without waiting.
  const t0 = Date.now();
  expect(await page.locator('.does-not-exist').allTextContents()).toEqual([]);
  expect(Date.now() - t0).toBeLessThan(2000);

  // Works inside frames and with filtered locators.
  expect(await page.frameLocator('#child').locator('.f-item').allTextContents()).toEqual([
    'Frame 1 hid',
    'Frame 2',
  ]);
  expect(await page.locator('#items li.item').filter({ hasText: 'Alpha' }).allTextContents()).toEqual([
    'Alpha hidden',
  ]);
});

test('allInnerTexts returns rendered innerText of all matches without waiting or strict mode', async ({ page }) => {
  await page.goto('/');

  // WebKit can include a trailing newline on the first list item. Preserve native innerText.
  const first = await page.evaluate(() => document.querySelector<HTMLElement>('#items li.item')!.innerText);
  expect(first.trim()).toBe('Alpha');
  expect(await page.locator('#items li.item').allInnerTexts()).toEqual([
    first,
    'BETA',
    '',
  ]);

  // No matches -> returns [] immediately without waiting.
  const t0 = Date.now();
  expect(await page.locator('.does-not-exist').allInnerTexts()).toEqual([]);
  expect(Date.now() - t0).toBeLessThan(2000);

  // Non-HTMLElement (SVG) falls back to empty string rather than null/undefined.
  expect(await page.locator('#icon').allInnerTexts()).toEqual(['']);

  // The same native line-break behavior applies inside frames.
  const frameFirst = await page.evaluate(() =>
    document.querySelector<HTMLIFrameElement>('#child')!.contentDocument!.querySelector<HTMLElement>('.f-item')!.innerText
  );
  expect(frameFirst.trim()).toBe('Frame 1');
  expect(await page.frameLocator('#child').locator('.f-item').allInnerTexts()).toEqual([
    frameFirst,
    'Frame 2',
  ]);
});

test('innerHTML returns markup, waits for attachment, and enforces strict mode and timeout', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#rich').innerHTML()).toBe('<span class="a">Hello</span> <b>world</b>');
  expect(await page.locator('#empty').innerHTML()).toBe('');
  // Hidden but attached element resolves immediately (waits for attachment, not visibility).
  expect(await page.locator('#hidden-rich').innerHTML()).toBe('<em>secret</em>');

  // Works inside frames.
  expect(await page.frameLocator('#child').locator('#f-rich').innerHTML()).toBe('<strong>inside</strong>');

  // Waits for delayed attachment.
  await page.locator('#btn-appear').click();
  expect(await page.locator('#delayed-html').innerHTML({ timeout: 2000 })).toBe('<i>arrived</i>');

  // Missing element rejects after timeout.
  await expectRejects(page.locator('#never-exists').innerHTML({ timeout: 150 }));

  // Multiple matches reject with strict mode violation.
  await expectRejects(
    page.locator('.dup').innerHTML({ timeout: 150 }),
    /strict mode violation/i
  );
});
"#;

#[test]
fn test_locator_text_and_html_methods() {
    let base = start_server();
    let env = new_env("text-html", &base);
    env.write("tests/locator-text-html.spec.ts", SPEC);
    let report = env.test_json(&["tests/locator-text-html.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "allTextContents returns textContent of all matches without waiting or strict mode",
            "allInnerTexts returns rendered innerText of all matches without waiting or strict mode",
            "innerHTML returns markup, waits for attachment, and enforces strict mode and timeout",
        ],
    );
}
