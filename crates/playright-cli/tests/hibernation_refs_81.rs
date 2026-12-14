//! Issue #81: `@N` ref recovery after hibernation (and WebKit same-URL reload) beyond bare
//! `(role, name)`, plus verification that secret field values and URL tokens are never persisted
//! into hibernation checkpoints.
//!
//! Run with `--test-threads=1`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TestEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
    freeze_secs: &'static str,
    hibernate_secs: &'static str,
}

impl TestEnv {
    fn with_idle(name: &str, freeze_secs: &'static str, hibernate_secs: &'static str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-h81-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        Self {
            runtime_dir,
            project_dir,
            freeze_secs,
            hibernate_secs,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        StdCommand::new(env!("CARGO_BIN_EXE_playright"))
            .args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env("PLAYRIGHT_FREEZE_SECS", self.freeze_secs)
            .env("PLAYRIGHT_HIBERNATE_SECS", self.hibernate_secs)
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .output()
            .expect("failed to execute playright")
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "non-JSON output for {args:?}: {e}\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    fn json_ok(&self, args: &[&str]) -> Value {
        let v = self.json(args);
        assert_eq!(v["status"], "ok", "playright {args:?} failed: {v:#}");
        v
    }

    fn eval(&self, session: &str, expr: &str) -> Value {
        self.json_ok(&["--session", session, "eval", expr])["data"]["payload"].clone()
    }

    fn session_state(&self, session: &str) -> String {
        let v = self.json_ok(&["sessions", "list"]);
        v["data"]["payload"]
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|s| s["session_id"] == session)
                    .and_then(|s| s["state"].as_str().map(ToString::to_string))
            })
            .unwrap_or_default()
    }

    fn wait_for_state(&self, session: &str, wanted: &str, within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            let state = self.session_state(session);
            if state == wanted {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "session '{session}' never reached {wanted} (last state: {state})"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

fn collect_msgpack_bytes(dir: &Path, out: &mut Vec<u8>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_msgpack_bytes(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("msgpack") {
            if let Ok(bytes) = std::fs::read(&path) {
                out.extend_from_slice(&bytes);
            }
        }
    }
}

const PAGE_ANCHORED: &str = r##"<!doctype html><html><head><title>Anchored</title></head>
<body style="font-family:sans-serif;padding:24px">
  <div id="row-1"><span>Item 1</span> <button onclick="window.__hit='del-1'">Delete</button></div>
  <div id="row-2"><span>Item 2</span> <button onclick="window.__hit='del-2'">Delete</button></div>
  <div data-row-id="r1">
    <button onclick="window.__hit='edit-r1'">Edit</button>
    <button onclick="window.__hit='archive-r1'">Archive</button>
  </div>
  <div data-row-id="r2">
    <button onclick="window.__hit='edit-r2'">Edit</button>
    <button onclick="window.__hit='archive-r2'">Archive</button>
  </div>
  <a href="/items/1" onclick="event.preventDefault();window.__hit='link-1'">Details</a>
  <a href="/items/2" onclick="event.preventDefault();window.__hit='link-2'">Details</a>
  <input type="text" name="email" style="width:160px;height:24px">
  <div id="icon-card"><button onclick="window.__hit='icon-card'" style="width:24px;height:24px"></button></div>
  <div><button onclick="window.__hit='pos-icon'" style="width:24px;height:24px"></button></div>
</body></html>"##;

const PAGE_ROW_VANISH_BEFORE: &str = r#"<!doctype html><html><head><title>Vanish</title></head>
<body style="font-family:sans-serif;padding:24px">
  <div id="row-1"><button onclick="window.__hit='del-1'">Delete</button></div>
  <div id="row-2"><button onclick="window.__hit='del-2'">Delete</button></div>
</body></html>"#;

const PAGE_ROW_VANISH_AFTER: &str = r#"<!doctype html><html><head><title>Vanish</title></head>
<body style="font-family:sans-serif;padding:24px">
  <div id="row-1"><button onclick="window.__hit='del-1'">Delete</button></div>
</body></html>"#;

const PAGE_SECRETS: &str = r##"<!doctype html><html><head><title>Secrets</title></head>
<body style="font-family:sans-serif;padding:24px">
  <input type="password" name="pw" style="width:160px;height:24px">
  <input type="text" autocomplete="one-time-code" name="otp" style="width:160px;height:24px">
  <input type="text" name="note" style="width:160px;height:24px">
  <a href="/magic?token=supersecret_tok_999" onclick="event.preventDefault()">Magic</a>
  <a href="/reset/AbCdEfGhIjKlMnOpQrStUvWx123456" onclick="event.preventDefault()">Reset</a>
</body></html>"##;

#[cfg(target_os = "macos")]
const PAGE_REFS_BEFORE: &str = r#"<!doctype html><html><head><title>Refs Before</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='alpha-1'">Alpha</button>
  <button onclick="document.title='beta-1'">Beta</button>
</body></html>"#;

#[cfg(target_os = "macos")]
const PAGE_REFS_AFTER: &str = r#"<!doctype html><html><head><title>Refs After</title></head>
<body style="font-family:sans-serif;padding:24px">
  <button onclick="document.title='intro-2'">Intro</button>
  <button onclick="document.title='alpha-2'">Alpha</button>
  <button onclick="document.title='gamma-2'">Gamma</button>
</body></html>"#;

#[cfg(target_os = "macos")]
const PAGE_INBOX_ONE: &str = r#"<!doctype html><html><head><title>Inbox</title></head>
<body style="font-family:sans-serif;padding:24px"><ul id="inbox">
  <li>Mail A <button onclick="window.__archived='A'">Archive</button></li>
</ul></body></html>"#;

#[cfg(target_os = "macos")]
const PAGE_INBOX_TWO: &str = r#"<!doctype html><html><head><title>Inbox</title></head>
<body style="font-family:sans-serif;padding:24px"><ul id="inbox">
  <li>Mail B <button onclick="window.__archived='B'">Archive</button></li>
  <li>Mail A <button onclick="window.__archived='A'">Archive</button></li>
</ul></body></html>"#;

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let vanish_visits = std::sync::Arc::new(AtomicU64::new(0));
    #[cfg(target_os = "macos")]
    let reload_gone_visits = std::sync::Arc::new(AtomicU64::new(0));
    #[cfg(target_os = "macos")]
    let reload_inbox_visits = std::sync::Arc::new(AtomicU64::new(0));

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let vanish_visits = std::sync::Arc::clone(&vanish_visits);
            #[cfg(target_os = "macos")]
            let reload_gone_visits = std::sync::Arc::clone(&reload_gone_visits);
            #[cfg(target_os = "macos")]
            let reload_inbox_visits = std::sync::Arc::clone(&reload_inbox_visits);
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
                    "/anchored" => ("200 OK", PAGE_ANCHORED),
                    "/vanish" => {
                        if vanish_visits.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("200 OK", PAGE_ROW_VANISH_BEFORE)
                        } else {
                            ("200 OK", PAGE_ROW_VANISH_AFTER)
                        }
                    }
                    "/secrets" => ("200 OK", PAGE_SECRETS),
                    #[cfg(target_os = "macos")]
                    "/reload-gone" => {
                        if reload_gone_visits.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("200 OK", PAGE_REFS_BEFORE)
                        } else {
                            ("200 OK", PAGE_REFS_AFTER)
                        }
                    }
                    #[cfg(target_os = "macos")]
                    "/reload-inbox" => {
                        if reload_inbox_visits.fetch_add(1, Ordering::SeqCst) == 0 {
                            ("200 OK", PAGE_INBOX_ONE)
                        } else {
                            ("200 OK", PAGE_INBOX_TWO)
                        }
                    }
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

fn ref_of(refs: &[Value], role: &str, name: &str, nth: usize) -> String {
    let id = refs
        .iter()
        .filter(|r| r["role"] == role && r["name"] == name)
        .nth(nth)
        .unwrap_or_else(|| panic!("missing ref role={role} name={name:?} nth={nth} in {refs:#?}"))
        ["ref_id"]
        .as_u64()
        .unwrap();
    format!("@{id}")
}

fn run_hibernation_recovery_suite(engine: &str) {
    let base = start_server();
    let env = TestEnv::with_idle(&format!("rec-{engine}"), "1", "3");

    let opened = env.json_ok(&[
        "--engine",
        engine,
        "--session",
        "a",
        "open",
        &format!("{base}/anchored"),
    ]);
    assert_eq!(opened["data"]["payload"]["engine"], engine, "{opened:#}");
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap().clone();

    let del_2 = ref_of(&refs, "button", "Delete", 1);
    let archive_r2 = ref_of(&refs, "button", "Archive", 1);
    let link_2 = ref_of(&refs, "link", "Details", 1);
    let email_input = ref_of(&refs, "textbox", "", 0);
    let icon_card_btn = ref_of(&refs, "button", "", 0);
    let pos_icon_btn = ref_of(&refs, "button", "", 1);

    env.wait_for_state("a", "COLD", Duration::from_secs(20));

    // 1. Namesake button inside `#row-2` recovers via `[bound-css]`.
    let r = env.json_ok(&["--session", "a", "click", &del_2]);
    assert_eq!(r["data"]["payload"]["rehydrated"], true, "{r:#}");
    assert_eq!(env.eval("a", "window.__hit"), "del-2");

    // Hibernate again and verify `[bound-anchor]` (Edit + Archive inside `[data-row-id="r2"]`).
    env.wait_for_state("a", "COLD", Duration::from_secs(20));
    env.json_ok(&["--session", "a", "click", &archive_r2]);
    assert_eq!(env.eval("a", "window.__hit"), "archive-r2");

    // Safe `a[href="/items/2"]` disambiguates two "Details" links after hibernation.
    env.wait_for_state("a", "COLD", Duration::from_secs(20));
    env.json_ok(&["--session", "a", "click", &link_2]);
    assert_eq!(env.eval("a", "window.__hit"), "link-2");

    // Unnamed `<input name="email">` and anchored `#icon-card button` recover after hibernation.
    env.wait_for_state("a", "COLD", Duration::from_secs(20));
    env.json_ok(&["--session", "a", "fill", &email_input, "ada@example.com"]);
    assert_eq!(
        env.eval("a", "document.querySelector('input[name=\"email\"]').value"),
        "ada@example.com"
    );

    env.wait_for_state("a", "COLD", Duration::from_secs(20));
    env.json_ok(&["--session", "a", "click", &icon_card_btn]);
    assert_eq!(env.eval("a", "window.__hit"), "icon-card");

    // Purely positional unnamed button is still refused with STALE_REF.
    env.wait_for_state("a", "COLD", Duration::from_secs(20));
    let pos_err = env.json(&["--session", "a", "--timeout", "800", "click", &pos_icon_btn]);
    assert_eq!(pos_err["error"]["code"], "STALE_REF", "{pos_err:#}");
    assert_ne!(env.eval("a", "window.__hit"), "pos-icon");

    // If `#row-2` vanishes while hibernated, clicking `@2` must NOT fall back to `#row-1`'s "Delete".
    let opened_v = env.json_ok(&[
        "--engine",
        engine,
        "--session",
        "v",
        "open",
        &format!("{base}/vanish"),
    ]);
    let v_refs = opened_v["data"]["payload"]["refs"].as_array().unwrap().clone();
    let v_del_2 = ref_of(&v_refs, "button", "Delete", 1);
    env.wait_for_state("v", "COLD", Duration::from_secs(20));
    let vanish_err = env.json(&["--session", "v", "--timeout", "800", "click", &v_del_2]);
    assert_eq!(vanish_err["error"]["code"], "STALE_REF", "{vanish_err:#}");
    assert_eq!(env.eval("v", "window.__hit === undefined"), true);
}

#[test]
fn test_hibernation_recovers_unnamed_and_anchored_namesake_refs_chromium() {
    run_hibernation_recovery_suite("chromium");
}

#[cfg(target_os = "macos")]
#[test]
fn test_hibernation_recovers_unnamed_and_anchored_namesake_refs_webkit() {
    run_hibernation_recovery_suite("webkit");
}

#[test]
fn test_hibernation_never_persists_secret_values_or_url_tokens_in_refs_or_drafts() {
    let base = start_server();
    let env = TestEnv::with_idle("secrets", "1", "3");
    let opened = env.json_ok(&["--session", "sec", "open", &format!("{base}/secrets")]);
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap().clone();
    let pw_ref = ref_of(&refs, "textbox", "", 0);
    let otp_ref = ref_of(&refs, "textbox", "", 1);
    let note_ref = ref_of(&refs, "textbox", "", 2);

    env.json_ok(&["--session", "sec", "fill", &pw_ref, "S3cr3tPass!"]);
    env.json_ok(&["--session", "sec", "fill", &otp_ref, "987654"]);
    env.json_ok(&["--session", "sec", "fill", &note_ref, "hello draft"]);

    env.wait_for_state("sec", "COLD", Duration::from_secs(20));

    let mut raw = Vec::new();
    collect_msgpack_bytes(&env.runtime_dir.join("hibernated"), &mut raw);
    assert!(!raw.is_empty(), "expected persisted hibernation checkpoint");
    let haystack = String::from_utf8_lossy(&raw);
    for forbidden in [
        "S3cr3tPass!",
        "987654",
        "supersecret_tok_999",
        "AbCdEfGhIjKlMnOpQrStUvWx123456",
    ] {
        assert!(
            !haystack.contains(forbidden),
            "hibernation checkpoint leaked secret {forbidden:?}"
        );
    }

    // Rehydrate: non-secret draft is restored, secret fields are empty, and unnamed password ref
    // (`input[name="pw"]`) still recovers after hibernation.
    env.json_ok(&["--session", "sec", "fill", &pw_ref, "NewPass!"]);
    assert_eq!(
        env.eval("sec", "document.querySelector('input[name=\"note\"]').value"),
        "hello draft"
    );
    assert_eq!(
        env.eval("sec", "document.querySelector('input[name=\"otp\"]').value"),
        ""
    );
    assert_eq!(
        env.eval("sec", "document.querySelector('input[name=\"pw\"]').value"),
        "NewPass!"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn test_webkit_same_url_reload_does_not_follow_position() {
    let base = start_server();
    let env = TestEnv::with_idle("wk-reload", "600", "600");

    // 1. `/reload-gone`: `@2` was "Beta"; after same-URL reload, `@2` is "Alpha" and "Beta" is gone.
    let opened = env.json_ok(&[
        "--engine",
        "webkit",
        "--session",
        "g",
        "open",
        &format!("{base}/reload-gone"),
    ]);
    assert_eq!(opened["data"]["payload"]["refs"][1]["name"], "Beta");
    env.json_ok(&["--session", "g", "eval", "location.reload()"]);
    for _ in 0..40 {
        let v = env.json(&["--session", "g", "eval", "document.body ? document.body.innerText : ''"]);
        if v["data"]["payload"].as_str().unwrap_or("").contains("Gamma") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let gone = env.json(&["--session", "g", "--timeout", "800", "click", "@2"]);
    assert_eq!(gone["error"]["code"], "STALE_REF", "{gone:#}");
    assert_eq!(env.eval("g", "document.title"), "Refs After");

    // 2. `/reload-inbox`: `@1` was "Archive" (Mail A); after same-URL reload, Mail B is prepended.
    let opened = env.json_ok(&[
        "--engine",
        "webkit",
        "--session",
        "i",
        "open",
        &format!("{base}/reload-inbox"),
    ]);
    assert_eq!(opened["data"]["payload"]["refs"][0]["name"], "Archive");
    env.json_ok(&["--session", "i", "eval", "location.reload()"]);
    for _ in 0..40 {
        let v = env.json(&["--session", "i", "eval", "document.body ? document.body.innerText : ''"]);
        if v["data"]["payload"].as_str().unwrap_or("").contains("Mail B") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let ambig = env.json(&["--session", "i", "--timeout", "800", "click", "@1"]);
    assert_eq!(ambig["error"]["code"], "STALE_REF", "{ambig:#}");
    assert_eq!(env.eval("i", "window.__archived === undefined"), true);

    // 3. `/anchored`: stable anchored refs recover across same-URL reload on WebKit.
    let opened = env.json_ok(&[
        "--engine",
        "webkit",
        "--session",
        "k",
        "open",
        &format!("{base}/anchored"),
    ]);
    let refs = opened["data"]["payload"]["refs"].as_array().unwrap().clone();
    let archive_r2 = ref_of(&refs, "button", "Archive", 1);
    let email_input = ref_of(&refs, "textbox", "", 0);
    let pos_icon_btn = ref_of(&refs, "button", "", 1);
    env.json_ok(&["--session", "k", "eval", "location.reload()"]);
    std::thread::sleep(std::time::Duration::from_millis(400));
    // Test positional unnamed ref FIRST while the pre-reload ref table is still active.
    let pos_err = env.json(&["--session", "k", "--timeout", "800", "click", &pos_icon_btn]);
    assert_eq!(pos_err["error"]["code"], "STALE_REF", "{pos_err:#}");
    env.json_ok(&["--session", "k", "click", &archive_r2]);
    assert_eq!(env.eval("k", "window.__hit"), "archive-r2");
    env.json_ok(&["--session", "k", "fill", &email_input, "wk@example.com"]);
    assert_eq!(
        env.eval("k", "document.querySelector('input[name=\"email\"]').value"),
        "wk@example.com"
    );
}
