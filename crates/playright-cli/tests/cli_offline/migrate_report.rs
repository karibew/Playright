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

#[test]
fn compat_clean_drop_in_repo_scores_100_with_worker_scope_and_teardown() {
    let env = TempSuite::new("compat-clean");
    env.write(
        "playwright.config.ts",
        r#"import { defineConfig, devices } from 'playwright/test';
import type { Reporter } from '@playwright/test/reporter';

export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  globalSetup: ['./setup-a.ts', './setup-b.ts'],
  globalTeardown: ['./teardown-a.ts'],
  reporter: [['list'], ['html']],
  projects: [
    { name: 'setup', testMatch: /.*\.setup\.ts/, teardown: 'cleanup' },
    { name: 'cleanup', testMatch: /.*\.teardown\.ts/ },
    {
      name: 'chromium',
      testDir: './tests',
      outputDir: './test-results/chromium',
      retries: 2,
      timeout: 45000,
      dependencies: ['setup'],
      use: { ...devices['Desktop Chrome'] },
    },
  ],
  webServer: { command: 'npm run dev', url: 'http://127.0.0.1:3000' },
});
"#,
    );
    env.write(
        "tests/fixtures.ts",
        r#"import { test as base } from 'playwright/test';
export const test = base.extend<{}, { workerDb: string }>({
  workerDb: [async ({}, use) => { await use('db'); }, { scope: 'worker' }],
});
"#,
    );
    env.write(
        "tests/app.spec.ts",
        r#"import { expect } from '@playwright/test';
import type { Page } from 'playwright-core';
import { test } from './fixtures';

test('loads app cleanly', async ({ page, browser }) => {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, defaultBrowserType: 'chromium' });
  await page.goto('/dashboard', { waitUntil: 'domcontentloaded', timeout: 10000 });
  await page.getByRole('button', { name: 'Save', exact: true }).click({ force: true });
  await page.selectOption('#color', { label: 'Two' });
  await page.setInputFiles('#file', { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') });
  await page.dispatchEvent('#box', 'custom', { detail: { ok: true } });
  await page.mainFrame().dispatchEvent('#box', 'custom', { detail: 1 });
  await page.mainFrame().dispatchEvent('#box', 'custom', { detail: 1 }, { timeout: 5000 });
  await expect(page).toHaveScreenshot({ maxDiffPixels: 10, animations: 'disabled' });
  await ctx.close();
});
"#,
    );

    let json_out = env
        .cli()
        .arg("compat")
        .arg(&env.0)
        .arg("--json")
        .output()
        .expect("run playright compat --json");
    assert!(
        json_out.status.success(),
        "playright compat failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    assert!(
        !env.0.join(".rt/playrightd.sock").exists(),
        "playright compat must not start playrightd"
    );

    let report: Value = serde_json::from_slice(&json_out.stdout).expect("parse compat JSON");
    assert_eq!(report["compatibilityScore"], 100, "report: {report}");
    assert_eq!(report["verdict"], "drop_in_ready", "report: {report}");
    assert_eq!(report["summary"]["partialCount"], 0, "report: {report}");
    assert_eq!(report["summary"]["unsupportedCount"], 0, "report: {report}");

    let findings = report["findings"].as_array().expect("findings");
    assert!(
        findings
            .iter()
            .any(|f| f["id"] == "fixture_worker_scope" && f["status"] == "supported"),
        "expected worker scope to be supported: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f["id"] == "config_project_teardown" && f["status"] == "supported"),
        "expected projects[].teardown to be recognized: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f["id"] == "config_global_hooks" && f["status"] == "supported"),
        "expected globalSetup/globalTeardown to be recognized: {findings:?}"
    );
}

#[test]
fn compat_flags_unsupported_options_firefox_chromium_launch_and_webserver_wait() {
    let env = TempSuite::new("compat-unsupported");
    env.write(
        "playwright.config.ts",
        r#"import { defineConfig, devices } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  projects: [
    { name: 'ff', use: { ...devices['Desktop Firefox'] } },
  ],
  webServer: {
    command: 'npm run dev',
    wait: { stdout: /listening on (?<port>\d+)/ },
  },
});
"#,
    );
    env.write(
        "tests/bad.spec.ts",
        r#"import { test, expect } from '@playwright/test';
import { chromium } from 'playwright';

test('uses unsupported apis and options', async ({ page, browser, request }) => {
  const b = await chromium.launch({ headless: true });
  const ctx = await browser.newContext({ permissions: ['clipboard-read'], acceptDownloads: false, proxy: { server: 'http://127.0.0.1:8080' }, bypassCSP: true, serviceWorkers: 'block', strictSelectors: true, clientCertificates: [{ origin: 'https://example.com' }] });
  const api = await request.newContext({ proxy: { server: 'http://127.0.0.1:8080' }, httpCredentials: { username: 'u', password: 'p' }, userAgent: 'ua', maxRedirects: 5, failOnStatusCode: true, clientCertificates: [] });
  await page.goto('http://127.0.0.1:3000', {
    waitUntil: 'load',
    referer: 'https://referrer.example',
    unknownNavOpt: true,
  });
  await page.waitForURL('/done', { waitUntil: 'domcontentloaded' });
  await page.waitForSelector('#x', { strict: true });
  const frame = page.mainFrame();
  await frame.waitForSelector('#x', { strict: true });
  await page.locator('#name').fill('alice', { force: true, unknownFillOpt: 1 });
  await expect(page).toHaveScreenshot({
    stylePath: './hide.css',
    maxDiffPixels: 5,
    _diffColor: '#ff0000',
  });
  await api.dispose();
  await ctx.close();
  await b.close();
});
"#,
    );

    let json_out = env
        .cli()
        .arg("compat")
        .arg(&env.0)
        .arg("--json")
        .output()
        .expect("run playright compat --json");
    assert!(
        json_out.status.success(),
        "playright compat failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: Value = serde_json::from_slice(&json_out.stdout).expect("parse JSON");
    assert_eq!(report["verdict"], "needs_adjustments");
    let findings = report["findings"].as_array().expect("findings");

    // 1. Firefox
    let ff = findings
        .iter()
        .find(|f| f["id"] == "engine_firefox" && f["status"] == "unsupported")
        .expect("expected engine_firefox unsupported finding");
    assert_eq!(ff["locations"][0]["file"], "playwright.config.ts");
    assert_eq!(ff["locations"][0]["line"], 5);

    // 2. webServer.wait stdout/stderr regex matching (now supported)
    let ws_wait = findings
        .iter()
        .find(|f| f["id"] == "config_webserver_wait_regex" && f["status"] == "supported")
        .expect("expected config_webserver_wait_regex supported finding");
    assert_eq!(ws_wait["locations"][0]["file"], "playwright.config.ts");
    assert_eq!(ws_wait["locations"][0]["line"], 9);

    // 3. chromium.launch() (now supported)
    let launch = findings
        .iter()
        .find(|f| f["id"] == "api_browser_launch" && f["status"] == "supported")
        .expect("expected api_browser_launch supported finding");
    assert_eq!(launch["locations"][0]["file"], "tests/bad.spec.ts");
    assert_eq!(launch["locations"][0]["line"], 5);

    // 4. Unsupported method options with exact line numbers
    let has_opt = |opt_name: &str, expected_line: u64| {
        findings.iter().any(|f| {
            f["status"] == "unsupported"
                && f["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("unsupported_option_") && id.ends_with(opt_name))
                && f["locations"]
                    .as_array()
                    .is_some_and(|locs| {
                        locs.iter()
                            .any(|l| l["file"] == "tests/bad.spec.ts" && l["line"] == expected_line)
                    })
        })
    };
    assert!(has_opt("clientCertificates", 6), "missing browser.newContext clientCertificates option finding: {findings:?}");
    assert!(has_opt("unknownNavOpt", 11), "missing unknownNavOpt option finding: {findings:?}");
    assert!(has_opt("unknownFillOpt", 17), "missing unknownFillOpt option finding: {findings:?}");
    assert!(has_opt("_diffColor", 21), "missing _diffColor option finding: {findings:?}");
    // Options implemented in Track 3A-2, Track 3A-3 & Wave 2 must NOT be flagged as unsupported:
    assert!(!has_opt("permissions", 6), "permissions should now be supported: {findings:?}");
    assert!(!has_opt("acceptDownloads", 6), "acceptDownloads should now be supported: {findings:?}");
    assert!(!has_opt("proxy", 6), "proxy should now be supported: {findings:?}");
    assert!(!has_opt("bypassCSP", 6), "bypassCSP should now be supported: {findings:?}");
    assert!(!has_opt("serviceWorkers", 6), "serviceWorkers should now be supported: {findings:?}");
    assert!(!has_opt("strictSelectors", 6), "strictSelectors should now be supported: {findings:?}");
    assert!(!has_opt("proxy", 7), "request.newContext proxy should now be supported: {findings:?}");
    assert!(!has_opt("httpCredentials", 7), "request.newContext httpCredentials should now be supported: {findings:?}");
    assert!(!has_opt("userAgent", 7), "request.newContext userAgent should now be supported: {findings:?}");
    assert!(!has_opt("maxRedirects", 7), "request.newContext maxRedirects should now be supported: {findings:?}");
    assert!(!has_opt("failOnStatusCode", 7), "request.newContext failOnStatusCode should now be supported: {findings:?}");
    assert!(!has_opt("clientCertificates", 7), "request.newContext clientCertificates should now be supported: {findings:?}");
    assert!(!has_opt("referer", 10), "referer should now be supported: {findings:?}");
    assert!(!has_opt("waitUntil", 13), "page.waitForURL waitUntil should now be supported: {findings:?}");
    assert!(!has_opt("strict", 14), "page.waitForSelector strict should now be supported: {findings:?}");
    assert!(!has_opt("strict", 16), "frame.waitForSelector strict should now be supported: {findings:?}");
    assert!(!has_opt("force", 17), "fill force should now be supported: {findings:?}");
    assert!(!has_opt("stylePath", 19), "stylePath should now be supported: {findings:?}");
}

#[cfg(unix)]
#[test]
fn compat_enforces_symlink_size_and_depth_bounds() {
    use std::os::unix::fs::symlink;

    let env = TempSuite::new("compat-bounds");
    let outside = TempSuite::new("compat-outside");
    outside.write(
        "secret.spec.ts",
        "import { firefox } from 'playwright';\nawait firefox.launch();\n",
    );

    env.write(
        "playwright.config.ts",
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './tests' });\n",
    );
    env.write(
        "tests/ok.spec.ts",
        "import { test, expect } from '@playwright/test';\ntest('ok', async ({ page }) => { await expect(page).toHaveTitle('ok'); });\n",
    );

    // 1. Symlinked spec file & symlinked directory pointing outside root
    symlink(
        outside.0.join("secret.spec.ts"),
        env.0.join("tests/linked.spec.ts"),
    )
    .expect("create symlinked file");
    symlink(&outside.0, env.0.join("tests/linked-dir")).expect("create symlinked dir");

    // 2. Oversized file (> 2 MiB) containing unsupported firefox.launch()
    let mut big = String::from("import { test } from '@playwright/test';\n// ");
    big.push_str(&"a".repeat(2 * 1024 * 1024 + 4096));
    big.push_str("\nawait firefox.launch();\n");
    env.write("tests/huge.spec.ts", &big);

    // 3. Deeply nested file beyond depth 32 containing unsupported firefox.launch()
    let mut deep = PathBuf::from("tests");
    for i in 0..36 {
        deep.push(format!("d{i}"));
    }
    deep.push("deep.spec.ts");
    env.write(
        deep.to_str().unwrap(),
        "import { test } from '@playwright/test';\nawait firefox.launch();\n",
    );

    let json_out = env
        .cli()
        .arg("compat")
        .arg(&env.0)
        .arg("--json")
        .output()
        .expect("run playright compat --json on bounded repo");
    assert!(
        json_out.status.success(),
        "compat failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: Value = serde_json::from_slice(&json_out.stdout).expect("parse JSON");
    assert_eq!(report["verdict"], "drop_in_ready", "report: {report}");
    assert_eq!(report["compatibilityScore"], 100, "report: {report}");
    assert_eq!(report["summary"]["unsupportedCount"], 0, "report: {report}");
    assert!(
        !report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "engine_firefox"),
        "symlinked/oversized/deep files must not be scanned: {report}"
    );
}

#[test]
fn compat_option_guard_drift_flags_zero_supported_options() {
    let guard_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/test/src/optionGuard.ts");
    let guard_src = fs::read_to_string(&guard_path).expect("read optionGuard.ts");

    // Parse `'method.name': [ 'opt1', 'opt2', ... ]` from SUPPORTED_OPTIONS
    let mut parsed: Vec<(String, Vec<String>)> = Vec::new();
    let start = guard_src
        .find("export const SUPPORTED_OPTIONS")
        .expect("SUPPORTED_OPTIONS");
    let block = &guard_src[start..];
    let end = block.find("} as const").expect("end of SUPPORTED_OPTIONS");
    let body = &block[..end];

    let mut cur_method: Option<String> = None;
    let mut cur_opts: Vec<String> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((left, right)) = trimmed.split_once(':') {
            let key = left.trim().trim_matches('\'').trim_matches('"');
            if key.contains('.') && right.contains('[') {
                if let Some(m) = cur_method.take() {
                    parsed.push((m, std::mem::take(&mut cur_opts)));
                }
                cur_method = Some(key.to_string());
                for part in right.split('\'').skip(1).step_by(2) {
                    if !part.is_empty() {
                        cur_opts.push(part.to_string());
                    }
                }
                if right.contains(']') {
                    if let Some(m) = cur_method.take() {
                        parsed.push((m, std::mem::take(&mut cur_opts)));
                    }
                }
                continue;
            }
        }
        if cur_method.is_some() {
            for part in trimmed.split('\'').skip(1).step_by(2) {
                if !part.is_empty() {
                    cur_opts.push(part.to_string());
                }
            }
            if trimmed.contains(']') {
                if let Some(m) = cur_method.take() {
                    parsed.push((m, std::mem::take(&mut cur_opts)));
                }
            }
        }
    }
    assert!(
        parsed.len() >= 40,
        "expected >=40 methods in optionGuard.ts, parsed {}",
        parsed.len()
    );

    // Generate a synthetic spec calling every method with all of its supported options
    let mut spec = String::from(
        "import { test, expect } from '@playwright/test';\n\
         test('all supported options', async ({ browser, context, page }) => {\n\
         const loc = page.locator('#el');\n\
         const frame = page.mainFrame();\n",
    );
    for (method, opts) in &parsed {
        let obj = opts
            .iter()
            .map(|k| format!("{k}: undefined"))
            .collect::<Vec<_>>()
            .join(", ");
        let call = match method.as_str() {
            "browser.newContext" => format!("await browser.newContext({{ {obj} }});"),
            m if m.starts_with("context.") => {
                let name = &m["context.".len()..];
                if name == "route" {
                    format!("await context.route('**/*', (r) => r.continue(), {{ {obj} }});")
                } else if name == "grantPermissions" || name == "routeFromHAR" {
                    format!("await context.{name}('x' as any, {{ {obj} }});")
                } else {
                    format!("await context.{name}({{ {obj} }});")
                }
            }
            m if m.starts_with("page.") => {
                let name = &m["page.".len()..];
                if name == "route" {
                    format!("await page.route('**/*', (r) => r.continue(), {{ {obj} }});")
                } else if matches!(
                    name,
                    "goto" | "setContent" | "waitForURL" | "waitForSelector" | "waitForRequest" | "waitForResponse" | "routeFromHAR"
                ) {
                    format!("await page.{name}('x' as any, {{ {obj} }});")
                } else {
                    format!("await page.{name}({{ {obj} }});")
                }
            }
            "browserType.launch" => format!("await chromium.launch({{ {obj} }});"),
            "browserType.launchPersistentContext" => {
                format!("await chromium.launchPersistentContext('/tmp/profile', {{ {obj} }});")
            }
            "browserType.launchServer" => format!("await chromium.launchServer({{ {obj} }});"),
            "browserType.connect" => {
                format!("await chromium.connect('ws://127.0.0.1:9444/tok', {{ {obj} }});")
            }
            "browserType.connectOverCDP" => {
                format!("await chromium.connectOverCDP('http://127.0.0.1:9222', {{ {obj} }});")
            }
            "request.newContext" => format!("await request.newContext({{ {obj} }});"),
            "clock.install" => format!("await page.clock.install({{ {obj} }});"),
            m if m.starts_with("frame.") => {
                let name = &m["frame.".len()..];
                format!("await frame.{name}('x' as any, {{ {obj} }});")
            }
            m if m.starts_with("route.") => {
                let name = &m["route.".len()..];
                format!("await page.route('**/*', async (route) => {{ await route.{name}({{ {obj} }}); }});")
            }
            m if m.starts_with("locator.") => {
                let name = &m["locator.".len()..];
                if matches!(
                    name,
                    "getByRole" | "getByText" | "getByLabel" | "getByPlaceholder" | "getByAltText" | "getByTitle"
                    | "setChecked" | "fill" | "press" | "pressSequentially" | "type" | "selectOption" | "setInputFiles" | "dragTo"
                ) {
                    format!("await loc.{name}('x' as any, {{ {obj} }});")
                } else if name == "dispatchEvent" {
                    format!("await loc.dispatchEvent('click', {{}}, {{ {obj} }});")
                } else {
                    format!("await loc.{name}({{ {obj} }});")
                }
            }
            m if m.starts_with("expect.") => {
                let name = &m["expect.".len()..];
                if name == "configure" {
                    format!("expect.configure({{ {obj} }});")
                } else if name == "poll" {
                    format!("await expect.poll(() => 1, {{ {obj} }}).toBe(1);")
                } else if matches!(
                    name,
                    "toHaveText" | "toContainText" | "toHaveClass" | "toContainClass" | "toHaveCount"
                    | "toHaveValue" | "toHaveValues" | "toHaveId" | "toHaveAccessibleName"
                    | "toHaveAccessibleDescription" | "toHaveAccessibleErrorMessage" | "toHaveRole"
                    | "toHaveURL" | "toHaveTitle" | "toMatchAriaSnapshot"
                ) {
                    format!("await expect(loc).{name}('x' as any, {{ {obj} }});")
                } else if matches!(name, "toHaveAttribute" | "toHaveCSS" | "toHaveJSProperty") {
                    format!("await expect(loc).{name}('a', 'b', {{ {obj} }});")
                } else {
                    format!("await expect(loc).{name}({{ {obj} }});")
                }
            }
            other => panic!("unexpected method group in optionGuard.ts: {other}"),
        };
        spec.push_str("  ");
        spec.push_str(&call);
        spec.push('\n');
    }
    spec.push_str("});\n");

    let env = TempSuite::new("compat-drift");
    env.write(
        "playwright.config.ts",
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './tests' });\n",
    );
    env.write("tests/supported.spec.ts", &spec);

    let json_out = env
        .cli()
        .arg("compat")
        .arg(&env.0)
        .arg("--json")
        .output()
        .expect("run playright compat --json");
    assert!(
        json_out.status.success(),
        "compat failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: Value = serde_json::from_slice(&json_out.stdout).expect("parse JSON");
    let bad_opts: Vec<&Value> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| {
            f["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("unsupported_option_"))
        })
        .collect();
    assert!(
        bad_opts.is_empty(),
        "SUPPORTED_OPTIONS keys must NEVER be flagged as unsupported: {bad_opts:#?}"
    );
}
