//! Integration tests for `playright ci-summary` (Turnkey PR & GitHub Step Summary Generator, v1.4.0).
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
            "playright-ci-summary-it-{tag}-{}-{id:x}",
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
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env_remove("GITHUB_STEP_SUMMARY");
        cmd
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ci_summary_aggregates_results_audits_visual_heals_and_redacts_secrets() {
    let ws = TempWorkspace::new("aggregate");
    let secret = concat!("super", "secret123");

    // Base run: 2 passing tests, clean audits & visual.
    ws.write_json(
        "base/results.json",
        &json!({
            "stats": { "passed": 2, "failed": 0, "skipped": 0 },
            "tests": [
                {
                    "file": "tests/checkout.spec.ts",
                    "title": "completes checkout",
                    "titlePath": ["Checkout", "completes checkout"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 140
                },
                {
                    "file": "tests/home.spec.ts",
                    "title": "loads home",
                    "titlePath": ["Home", "loads home"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 100
                }
            ]
        }),
    );
    ws.write_json(
        "base/playright-audit.json",
        &json!({
            "a11y": { "violations": [] },
            "perf": { "metrics": { "lcpMs": 1100.0, "cls": 0.01 } },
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

    // Head run: 1 failed test (with secret URL), 1 passed, 1 skipped, new a11y + security + CWV perf regression,
    // 1 pending visual diff, and 1 heal entry with 2 suggestions containing secret URL.
    ws.write_json(
        "head/results.json",
        &json!({
            "stats": { "passed": 1, "failed": 1, "skipped": 1 },
            "tests": [
                {
                    "file": "tests/checkout.spec.ts",
                    "title": "completes checkout",
                    "titlePath": ["Checkout", "completes checkout"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "failed",
                    "retry": 0,
                    "durationMs": 220,
                    "errorMessage": format!("500 at https://api.example.com/pay?token={secret}")
                },
                {
                    "file": "tests/home.spec.ts",
                    "title": "loads home",
                    "titlePath": ["Home", "loads home"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 110
                },
                {
                    "file": "tests/beta.spec.ts",
                    "title": "experimental flow",
                    "titlePath": ["Beta", "experimental flow"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "skipped",
                    "retry": 0,
                    "durationMs": 0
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
                        "id": "color-contrast",
                        "impact": "serious",
                        "help": "Elements must meet minimum color contrast ratio"
                    }
                ]
            },
            "perf": { "metrics": { "lcpMs": 2400.0, "cls": 0.12 } },
            "security": {
                "findings": [
                    {
                        "id": "secret-in-url",
                        "severity": "high",
                        "message": "Sensitive token in URL",
                        "url": format!("https://app.example.com/auth?token={secret}")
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
                    "id": "vis-1",
                    "test_title": "Home > hero matches baseline",
                    "file": "tests/home.spec.ts",
                    "line": 10,
                    "project": "chromium",
                    "expected_path": "tests/__snapshots__/hero.png",
                    "actual_path": "test-results/hero-actual.png",
                    "is_new_baseline": false,
                    "diff_pixels": 300,
                    "diff_ratio": 0.15,
                    "status": "pending"
                }
            ]
        }),
    );
    ws.write_json(
        "head/.playright-heal.json",
        &json!({
            "schema_version": 1,
            "entries": [
                {
                    "file": "tests/checkout.spec.ts",
                    "line": 24,
                    "test_title": "Checkout > completes checkout",
                    "original_locator": format!("page.locator('a[href=\"https://api.example.com/pay?token={secret}\"]')"),
                    "suggestions": [
                        {
                            "locator_expr": "page.getByRole('button', { name: 'Pay Now' })",
                            "confidence": 0.94,
                            "reason": "Matched role=button and accessible name"
                        },
                        {
                            "locator_expr": "page.getByTestId('pay-submit')",
                            "confidence": 0.88,
                            "reason": "Matched data-testid"
                        }
                    ]
                }
            ]
        }),
    );

    let out = ws
        .cli()
        .args([
            "ci-summary",
            "head",
            "--base",
            "base",
            "--title",
            "PR #999 Summary",
            "--json",
            "--fail-on-regression",
        ])
        .output()
        .expect("run playright ci-summary");

    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 with --fail-on-regression, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !ws.0.join(".rt/playrightd.sock").exists(),
        "playright ci-summary must not start playrightd"
    );

    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout_str.contains(secret),
        "ci-summary --json leaked secret `{secret}`:\n{stdout_str}"
    );

    let parsed: Value = serde_json::from_str(&stdout_str).expect("parse ci-summary JSON");
    assert_eq!(parsed["title"].as_str(), Some("PR #999 Summary"));
    assert_eq!(parsed["hasRegressions"].as_bool(), Some(true));
    assert_eq!(parsed["redacted"].as_bool(), Some(true));
    assert_eq!(parsed["tests"]["total"].as_u64(), Some(3));
    assert_eq!(parsed["tests"]["passed"].as_u64(), Some(1));
    assert_eq!(parsed["tests"]["failed"].as_u64(), Some(1));
    assert_eq!(parsed["tests"]["skipped"].as_u64(), Some(1));
    assert_eq!(parsed["audits"]["a11yViolations"].as_u64(), Some(1));
    assert_eq!(parsed["audits"]["securityFindings"].as_u64(), Some(1));
    assert_eq!(parsed["visual"]["pendingDiffs"].as_u64(), Some(1));
    assert_eq!(parsed["heal"]["entries"].as_u64(), Some(1));
    assert_eq!(parsed["heal"]["suggestions"].as_u64(), Some(2));
    assert_eq!(
        parsed["comparison"]["summary"]["hasRegressions"].as_bool(),
        Some(true)
    );
}

#[test]
fn ci_summary_markdown_out_and_step_summary_enforce_0600_and_reject_symlinks() {
    let ws = TempWorkspace::new("step-summary");

    ws.write_json(
        "head/results.json",
        &json!({
            "stats": { "passed": 2, "failed": 0, "skipped": 0 },
            "tests": [
                {
                    "file": "tests/app.spec.ts",
                    "title": "loads home",
                    "titlePath": ["App", "loads home"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 95
                },
                {
                    "file": "tests/app.spec.ts",
                    "title": "navigates pricing",
                    "titlePath": ["App", "navigates pricing"],
                    "projectName": "chromium",
                    "engine": "chromium",
                    "status": "passed",
                    "retry": 0,
                    "durationMs": 110
                }
            ]
        }),
    );

    let out_file = ws.0.join("reports/summary.md");
    let step_summary_file = ws.0.join("step-summary.md");
    fs::write(&step_summary_file, "<!-- existing header -->\n").unwrap();

    let out = ws
        .cli()
        .env("GITHUB_STEP_SUMMARY", &step_summary_file)
        .args([
            "ci-summary",
            "head",
            "--title",
            "Clean Build Summary",
            "--markdown",
            "--out",
            out_file.to_str().unwrap(),
            "--step-summary",
            "--fail-on-regression",
        ])
        .output()
        .expect("run playright ci-summary --markdown --out --step-summary");

    assert!(
        out.status.success(),
        "expected exit 0 on clean run, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_file.is_file(), "expected --out file at {}", out_file.display());

    let out_md = fs::read_to_string(&out_file).expect("read --out markdown");
    assert!(
        out_md.contains("Clean Build Summary") && out_md.contains('#'),
        "expected PR Markdown with title, got:\n{out_md}"
    );

    let step_md = fs::read_to_string(&step_summary_file).expect("read GITHUB_STEP_SUMMARY");
    assert!(
        step_md.contains("<!-- existing header -->") && step_md.contains("Clean Build Summary"),
        "expected Markdown appended to GITHUB_STEP_SUMMARY, got:\n{step_md}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mode = fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "expected 0600 permissions on --out file, got {mode:o}"
        );

        // Symlink rejection for --out
        let victim_out = ws.0.join("victim-out.txt");
        fs::write(&victim_out, "KEEP_OUT").unwrap();
        let evil_out = ws.0.join("evil-out.md");
        symlink(&victim_out, &evil_out).expect("create symlink for --out");

        let sym_out = ws
            .cli()
            .args([
                "ci-summary",
                "head",
                "--markdown",
                "--out",
                evil_out.to_str().unwrap(),
            ])
            .output()
            .expect("run ci-summary --out <symlink>");
        assert!(
            !sym_out.status.success(),
            "ci-summary --out must reject symlink destination"
        );
        assert_eq!(
            fs::read_to_string(&victim_out).unwrap(),
            "KEEP_OUT",
            "symlink target of --out must not be modified"
        );

        // Symlink rejection for GITHUB_STEP_SUMMARY
        let victim_step = ws.0.join("victim-step.txt");
        fs::write(&victim_step, "KEEP_STEP").unwrap();
        let evil_step = ws.0.join("evil-step.md");
        symlink(&victim_step, &evil_step).expect("create symlink for GITHUB_STEP_SUMMARY");

        let sym_step = ws
            .cli()
            .env("GITHUB_STEP_SUMMARY", &evil_step)
            .args(["ci-summary", "head", "--markdown", "--step-summary"])
            .output()
            .expect("run ci-summary --step-summary with symlinked GITHUB_STEP_SUMMARY");
        assert!(
            !sym_step.status.success(),
            "ci-summary --step-summary must reject symlinked GITHUB_STEP_SUMMARY"
        );
        assert_eq!(
            fs::read_to_string(&victim_step).unwrap(),
            "KEEP_STEP",
            "symlink target of GITHUB_STEP_SUMMARY must not be modified"
        );
    }
}

#[test]
fn ci_summary_markdown_emits_verified_pr_suggestion_fences_vs_unverified_badges() {
    let ws = TempWorkspace::new("verified-pr-suggestions");
    ws.write_json(
        "head/results.json",
        &json!({
            "stats": { "passed": 0, "failed": 1, "skipped": 0 },
            "tests": [{
                "file": "tests/checkout.spec.ts",
                "title": "pays order",
                "titlePath": ["Checkout", "pays order"],
                "projectName": "chromium",
                "engine": "chromium",
                "status": "failed",
                "retry": 0,
                "durationMs": 120
            }]
        }),
    );
    ws.write_json(
        "head/.playright-heal-verified.json",
        &json!({
            "schema_version": 1,
            "entries": [
                {
                    "file": "tests/checkout.spec.ts",
                    "line": 14,
                    "test_title": "Checkout > pays order",
                    "original_locator": "getByRole('button', { name: 'Submit' })",
                    "verified": true,
                    "verified_locator": "getByRole('button', { name: 'Pay Now' })",
                    "verified_after_line": "  await page.getByRole('button', { name: 'Pay Now' }).click();",
                    "verification_attempts": 1,
                    "suggestions": [{
                        "locator_expr": "getByRole('button', { name: 'Pay Now' })",
                        "confidence": 0.96,
                        "reason": "role+name",
                        "verified": true
                    }]
                },
                {
                    "file": "tests/legacy.spec.ts",
                    "line": 22,
                    "test_title": "legacy banner",
                    "original_locator": "getByText('Old')",
                    "suggestions": [{
                        "locator_expr": "getByText('New')",
                        "confidence": 0.81,
                        "reason": "text"
                    }]
                }
            ]
        }),
    );

    let out = ws
        .cli()
        .args(["ci-summary", "head", "--markdown"])
        .output()
        .expect("run ci-summary --markdown");
    assert!(out.status.success());
    let md = String::from_utf8_lossy(&out.stdout);
    assert!(
        md.contains("**[Verified PASS]** `tests/checkout.spec.ts` (`L14-L14`)"),
        "expected [Verified PASS] badge in:\n{md}"
    );
    assert!(
        md.contains("```suggestion\n  await page.getByRole('button', { name: 'Pay Now' }).click();\n```"),
        "expected GitHub suggestion block in:\n{md}"
    );
    assert!(
        md.contains("**[Unverified]** `tests/legacy.spec.ts` (`L22-L22`)"),
        "expected [Unverified] badge in:\n{md}"
    );
}
