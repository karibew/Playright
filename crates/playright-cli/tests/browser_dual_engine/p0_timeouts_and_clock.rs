//! P0 Tracks A & D dual-engine (Chromium + macOS WebKit) integration regressions:
//! - Track A: `use.actionTimeout` caps actions and NEVER caps page/frame navigations.
//! - Track D: `page.clock` / `context.clock` applies to already-loaded same-origin and
//!   cross-origin iframes (OOPIFs), syncs across pages, and persists across navigations.

use std::time::Duration;

use crate::common::{
    assert_passed_on_all_engines as assert_passed_everywhere, respond, start_http_server, RunnerEnv,
};

#[test]
fn p0_track_a_action_timeout_never_caps_page_or_frame_navigations() {
    let base = start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/slow" => {
                std::thread::sleep(Duration::from_millis(550));
                respond(
                    socket,
                    "200 OK",
                    html,
                    "<!doctype html><title>SlowOK</title><h1 id=\"ok\">Loaded</h1>",
                );
            }
            "/host" => {
                respond(
                    socket,
                    "200 OK",
                    html,
                    "<!doctype html><title>Host</title><iframe name=\"child\" src=\"/fast\"></iframe>",
                );
            }
            "/fast" => {
                respond(
                    socket,
                    "200 OK",
                    html,
                    "<!doctype html><title>Fast</title><p id=\"f\">fast</p>",
                );
            }
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    });

    let env = RunnerEnv::with_shared_engines("pr-p0a", "timeouts", Some(&base));
    env.write(
        "tests/p0a-timeouts.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.describe('with actionTimeout 200ms', () => {
  test.use({ actionTimeout: 200 });

  test('page.goto, reload, and child frame.goto exceed 200ms actionTimeout without timing out', async ({ page, baseURL }) => {
    await page.goto('/slow');
    await expect(page.locator('#ok')).toHaveText('Loaded');
    await page.reload();
    await expect(page.locator('#ok')).toHaveText('Loaded');

    // Child frame navigation must also use navigationTimeout, not actionTimeout.
    await page.goto('/host');
    const child = page.frame({ name: 'child' });
    expect(child).not.toBeNull();
    await child!.goto(`${baseURL}/slow`);
    await expect(child!.locator('#ok')).toHaveText('Loaded');

    // Actions MUST still be capped at 200ms.
    const t0 = Date.now();
    let clickErr: unknown = null;
    try {
      await page.locator('#does-not-exist').click();
    } catch (e) {
      clickErr = e;
    }
    const elapsed = Date.now() - t0;
    expect(clickErr).not.toBeNull();
    expect(String(clickErr)).toMatch(/timeout|timed out/i);
    expect(elapsed).toBeLessThan(1800);
  });
});

test.describe('with navigationTimeout 200ms', () => {
  test.use({ navigationTimeout: 200 });

  test('page.goto respects explicit use.navigationTimeout', async ({ page }) => {
    let navErr: unknown = null;
    try {
      await page.goto('/slow');
    } catch (e) {
      navErr = e;
    }
    expect(navErr).not.toBeNull();
    expect(String(navErr)).toMatch(/timeout|timed out/i);
  });
});
"#,
    );

    let report = env.test_json(&["tests/p0a-timeouts.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "page.goto, reload, and child frame.goto exceed 200ms actionTimeout without timing out",
            "page.goto respects explicit use.navigationTimeout",
        ],
    );
}

#[test]
fn p0_track_d_clock_propagates_to_already_loaded_same_and_cross_origin_iframes() {
    let cross_base = start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/cross-frame" => respond(
                socket,
                "200 OK",
                html,
                r#"<!doctype html><title>Cross</title><div id="c">cross</div>
<script>
  window.__fired = 0;
  window.__armTimer = () => setTimeout(() => { window.__fired += 1; }, 4000);
</script>"#,
            ),
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    });
    // Use `localhost` for cross-origin vs `127.0.0.1` for main page (different origins -> OOPIF).
    let cross_localhost = cross_base.replace("http://127.0.0.1:", "http://localhost:");
    let cross_for_main = cross_localhost.clone();

    let base = start_http_server(move |socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/same-frame" => respond(
                socket,
                "200 OK",
                html,
                r#"<!doctype html><title>Same</title><div id="s">same</div>
<script>
  window.__fired = 0;
  window.__armTimer = () => setTimeout(() => { window.__fired += 1; }, 4000);
</script>"#,
            ),
            "/page" => {
                let body = format!(
                    r#"<!doctype html><title>ClockHost</title>
<iframe id="same" name="same" src="/same-frame"></iframe>
<iframe id="cross" name="cross" src="{cross_for_main}/cross-frame"></iframe>
<script>
  window.__fired = 0;
  window.__armTimer = () => setTimeout(() => {{ window.__fired += 1; }}, 4000);
</script>"#
                );
                respond(socket, "200 OK", html, &body);
            }
            "/next" => respond(
                socket,
                "200 OK",
                html,
                "<!doctype html><title>Next</title><div id=\"n\">next</div>",
            ),
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    });

    let env = RunnerEnv::with_shared_engines("pr-p0d", "clock-iframes", Some(&base));
    env.write(
        "tests/p0d-clock.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('clock applies to already-loaded same-origin and cross-origin iframes and syncs across pages', async ({ page, context }) => {
  await page.goto('/page');
  await expect(page.frameLocator('#same').locator('#s')).toHaveText('same');
  await expect.poll(() => {
    const f = page.frame({ name: 'cross' });
    return f ? f.url().includes('/cross-frame') : false;
  }, { timeout: 5000 }).toBe(true);

  const sameFrame = page.frame({ name: 'same' });
  const crossFrame = page.frame({ name: 'cross' });
  expect(sameFrame).not.toBeNull();
  expect(crossFrame).not.toBeNull();
  await expect.poll(() => crossFrame!.evaluate(() => document.getElementById('c')?.textContent ?? ''), { timeout: 5000 }).toBe('cross');

  // Anti-false-pass: all three already-loaded frames MUST start on real wall-clock time (> 2024).
  const realMain = await page.evaluate(() => Date.now());
  const realSame = await sameFrame!.evaluate(() => Date.now());
  const realCross = await crossFrame!.evaluate(() => Date.now());
  expect(realMain).toBeGreaterThan(1_700_000_000_000);
  expect(realSame).toBeGreaterThan(1_700_000_000_000);
  expect(realCross).toBeGreaterThan(1_700_000_000_000);

  // Strict option guard rejects unknown options in clock.install().
  await expect(page.clock.install({ bogusClockOpt: 1 } as any)).rejects.toThrow(/bogusClockOpt/);

  // Pause directly at a fixed historic timestamp WITHOUT prior install() AFTER iframes loaded!
  // Proves both historic pauseAt without prior install() and zero 100ms real-time tick race.
  const targetMs = Date.parse('2020-03-04T05:06:07.000Z');
  await page.clock.pauseAt(targetMs);

  expect(await page.evaluate(() => Date.now())).toBe(targetMs);
  expect(await sameFrame!.evaluate(() => Date.now())).toBe(targetMs);
  expect(await crossFrame!.evaluate(() => Date.now())).toBe(targetMs);

  // Arm timers in all three frames and advance via runFor -> all three must fire.
  await page.evaluate(() => (window as any).__armTimer());
  await sameFrame!.evaluate(() => (window as any).__armTimer());
  await crossFrame!.evaluate(() => (window as any).__armTimer());
  await page.clock.runFor(5000);
  expect(await page.evaluate(() => (window as any).__fired)).toBe(1);
  expect(await sameFrame!.evaluate(() => (window as any).__fired)).toBe(1);
  expect(await crossFrame!.evaluate(() => (window as any).__fired)).toBe(1);
  expect(await crossFrame!.evaluate(() => Date.now())).toBe(targetMs + 5000);

  // fastForward + setSystemTime + context.clock multi-page sync + cross-navigation persistence.
  await context.clock.fastForward(10_000);
  expect(await sameFrame!.evaluate(() => Date.now())).toBe(targetMs + 15_000);
  expect(await crossFrame!.evaluate(() => Date.now())).toBe(targetMs + 15_000);

  const fixed2 = Date.parse('2021-01-01T00:00:00.000Z');
  await context.clock.setSystemTime(fixed2);
  expect(await page.evaluate(() => Date.now())).toBe(fixed2);
  expect(await crossFrame!.evaluate(() => Date.now())).toBe(fixed2);

  // Second page in the same context + fresh navigation inherit the mocked clock.
  const page2 = await context.newPage();
  await page2.goto('/next');
  expect(await page2.evaluate(() => Date.now())).toBe(fixed2);

  // Detaching an iframe mid-session must not crash subsequent clock calls.
  await page.evaluate(() => document.getElementById('same')?.remove());
  await page.clock.resume();
  await page.clock.setFixedTime(fixed2 + 60_000);
  expect(await page.evaluate(() => Date.now())).toBe(fixed2 + 60_000);
  expect(await page2.evaluate(() => Date.now())).toBe(fixed2 + 60_000);
  await page2.close();
});

test('fastForward without prior install stays on real wall-clock time instead of jumping to 1970', async ({ page, context }) => {
  await page.goto('/next');
  const before = await page.evaluate(() => Date.now());
  expect(before).toBeGreaterThan(1_700_000_000_000);

  await Promise.all([
    context.clock.fastForward(1_000),
    context.clock.fastForward(2_000),
  ]);
  const after = await page.evaluate(() => Date.now());
  expect(after).toBeGreaterThanOrEqual(before + 2_500);
});
"#,
    );

    let report = env.test_json(&["tests/p0d-clock.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "clock applies to already-loaded same-origin and cross-origin iframes and syncs across pages",
            "fastForward without prior install stays on real wall-clock time instead of jumping to 1970",
        ],
    );
}
