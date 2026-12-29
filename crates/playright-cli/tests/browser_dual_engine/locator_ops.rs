//! Issue #31: `locator.blur()`, `locator.tap()`, `locator.selectText()`, and `locator.highlight()`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_passed_on_all_engines, respond, start_http_server,
    RunnerEnv,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/ops" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>locator ops</title></head>
<body>
  <input id="name-input" type="text" value="Hello PlayRight" />
  <textarea id="bio">Line one and two</textarea>
  <p id="para">Selectable paragraph text</p>
  <div class="item">Item A</div>
  <div class="item">Item B</div>
  <button id="tap-btn" style="width:120px;height:48px;">Tap Me</button>
  <div id="log"></div>
  <script>
    window.__events = [];
    const input = document.getElementById('name-input');
    input.addEventListener('focus', () => window.__events.push('input:focus'));
    input.addEventListener('blur', () => window.__events.push('input:blur'));

    const btn = document.getElementById('tap-btn');
    btn.addEventListener('touchstart', (e) => {
      window.__events.push('touchstart:' + (e.shiftKey ? 'shift' : 'plain'));
    });
    btn.addEventListener('touchend', () => window.__events.push('touchend'));
    btn.addEventListener('click', () => window.__events.push('click'));
  </script>
</body>
</html>"#,
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-loc-ops", name, Some(base))
}

#[test]
fn locator_blur_tap_select_text_and_highlight() {
    let base = start_server();
    let env = new_env("all", &base);

    env.write(
        "tests/locator-ops.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('locator.blur removes focus and fires blur event', async ({ page }) => {
  await page.goto('/ops');
  const input = page.locator('#name-input');
  await input.focus();
  await expect(input).toBeFocused();

  await input.blur();
  await expect(input).not.toBeFocused();

  const events = await page.evaluate(() => (window as any).__events as string[]);
  expect(events).toContain('input:focus');
  expect(events).toContain('input:blur');
});

test('locator.selectText selects text in paragraph, input, and textarea', async ({ page }) => {
  await page.goto('/ops');

  await page.locator('#para').selectText();
  const paraSel = await page.evaluate(() => window.getSelection()?.toString() ?? '');
  expect(paraSel).toBe('Selectable paragraph text');

  await page.locator('#name-input').selectText();
  const inputSel = await page.evaluate(() => {
    const el = document.getElementById('name-input') as HTMLInputElement;
    return { start: el.selectionStart, end: el.selectionEnd, len: el.value.length };
  });
  expect(inputSel.start).toBe(0);
  expect(inputSel.end).toBe(inputSel.len);

  await page.locator('#bio').selectText();
  const bioSel = await page.evaluate(() => {
    const el = document.getElementById('bio') as HTMLTextAreaElement;
    return { start: el.selectionStart, end: el.selectionEnd, len: el.value.length };
  });
  expect(bioSel.start).toBe(0);
  expect(bioSel.end).toBe(bioSel.len);
});

test('locator.highlight renders non-intrusive overlay and replaces previous highlight', async ({ page }) => {
  await page.goto('/ops');

  // Multiple matches are all highlighted without strict-mode failure.
  await page.locator('.item').highlight();
  const first = await page.evaluate(() => {
    const host = document.querySelector('x-pr-highlight[data-playright-highlight]');
    return {
      exists: !!host,
      count: host?.getAttribute('data-playright-highlight-count'),
      ariaHidden: host?.getAttribute('aria-hidden'),
      shadowOpen: !!(host as any)?.shadowRoot,
    };
  });
  expect(first.exists).toBe(true);
  expect(first.count).toBe('2');
  expect(first.ariaHidden).toBe('true');
  expect(first.shadowOpen).toBe(false);

  // Highlighting a different locator replaces the overlay.
  await page.locator('#para').highlight();
  const second = await page.evaluate(() => {
    const hosts = document.querySelectorAll('x-pr-highlight[data-playright-highlight]');
    return {
      hostCount: hosts.length,
      highlightedCount: hosts[0]?.getAttribute('data-playright-highlight-count'),
    };
  });
  expect(second.hostCount).toBe(1);
  expect(second.highlightedCount).toBe('1');

  // Highlighting 0 matches clears any existing overlay without throwing.
  await page.locator('#does-not-exist').highlight();
  const cleared = await page.evaluate(
    () => document.querySelectorAll('x-pr-highlight[data-playright-highlight]').length
  );
  expect(cleared).toBe(0);
});

test('locator.tap rejects without hasTouch and dispatches touch events with hasTouch on Chromium', async ({ page, browser, browserName }) => {
  await page.goto('/ops');

  // Default context has hasTouch: false -> tap() must reject immediately with Playwright's message.
  let tapErr = '';
  try {
    await page.locator('#tap-btn').tap();
  } catch (err) {
    tapErr = err instanceof Error ? err.message : String(err);
  }
  expect(tapErr).toContain('hasTouch');

  if (browserName === 'webkit') {
    return;
  }

  const touchCtx = await browser.newContext({ hasTouch: true });
  const touchPage = await touchCtx.newPage();
  await touchPage.goto('/ops');

  // trial: true performs checks without dispatching touch events.
  await touchPage.locator('#tap-btn').tap({ trial: true });
  const afterTrial = await touchPage.evaluate(() => (window as any).__events as string[]);
  expect(afterTrial).toEqual([]);

  // Real tap dispatches touchstart + touchend (+ click) and respects modifiers.
  await touchPage.locator('#tap-btn').tap({ modifiers: ['Shift'] });
  const events = await touchPage.evaluate(() => (window as any).__events as string[]);
  expect(events).toContain('touchstart:shift');
  expect(events).toContain('touchend');

  await touchCtx.close();
});
"#,
    );

    let report = env.test_json(&["tests/locator-ops.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "locator.blur removes focus and fires blur event",
            "locator.selectText selects text in paragraph, input, and textarea",
            "locator.highlight renders non-intrusive overlay and replaces previous highlight",
            "locator.tap rejects without hasTouch and dispatches touch events with hasTouch on Chromium",
        ],
    );
}

#[test]
fn locator_click_with_touch_enabled() {
    if !crate::common::engines().contains(&"chromium") {
        return;
    }
    let env = new_env("touch-click", "http://localhost");
    env.write(
        "tests/touch-click.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test.use({ hasTouch: true });

test('locator.click remains a mouse click with hasTouch', async ({ page, context }) => {
  for (const p of [page, await context.newPage()]) {
    await p.setContent(`<button onclick="this.textContent='ok'"
      onpointerdown="this.dataset.pointer=event.pointerType">Add</button>`);
    const button = p.getByRole('button');
    await expect(button).toBeVisible();
    await button.click();
    await expect(button).toHaveText('ok');
    await expect(button).toHaveAttribute('data-pointer', 'mouse');
  }
});
"#,
    );
    let report = env.test_json(&["tests/touch-click.spec.ts", "--project", "chromium"]);
    assert_eq!(report["tests"][0]["status"], "passed", "{report:#}");
}
