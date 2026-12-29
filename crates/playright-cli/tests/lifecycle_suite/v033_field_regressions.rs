//! v0.3.3 field-hardening regressions (agent UX): frozen/background-tab clicks, `--timeout`
//! propagation, `role=`/`text=` resolution, stale-ref diagnostics, entrance-animation settle,
//! full-page reveal + raw companion frames, and CLI ergonomics.
//!
//! Every test runs its own daemon inside an isolated `PLAYRIGHT_RUNTIME_DIR` against a local
//! HTTP server.
//!
//! Run with `--test-threads=1` (as CI does). Within a test the steps are sequential on one
//! session and each assertion builds on the page state left by the previous step (click
//! counters, ref tables): keep the order when adding steps.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::ImageFormat;
use playright_protocol::batch::parse_batch_step;
use playright_protocol::BatchStep;

use crate::common::{exclusive_test_guard, RunnerEnv};

struct FieldEnv;

impl FieldEnv {
    fn shared(name: &str) -> RunnerEnv {
        RunnerEnv::with_shared_daemon("pr-v033", name)
    }

    fn with_idle_ms(
        name: &str,
        freeze_ms: &'static str,
        hibernate_ms: &'static str,
    ) -> RunnerEnv {
        RunnerEnv::new("pr-v033", name)
            .with_max_hot_tabs("4")
            .with_idle_ms(freeze_ms, hibernate_ms)
            .with_sweep_ms("25")
    }
}

const PAGE_STATIC: &str = r#"<!doctype html><html><head><title>Static</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button id="go" onclick="document.title='clicked-static-'+(window.__n=(window.__n||0)+1)">Continue</button>
</body></html>"#;

// Continuous rAF work (canvas) plus a CTA that bobs several px per frame, forever.
const PAGE_ANIM: &str = r#"<!doctype html><html><head><title>Anim</title>
<style>
  @keyframes bob { from { transform: translateY(-7px); } to { transform: translateY(7px); } }
  #go { animation: bob 0.35s ease-in-out infinite alternate; padding: 14px 28px; font-size: 18px; margin-top: 40px; }
</style></head>
<body style="font-family:sans-serif;padding:24px">
  <canvas id="c" width="300" height="60"></canvas><br>
  <button id="go" onclick="document.title='clicked-anim-'+(window.__n=(window.__n||0)+1)">Continue</button>
  <script>
    const ctx = document.getElementById('c').getContext('2d');
    let f = 0;
    (function loop() { f++; ctx.clearRect(0,0,300,60); ctx.fillRect(f % 280, 20, 20, 20); requestAnimationFrame(loop); })();
  </script>
</body></html>"#;

// requestAnimationFrame never fires here — what a frozen/occluded headless tab looks like to
// page code. v0.3.2 awaited it unbounded and died at the 30s CDP cap.
const PAGE_NORAF: &str = r#"<!doctype html><html><head><title>NoRaf</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='clicked-noraf'">Continue</button>
  <script>window.requestAnimationFrame = () => 0;</script>
</body></html>"#;

// Neither frames nor timers ever fire: the page-side actionability probe can never return.
const PAGE_HUNG: &str = r#"<!doctype html><html><head><title>Hung</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='clicked-hung'">Continue</button>
  <script>window.requestAnimationFrame = () => 0; window.setTimeout = () => 0;</script>
</body></html>"#;

// Nested controls that must stay distinct, and a role-less clickable sharing a real button's name.
const PAGE_CARDS: &str = r##"<!doctype html><html><head><title>Cards</title></head>
<body style="font-family:sans-serif;padding:24px">
  <a href="#card" style="display:block;width:420px;padding:24px;border:1px solid #999">
    Project Alpha <button onclick="event.preventDefault();window.__deleted=1">Delete</button>
  </a>
  <div tabindex="0" style="width:300px;margin-top:16px;border:1px solid #999">
    <div style="cursor:pointer;padding:8px" onclick="window.__row='profile'">Profile</div>
    <div style="cursor:pointer;padding:8px" onclick="window.__row='settings'">Settings</div>
    <div style="cursor:pointer;padding:8px" onclick="window.__row='billing'">Billing</div>
  </div>
  <div id="soft" style="cursor:pointer;margin-top:16px;width:120px" onclick="window.__archive='div'">Archive</div>
  <button style="margin-top:16px" onclick="window.__archive='button'">Archive</button>
</body></html>"##;

const PAGE_RESOLVE: &str = r##"<!doctype html><html><head><title>Resolve</title></head>
<body style="font-family:sans-serif;padding:24px">
  <nav>
    <a href="#mobile" style="display:none" onclick="window.__signin='hidden'">Sign In</a>
    <a href="#desktop" onclick="window.__signin='visible'">Sign In</a>
  </nav>
  <button id="accept" onclick="window.__accepted=(window.__accepted||0)+1"><span>Accept</span></button>
  <button id="decline" onclick="window.__declined=1">Decline all cookies</button>
  <footer><p>By continuing you accept our terms and may sign in at any time.</p></footer>
</body></html>"##;

const PAGE_REFS_A: &str = r#"<!doctype html><html><head><title>Refs A</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='alpha-a'">Alpha</button>
  <button onclick="document.title='beta-a'">Beta</button>
  <button onclick="location.href='/refs-b'">Go B</button>
</body></html>"#;

// Same controls, shifted by one: `@2` is "Alpha" here but was "Beta" on page A.
const PAGE_REFS_B: &str = r#"<!doctype html><html><head><title>Refs B</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='intro-b'">Intro</button>
  <button onclick="document.title='alpha-b'">Alpha</button>
  <button onclick="document.title='beta-b'">Beta</button>
</body></html>"#;

const PAGE_LONG: &str = r##"<!doctype html><html><head><title>Long</title></head>
<body style="font-family:sans-serif;margin:0">
  <header style="padding:24px">
    <a href="#docs"><span style="cursor:pointer">Docs Link</span></a>
    <button id="cta" style="margin-left:24px"><span>Get Started</span></button>
  </header>
  <div style="height:2400px;background:linear-gradient(#fff,#ddd)"></div>
  <section id="late" style="height:500px;opacity:0;transition:opacity .1s;background:#2563eb;color:#fff">
    Revealed on scroll
  </section>
  <script>
    const late = document.getElementById('late');
    new IntersectionObserver((entries) => {
      for (const e of entries) {
        if (e.isIntersecting) { late.dataset.revealed = '1'; late.style.opacity = '1'; }
      }
    }).observe(late);
  </script>
</body></html>"##;

// A short one-shot entrance fade next to an infinite spinner; no DOM mutations at all.
const PAGE_ENTRANCE: &str = r#"<!doctype html><html><head><title>Entrance</title>
<style>
  @keyframes fadein { from { opacity: 0; } to { opacity: 1; } }
  @keyframes spin { to { transform: rotate(360deg); } }
  #hero { animation: fadein 400ms ease-out both; font-size: 40px; }
  #spinner { width: 24px; height: 24px; border: 3px solid #999; border-top-color: #000; border-radius: 50%; animation: spin 0.8s linear infinite; }
</style></head>
<body style="font-family:sans-serif;padding:24px">
  <h1 id="hero">Hero</h1>
  <div id="spinner"></div>
</body></html>"#;

// Mutates a DOM attribute on every frame, forever: the DOM never goes quiet.
const PAGE_TICKER: &str = r#"<!doctype html><html><head><title>Ticker</title></head>
<body style="font-family:sans-serif;padding:24px">
  <div id="tick" data-frame="0">ticker</div>
  <button onclick="document.title='ticked'">Poke</button>
  <script>
    const el = document.getElementById('tick');
    let f = 0;
    // A timer rather than requestAnimationFrame: a CI machine without a display may not
    // produce frames, and the page would then be quiet.
    setInterval(() => el.setAttribute('data-frame', String(++f)), 16);
  </script>
</body></html>"#;

const PAGE_MAGIC: &str = r#"<!doctype html><html><head><title>Magic</title></head>
<body><h1>Magic link landing</h1></body></html>"#;

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let flip_visits = Arc::new(AtomicU64::new(0));
    let gone_visits = Arc::new(AtomicU64::new(0));
    let inbox_visits = Arc::new(AtomicU64::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let flip_visits = Arc::clone(&flip_visits);
            let gone_visits = Arc::clone(&gone_visits);
            let inbox_visits = Arc::clone(&inbox_visits);
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let raw_path = req.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or("/");
                let (status, body) = match path {
                    "/static" => ("200 OK", PAGE_STATIC),
                    "/anim" => ("200 OK", PAGE_ANIM),
                    "/resolve" => ("200 OK", PAGE_RESOLVE),
                    "/noraf" => ("200 OK", PAGE_NORAF),
                    "/hung" => ("200 OK", PAGE_HUNG),
                    "/cards" => ("200 OK", PAGE_CARDS),
                    "/refs-a" => ("200 OK", PAGE_REFS_A),
                    "/refs-b" => ("200 OK", PAGE_REFS_B),
                    // Page A on the first visit, page B (same controls, shifted) afterwards.
                    "/refs-flip" => {
                        if flip_visits.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("200 OK", PAGE_REFS_A)
                        } else {
                            ("200 OK", PAGE_REFS_B)
                        }
                    }
                    // Page A first, then a page where "Beta" no longer exists at all.
                    "/refs-gone" => {
                        if gone_visits.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("200 OK", PAGE_REFS_A)
                        } else {
                            ("200 OK", PAGE_REFS_GONE)
                        }
                    }
                    "/rows" => ("200 OK", PAGE_ROWS),
                    "/del3" => ("200 OK", PAGE_DEL3),
                    "/to-del3" => ("200 OK", "<!doctype html><script>location.replace('/del3?via=redirect')</script>"),
                    "/gate-origin" => (
                        "200 OK",
                        r#"<!doctype html><html><body><button onclick="window.__origin_clicked=true">Confirm</button></body></html>"#,
                    ),
                    "/gate-late-redirect" => (
                        "200 OK",
                        r#"<!doctype html><html><body><button>Proceed</button></body></html>"#,
                    ),
                    "/gate-bounce-back" => (
                        "200 OK",
                        r#"<!doctype html><html><body><button>Proceed</button></body></html>"#,
                    ),
                    "/gate-landing" => (
                        "200 OK",
                        r#"<!doctype html><html><body><button onclick="window.__landing_clicked=true">Confirm</button></body></html>"#,
                    ),
                    // One mail on the first visit; a newer one sits above it afterwards.
                    "/inbox" => {
                        if inbox_visits.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("200 OK", PAGE_INBOX_ONE)
                        } else {
                            ("200 OK", PAGE_INBOX_TWO)
                        }
                    }
                    "/long" => ("200 OK", PAGE_LONG),
                    "/entrance" => ("200 OK", PAGE_ENTRANCE),
                    "/ticker" => ("200 OK", PAGE_TICKER),
                    "/magic-link" => ("200 OK", PAGE_MAGIC),
                    "/favicon.ico" => ("204 No Content", ""),
                    _ => ("404 Not Found", "<!doctype html><title>404</title>"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

fn assert_valid_webp(path: &str) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("missing frame {path}: {e}"));
    image::load_from_memory_with_format(&bytes, ImageFormat::WebP)
        .unwrap_or_else(|e| panic!("{path} is not a valid WebP: {e}"));
}

/// Item 1 (P0), as reproduced on v0.3.2: a click on a session that went FROZEN hung for the
/// 30s CDP transport cap and ignored `--timeout`.
#[test]
fn test_click_on_frozen_session_wakes_and_completes() {
    let _exclusive = exclusive_test_guard();
    let base = start_server();
    let env = FieldEnv::with_idle_ms("frozen", "100", "600000");
    env.json_ok(&["--session", "idle", "open", &format!("{base}/static")]);
    env.wait_for_state("idle", "FROZEN", Duration::from_secs(15));

    let t = Instant::now();
    let resp = env.json(&["--session", "idle", "--timeout", "5000", "click", "text=Continue"]);
    let took = t.elapsed();
    assert_eq!(resp["status"], "ok", "click on frozen session failed: {resp:#}");
    assert!(took < Duration::from_secs(8), "click on frozen session took {took:?}");
    assert_eq!(env.eval("idle", "document.title"), "clicked-static-1");

    // Same through a ref inside a batch, after freezing again.
    env.wait_for_state("idle", "FROZEN", Duration::from_secs(15));
    let t = Instant::now();
    let resp = env.json(&["--session", "idle", "--timeout", "5000", "do", "click @1"]);
    assert_eq!(resp["status"], "ok", "batch click on frozen session failed: {resp:#}");
    assert!(t.elapsed() < Duration::from_secs(3), "batch click took {:?}", t.elapsed());
    assert_eq!(env.eval("idle", "document.title"), "clicked-static-2");
}

#[test]
fn test_multi_tab_background_click_and_continuous_animation() {
    struct CloseSessionsGuard<'a>(&'a crate::common::RunnerEnv, &'static [&'static str]);
    impl Drop for CloseSessionsGuard<'_> {
        fn drop(&mut self) {
            for sid in self.1 {
                let _ = self.0.run(&["sessions", "close", sid]);
            }
        }
    }

    let _exclusive = exclusive_test_guard();
    let base = start_server();
    let env = FieldEnv::shared("multitab");
    let _close_sessions =
        CloseSessionsGuard(&env, &["v033-a", "v033-b", "v033-n", "v033-h", "v033-w"]);

    // Overlap the independent session groups (`a`+`b`, `n`+`h`, and wedged `w`) against the
    // shared daemon so the wedged renderer's bounded failure-capture timeout overlaps with the
    // `/anim` clicks.
    std::thread::scope(|s| {
        let g_ab = s.spawn(|| {
            env.json_ok(&["--session", "v033-a", "open", &format!("{base}/static")]);
            env.json_ok(&["--session", "v033-b", "open", &format!("{base}/anim")]);

            // Alternate between the two targets of the single headless browser. The regression
            // was a 30 s transport timeout; the 8 s bound leaves room for a loaded CI machine.
            for round in 1..=2 {
                for (session, title_prefix) in [("v033-a", "clicked-static"), ("v033-b", "clicked-anim")] {
                    let t = Instant::now();
                    let resp = env.json(&["--session", session, "click", "text=Continue"]);
                    let took = t.elapsed();
                    assert_eq!(resp["status"], "ok", "click on '{session}' failed: {resp:#}");
                    assert!(took < Duration::from_secs(8), "click on '{session}' took {took:?}");

                    let t = Instant::now();
                    let resp = env.json(&["--session", session, "do", "click @1"]);
                    let took = t.elapsed();
                    assert_eq!(resp["status"], "ok", "do click @1 on '{session}' failed: {resp:#}");
                    assert!(took < Duration::from_secs(8), "do click @1 on '{session}' took {took:?}");

                    assert_eq!(
                        env.eval(session, "document.title"),
                        format!("{title_prefix}-{}", round * 2),
                        "both clicks must have landed on '{session}'"
                    );
                }
            }

            // `--timeout` also governs how long a missing target is waited for.
            let t = Instant::now();
            let resp = env.json(&["--session", "v033-b", "--timeout", "400", "click", "text=Does Not Exist"]);
            let took = t.elapsed();
            assert_eq!(resp["status"], "error", "{resp:#}");
            assert_eq!(resp["error"]["code"], "ELEMENT_NOT_FOUND", "{resp:#}");
            assert!(
                took >= Duration::from_millis(350) && took < Duration::from_millis(2000),
                "--timeout 400 on a missing selector returned after {took:?}"
            );
        });

        let g_nh = s.spawn(|| {
            // A page whose requestAnimationFrame never fires must not hang the click.
            env.json_ok(&["--session", "v033-n", "open", &format!("{base}/noraf")]);
            let t = Instant::now();
            let resp = env.json(&["--session", "v033-n", "click", "text=Continue"]);
            assert_eq!(resp["status"], "ok", "click without rAF failed: {resp:#}");
            assert!(t.elapsed() < Duration::from_secs(3), "click without rAF took {:?}", t.elapsed());
            assert_eq!(env.eval("v033-n", "document.title"), "clicked-noraf");

            // A page that replaces `requestAnimationFrame` and `setTimeout` cannot wedge the probes:
            // they use the native timers captured before any page script (as Playwright's utility world
            // does), so the click lands.
            env.json_ok(&["--session", "v033-h", "open", &format!("{base}/hung")]);
            let t = Instant::now();
            env.json_ok(&["--session", "v033-h", "--timeout", "1200", "click", "text=Continue"]);
            assert!(t.elapsed() < Duration::from_secs(3), "click on a timer-sabotaged page took {:?}", t.elapsed());
            assert_eq!(env.eval("v033-h", "document.title"), "clicked-hung");
        });

        let g_w = s.spawn(|| {
            // When the page-side probe can never return at all (a busy main thread), `--timeout` still
            // bounds the command and the error says what happened (was: raw "CDP call timed out" after 30s).
            env.json_ok(&["--session", "v033-w", "open", &format!("{base}/hung")]);
            // `setTimeout` is sabotaged on this page: arm the busy loop through a message port.
            env.eval(
                "v033-w",
                "(() => { const c = new MessageChannel(); c.port1.onmessage = () => { for (;;) {} }; \
                 c.port2.postMessage(0); return 'armed'; })()",
            );
            std::thread::sleep(Duration::from_millis(50));
            let t = Instant::now();
            let resp = env.json(&["--session", "v033-w", "--timeout", "400", "click", "text=Continue"]);
            let took = t.elapsed();
            assert_eq!(resp["status"], "error", "{resp:#}");
            assert!(
                took >= Duration::from_millis(350) && took < Duration::from_millis(2500),
                "--timeout 400 on a hung probe returned after {took:?}: {resp:#}"
            );
            // A step failing on such a wedged page still fails fast: the failure capture is bounded
            // (no pixels can come from a renderer whose main thread never yields).
            let t = Instant::now();
            let failed = env.json(&["--session", "v033-w", "--timeout", "400", "do", "click text=Continue", "--snap"]);
            assert_eq!(failed["error"]["code"], "BATCH_STEP_FAILED", "{failed:#}");
            if let Some(path) = failed["error"]["snapshot_path"].as_str() {
                assert_valid_webp(path);
            }
            assert!(t.elapsed() < Duration::from_secs(12), "failing step on a wedged page took {:?}", t.elapsed());
        });

        g_ab.join().unwrap();
        g_nh.join().unwrap();
        g_w.join().unwrap();
    });
}

// Rows whose controls share one name, plus an unnamed icon button and a uniquely named one.
const PAGE_ROWS: &str = r#"<!doctype html><html><head><title>Rows</title></head>
<body style="font-family:sans-serif;padding:24px">
  <div><button onclick="window.__deleted='row-1'">Delete</button></div>
  <div><button onclick="window.__deleted='row-2'">Delete</button></div>
  <div><button onclick="window.__deleted='icon'" style="width:24px;height:24px"></button></div>
  <button onclick="window.__saved=1">Save all</button>
</body></html>"#;

const PAGE_DEL3: &str = r#"<!doctype html><html><head><title>Del3</title></head>
<body style="font-family:sans-serif;padding:24px"><script>window.__gone = [];</script>
  <div id="a">A <button onclick="window.__gone.push('A'); this.parentNode.remove()">Delete</button></div>
  <div id="b">B <button onclick="window.__gone.push('B'); this.parentNode.remove()">Delete</button></div>
  <div id="c">C <button onclick="window.__gone.push('C'); this.parentNode.remove()">Delete</button></div>
</body></html>"#;

const PAGE_INBOX_ONE: &str = r#"<!doctype html><html><head><title>Inbox</title></head>
<body style="font-family:sans-serif;padding:24px"><ul id="inbox">
  <li>Mail A <button onclick="window.__archived='A'">Archive</button></li>
</ul></body></html>"#;

const PAGE_INBOX_TWO: &str = r#"<!doctype html><html><head><title>Inbox</title></head>
<body style="font-family:sans-serif;padding:24px"><ul id="inbox">
  <li>Mail B <button onclick="window.__archived='B'">Archive</button></li>
  <li>Mail A <button onclick="window.__archived='A'">Archive</button></li>
</ul></body></html>"#;

// Page A without "Beta": its second button is now "Alpha".
const PAGE_REFS_GONE: &str = r#"<!doctype html><html><head><title>Refs Gone</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='intro-c'">Intro</button>
  <button onclick="document.title='alpha-c'">Alpha</button>
  <button onclick="document.title='gamma-c'">Gamma</button>
</body></html>"#;

#[test]
fn test_role_bracket_and_text_visibility_resolution() {
    let base = start_server();
    let env = FieldEnv::shared("resolve").with_env("PLAYRIGHT_SESSION", "v033-resolve");
    env.json_ok(&["open", &format!("{base}/resolve")]);

    env.json_ok(&["click", r#"role=button[name="Accept"]"#]);
    assert_eq!(env.eval("v033-resolve", "window.__accepted"), 1);
    env.json_ok(&["click", "role=button[name='Accept']"]);
    env.json_ok(&["click", "role=button[name=Accept]"]);
    env.json_ok(&["click", "role=button:Accept"]);
    assert_eq!(env.eval("v033-resolve", "window.__accepted"), 4);

    // Substring matching is the default for role targets; `[exact]` turns it off.
    env.json_ok(&["click", "role=button[name=Decline]"]);
    assert_eq!(env.eval("v033-resolve", "window.__declined"), 1);
    let strict = env.json(&["--timeout", "400", "click", "role=button[name=Decline][exact]"]);
    assert_eq!(strict["error"]["code"], "ELEMENT_NOT_FOUND", "{strict:#}");

    // `text=` picks the visible link: not the hidden duplicate earlier in the DOM, not <body>
    // (whose text also contains "sign in"), not the footer paragraph.
    env.json_ok(&["click", "text=Sign In"]);
    assert_eq!(env.eval("v033-resolve", "window.__signin"), "visible");
    assert_eq!(env.eval("v033-resolve", "location.hash"), "#desktop");
    env.json_ok(&["click", r#"text="Accept""#]);
    assert_eq!(env.eval("v033-resolve", "window.__accepted"), 5);

    // A miss lists controls related to the query, and nothing unrelated.
    let miss = env.json(&["--timeout", "400", "click", "text=Accept everything"]);
    assert_eq!(miss["error"]["code"], "ELEMENT_NOT_FOUND", "{miss:#}");
    let near = miss["error"]["near_matches"].as_array().expect("near_matches populated");
    assert_eq!(near[0]["name"], "Accept", "{miss:#}");
    assert!(near.iter().all(|m| m["name"] != "Sign In"), "{miss:#}");

    // A bare role that designates several controls is "ambiguous", not "not found", and
    // nothing is clicked.
    let bare = env.json(&["--timeout", "400", "click", "role=button"]);
    assert_eq!(bare["error"]["code"], "STRICT_MODE_VIOLATION", "{bare:#}");
    assert!(bare["error"]["message"].as_str().unwrap().contains("matches 2 elements"), "{bare:#}");
    assert_eq!(env.eval("v033-resolve", "window.__accepted"), 5);
    assert_eq!(env.eval("v033-resolve", "window.__declined"), 1);

    let (ok, text) = env.human(&["--timeout", "400", "click", r#"role=button[name="Acceptt"]"#]);
    assert!(!ok);
    assert!(text.contains("Near matches on page:"), "{text}");
    assert!(text.contains("\"Accept\""), "{text}");
    let _ = env.run(&["sessions", "close", "v033-resolve"]);
}

#[test]
fn test_stale_ref_diagnostics_and_hibernation_continuity() {
    let base = start_server();
    let env = FieldEnv::with_idle_ms("staleref", "800", "1800");
    let opened = env.json_ok(&["--session", "s", "open", &format!("{base}/refs-a")]);
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap();
    assert_eq!(refs[1]["name"], "Beta");
    assert_eq!(refs[2]["name"], "Go B");

    // A ref that never existed: explained, not just "unknown".
    let unknown = env.json(&["--session", "s", "click", "@999"]);
    assert_eq!(unknown["error"]["code"], "STALE_REF", "{unknown:#}");
    let msg = unknown["error"]["message"].as_str().unwrap();
    assert!(msg.contains("unknown ref '@999'") && msg.contains("refs rebuilt by: open "), "{msg}");

    // Step 0 navigates to page B, step 1 fails there. The failure snap renumbers refs, but the
    // error carries no ref table: the caller still believes `@2` is "Beta".
    let failed = env.json(&[
        "--session", "s", "--timeout", "600", "do", "click @3", r#"click "text=Not On Page B""#, "--snap",
    ]);
    assert_eq!(failed["error"]["code"], "BATCH_STEP_FAILED", "{failed:#}");
    assert_eq!(failed["error"]["failed_step_index"], 1);
    assert_valid_webp(failed["error"]["snapshot_path"].as_str().expect("failure frame always present"));

    let stale = env.json(&["--session", "s", "click", "@2"]);
    assert_eq!(stale["error"]["code"], "STALE_REF", "{stale:#}");
    let msg = stale["error"]["message"].as_str().unwrap();
    assert!(msg.contains("batch step #1 failure snap"), "{msg}");
    assert!(msg.contains("previously [button] \"Beta\"") && msg.contains("now @3"), "{msg}");
    assert_eq!(stale["error"]["near_matches"][0]["ref_id"], 3, "{stale:#}");
    assert_eq!(stale["error"]["near_matches"][0]["name"], "Beta", "{stale:#}");
    assert_eq!(
        env.eval("s", "document.title"),
        "Refs B",
        "the stale @2 must not have clicked page B's 'Alpha'"
    );

    // Retrying the same stale ref, or another one from the old table, is refused again.
    let retry = env.json(&["--session", "s", "click", "@2"]);
    assert_eq!(retry["error"]["code"], "STALE_REF", "{retry:#}");
    let other = env.json(&["--session", "s", "click", "@1"]);
    assert_eq!(other["error"]["code"], "STALE_REF", "{other:#}");
    assert_eq!(env.eval("s", "document.title"), "Refs B");

    // Following the diagnostic works.
    env.json_ok(&["--session", "s", "click", "@3"]);
    assert_eq!(env.eval("s", "document.title"), "beta-b");

    // Refs survive hibernation to COLD: `@2` is still "Alpha" after rehydration.
    env.wait_for_state("s", "COLD", Duration::from_secs(20));
    let woke = env.json_ok(&["--session", "s", "click", "@2"]);
    assert_eq!(woke["data"]["payload"]["rehydrated"], true, "{woke:#}");
    assert_eq!(env.eval("s", "document.title"), "alpha-b");
}

#[test]
fn test_full_page_intersection_observer_and_raw_companion() {
    let base = start_server();
    let env = FieldEnv::shared("fullpage").with_env("PLAYRIGHT_SESSION", "v033-fullpage");
    let opened = env.json_ok(&["open", &format!("{base}/long")]);
    assert_eq!(
        env.eval("v033-fullpage", "document.getElementById('late').dataset.revealed || 'no'"),
        "no",
        "section must start unrevealed"
    );

    // Nested link+span / button+span emit one ref per control.
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap();
    let count = |name: &str| refs.iter().filter(|r| r["name"] == name).count();
    assert_eq!(count("Docs Link"), 1, "{refs:#?}");
    assert_eq!(count("Get Started"), 1, "{refs:#?}");
    assert_eq!(refs.len(), 2, "{refs:#?}");

    let snap = env.json_ok(&["snap", "--full"]);
    let cap = &snap["data"]["payload"];
    assert_eq!(
        env.eval("v033-fullpage", "document.getElementById('late').dataset.revealed"),
        "1",
        "snap --full must scroll lazy sections into view"
    );
    assert_eq!(env.eval("v033-fullpage", "window.scrollY"), 0, "scroll position restored");
    assert!(cap["frame_height"].as_u64().unwrap() >= 2900, "{cap:#}");

    let frame = cap["frame_path"].as_str().unwrap();
    let raw = cap["raw_frame_path"].as_str().expect("raw companion path");
    assert!(frame.ends_with(".webp") && !frame.ends_with(".raw.webp"), "{frame}");
    assert_eq!(raw, frame.replace(".webp", ".raw.webp"));
    assert_valid_webp(frame);
    assert_valid_webp(raw);
    assert_ne!(
        std::fs::read(frame).unwrap(),
        std::fs::read(raw).unwrap(),
        "raw companion must not carry Set-of-Mark overlays"
    );

    let (_, text) = env.human(&["snap"]);
    assert!(text.contains("\nRaw: ") && text.contains(".raw.webp"), "{text}");
    // An explicit raw capture has no companion.
    let raw_only = env.json_ok(&["snap", "--raw"]);
    assert!(raw_only["data"]["payload"]["raw_frame_path"].is_null(), "{raw_only:#}");
    let _ = env.run(&["sessions", "close", "v033-fullpage"]);
}

#[test]
fn test_settle_waits_for_short_entrance_but_caps_infinite_loop() {
    let _exclusive = exclusive_test_guard();
    let base = start_server();
    let env = FieldEnv::shared("settle");
    // Launch the browser first so the timings below measure settling, not Chromium start-up.
    let warm = env.json_ok(&["--session", "v033-warm", "open", &format!("{base}/static")]);
    let baseline = warm["data"]["payload"]["elapsed_ms"].as_u64().unwrap();
    let warm = env.json_ok(&["--session", "v033-warm", "open", &format!("{base}/static")]);
    let baseline = baseline.min(warm["data"]["payload"]["elapsed_ms"].as_u64().unwrap());
    assert!(baseline < 300, "a static page should open well under the fade duration: {baseline}ms");

    // Overlap the independent entrance, continuous-ticker, and strict-settle sessions.
    std::thread::scope(|s| {
        let g_entrance = s.spawn(|| {
            // A 400ms one-shot fade is waited for; the infinite spinner beside it is ignored.
            let opened = env.json_ok(&["--session", "v033-e", "open", &format!("{base}/entrance")]);
            let cap = &opened["data"]["payload"];
            assert_eq!(cap["settled"], true, "{cap:#}");
            let elapsed = cap["elapsed_ms"].as_u64().unwrap();
            assert!(
                (300..2500).contains(&elapsed),
                "open should wait out the entrance fade but not the spinner: {elapsed}ms"
            );
            let opacity = env.eval("v033-e", "getComputedStyle(document.getElementById('hero')).opacity");
            assert_eq!(opacity, "1");
        });

        let g_ticker = s.spawn(|| {
            // A DOM that mutates every frame no longer burns the whole --timeout.
            let t = Instant::now();
            let opened = env.json_ok(&["--session", "v033-t", "--timeout", "8000", "open", &format!("{base}/ticker")]);
            let took = t.elapsed();
            let cap = &opened["data"]["payload"];
            assert_eq!(cap["settled"], false, "{cap:#}");
            assert!(cap["settle_warning"].as_str().unwrap().contains("continuously"), "{cap:#}");
            assert!(took < Duration::from_secs(4), "open on a ticking page took {took:?}");

            let t = Instant::now();
            env.json_ok(&["--session", "v033-t", "--timeout", "8000", "click", "text=Poke"]);
            assert!(t.elapsed() < Duration::from_secs(4), "click on a ticking page took {:?}", t.elapsed());
            assert_eq!(env.eval("v033-t", "document.title"), "ticked");
        });

        let g_strict = s.spawn(|| {
            // --strict-settle keeps its contract: it fails rather than returning early.
            let strict = env.json(&[
                "--session", "v033-ts", "--timeout", "400", "--strict-settle", "open", &format!("{base}/ticker"),
            ]);
            assert_eq!(strict["error"]["code"], "SETTLE_TIMEOUT", "{strict:#}");
        });

        g_entrance.join().unwrap();
        g_ticker.join().unwrap();
        g_strict.join().unwrap();
    });

    for sid in ["v033-warm", "v033-e", "v033-t", "v033-ts"] {
        let _ = env.run(&["sessions", "close", sid]);
    }
}

/// A daemon restart must not turn `@N` into "whatever is Nth now": the refs the caller saw are
/// kept with the hibernated session, so `@2` ("Beta") never lands on the control that took
/// its place.
#[test]
fn test_refs_keep_their_meaning_across_a_daemon_restart() {
    let base = start_server();
    let env = FieldEnv::with_idle_ms("restart", "400", "900");
    let opened = env.json_ok(&["--session", "r", "open", &format!("{base}/refs-flip")]);
    assert_eq!(opened["data"]["payload"]["refs"][1]["name"], "Beta");
    env.json_ok(&["--session", "g", "open", &format!("{base}/refs-gone")]);
    env.wait_for_state("r", "COLD", Duration::from_secs(20));
    env.wait_for_state("g", "COLD", Duration::from_secs(20));
    let stopped = env.run(&["daemon", "stop"]);
    assert!(stopped.status.success(), "{}", String::from_utf8_lossy(&stopped.stderr));

    // The new daemon reloads the page, which now shows page B: `@2` there is "Alpha".
    // Give the restarted daemon normal idle timeouts so post-restart cold-boot + rehydration
    // never races against the short pre-restart hibernation window.
    let after_out = env.run_with_env(
        &["--json", "--session", "r", "click", "@2"],
        &[
            ("PLAYRIGHT_FREEZE_MS", "600000"),
            ("PLAYRIGHT_HIBERNATE_MS", "600000"),
        ],
    );
    let after: serde_json::Value =
        serde_json::from_slice(&after_out.stdout).expect("valid JSON from post-restart click");
    let title = env.eval("r", "document.title");
    assert_ne!(title, "alpha-b", "@2 acted on the control that replaced it: {after:#}");
    if after["status"] == "ok" {
        assert_eq!(title, "beta-b", "{after:#}");
    } else {
        assert_eq!(after["error"]["code"], "STALE_REF", "{after:#}");
    }

    // When the control is gone altogether, the ref is refused: it does not fall back to
    // whatever now sits at the same position.
    let gone = env.json(&["--session", "g", "--timeout", "250", "click", "@2"]);
    assert_eq!(gone["error"]["code"], "STALE_REF", "{gone:#}");
    assert_eq!(env.eval("g", "document.title"), "Refs Gone");
    // Trying again does not get through either: the failed attempt must not have given `@2`
    // the meaning it has on the new page.
    let again = env.json(&["--session", "g", "--timeout", "250", "click", "@2"]);
    assert_eq!(again["status"], "error", "{again:#}");
    assert_eq!(env.eval("g", "document.title"), "Refs Gone");
}

/// After a hibernation the page is rebuilt and a ref can only be found again by role and name.
/// That identifies "Save all"; it does not identify one "Delete" among several, nor a button
/// without a name: those are refused instead of acting on whichever control is there now.
#[test]
fn test_refs_that_cannot_be_told_apart_are_refused_after_hibernation() {
    let base = start_server();
    let env = FieldEnv::with_idle_ms("rows", "800", "1800");
    let opened = env.json_ok(&["--session", "w", "open", &format!("{base}/rows")]);
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap().clone();
    let ref_of = |name: &str, nth: usize| -> String {
        let id = refs.iter().filter(|r| r["name"] == name).nth(nth).unwrap()["ref_id"].as_u64().unwrap();
        format!("@{id}")
    };
    let (delete_2, unnamed, save) = (ref_of("Delete", 1), ref_of("", 0), ref_of("Save all", 0));
    env.wait_for_state("w", "COLD", Duration::from_secs(20));

    for target in [&delete_2, &unnamed] {
        let resp = env.json(&["--session", "w", "--timeout", "250", "click", target]);
        assert_eq!(resp["error"]["code"], "STALE_REF", "{target}: {resp:#}");
    }
    assert_eq!(env.eval("w", "window.__deleted === undefined"), true);

    // A fresh snap gives usable refs again, and a uniquely named control never needed one.
    env.json_ok(&["--session", "w", "snap"]);
    env.json_ok(&["--session", "w", "click", &save]);
    assert_eq!(env.eval("w", "window.__saved"), 1);
    env.json_ok(&["--session", "w", "click", &delete_2]);
    assert_eq!(env.eval("w", "window.__deleted"), "row-2");
}

/// A ref whose number now designates a neighbour with the same label is refused: rebuilt
/// tables are compared by DOM node, not just by role and name.
#[test]
fn test_refs_never_slide_onto_a_namesake() {
    let base = start_server();
    let env = FieldEnv::shared("namesake");
    let opened = env.json_ok(&["--session", "v033-n", "open", &format!("{base}/del3")]);
    let deletes: Vec<String> = opened["data"]["payload"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["name"] == "Delete")
        .map(|r| format!("@{}", r["ref_id"].as_u64().unwrap()))
        .collect();
    assert_eq!(deletes.len(), 3, "{opened:#}");

    // Row A goes, then a failing step rebuilds the table without the caller seeing it.
    let batch = env.json(&["--session", "v033-n", "--timeout", "400", "do", &format!("click {}", deletes[0]), "click text=Absent"]);
    assert_ne!(batch["status"], "ok", "{batch:#}");
    assert_eq!(env.eval("v033-n", "window.__gone.join()"), "A");

    // The old number for row B now sits on row C: it must not delete C.
    let resp = env.json(&["--session", "v033-n", "--timeout", "250", "click", &deletes[1]]);
    assert_eq!(resp["error"]["code"], "STALE_REF", "{resp:#}");
    // Two rows still answer to "Delete": the diagnostic lists them without naming a successor.
    assert!(!resp["error"]["message"].as_str().unwrap_or_default().contains("now @"), "{resp:#}");
    // Trying again is the usual reaction to an error: it must not go through either.
    let again = env.json(&["--session", "v033-n", "--timeout", "250", "click", &deletes[1]]);
    assert_eq!(again["error"]["code"], "STALE_REF", "{again:#}");
    assert_eq!(env.eval("v033-n", "window.__gone.join()"), "A");
    // A fresh snap gives refs the caller has seen: they work.
    let snap = env.json_ok(&["--session", "v033-n", "snap"]);
    let first = snap["data"]["payload"]["refs"].as_array().unwrap().iter().find(|r| r["name"] == "Delete").unwrap()["ref_id"]
        .as_u64()
        .unwrap();
    env.json_ok(&["--session", "v033-n", "click", &format!("@{first}")]);
    assert_eq!(env.eval("v033-n", "window.__gone.join()"), "A,B");

    // `do 'open …' '<action> @N'`: refs of the page the batch itself opened are usable.
    env.json_ok(&["--session", "v033-o", "open", &format!("{base}/rows")]);
    env.json_ok(&["--session", "v033-o", "do", &format!("open {base}/del3"), "click @1"]);
    assert_eq!(env.eval("v033-o", "window.__gone.join()"), "A");
    // The same when the opened URL lands somewhere else.
    env.json_ok(&["--session", "v033-o", "do", &format!("open {base}/to-del3"), "click @1"]);
    assert_eq!(env.eval("v033-o", "location.search + window.__gone.join()"), "?via=redirectA");
    let _ = env.run(&["sessions", "close", "v033-n"]);
    let _ = env.run(&["sessions", "close", "v033-o"]);
}

#[test]
fn test_post_open_client_redirect_in_batch_refuses_unique_namesake_on_landing() {
    let base = start_server();
    let env = FieldEnv::shared("postopenredir");

    // Pre-batch page has a uniquely named `@1` = [button] "Confirm".
    let opened = env.json_ok(&["--session", "v033-r", "open", &format!("{base}/gate-origin")]);
    assert_eq!(opened["data"]["payload"]["refs"][0]["name"], "Confirm");

    // Batch opens `/gate-late-redirect`, which settles, then a step makes the page redirect
    // client-side to `/gate-landing` (where `@1` is also uniquely [button] "Confirm") and the
    // batch waits for that landing by URL, not by clock. `@1` must be refused rather than
    // clicking the landing page's control (#83).
    let redirected = env.json(&[
        "--session",
        "v033-r",
        "do",
        &format!("open {base}/gate-late-redirect"),
        "eval setTimeout(() => location.replace('/gate-landing'), 0)",
        "wait --url **/gate-landing",
        "click @1",
    ]);
    assert_eq!(redirected["error"]["code"], "BATCH_STEP_FAILED", "{redirected:#}");
    assert_eq!(redirected["error"]["failed_step_index"], 3, "{redirected:#}");
    assert!(
        redirected["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown ref '@1'"),
        "{redirected:#}"
    );
    assert_eq!(
        env.eval("v033-r", "Boolean(window.__landing_clicked)"),
        false,
        "must not have clicked 'Confirm' on /gate-landing"
    );
    // Retrying `click @1` right after the failed batch (whose failure screenshot ran an internal
    // capsule rebuild without disclosing refs) must STILL refuse `@1` until a real `snap` (#83).
    let retry_after_fail = env.json(&["--session", "v033-r", "click", "@1"]);
    assert_eq!(retry_after_fail["error"]["code"], "STALE_REF", "{retry_after_fail:#}");
    assert_eq!(
        env.eval("v033-r", "Boolean(window.__landing_clicked)"),
        false,
        "follow-up click @1 after failed batch must not click /gate-landing"
    );

    // Same guard when the client-side redirect bounces back to the pre-batch URL (`/gate-origin`).
    env.json_ok(&["--session", "v033-r", "open", &format!("{base}/gate-origin")]);
    let bounced = env.json(&[
        "--session",
        "v033-r",
        "do",
        &format!("open {base}/gate-bounce-back"),
        "eval setTimeout(() => location.replace('/gate-origin'), 0)",
        "wait --url **/gate-origin",
        "click @1",
    ]);
    assert_eq!(bounced["error"]["code"], "BATCH_STEP_FAILED", "{bounced:#}");
    assert_eq!(bounced["error"]["failed_step_index"], 3, "{bounced:#}");
    assert_eq!(
        env.eval("v033-r", "Boolean(window.__origin_clicked)"),
        false,
        "must not have clicked 'Confirm' after bounce back to /gate-origin"
    );
    let _ = env.run(&["sessions", "close", "v033-r"]);
}

/// After hibernation a ref is found again by role and name; when a second control with that
/// name appeared meanwhile, the ref is refused instead of following its old position.
#[test]
fn test_a_rebound_ref_is_refused_when_a_namesake_appeared() {
    let base = start_server();
    let env = FieldEnv::with_idle_ms("inbox", "800", "1800");
    let opened = env.json_ok(&["--session", "i", "open", &format!("{base}/inbox")]);
    let archive = opened["data"]["payload"]["refs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "Archive")
        .map(|r| format!("@{}", r["ref_id"].as_u64().unwrap()))
        .expect("Archive ref");
    env.wait_for_state("i", "COLD", Duration::from_secs(20));

    let resp = env.json(&["--session", "i", "--timeout", "250", "click", &archive]);
    assert_eq!(resp["error"]["code"], "STALE_REF", "{resp:#}");
    assert_eq!(env.eval("i", "window.__archived === undefined"), true);
}

/// The installer keeps Claude Code's copy of the skill in step with the primary one, leaves a
/// symlinked copy alone, and never fails because the mirror could not be written.
#[cfg(unix)]
#[test]
fn test_installer_mirrors_the_skill_for_claude_code() {
    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = std::fs::read_to_string(repo.join("install.sh")).unwrap();
    let start = script.find("install_skill_file() {").expect("install_skill_file defined");
    let end = start + script[start..].find("\n}\n").expect("function end") + 3;
    let function = &script[start..end];

    let base = crate::common::unique_temp_dir("pr-v033-skill", "s");
    let source = repo.join("skills/playright/SKILL.md");
    let expected = std::fs::read(&source).unwrap();
    let run = |primary: &std::path::Path, claude: &std::path::Path| {
        std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("set -euo pipefail\n{function}\ninstall_skill_file \"$1\""))
            .arg("bash")
            .arg(&source)
            .env("SKILLS_DIR", primary)
            .env("CLAUDE_SKILLS_DIR", claude)
            .output()
            .unwrap()
    };

    // Both copies are written and identical, replacing an outdated mirror.
    let (primary, claude) = (base.join("agents"), base.join("claude"));
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(claude.join("SKILL.md"), "outdated").unwrap();
    let out = run(&primary, &claude);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read(primary.join("SKILL.md")).unwrap(), expected);
    assert_eq!(std::fs::read(claude.join("SKILL.md")).unwrap(), expected);

    // A symlinked mirror (a developer pointing at a checkout) is left untouched.
    let linked = base.join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::fs::write(base.join("checkout.md"), "mine").unwrap();
    std::os::unix::fs::symlink(base.join("checkout.md"), linked.join("SKILL.md")).unwrap();
    let out = run(&primary, &linked);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(linked.join("SKILL.md").is_symlink());
    assert_eq!(std::fs::read_to_string(base.join("checkout.md")).unwrap(), "mine");

    // So is a skill directory that is itself a symlink to a checkout.
    let checkout = base.join("checkout-dir");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(checkout.join("SKILL.md"), "tracked").unwrap();
    std::os::unix::fs::symlink(&checkout, base.join("linked-dir")).unwrap();
    let out = run(&primary, &base.join("linked-dir"));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(checkout.join("SKILL.md")).unwrap(), "tracked");
    assert!(linked.join("SKILL.md").is_symlink() && !checkout.join("SKILL.md").is_symlink());

    // A mirror that cannot be written warns; the install still succeeds.
    std::fs::write(base.join("blocker"), "a file, not a directory").unwrap();
    let out = run(&primary, &base.join("blocker/skills"));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("could not update the Claude Code skill"));
    // A primary directory that cannot be written fails the install.
    let out = run(&base.join("blocker/primary"), &claude);
    assert!(!out.status.success(), "a broken primary skills directory must fail the install");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn test_cli_wait_shorthand_telemetry_count_and_secret_redaction() {
    for (input, expected) in [("wait 600", 600), ("wait 600ms", 600), ("wait --ms 250", 250)] {
        match parse_batch_step(input).unwrap_or_else(|e| panic!("{input}: {e}")) {
            BatchStep::Wait(w) => assert_eq!(w.ms, Some(expected), "{input}"),
            other => panic!("{input} parsed as {other:?}"),
        }
    }
    assert!(parse_batch_step("wait soon").is_err());
    assert!(parse_batch_step("wait 600 700").is_err());
    assert!(matches!(
        parse_batch_step("wait --text Saved 300"),
        Ok(BatchStep::Wait(w)) if w.ms == Some(300) && w.text.as_deref() == Some("Saved")
    ));

    let base = start_server();
    let env = FieldEnv::shared("cli").with_env("PLAYRIGHT_SESSION", "v033-cli");
    let url = format!("{base}/magic-link?token=secret123&item=42");

    let (ok, text) = env.human(&["open", &url]);
    assert!(ok, "{text}");
    assert!(text.contains("/magic-link?token=[REDACTED]&item=42"), "{text}");
    assert!(!text.contains("secret123"), "{text}");

    let (_, text) = env.human(&["--show-secrets", "snap"]);
    assert!(text.contains("/magic-link?token=secret123&item=42"), "{text}");
    // Machine output is never redacted.
    let snap = env.json_ok(&["snap"]);
    assert_eq!(snap["data"]["payload"]["url"], url);

    // `wait 600` works in a batch and as a top-level command.
    let t = Instant::now();
    env.json_ok(&["do", "wait 600"]);
    assert!(t.elapsed() >= Duration::from_millis(600));
    let t = Instant::now();
    env.json_ok(&["wait", "300ms"]);
    assert!(t.elapsed() >= Duration::from_millis(300));

    // Nothing failed, but requests were recorded: say so instead of "no events".
    let (_, text) = env.human(&["network", "--errors"]);
    let marker = "No matching telemetry events (0 matched / ";
    let tail = text.split(marker).nth(1).unwrap_or_else(|| panic!("unexpected output: {text}"));
    let recorded: usize = tail.split(' ').next().unwrap().parse().unwrap();
    assert!(recorded >= 1, "{text}");
    assert!(tail.contains("recorded in session)."), "{text}");
    let net = env.json_ok(&["network", "--errors"]);
    assert!(net["telemetry_total_recorded"].as_u64().unwrap() >= 1, "{net:#}");
    let (_, text) = env.human(&["network"]);
    assert!(text.contains("token=[REDACTED]") && !text.contains("secret123"), "{text}");
    let _ = env.run(&["sessions", "close", "v033-cli"]);
}

/// Dedup must fold `<a><span>` but keep real nested actions and rows of a focusable list, and
/// `@N` must act on the element it was read from even when a real button shares its name.
#[test]
fn test_dedup_keeps_distinct_controls_and_refs_stay_on_their_element() {
    let base = start_server();
    let env = FieldEnv::shared("cards").with_env("PLAYRIGHT_SESSION", "v033-cards");
    let opened = env.json_ok(&["open", &format!("{base}/cards")]);
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap();
    let names: Vec<&str> = refs.iter().map(|r| r["name"].as_str().unwrap()).collect();
    for wanted in ["Delete", "Profile", "Settings", "Billing"] {
        assert_eq!(names.iter().filter(|n| **n == wanted).count(), 1, "{wanted}: {names:?}");
    }
    assert!(names.iter().any(|n| n.starts_with("Project Alpha")), "{names:?}");
    assert_eq!(names.iter().filter(|n| **n == "Archive").count(), 2, "{names:?}");

    let ref_of = |name: &str, nth: usize| -> String {
        let id = refs.iter().filter(|r| r["name"] == name).nth(nth).unwrap()["ref_id"].as_u64().unwrap();
        format!("@{id}")
    };
    env.json_ok(&["click", &ref_of("Delete", 0)]);
    assert_eq!(env.eval("v033-cards", "window.__deleted"), 1);
    env.json_ok(&["click", &ref_of("Settings", 0)]);
    assert_eq!(env.eval("v033-cards", "window.__row"), "settings");

    // First "Archive" in reading order is the clickable <div>, second the real <button>.
    env.json_ok(&["click", &ref_of("Archive", 0)]);
    assert_eq!(env.eval("v033-cards", "window.__archive"), "div");
    env.json_ok(&["click", &ref_of("Archive", 1)]);
    assert_eq!(env.eval("v033-cards", "window.__archive"), "button");

    // What `snap` lists as [button] is addressable as role=button, real controls first.
    env.json_ok(&["click", "role=button[name=Billing]"]);
    assert_eq!(env.eval("v033-cards", "window.__row"), "billing");
    env.json_ok(&["click", "role=button[name=Archive]"]);
    assert_eq!(env.eval("v033-cards", "window.__archive"), "button");

    // A bare role naming several controls is refused, with the candidates listed.
    let bare = env.json(&["--timeout", "400", "click", "role=button"]);
    assert_eq!(bare["error"]["code"], "STRICT_MODE_VIOLATION", "{bare:#}");
    assert!(bare["error"]["near_matches"].as_array().is_some_and(|m| !m.is_empty()), "{bare:#}");
    let _ = env.run(&["sessions", "close", "v033-cards"]);
}

/// WebKit resolves every target through the page-side resolver (no backendNodeId), so `@N`
/// there depends entirely on it.
#[cfg(target_os = "macos")]
#[test]
fn test_webkit_refs_and_role_text_targets_resolve() {
    let base = start_server();
    let env = FieldEnv::shared("wk").with_env("PLAYRIGHT_SESSION", "v033-wk");
    let opened = env.json_ok(&["--engine", "webkit", "open", &format!("{base}/cards")]);
    assert_eq!(opened["data"]["payload"]["engine"], "webkit", "{opened:#}");
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap();
    let ref_of = |name: &str, nth: usize| -> String {
        let id = refs.iter().filter(|r| r["name"] == name).nth(nth).unwrap()["ref_id"].as_u64().unwrap();
        format!("@{id}")
    };
    env.json_ok(&["click", &ref_of("Archive", 0)]);
    assert_eq!(env.eval("v033-wk", "window.__archive"), "div");
    env.json_ok(&["click", &ref_of("Archive", 1)]);
    assert_eq!(env.eval("v033-wk", "window.__archive"), "button");
    env.json_ok(&["click", &ref_of("Delete", 0)]);
    assert_eq!(env.eval("v033-wk", "window.__deleted"), 1);

    env.json_ok(&["--engine", "webkit", "open", &format!("{base}/resolve")]);
    env.json_ok(&["click", r#"role=button[name="Accept"]"#]);
    assert_eq!(env.eval("v033-wk", "window.__accepted"), 1);
    env.json_ok(&["click", "text=Sign In"]);
    assert_eq!(env.eval("v033-wk", "window.__signin"), "visible");
    let _ = env.run(&["sessions", "close", "v033-wk"]);
}
