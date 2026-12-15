//! Integration tests for GitHub issue #136:
//! - `playright review --json` (manifest & `results.json` loading without starting daemon)
//! - `playright review` local HTTP server: `GET /`, `GET /api/state`, `GET /api/image/<id>/<kind>`,
//!   `POST /api/accept`, `POST /api/undo`, `POST /api/reject`, and CSRF `403 Forbidden` rejection.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "playright-visual-review-it-{tag}-{}-{id:x}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp workspace");
        let canon = fs::canonicalize(&dir).unwrap_or(dir);
        Self(canon)
    }

    fn write_text(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&full, content).expect("write fixture");
        full
    }

    fn write_png(&self, rel: &str, w: u32, h: u32, rgba: [u8; 4]) -> PathBuf {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        img.save(&full).expect("save png fixture");
        full
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.0)
            .env("PLAYRIGHT_RUNTIME_DIR", self.0.join(".rt"))
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env("PLAYRIGHT_REVIEW_NO_OPEN", "1")
            .env_remove("PLAYWRIGHT_HTML_HOST")
            .env_remove("PLAYWRIGHT_HTML_PORT");
        cmd
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (u16, String, Vec<u8>) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("connect to Visual Review server");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();

    let payload = body.unwrap_or(&[]);
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n"
    );
    if !payload.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !payload.is_empty() {
        stream.write_all(payload).unwrap();
    }

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("malformed HTTP response");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body_bytes = raw[split + 4..].to_vec();
    let status: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head, body_bytes)
}

fn parse_bound_port(line: &str) -> Option<u16> {
    let marker = "http://127.0.0.1:";
    let idx = line.find(marker)?;
    let rest = &line[idx + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().ok()
}

fn write_sample_manifest(ws: &TempWorkspace) -> (PathBuf, PathBuf, PathBuf, String) {
    let exp = ws.write_png("tests/__snapshots__/hero.png", 4, 4, [10, 20, 30, 255]);
    let act = ws.write_png("test-results/hero-actual.png", 4, 4, [240, 20, 30, 255]);
    let diff = ws.write_png("test-results/hero-diff.png", 4, 4, [255, 0, 255, 255]);
    let id = "a1b2c3d4e5f60708".to_string();

    let manifest = json!({
        "version": 1,
        "generated_at_ms": 1700000000000u64,
        "workspace_root": ws.0.to_string_lossy(),
        "items": [
            {
                "id": id,
                "test_title": "Home > hero matches baseline",
                "file": ws.0.join("tests/home.spec.ts").to_string_lossy(),
                "line": 14,
                "project": "chromium",
                "error_message": "Screenshot mismatch (100% pixels differ)",
                "expected_path": exp.to_string_lossy(),
                "actual_path": act.to_string_lossy(),
                "diff_path": diff.to_string_lossy(),
                "is_new_baseline": false,
                "expected_size": [4, 4],
                "actual_size": [4, 4],
                "diff_pixels": 16,
                "diff_ratio": 1.0,
                "status": "pending"
            }
        ]
    });
    ws.write_text(
        "test-results/.playright-visual.json",
        &serde_json::to_string_pretty(&manifest).unwrap(),
    );
    (exp, act, diff, id)
}

#[test]
fn review_json_prints_manifest_and_loads_results_json_without_daemon() {
    let ws = TempWorkspace::new("json");
    let (exp, act, diff, id) = write_sample_manifest(&ws);

    let out = ws
        .cli()
        .args(["review", "--json"])
        .output()
        .expect("run playright review --json");
    assert!(
        out.status.success(),
        "playright review --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ws.0.join(".rt/playrightd.sock").exists(),
        "playright review must not start playrightd"
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse review JSON");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["items"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["items"][0]["id"], id);
    assert_eq!(parsed["items"][0]["status"], "pending");
    assert!(
        parsed.get("matrix").is_none(),
        "non-matrix manifest must omit matrix summary"
    );
    assert!(
        parsed.get("matrix_groups").is_none(),
        "non-matrix manifest must omit matrix_groups"
    );

    // Also test loading from a PlayRight results.json file directly.
    let results_json = json!({
        "tests": [
            {
                "type": "test_result",
                "file": ws.0.join("tests/home.spec.ts").to_string_lossy(),
                "line": 14,
                "title": "hero matches baseline",
                "titlePath": ["Home", "hero matches baseline"],
                "projectName": "chromium",
                "engine": "chromium",
                "status": "failed",
                "durationMs": 55,
                "errorMessage": "Visual diff failed",
                "diffPaths": {
                    "expected": exp.to_string_lossy(),
                    "actual": act.to_string_lossy(),
                    "diff": diff.to_string_lossy()
                }
            }
        ]
    });
    let results_path = ws.write_text(
        "test-results/results.json",
        &serde_json::to_string_pretty(&results_json).unwrap(),
    );
    let res_out = ws
        .cli()
        .args(["review", results_path.to_str().unwrap(), "--json"])
        .output()
        .expect("run playright review results.json --json");
    assert!(
        res_out.status.success(),
        "playright review results.json --json failed: {}",
        String::from_utf8_lossy(&res_out.stderr)
    );
    let from_results: Value =
        serde_json::from_slice(&res_out.stdout).expect("parse results.json review output");
    assert_eq!(from_results["items"].as_array().unwrap().len(), 1);
    assert_eq!(from_results["items"][0]["diff_pixels"], 16);
    assert_eq!(from_results["items"][0]["diff_ratio"], 1.0);
}

#[test]
fn review_http_server_supports_inspect_accept_undo_reject_and_csrf_guard() {
    let ws = TempWorkspace::new("http");
    let (exp, act, _diff, id) = write_sample_manifest(&ws);
    let orig_expected_bytes = fs::read(&exp).unwrap();
    let actual_bytes = fs::read(&act).unwrap();
    assert_ne!(orig_expected_bytes, actual_bytes);

    let mut child = ws
        .cli()
        .args(["review", "--host", "127.0.0.1", "--port", "0", "--no-open"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright review server");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read listening URL line");
    let _guard = ChildGuard(child);

    let port = parse_bound_port(&line)
        .unwrap_or_else(|| panic!("could not parse bound port from line: {line:?}"));

    // 1. GET / serves self-contained HTML with CSP and zero innerHTML.
    let (status, head, body) = http_request(port, "GET", "/", &[], None);
    assert_eq!(status, 200);
    assert!(head.contains("Content-Security-Policy:"));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("Visual Review"));
    assert!(!html.contains("innerHTML"));

    // 2. GET /api/state returns manifest state.
    let (status, _head, body) = http_request(port, "GET", "/api/state", &[], None);
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["counts"]["total"], 1);
    assert_eq!(st["counts"]["pending"], 1);

    // 3. GET /api/image/<id>/expected and /actual serve raw PNG bytes with sandbox CSP.
    let (status, head, img_bytes) =
        http_request(port, "GET", &format!("/api/image/{id}/expected"), &[], None);
    assert_eq!(status, 200);
    assert!(head.contains("Content-Type: image/png"));
    assert!(head.contains("Content-Security-Policy: sandbox"));
    assert_eq!(img_bytes, orig_expected_bytes);

    let (status, _head, img_bytes) =
        http_request(port, "GET", &format!("/api/image/{id}/actual"), &[], None);
    assert_eq!(status, 200);
    assert_eq!(img_bytes, actual_bytes);

    // 4. CSRF protection rejects cross-origin & cross-site POSTs with 403.
    let accept_body = serde_json::to_vec(&json!({ "id": id })).unwrap();
    let (status, _head, _body) = http_request(
        port,
        "POST",
        "/api/accept",
        &[("Origin", "https://evil.example")],
        Some(&accept_body),
    );
    assert_eq!(status, 403);

    let (status, _head, _body) = http_request(
        port,
        "POST",
        "/api/accept",
        &[("Sec-Fetch-Site", "cross-site")],
        Some(&accept_body),
    );
    assert_eq!(status, 403);
    assert_eq!(fs::read(&exp).unwrap(), orig_expected_bytes);

    // 5. Same-origin POST /api/accept overwrites baseline and creates backup.
    let same_origin = format!("http://127.0.0.1:{port}");
    let (status, _head, body) = http_request(
        port,
        "POST",
        "/api/accept",
        &[("Origin", &same_origin), ("Sec-Fetch-Site", "same-origin")],
        Some(&accept_body),
    );
    assert_eq!(status, 200);
    let accepted_state: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(accepted_state["counts"]["accepted"], 1);
    assert_eq!(accepted_state["counts"]["pending"], 0);
    assert_eq!(fs::read(&exp).unwrap(), actual_bytes);

    let backup_path_str = accepted_state["items"][0]["backup_path"]
        .as_str()
        .expect("backup_path recorded");
    assert!(Path::new(backup_path_str).is_file());

    // 6. POST /api/undo restores original baseline bytes and resets status to pending.
    let (status, _head, body) = http_request(
        port,
        "POST",
        "/api/undo",
        &[("Origin", &same_origin), ("Sec-Fetch-Site", "same-origin")],
        Some(&accept_body),
    );
    assert_eq!(status, 200);
    let undone_state: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(undone_state["counts"]["pending"], 1);
    assert_eq!(undone_state["counts"]["accepted"], 0);
    assert_eq!(fs::read(&exp).unwrap(), orig_expected_bytes);

    // 7. POST /api/reject marks item rejected without touching baseline.
    let (status, _head, body) = http_request(
        port,
        "POST",
        "/api/reject",
        &[("Origin", &same_origin), ("Sec-Fetch-Site", "same-origin")],
        Some(&accept_body),
    );
    assert_eq!(status, 200);
    let rejected_state: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rejected_state["counts"]["rejected"], 1);
    assert_eq!(rejected_state["counts"]["pending"], 0);
    assert_eq!(fs::read(&exp).unwrap(), orig_expected_bytes);
}

struct MatrixFixtureCell {
    expected: PathBuf,
    orig_expected_bytes: Vec<u8>,
    actual_bytes: Vec<u8>,
}

fn write_matrix_manifest(ws: &TempWorkspace) -> Vec<MatrixFixtureCell> {
    let specs = [
        ("m001", "desktop-light-chromium", "desktop", 1280u32, 720u32, "light", "chromium", "hero", [10, 20, 30, 255], [200, 20, 30, 255]),
        ("m002", "desktop-dark-chromium", "desktop", 1280, 720, "dark", "chromium", "hero", [20, 30, 40, 255], [210, 30, 40, 255]),
        ("m003", "mobile-light-webkit", "mobile", 390, 844, "light", "webkit", "hero", [30, 40, 50, 255], [220, 40, 50, 255]),
        ("m004", "mobile-dark-webkit", "mobile", 390, 844, "dark", "webkit", "hero", [40, 50, 60, 255], [230, 50, 60, 255]),
        ("m005", "desktop-light-chromium", "desktop", 1280, 720, "light", "chromium", "footer", [50, 60, 70, 255], [240, 60, 70, 255]),
        ("m006", "mobile-dark-webkit", "mobile", 390, 844, "dark", "webkit", "footer", [60, 70, 80, 255], [250, 70, 80, 255]),
    ];

    let mut items = Vec::new();
    let mut fixtures = Vec::new();
    for (id, cell_id, vp, w, h, theme, engine, snap, exp_rgba, act_rgba) in specs {
        let exp = ws.write_png(
            &format!("tests/__snapshots__/home.spec.ts/{cell_id}-{snap}.png"),
            4,
            4,
            exp_rgba,
        );
        let act = ws.write_png(
            &format!("test-results/{cell_id}-{snap}-actual.png"),
            4,
            4,
            act_rgba,
        );
        let diff = ws.write_png(
            &format!("test-results/{cell_id}-{snap}-diff.png"),
            4,
            4,
            [255, 0, 255, 255],
        );
        let orig_expected_bytes = fs::read(&exp).unwrap();
        let actual_bytes = fs::read(&act).unwrap();
        assert_ne!(orig_expected_bytes, actual_bytes);

        items.push(json!({
            "id": id,
            "test_title": format!("Home > {snap} matches baseline"),
            "file": ws.0.join("tests/home.spec.ts").to_string_lossy(),
            "line": if snap == "hero" { 14 } else { 28 },
            "project": cell_id,
            "expected_path": exp.to_string_lossy(),
            "actual_path": act.to_string_lossy(),
            "diff_path": diff.to_string_lossy(),
            "is_new_baseline": false,
            "expected_size": [4, 4],
            "actual_size": [4, 4],
            "diff_pixels": 16,
            "diff_ratio": 1.0,
            "status": "pending",
            "matrix": {
                "id": cell_id,
                "viewport": vp,
                "width": w,
                "height": h,
                "theme": theme,
                "engine": engine
            },
            "snapshot_name": snap
        }));

        fixtures.push(MatrixFixtureCell {
            expected: exp,
            orig_expected_bytes,
            actual_bytes,
        });
    }

    let manifest = json!({
        "version": 1,
        "generated_at_ms": 1700000000000u64,
        "workspace_root": ws.0.to_string_lossy(),
        "matrix": {
            "viewports": ["desktop", "mobile"],
            "themes": ["light", "dark"],
            "engines": ["chromium", "webkit"]
        },
        "items": items
    });
    ws.write_text(
        "test-results/.playright-visual.json",
        &serde_json::to_string_pretty(&manifest).unwrap(),
    );
    fixtures
}

#[test]
fn review_matrix_json_groups_variants_across_viewports_themes_and_engines() {
    let ws = TempWorkspace::new("matrix-json");
    let _fixtures = write_matrix_manifest(&ws);

    let out = ws
        .cli()
        .args(["review", "--json"])
        .output()
        .expect("run playright review --json on matrix manifest");
    assert!(
        out.status.success(),
        "playright review --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ws.0.join(".rt/playrightd.sock").exists(),
        "playright review must not start playrightd"
    );

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse matrix review JSON");
    assert_eq!(parsed["matrix"]["viewports"], json!(["desktop", "mobile"]));
    assert_eq!(parsed["matrix"]["themes"], json!(["light", "dark"]));
    assert_eq!(parsed["matrix"]["engines"], json!(["chromium", "webkit"]));

    let groups = parsed["matrix_groups"]
        .as_array()
        .expect("matrix_groups array present");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["snapshot_name"], "hero");
    assert_eq!(groups[0]["item_ids"], json!(["m001", "m002", "m003", "m004"]));
    assert_eq!(groups[0]["pending"], 4);
    assert_eq!(groups[1]["snapshot_name"], "footer");
    assert_eq!(groups[1]["item_ids"], json!(["m005", "m006"]));
    assert_eq!(groups[1]["pending"], 2);
}

#[test]
fn review_matrix_http_server_supports_grid_ui_cell_actions_and_scoped_accept_all() {
    let ws = TempWorkspace::new("matrix-http");
    let fixtures = write_matrix_manifest(&ws);

    let mut child = ws
        .cli()
        .args(["review", "--host", "127.0.0.1", "--port", "0", "--no-open"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn playright review matrix server");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read listening URL line");
    let _guard = ChildGuard(child);

    let port = parse_bound_port(&line)
        .unwrap_or_else(|| panic!("could not parse bound port from line: {line:?}"));
    let same_origin = format!("http://127.0.0.1:{port}");
    let same_origin_hdrs = [
        ("Origin", same_origin.as_str()),
        ("Sec-Fetch-Site", "same-origin"),
    ];

    // 1. HTML includes Matrix Grid mode, CSP header, and zero innerHTML.
    let (status, head, body) = http_request(port, "GET", "/", &[], None);
    assert_eq!(status, 200);
    assert!(head.contains("Content-Security-Policy:"));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("Matrix Grid"));
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("outerHTML"));
    assert!(!html.contains("insertAdjacentHTML"));

    // 2. GET /api/state exposes matrix summary & matrix_groups.
    let (status, _head, body) = http_request(port, "GET", "/api/state", &[], None);
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["counts"]["total"], 6);
    assert_eq!(st["counts"]["pending"], 6);
    assert_eq!(st["matrix"]["viewports"], json!(["desktop", "mobile"]));
    assert_eq!(st["matrix_groups"].as_array().unwrap().len(), 2);

    // 3. Accept single matrix cell (m001: desktop-light-chromium hero).
    let body_m001 = serde_json::to_vec(&json!({ "id": "m001" })).unwrap();
    let (status, _head, body) =
        http_request(port, "POST", "/api/accept", &same_origin_hdrs, Some(&body_m001));
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["counts"]["accepted"], 1);
    assert_eq!(st["matrix_groups"][0]["accepted"], 1);
    assert_eq!(st["matrix_groups"][0]["pending"], 3);
    assert_eq!(fs::read(&fixtures[0].expected).unwrap(), fixtures[0].actual_bytes);
    assert_eq!(
        fs::read(&fixtures[1].expected).unwrap(),
        fixtures[1].orig_expected_bytes
    );

    // 4. Reject single matrix cell (m002: desktop-dark-chromium hero).
    let body_m002 = serde_json::to_vec(&json!({ "id": "m002" })).unwrap();
    let (status, _head, body) =
        http_request(port, "POST", "/api/reject", &same_origin_hdrs, Some(&body_m002));
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["matrix_groups"][0]["rejected"], 1);
    assert_eq!(st["matrix_groups"][0]["pending"], 2);
    assert_eq!(
        fs::read(&fixtures[1].expected).unwrap(),
        fixtures[1].orig_expected_bytes
    );

    // 5. Cross-origin POST /api/accept-all is rejected with 403.
    let accept_mobile = serde_json::to_vec(&json!({ "viewport": "mobile" })).unwrap();
    let (status, _head, _body) = http_request(
        port,
        "POST",
        "/api/accept-all",
        &[("Origin", "https://evil.example")],
        Some(&accept_mobile),
    );
    assert_eq!(status, 403);

    // 5b. Explicit empty ids list in POST /api/accept-all must fail-closed (accept 0 items).
    let empty_ids = serde_json::to_vec(&json!({ "ids": [] })).unwrap();
    let (status, _head, body) = http_request(
        port,
        "POST",
        "/api/accept-all",
        &same_origin_hdrs,
        Some(&empty_ids),
    );
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["accepted_count"], 0);
    assert_eq!(st["counts"]["accepted"], 1);
    assert_eq!(st["counts"]["pending"], 4);

    // 6. Scoped POST /api/accept-all for viewport=mobile accepts all 3 pending mobile cells (m003, m004, m006).
    let (status, _head, body) = http_request(
        port,
        "POST",
        "/api/accept-all",
        &same_origin_hdrs,
        Some(&accept_mobile),
    );
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["accepted_count"], 3);
    assert_eq!(st["counts"]["accepted"], 4);
    assert_eq!(st["counts"]["rejected"], 1);
    assert_eq!(st["counts"]["pending"], 1); // m005 (desktop footer) still pending
    assert_eq!(fs::read(&fixtures[2].expected).unwrap(), fixtures[2].actual_bytes);
    assert_eq!(fs::read(&fixtures[3].expected).unwrap(), fixtures[3].actual_bytes);
    assert_eq!(fs::read(&fixtures[5].expected).unwrap(), fixtures[5].actual_bytes);
    assert_eq!(
        fs::read(&fixtures[4].expected).unwrap(),
        fixtures[4].orig_expected_bytes
    );

    // 7. Undo m003 restores its original baseline bytes and updates matrix group counts.
    let body_m003 = serde_json::to_vec(&json!({ "id": "m003" })).unwrap();
    let (status, _head, body) =
        http_request(port, "POST", "/api/undo", &same_origin_hdrs, Some(&body_m003));
    assert_eq!(status, 200);
    let st: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(st["counts"]["accepted"], 3);
    assert_eq!(st["counts"]["pending"], 2);
    assert_eq!(st["matrix_groups"][0]["accepted"], 2);
    assert_eq!(st["matrix_groups"][0]["pending"], 1);
    assert_eq!(
        fs::read(&fixtures[2].expected).unwrap(),
        fixtures[2].orig_expected_bytes
    );
}
