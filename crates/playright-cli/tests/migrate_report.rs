use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

struct TempSuite(PathBuf);

impl TempSuite {
    fn new(tag: &str) -> Self {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "playright-migrate-report-it-{tag}-{}-{id:x}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp suite dir");
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(full, content).expect("write fixture");
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.env("PLAYRIGHT_RUNTIME_DIR", self.0.join(".rt"))
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1");
        cmd
    }
}

impl Drop for TempSuite {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn migrate_report_audits_realistic_suite_read_only_without_daemon() {
    let env = TempSuite::new("realistic");
    let suite_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../trials/realistic-suite");
    assert!(
        suite_dir.exists(),
        "expected trials/realistic-suite at {}",
        suite_dir.display()
    );

    let output = env
        .cli()
        .args(["migrate", "--report"])
        .arg(&suite_dir)
        .arg("--json")
        .output()
        .expect("run playright migrate --report --json");

    assert!(
        output.status.success(),
        "migrate --report failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !env.0.join(".rt/playrightd.sock").exists(),
        "migrate --report must not start playrightd"
    );

    let report: Value =
        serde_json::from_slice(&output.stdout).expect("parse migrate --report JSON");
    assert_eq!(report["summary"]["configFiles"], 1);
    assert!(
        report["summary"]["specFiles"].as_u64().unwrap_or(0) >= 10,
        "expected >=10 spec files in realistic-suite, got {}",
        report["summary"]["specFiles"]
    );
    assert!(
        report["summary"]["estimatedTests"].as_u64().unwrap_or(0) >= 10,
        "expected >=10 estimated tests in realistic-suite, got {}",
        report["summary"]["estimatedTests"]
    );
    assert_eq!(report["summary"]["unsupportedCount"], 0);
    let score = report["compatibilityScore"].as_u64().unwrap_or(0);
    assert!(
        (85..=100).contains(&score),
        "expected high compatibility score for realistic-suite, got {score}"
    );

    let findings = report["findings"].as_array().expect("findings array");
    let has_finding = |id: &str| findings.iter().any(|f| f["id"] == id);
    assert!(has_finding("import_playwright_test"));
    assert!(has_finding("config_define_config"));
    assert!(has_finding("config_projects"));
    assert!(has_finding("config_web_server"));
    assert!(has_finding("fixture_worker_scope"));
}

#[test]
fn migrate_report_classifies_findings_and_leaves_files_untouched() {
    let env = TempSuite::new("classified");
    let cfg_content = r#"import { defineConfig, devices } from '@playwright/test';

export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  reporter: [['list'], ['html']],
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'] } },
    { name: 'firefox', use: { ...devices['Desktop Firefox'] } },
  ],
});
"#;
    let spec_content = r#"import { test, expect } from '@playwright/experimental-ct-react';

test('prints pdf and checks heading', async ({ page }) => {
  await page.pdf();
  await expect(page.getByRole('heading')).toBeVisible();
});
"#;
    env.write("playwright.config.ts", cfg_content);
    env.write("tests/report.spec.ts", spec_content);
    env.write(
        ".github/workflows/playwright.yml",
        "name: PW\non: push\njobs:\n  e2e:\n    runs-on: windows-latest\n    steps:\n      - run: npx playwright test\n",
    );
    // Must be ignored:
    env.write(
        "node_modules/pkg/ignored.spec.ts",
        "import { _electron } from 'playwright';\n",
    );

    // Run human-readable report first
    let human_out = env
        .cli()
        .args(["migrate", "--report"])
        .arg(&env.0)
        .output()
        .expect("run human report");
    assert!(
        human_out.status.success(),
        "human report failed: {}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let human_txt = String::from_utf8_lossy(&human_out.stdout);
    assert!(human_txt.contains("PlayRight Migration Compatibility Report"));
    assert!(human_txt.contains("Needs Adjustments"));
    assert!(human_txt.contains("playwright.config.ts:9"));
    assert!(human_txt.contains("#86"));
    assert!(human_txt.contains("#75"));
    assert!(human_txt.contains("#85"));

    // Run JSON report
    let json_out = env
        .cli()
        .args(["migrate", "--report"])
        .arg(&env.0)
        .arg("--json")
        .output()
        .expect("run json report");
    assert!(json_out.status.success());
    let report: Value = serde_json::from_slice(&json_out.stdout).expect("valid json");
    assert_eq!(report["verdict"], "needs_adjustments");
    assert_eq!(report["summary"]["specFiles"], 1);
    assert_eq!(report["summary"]["estimatedTests"], 1);

    let findings = report["findings"].as_array().expect("findings array");
    assert!(findings.iter().any(|f| f["id"] == "engine_firefox" && f["status"] == "unsupported"));
    assert!(findings.iter().any(|f| f["id"] == "import_experimental_ct" && f["status"] == "unsupported"));
    assert!(findings.iter().any(|f| f["id"] == "platform_windows_ci" && f["status"] == "unsupported"));
    assert!(findings.iter().any(|f| f["id"] == "api_page_pdf" && f["status"] == "partial"));
    assert!(!findings.iter().any(|f| f["id"] == "api_electron"));

    // Strictly read-only: no files modified or created (such as playright.config.ts)
    assert!(!env.0.join("playright.config.ts").exists());
    assert_eq!(
        fs::read_to_string(env.0.join("playwright.config.ts")).expect("read config"),
        cfg_content
    );
    assert_eq!(
        fs::read_to_string(env.0.join("tests/report.spec.ts")).expect("read spec"),
        spec_content
    );
}

#[test]
fn migrate_report_errors_on_missing_directory() {
    let env = TempSuite::new("missing");
    let missing = env.0.join("does-not-exist");
    let output = env
        .cli()
        .args(["migrate", "--report"])
        .arg(&missing)
        .output()
        .expect("run migrate --report on missing dir");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("directory does not exist"),
        "unexpected stderr: {stderr}"
    );
}
