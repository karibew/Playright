//! Playwright's `:visible` pseudo-class in CSS locators (issue #10): `locator('a:visible')`
//! matches only the visible elements, as Playwright's CSS engine does. Native
//! `querySelectorAll` rejects `:visible`, so before the fix such a locator matched nothing.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_passed_on_all_engines, respond, start_http_server,
    RunnerEnv,
};

const VISIBLE_PAGE: &str = r##"<!doctype html><html><head><title>visible</title></head><body>
<nav aria-label="Crumbs">
  <a href="#a" style="display:none" aria-current="page">Hidden</a>
  <a href="#b" aria-current="page">Shown</a>
</nav>
<section style="display:none"><p class="x">In hidden</p></section>
<section><p class="x">In shown</p></section>
<span title="a:visible">Literal</span>
<ul><li class="i" style="display:none">h</li><li class="i">s1</li><li class="i">s2</li></ul>
</body></html>"##;

fn start_server() -> String {
    start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/visible" => respond(socket, "200 OK", html, VISIBLE_PAGE),
            "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
            _ => respond(socket, "404 Not Found", html, "<!doctype html><title>404</title>"),
        }
    })
}

fn new_env(name: &str) -> RunnerEnv {
    RunnerEnv::with_engines("pr-cssvis", name, None).with_max_hot_tabs("4")
}

const VISIBLE_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('v1 :visible in a CSS locator picks the visible match', async ({ page }) => {
  await page.goto(B + '/visible');
  await expect(page.locator('[aria-current="page"]:visible')).toHaveText('Shown');
  await expect(page.locator('[aria-current="page"]:visible')).toHaveCount(1);
  await expect(page.locator('[aria-current="page"]')).toHaveCount(2);
});

test('v2 :visible in any compound, with every combinator, a list and chaining', async ({ page }) => {
  await page.goto(B + '/visible');
  await expect(page.locator('section:visible > p.x')).toHaveText('In shown');
  await expect(page.locator('section:visible p')).toHaveText('In shown');
  await expect(page.locator('p.x:visible')).toHaveText('In shown');
  await expect(page.locator('p:visible.x')).toHaveText('In shown');
  await expect(page.locator('li.i:visible + li')).toHaveText('s2');
  await expect(page.locator('li.i:visible ~ li.i')).toHaveText('s2');
  await expect(page.locator('li.i ~ li.i:visible')).toHaveText(['s1', 's2']);
  await expect(page.locator('li.i:visible, [aria-current="page"]:visible')).toHaveText(['Shown', 's1', 's2']);
  await expect(page.locator('nav').locator('a:visible')).toHaveText('Shown');
  await expect(page.locator('nav :visible')).toHaveText('Shown');
  // `:visible` inside a quoted attribute value is text, not the pseudo-class.
  await expect(page.locator('[title="a:visible"]')).toHaveText('Literal');
  await expect(page.locator('[title="a:visible"]:visible')).toHaveText('Literal');
  // Malformed selectors stay errors (no match) instead of turning into looser ones; an escape
  // after `:visible` continues the identifier, so `:visible\31` is an unknown pseudo-class.
  await expect(page.locator('> a:visible')).toHaveCount(0);
  await expect(page.locator('a:visible >')).toHaveCount(0);
  await expect(page.locator('a:visible,')).toHaveCount(0);
  await expect(page.locator('a:visible\\31')).toHaveCount(0);
  // It follows visibility changes, as every locator re-resolves.
  await page.evaluate(() => { (document.querySelector('section') as HTMLElement).style.display = 'block'; });
  await expect(page.locator('section:visible > p.x')).toHaveText(['In hidden', 'In shown']);
});
"#;

#[test]
fn test_css_visible_pseudo_class_matches_playwright() {
    let base = start_server();
    let env = new_env("visible");
    env.write("tests/visible.spec.ts", &VISIBLE_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/visible.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "v1 :visible in a CSS locator picks the visible match",
            "v2 :visible in any compound, with every combinator, a list and chaining",
        ],
    );
}
