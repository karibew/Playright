//! Acceptance tests for `locator.waitFor()` (issue #28) and
//! `locator.isHidden()` / `locator.isDisabled()` / `locator.isEditable()` (issue #29).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{respond, start_http_server, RunnerEnv};

const PAGE: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Locator Wait & States</title></head>
<body>
  <div id="visible-box" style="width:80px;height:20px;">visible</div>
  <div id="display-none" style="display:none;">none</div>
  <div id="vis-hidden" style="visibility:hidden;width:80px;height:20px;">hidden</div>
  <div id="zero-size" style="width:0;height:0;overflow:hidden;"></div>

  <div class="dup">one</div>
  <div class="dup">two</div>

  <button id="btn-enabled">Enabled</button>
  <button id="btn-disabled" disabled>Disabled</button>
  <div id="aria-disabled-btn" role="button" aria-disabled="true">Aria Disabled</div>
  <fieldset disabled>
    <button id="btn-in-disabled-fs">In Disabled Fieldset</button>
    <input id="input-in-disabled-fs" type="text" value="locked" />
  </fieldset>

  <input id="inp-editable" type="text" value="hello" />
  <input id="inp-readonly" type="text" readonly value="ro" />
  <input id="inp-disabled" type="text" disabled value="dis" />
  <textarea id="ta-editable">text</textarea>
  <textarea id="ta-readonly" readonly>ro</textarea>
  <select id="sel-editable"><option>A</option></select>
  <select id="sel-disabled" disabled><option>B</option></select>
  <div id="ce-editable" contenteditable="true">editable div</div>
  <div id="role-tb" role="textbox">tb</div>
  <div id="role-tb-ro" role="textbox" aria-readonly="true">tb-ro</div>
  <div id="role-tb-dis" role="textbox" aria-disabled="true">tb-dis</div>
  <label id="lbl-for-inp" for="inp-editable">Editable Label</label>
  <label id="lbl-for-ro" for="inp-readonly">Readonly Label</label>
  <div id="plain-div">not editable</div>

  <div id="stage"></div>
  <button id="btn-appear">Appear</button>
  <button id="btn-hide">Hide</button>
  <button id="btn-detach">Detach</button>

  <script>
    document.getElementById('btn-appear').addEventListener('click', () => {
      const stage = document.getElementById('stage');
      setTimeout(() => {
        const el = document.createElement('div');
        el.id = 'delayed-el';
        el.style.display = 'none';
        el.textContent = 'arrived';
        stage.appendChild(el);
        setTimeout(() => {
          el.style.display = 'block';
        }, 120);
      }, 100);
    });

    document.getElementById('btn-hide').addEventListener('click', () => {
      setTimeout(() => {
        const el = document.getElementById('visible-box');
        if (el) el.style.display = 'none';
      }, 100);
    });

    document.getElementById('btn-detach').addEventListener('click', () => {
      setTimeout(() => {
        const el = document.getElementById('visible-box');
        if (el) el.remove();
      }, 100);
    });
  </script>
</body>
</html>"#;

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
    RunnerEnv::with_shared_single_engine_parallel("pr-loc2829", name, "chromium", Some(base))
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

test('waitFor resolves for attached, visible, hidden, and detached transitions', async ({ page }) => {
  await page.goto('/');

  // Already-satisfied states resolve immediately.
  await page.locator('#visible-box').waitFor();
  await page.locator('#visible-box').waitFor({ state: 'visible' });
  await page.locator('#display-none').waitFor({ state: 'attached' });
  await page.locator('#display-none').waitFor({ state: 'hidden' });
  await page.locator('#non-existent').waitFor({ state: 'hidden' });
  await page.locator('#non-existent').waitFor({ state: 'detached' });

  // Delayed attach then show.
  await page.locator('#btn-appear').click();
  await page.locator('#delayed-el').waitFor({ state: 'attached', timeout: 2000 });
  expect(await page.locator('#delayed-el').isHidden()).toBe(true);
  await page.locator('#delayed-el').waitFor({ state: 'visible', timeout: 2000 });
  expect(await page.locator('#delayed-el').isVisible()).toBe(true);

  // Delayed hide (still attached).
  await page.locator('#btn-hide').click();
  await page.locator('#visible-box').waitFor({ state: 'hidden', timeout: 2000 });
  await page.locator('#visible-box').waitFor({ state: 'attached', timeout: 500 });

  // Delayed detach.
  await page.locator('#btn-detach').click();
  await page.locator('#visible-box').waitFor({ state: 'detached', timeout: 2000 });
  expect(await page.locator('#visible-box').count()).toBe(0);
});

test('waitFor rejects on timeout, strict mode violation, and invalid state', async ({ page }) => {
  await page.goto('/');

  await expectRejects(
    page.locator('#display-none').waitFor({ state: 'visible', timeout: 150 }),
    /locator\.waitFor: Timeout 150ms exceeded.*visible/
  );

  await expectRejects(
    page.locator('#visible-box').waitFor({ state: 'hidden', timeout: 150 }),
    /locator\.waitFor: Timeout 150ms exceeded.*hidden/
  );

  await expectRejects(
    page.locator('#non-existent').waitFor({ state: 'attached', timeout: 150 }),
    /locator\.waitFor: Timeout 150ms exceeded.*attached/
  );

  await expectRejects(
    page.locator('#display-none').waitFor({ state: 'detached', timeout: 150 }),
    /locator\.waitFor: Timeout 150ms exceeded.*detached/
  );

  await expectRejects(
    page.locator('.dup').waitFor({ state: 'visible', timeout: 150 }),
    /strict mode violation/i
  );

  await expectRejects(
    page.locator('#visible-box').waitFor({ state: 'bogus' as any }),
    /state must be one of/
  );
});

test('isHidden reflects visibility, non-existence, and strict mode', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#visible-box').isHidden()).toBe(false);
  expect(await page.locator('#display-none').isHidden()).toBe(true);
  expect(await page.locator('#vis-hidden').isHidden()).toBe(true);
  expect(await page.locator('#zero-size').isHidden()).toBe(true);
  expect(await page.locator('#non-existent').isHidden()).toBe(true);

  await expectRejects(
    page.locator('.dup').isHidden({ timeout: 150 }),
    /strict mode violation/i
  );
});

test('isDisabled reflects native, fieldset, aria-disabled, and strict/missing errors', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#btn-enabled').isDisabled()).toBe(false);
  expect(await page.locator('#btn-disabled').isDisabled()).toBe(true);
  expect(await page.locator('#aria-disabled-btn').isDisabled()).toBe(true);
  expect(await page.locator('#btn-in-disabled-fs').isDisabled()).toBe(true);

  await expectRejects(page.locator('#non-existent').isDisabled({ timeout: 150 }));
  await expectRejects(
    page.locator('.dup').isDisabled({ timeout: 150 }),
    /strict mode violation/i
  );
});

test('isEditable handles inputs, readonly, disabled, contenteditable, aria roles, labels, and errors', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#inp-editable').isEditable()).toBe(true);
  expect(await page.locator('#inp-readonly').isEditable()).toBe(false);
  expect(await page.locator('#inp-disabled').isEditable()).toBe(false);
  expect(await page.locator('#input-in-disabled-fs').isEditable()).toBe(false);

  expect(await page.locator('#ta-editable').isEditable()).toBe(true);
  expect(await page.locator('#ta-readonly').isEditable()).toBe(false);

  expect(await page.locator('#sel-editable').isEditable()).toBe(true);
  expect(await page.locator('#sel-disabled').isEditable()).toBe(false);

  expect(await page.locator('#ce-editable').isEditable()).toBe(true);
  expect(await page.locator('#role-tb').isEditable()).toBe(true);
  expect(await page.locator('#role-tb-ro').isEditable()).toBe(false);
  expect(await page.locator('#role-tb-dis').isEditable()).toBe(false);

  // Label retargeting follows label -> control.
  expect(await page.locator('#lbl-for-inp').isEditable()).toBe(true);
  expect(await page.locator('#lbl-for-ro').isEditable()).toBe(false);

  // Non-editable elements throw immediately with Playwright's error message.
  await expectRejects(
    page.locator('#plain-div').isEditable(),
    /Element is not an <input>, <textarea>, <select> or \[contenteditable\]/
  );
  await expectRejects(
    page.locator('#btn-enabled').isEditable(),
    /Element is not an <input>, <textarea>, <select> or \[contenteditable\]/
  );

  // Missing and strict mode errors.
  await expectRejects(page.locator('#non-existent').isEditable({ timeout: 150 }));
  await expectRejects(
    page.locator('.dup').isEditable({ timeout: 150 }),
    /strict mode violation/i
  );
});
"#;

#[test]
fn test_locator_wait_for_and_states() {
    let base = start_server();
    let env = new_env("wait-states", &base);
    env.write("tests/locator-wait-states.spec.ts", SPEC);
    let report = env.test_json(&["tests/locator-wait-states.spec.ts"]);
    let tests = report["tests"].as_array().expect("tests array");
    let expected_titles = [
        "waitFor resolves for attached, visible, hidden, and detached transitions",
        "waitFor rejects on timeout, strict mode violation, and invalid state",
        "isHidden reflects visibility, non-existence, and strict mode",
        "isDisabled reflects native, fieldset, aria-disabled, and strict/missing errors",
        "isEditable handles inputs, readonly, disabled, contenteditable, aria roles, labels, and errors",
    ];
    for title in expected_titles {
        let r = tests
            .iter()
            .find(|t| t["title"] == title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(
        tests.len(),
        expected_titles.len(),
        "unexpected test count in {report:#}"
    );
}
