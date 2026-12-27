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
            "playright-self-heal-it-{tag}-{}-{id:x}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp workspace");
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&full, content).expect("write fixture");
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
        if self.0.join(".rt/playrightd.sock").exists() || self.0.join(".rt/playrightd.pid").exists()
        {
            let _ = self.cli().args(["daemon", "stop"]).output();
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fix_dry_run_previews_diff_without_modifying_files_or_starting_daemon() {
    let ws = TempWorkspace::new("dry-run");
    let spec_src = "\
import { test } from '@crewkit/playright';

test('saves settings', async ({ page }) => {
  await page.getByRole('button', { name: 'Submit' }).click();
  await page.getByText('Legacy Banner').click();
});
";
    let spec_path = ws.write("tests/settings.spec.ts", spec_src);

    let heal_report = json!({
        "schema_version": 1,
        "entries": [
            {
                "file": spec_path.to_string_lossy(),
                "line": 4,
                "test_title": "saves settings",
                "original_locator": "getByRole(\"button\", { name: \"Submit\" })",
                "suggestions": [
                    {
                        "locator_expr": "getByRole('button', { name: 'Save changes' })",
                        "confidence": 0.92,
                        "reason": "same role 'button' with similar accessible name",
                        "role": "button",
                        "name": "Save changes"
                    }
                ]
            },
            {
                "file": spec_path.to_string_lossy(),
                "line": 5,
                "test_title": "saves settings",
                "original_locator": "getByText(\"Legacy Banner\")",
                "suggestions": [
                    {
                        "locator_expr": "getByText('Dashboard')",
                        "confidence": 0.55,
                        "reason": "weak text overlap",
                        "role": "heading",
                        "name": "Dashboard"
                    }
                ]
            }
        ]
    });
    ws.write(
        "test-results/.playright-heal.json",
        &serde_json::to_string_pretty(&heal_report).unwrap(),
    );

    // Human diff preview (default dry-run)
    let human_out = ws.cli().arg("fix").output().expect("run playright fix");
    assert!(
        human_out.status.success(),
        "playright fix failed: {}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    assert!(
        !ws.0.join(".rt/playrightd.sock").exists(),
        "playright fix must not start playrightd"
    );
    let stdout = String::from_utf8_lossy(&human_out.stdout);
    assert!(stdout.contains("-  await page.getByRole('button', { name: 'Submit' }).click();"));
    assert!(stdout.contains("+  await page.getByRole('button', { name: 'Save changes' }).click();"));
    assert!(stdout.contains("92%"));
    assert!(stdout.contains("dry-run"));

    // JSON preview
    let json_out = ws
        .cli()
        .args(["fix", "--dry-run", "--json"])
        .output()
        .expect("run playright fix --dry-run --json");
    assert!(json_out.status.success());
    let payload: Value = serde_json::from_slice(&json_out.stdout).expect("parse fix JSON");
    assert_eq!(payload["applied"], false);
    assert_eq!(payload["total_entries"], 2);
    assert_eq!(payload["matched"], 1);
    assert_eq!(payload["applied_count"], 0);
    assert_eq!(payload["skipped_count"], 1);

    // Spec file must remain untouched
    let on_disk = fs::read_to_string(&spec_path).expect("read spec");
    assert_eq!(on_disk, spec_src);
}

#[test]
fn fix_apply_patches_verified_line_and_skips_edited_line() {
    let ws = TempWorkspace::new("apply");
    let spec_src = "\
import { test } from '@crewkit/playright';

test('checkout flow', async ({ page }) => {
  await page.getByRole('button', { name: 'Submit' }).click();
  await page.getByTestId('already-updated-id').click();
});
";
    let spec_path = ws.write("tests/checkout.spec.ts", spec_src);

    let heal_report = json!({
        "schema_version": 1,
        "entries": [
            {
                "file": spec_path.to_string_lossy(),
                "line": 4,
                "original_locator": "getByRole(\"button\", { name: \"Submit\" })",
                "suggestions": [
                    {
                        "locator_expr": "getByRole('button', { name: 'Save changes' })",
                        "confidence": 0.91,
                        "reason": "same role 'button' with similar accessible name",
                        "role": "button",
                        "name": "Save changes"
                    }
                ]
            },
            {
                "file": spec_path.to_string_lossy(),
                "line": 5,
                "original_locator": "getByTestId(\"old-id\")",
                "suggestions": [
                    {
                        "locator_expr": "getByTestId('new-id')",
                        "confidence": 0.94,
                        "reason": "similar data-testid",
                        "test_id": "new-id"
                    }
                ]
            }
        ]
    });
    let report_path = ws.write(
        "custom-heal.json",
        &serde_json::to_string_pretty(&heal_report).unwrap(),
    );

    let out = ws
        .cli()
        .arg("fix")
        .arg(&report_path)
        .args(["--apply", "--min-confidence", "0.80", "--json"])
        .output()
        .expect("run playright fix --apply");
    assert!(
        out.status.success(),
        "playright fix --apply failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("parse apply JSON");
    assert_eq!(payload["applied"], true);
    assert_eq!(payload["applied_count"], 1);
    assert_eq!(payload["skipped_count"], 1);

    let patched = fs::read_to_string(&spec_path).expect("read patched spec");
    assert!(patched.contains("await page.getByRole('button', { name: 'Save changes' }).click();"));
    assert!(patched.contains("await page.getByTestId('already-updated-id').click();"));
}

#[test]
fn fix_accepts_json_test_report_and_preserves_quote_style() {
    let ws = TempWorkspace::new("json-report");
    let spec_src = "\
import { test } from '@crewkit/playright';

test('login', async ({ page }) => {
  await page.getByTestId(\"checkout-submit\").click();
});
";
    let spec_path = ws.write("tests/login.spec.ts", spec_src);

    let test_report = json!({
        "stats": {
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "interrupted": 0,
            "durationMs": 42
        },
        "config": { "metadata": {} },
        "tests": [
            {
                "type": "test_result",
                "file": spec_path.to_string_lossy(),
                "line": 3,
                "title": "login",
                "titlePath": ["login"],
                "projectName": "chromium",
                "engine": "chromium",
                "status": "failed",
                "durationMs": 42,
                "errorMessage": "Element not found",
                "errorLocation": format!("{}:4:14", spec_path.display()),
                "locator": "getByTestId(\"checkout-submit\")",
                "nearMatches": [
                    {
                        "ref_id": 1,
                        "role": "button",
                        "name": "Place order",
                        "test_id": "checkout-submit-btn"
                    }
                ],
                "telemetryEvents": []
            }
        ]
    });
    let report_path = ws.write(
        "test-results/results.json",
        &serde_json::to_string_pretty(&test_report).unwrap(),
    );

    let out = ws
        .cli()
        .arg("fix")
        .arg(&report_path)
        .args(["--apply", "--min-confidence", "0.75", "--json"])
        .output()
        .expect("run playright fix on results.json");
    assert!(
        out.status.success(),
        "playright fix failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("parse JSON");
    assert_eq!(payload["applied"], true);
    assert_eq!(payload["applied_count"], 1);

    let patched = fs::read_to_string(&spec_path).expect("read patched spec");
    assert!(
        patched.contains("await page.getByTestId(\"checkout-submit-btn\").click();"),
        "expected double-quoted replacement, got:\n{patched}"
    );
}

#[test]
fn fix_apply_rejects_outside_workspace_paths_and_symlinks() {
    let outer = TempWorkspace::new("sec-outer");
    let outside_src = "  await page.getByRole('button', { name: 'Submit' }).click();\n";
    let outside_path = outer.write("outside.spec.ts", outside_src);

    let ws_dir = outer.0.join("workspace");
    fs::create_dir_all(ws_dir.join("tests")).expect("create workspace/tests");
    let inside_src = "  await page.getByRole('button', { name: 'Submit' }).click();\n";
    let inside_path = ws_dir.join("tests/real.spec.ts");
    fs::write(&inside_path, inside_src).expect("write inside spec");

    #[allow(unused_mut)]
    let mut entries = vec![
        json!({
            "file": "../outside.spec.ts",
            "line": 1,
            "original_locator": "getByRole('button', { name: 'Submit' })",
            "suggestions": [{
                "locator_expr": "getByRole('button', { name: 'Pwned' })",
                "confidence": 0.99,
                "reason": "test"
            }]
        }),
        json!({
            "file": outside_path.to_string_lossy(),
            "line": 1,
            "original_locator": "getByRole('button', { name: 'Submit' })",
            "suggestions": [{
                "locator_expr": "getByRole('button', { name: 'Pwned' })",
                "confidence": 0.99,
                "reason": "test"
            }]
        }),
    ];

    #[cfg(unix)]
    {
        let link_path = ws_dir.join("tests/link.spec.ts");
        std::os::unix::fs::symlink(&inside_path, &link_path).expect("create symlink");
        entries.push(json!({
            "file": "tests/link.spec.ts",
            "line": 1,
            "original_locator": "getByRole('button', { name: 'Submit' })",
            "suggestions": [{
                "locator_expr": "getByRole('button', { name: 'Pwned' })",
                "confidence": 0.99,
                "reason": "test"
            }]
        }));
    }

    let heal_path = ws_dir.join("test-results/.playright-heal.json");
    fs::create_dir_all(heal_path.parent().unwrap()).expect("create test-results");
    fs::write(
        &heal_path,
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "entries": entries
        }))
        .unwrap(),
    )
    .expect("write heal report");

    let out = Command::new(env!("CARGO_BIN_EXE_playright"))
        .current_dir(&ws_dir)
        .env("PLAYRIGHT_RUNTIME_DIR", outer.0.join(".rt"))
        .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
        .args(["fix", "--apply", "--json"])
        .output()
        .expect("run playright fix --apply --json");
    assert!(
        out.status.success(),
        "playright fix failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let payload: Value = serde_json::from_slice(&out.stdout).expect("parse JSON");
    assert_eq!(payload["applied_count"], 0);
    assert_eq!(payload["skipped_count"], entries.len());
    assert_eq!(fs::read_to_string(&outside_path).unwrap(), outside_src);
    assert_eq!(fs::read_to_string(&inside_path).unwrap(), inside_src);
}

#[test]
fn fix_verify_rolls_back_spec_atomically_when_candidate_fails_verification() {
    let ws = TempWorkspace::new("verify-rollback");
    let spec_src = "\
import { test } from '@crewkit/playright';

test('failing heal candidate', async ({ page }) => {
  await page.getByRole('button', { name: 'Old Submit' }).click();
});
";
    let spec_path = ws.write("tests/fail.spec.ts", spec_src);
    // Point config to a non-existent test runtime / broken syntax in candidate run so verification fails fast without starting browsers
    let heal_report = json!({
        "schema_version": 1,
        "entries": [{
            "file": "tests/fail.spec.ts",
            "line": 4,
            "test_line": 3,
            "test_title": "nonexistent title that matches 0 tests",
            "original_locator": "getByRole('button', { name: 'Old Submit' })",
            "suggestions": [{
                "locator_expr": "getByRole('button', { name: 'Candidate 1' })",
                "confidence": 0.93,
                "reason": "similar name"
            }]
        }]
    });
    ws.write(
        "test-results/.playright-heal.json",
        &serde_json::to_string_pretty(&heal_report).unwrap(),
    );

    let out = ws
        .cli()
        .args(["fix", "--verify", "--timeout-ms", "3000", "--json"])
        .output()
        .expect("run playright fix --verify --json");
    assert!(
        out.status.success(),
        "playright fix --verify exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("parse JSON");
    assert_eq!(payload["verify"], true);
    assert_eq!(payload["verified_count"], 0);
    assert_eq!(payload["verification_failed_count"], 1);
    assert_eq!(payload["fixes"][0]["status"], "verification_failed");

    // Spec file MUST be atomically restored byte-for-byte to original_src!
    assert_eq!(fs::read_to_string(&spec_path).unwrap(), spec_src);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let verified_file = ws.0.join("test-results/.playright-heal-verified.json");
        assert!(verified_file.is_file());
        let mode = fs::metadata(&verified_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
