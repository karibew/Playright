//! E2E tests for issues #52 (cross-origin iframes and frame actions: `frame.evaluate()`,
//! `frame.goto()`, `frame.waitForLoadState()`, `frame.content()`, `page.frames()` / `page.frame()`)
//! and #45 (live frame lifecycle events: `frameattached`, `framenavigated`, `framedetached`).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_all_passed_min as assert_all_passed, engines, respond, start_http_server, RunnerEnv,
};

fn start_server(origin_label: &'static str) -> String {
    start_http_server(move |socket, req| {
        let query = req.raw_path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let body = match req.path.as_str() {
            "/host" => {
                let cross_src = query.strip_prefix("cross=").unwrap_or("about:blank");
                format!(
                    r#"<!doctype html>
<html>
<head><title>Host Page</title></head>
<body>
  <h1>Host</h1>
  <iframe name="cross-frame" src="{cross_src}"></iframe>
</body>
</html>"#
                )
            }
            "/dynamic" => r#"<!doctype html>
<html>
<head><title>Dynamic Frames</title></head>
<body>
  <h1>Dynamic</h1>
  <script>
    window.__addFrame = (name, src) => {
      const f = document.createElement('iframe');
      f.name = name;
      f.src = src;
      document.body.appendChild(f);
    };
    window.__removeFrame = (name) => {
      const f = document.querySelector(`iframe[name="${name}"]`);
      if (f) f.remove();
    };
  </script>
</body>
</html>"#
                .to_string(),
            "/child-a" => format!(
                r#"<!doctype html>
<html>
<head><title>Child A ({origin_label})</title></head>
<body>
  <p id="msg">hello-from-child-a-{origin_label}</p>
  <script>window.__frameVal = 'alpha-{origin_label}';</script>
</body>
</html>"#
            ),
            "/child-b" => format!(
                r#"<!doctype html>
<html>
<head><title>Child B ({origin_label})</title></head>
<body>
  <p id="msg">hello-from-child-b-{origin_label}</p>
  <script>window.__frameVal = 'beta-{origin_label}';</script>
</body>
</html>"#
            ),
            _ => "<!doctype html><html><body>ok</body></html>".to_string(),
        };
        respond(socket, "200 OK", "text/html; charset=utf-8", &body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-fr", name, Some(base))
}

#[test]
fn cross_origin_frames_and_lifecycle_events() {
    let origin_a = start_server("originA");
    let origin_b = start_server("originB");
    let env = new_env("xorigin", &origin_a);

    env.write(
        "tests/frames.spec.ts",
        &format!(
            r#"import {{ test, expect }} from '@crewkit/playright';

const ORIGIN_B = '{origin_b}';

test('cross-origin frame actions: evaluate, content, goto, waitForLoadState', async ({{ page }}) => {{
  await page.goto(`/host?cross=${{ORIGIN_B}}/child-a`);

  // Wait until the cross-origin frame appears in page.frames().
  let crossFrame = page.frame({{ name: 'cross-frame' }});
  for (let i = 0; i < 30 && !crossFrame; i++) {{
    await page.waitForTimeout(50);
    crossFrame = page.frame({{ name: 'cross-frame' }});
  }}
  expect(crossFrame).not.toBeNull();
  expect(crossFrame!.isDetached()).toBe(false);
  expect(crossFrame!.parentFrame()).toBe(page.mainFrame());
  expect(page.mainFrame().childFrames()).toContain(crossFrame);

  await crossFrame!.waitForLoadState('load');

  const val = await crossFrame!.evaluate((suffix: string) => `${{(window as any).__frameVal}}:${{suffix}}`, 'ok');
  expect(val).toBe('alpha-originB:ok');

  const html = await crossFrame!.content();
  expect(html).toContain('hello-from-child-a-originB');

  const title = await crossFrame!.title();
  expect(title).toContain('Child A (originB)');

  await crossFrame!.goto(`${{ORIGIN_B}}/child-b`, {{ waitUntil: 'load' }});
  await crossFrame!.waitForLoadState('domcontentloaded');

  const valB = await crossFrame!.evaluate(() => (window as any).__frameVal);
  expect(valB).toBe('beta-originB');
  expect(await crossFrame!.content()).toContain('hello-from-child-b-originB');
}});

test('live frame lifecycle events: frameattached, framenavigated, framedetached', async ({{ page }}) => {{
  await page.goto('/dynamic');

  const attached: string[] = [];
  const navigated: string[] = [];
  const detached: string[] = [];

  page.on('frameattached', (f) => attached.push(f.name() || f.url()));
  page.on('framenavigated', (f) => navigated.push(f.url()));
  page.on('framedetached', (f) => detached.push(f.name() || f.url()));

  const attachPromise = page.waitForEvent('frameattached');
  const navPromise = page.waitForEvent('framenavigated', (f) => f.url().includes('/child-a'));
  await page.evaluate((src: string) => (window as any).__addFrame('dyn', src), `${{ORIGIN_B}}/child-a`);

  const dynFrame = await attachPromise;
  const navFrame = await navPromise;
  expect(navFrame.url()).toContain('/child-a');
  expect(attached.length).toBeGreaterThan(0);
  expect(navigated.some((u) => u.includes('/child-a'))).toBe(true);

  const detachPromise = page.waitForEvent('framedetached');
  await page.evaluate(() => (window as any).__removeFrame('dyn'));
  const gone = await detachPromise;
  expect(gone.isDetached()).toBe(true);
  expect(detached.length).toBeGreaterThan(0);

  let evalThrew = false;
  try {{
    await gone.evaluate(() => 1);
  }} catch {{
    evalThrew = true;
  }}
  expect(evalThrew).toBe(true);
  expect(dynFrame).toBeDefined();
}});
"#
        ),
    );

    let report = env.test_json(&["tests/frames.spec.ts"]);
    assert_all_passed(&report, engines().len() * 2);
}
