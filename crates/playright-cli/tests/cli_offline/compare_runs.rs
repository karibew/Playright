//! Integration tests for `playright compare <base> <head>` (Unified Regression Diff Engine, v1.1.0).
//!
//! Runs purely offline against the compiled `playright` binary without starting `playrightd`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "playright-compare-it-{tag}-{}-{id:x}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp workspace");
        let canon = fs::canonicalize(&dir).unwrap_or(dir);
        Self(canon)
    }

    fn write_json(&self, rel: &str, val: &Value) -> PathBuf {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&full, serde_json::to_string_pretty(val).unwrap()).expect("write json fixture");
        full
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.0)
            .env("PLAYRIGHT_RUNTIME_DIR", self.0.join(".rt"))
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1");
        cmd
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn compare_detects_status_perf_a11y_security_visual_regressions_and_redacts_secrets() {
    let ws = TempWorkspace::new("regressions");
    let secret = concat!("super", "secret123");

    // Base run: checkout & search pass, login fails, clean a11y/security/visual, fast CWV.
    ws.write_json(
        "base/results.json",
        &json!({
            "stats": { "passed": 2, "failed": 1, "skipped": 0 },
            "tests": [
                {
                    "file": "tests/checkout.spec.ts",
                    "title": "completes payment",
                    "titlePath": ["Checkout", "completes payment"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 120
                },
                {
                    "file": "tests/login.spec.ts",
                    "title": "signs in",
                    "titlePath": ["Login", "signs in"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "failed",
                    "retry": 0,
                    "durationMs": 200,
                    "errorMessage": "Timed out waiting for dashboard"
                },
                {
                    "file": "tests/search.spec.ts",
                    "title": "renders results",
                    "titlePath": ["Search", "renders results"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 200
                }
            ]
        }),
    );
    ws.write_json(
        "base/playright-audit.json",
        &json!({
            "a11y": { "violations": [] },
            "perf": {
                "metrics": {
                    "lcpMs": 1200.0,
                    "cls": 0.02,
                    "fcpMs": 600.0,
                    "ttfbMs": 120.0
                }
            },
            "security": { "findings": [] }
        }),
    );
    ws.write_json(
        "base/.playright-visual.json",
        &json!({
            "version": 1,
            "generated_at_ms": 1700000000000u64,
            "workspace_root": ws.0.to_string_lossy(),
            "items": []
        }),
    );

    // Head run: checkout regresses (with secret URL in error), login fixed, search slowed (+450ms / +225%),
    // profile added, LCP & CLS regress, 1 new a11y violation, 1 new security finding with ?token=secret, 1 new visual diff.
    ws.write_json(
        "head/results.json",
        &json!({
            "stats": { "passed": 3, "failed": 1, "skipped": 0 },
            "tests": [
                {
                    "file": "tests/checkout.spec.ts",
                    "title": "completes payment",
                    "titlePath": ["Checkout", "completes payment"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "failed",
                    "retry": 0,
                    "durationMs": 180,
                    "errorMessage": format!("500 at https://api.example.com/pay?token={secret}")
                },
                {
                    "file": "tests/login.spec.ts",
                    "title": "signs in",
                    "titlePath": ["Login", "signs in"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 190
                },
                {
                    "file": "tests/search.spec.ts",
                    "title": "renders results",
                    "titlePath": ["Search", "renders results"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 650
                },
                {
                    "file": "tests/profile.spec.ts",
                    "title": "loads avatar",
                    "titlePath": ["Profile", "loads avatar"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 95
                }
            ]
        }),
    );
    ws.write_json(
        "head/playright-audit.json",
        &json!({
            "a11y": {
                "violations": [
                    {
                        "id": "image-alt",
                        "impact": "serious",
                        "help": "Images must have alternate text"
                    }
                ]
            },
            "perf": {
                "metrics": {
                    "lcpMs": 2100.0,
                    "cls": 0.14,
                    "fcpMs": 610.0,
                    "ttfbMs": 125.0
                }
            },
            "security": {
                "findings": [
                    {
                        "id": "secret-in-url",
                        "severity": "high",
                        "message": "Sensitive token parameter exposed in URL",
                        "url": format!("https://app.example.com/callback?token={secret}")
                    }
                ]
            }
        }),
    );
    ws.write_json(
        "head/.playright-visual.json",
        &json!({
            "version": 1,
            "generated_at_ms": 1700000005000u64,
            "workspace_root": ws.0.to_string_lossy(),
            "items": [
                {
                    "id": "v001",
                    "test_title": "Hero > matches baseline",
                    "file": "tests/home.spec.ts",
                    "line": 12,
                    "project": "chromium",
                    "expected_path": "tests/__snapshots__/hero.png",
                    "actual_path": "test-results/hero-actual.png",
                    "is_new_baseline": false,
                    "diff_pixels": 420,
                    "diff_ratio": 0.18,
                    "status": "pending"
                }
            ]
        }),
    );

    let out = ws
        .cli()
        .args(["compare", "base", "head", "--json", "--fail-on-regression"])
        .output()
        .expect("run playright compare --json --fail-on-regression");

    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 with --fail-on-regression, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ws.0.join(".rt/playrightd.sock").exists(),
        "playright compare must not start playrightd"
    );

    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout_str.contains(secret),
        "compare --json leaked secret `{secret}`:\n{stdout_str}"
    );

    let parsed: Value = serde_json::from_str(&stdout_str).expect("parse compare JSON report");
    let summary = &parsed["summary"];
    assert_eq!(summary["hasRegressions"].as_bool(), Some(true));
    assert_eq!(summary["statusRegressions"].as_u64(), Some(1));
    assert_eq!(summary["fixedTests"].as_u64(), Some(1));
    assert_eq!(summary["addedTests"].as_u64(), Some(1));
    assert_eq!(summary["durationRegressions"].as_u64(), Some(1));
    assert_eq!(summary["newA11yViolations"].as_u64(), Some(1));
    assert_eq!(summary["newSecurityFindings"].as_u64(), Some(1));
    assert!(
        summary["perfRegressions"].as_u64().unwrap_or(0) >= 2,
        "expected >= 2 CWV perf regressions (LCP + CLS), got: {parsed}"
    );
    assert_eq!(summary["newVisualDiffs"].as_u64(), Some(1));
    assert!(summary["totalRegressions"].as_u64().unwrap_or(0) >= 6);
}

#[test]
fn compare_markdown_out_file_enforces_0600_and_rejects_symlinks() {
    let ws = TempWorkspace::new("markdown-out");

    // Base has a failing test; head fixes it and is faster -> 0 regressions.
    ws.write_json(
        "base/results.json",
        &json!({
            "tests": [
                {
                    "file": "tests/app.spec.ts",
                    "title": "loads home",
                    "titlePath": ["App", "loads home"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "failed",
                    "retry": 0,
                    "durationMs": 300
                }
            ]
        }),
    );
    ws.write_json(
        "head/results.json",
        &json!({
            "tests": [
                {
                    "file": "tests/app.spec.ts",
                    "title": "loads home",
                    "titlePath": ["App", "loads home"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 180
                }
            ]
        }),
    );

    let out_file = ws.0.join("reports/compare.md");
    let out = ws
        .cli()
        .args([
            "compare",
            "base",
            "head",
            "--markdown",
            "--out",
            out_file.to_str().unwrap(),
            "--fail-on-regression",
        ])
        .output()
        .expect("run playright compare --markdown --out");

    assert!(
        out.status.success(),
        "expected exit 0 on clean/improved run, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_file.is_file(), "expected markdown report at {}", out_file.display());

    let md = fs::read_to_string(&out_file).expect("read markdown report");
    assert!(
        md.contains('#') && (md.contains("Fixed") || md.contains("fixed")),
        "expected PR-ready Markdown report mentioning fixed test, got:\n{md}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mode = fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "expected 0600 permissions on --out report, got {mode:o}"
        );

        let victim = ws.0.join("victim.txt");
        fs::write(&victim, "DO_NOT_OVERWRITE").unwrap();
        let evil_link = ws.0.join("evil-link.md");
        symlink(&victim, &evil_link).expect("create symlink target");

        let sym_out = ws
            .cli()
            .args([
                "compare",
                "base",
                "head",
                "--markdown",
                "--out",
                evil_link.to_str().unwrap(),
            ])
            .output()
            .expect("run playright compare --out <symlink>");
        assert!(
            !sym_out.status.success(),
            "compare --out must reject symlink destination"
        );
        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "DO_NOT_OVERWRITE",
            "symlink target file must not be modified"
        );
    }
}
