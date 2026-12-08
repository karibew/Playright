use std::path::{Path, PathBuf};

use playright_daemon::config::RuntimePaths;
use serde::Serialize;

use crate::test_runner::{ensure_project_sdk_symlink, resolve_test_package_dir};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InitReport {
    directory: String,
    created_config: Option<String>,
    created_example: Option<String>,
    linked_sdk: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MigrateReport {
    directory: String,
    dry_run: bool,
    created_config: Option<String>,
    updated_specs: Vec<String>,
    linked_sdk: Option<String>,
}

pub fn run_init(
    paths: &RuntimePaths,
    _yes: bool,
    dir: Option<&str>,
    json_out: bool,
) -> anyhow::Result<()> {
    let target_dir = resolve_target_dir(dir)?;
    std::fs::create_dir_all(&target_dir)?;

    let mut created_config = None;
    let has_config = ["playright.config.ts", "playright.config.mts", "playright.config.js"]
        .iter()
        .any(|name| target_dir.join(name).exists());

    if !has_config {
        let cfg_path = target_dir.join("playright.config.ts");
        std::fs::write(&cfg_path, default_config_ts())?;
        created_config = Some(cfg_path.to_string_lossy().to_string());
    }

    let tests_dir = target_dir.join("tests");
    std::fs::create_dir_all(&tests_dir)?;
    let mut created_example = None;
    if !dir_contains_specs(&tests_dir) {
        let ex_path = tests_dir.join("example.spec.ts");
        std::fs::write(&ex_path, default_example_spec_ts())?;
        created_example = Some(ex_path.to_string_lossy().to_string());
    }

    let linked_sdk = link_local_sdk(&target_dir, paths)?;

    let report = InitReport {
        directory: target_dir.to_string_lossy().to_string(),
        created_config,
        created_example,
        linked_sdk,
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("[playright] initialized workspace at {}", report.directory);
        if let Some(ref c) = report.created_config {
            println!("  + config:  {c}");
        }
        if let Some(ref e) = report.created_example {
            println!("  + example: {e}");
        }
        if let Some(ref s) = report.linked_sdk {
            println!("  + sdk:     {s}");
        }
        println!("\nNext:\n  playright test");
    }

    Ok(())
}

pub fn run_migrate(
    paths: &RuntimePaths,
    dir: Option<&str>,
    dry_run: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    let target_dir = resolve_target_dir(dir)?;
    if !target_dir.exists() {
        anyhow::bail!("directory does not exist: {}", target_dir.display());
    }

    let mut updated_specs = Vec::new();
    let mut candidate_files = Vec::new();
    collect_spec_files(&target_dir, &mut candidate_files);

    for path in candidate_files {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let rewritten = rewrite_playwright_imports(&content);
        if rewritten != content {
            if !dry_run {
                std::fs::write(&path, rewritten)?;
            }
            updated_specs.push(path.to_string_lossy().to_string());
        }
    }

    let mut created_config = None;
    let out_cfg = target_dir.join("playright.config.ts");
    if !out_cfg.exists() {
        for legacy in [
            "playwright.config.ts",
            "playwright.config.mts",
            "playwright.config.js",
            "playwright.config.mjs",
        ] {
            let legacy_path = target_dir.join(legacy);
            if legacy_path.exists() {
                let raw = std::fs::read_to_string(&legacy_path)?;
                let translated = translate_playwright_config(&raw);
                if !dry_run {
                    std::fs::write(&out_cfg, translated)?;
                }
                created_config = Some(out_cfg.to_string_lossy().to_string());
                break;
            }
        }
    }

    let linked_sdk = if dry_run {
        None
    } else {
        link_local_sdk(&target_dir, paths)?
    };

    let report = MigrateReport {
        directory: target_dir.to_string_lossy().to_string(),
        dry_run,
        created_config,
        updated_specs,
        linked_sdk,
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let prefix = if dry_run { "[dry-run] " } else { "" };
        println!("[playright] {prefix}migrated {}", report.directory);
        if let Some(ref c) = report.created_config {
            println!("  + config: {c}");
        }
        for s in &report.updated_specs {
            println!("  ~ spec:   {s}");
        }
        if report.created_config.is_none() && report.updated_specs.is_empty() {
            println!("  (no @playwright/test files needed updates)");
        }
        if let Some(ref sdk) = report.linked_sdk {
            println!("  + sdk:    {sdk}");
        }
    }

    Ok(())
}

fn resolve_target_dir(dir: Option<&str>) -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let p = match dir {
        Some(raw) => {
            let pb = PathBuf::from(raw);
            if pb.is_absolute() {
                pb
            } else {
                cwd.join(pb)
            }
        }
        None => cwd,
    };
    Ok(p)
}

fn link_local_sdk(target_dir: &Path, paths: &RuntimePaths) -> anyhow::Result<Option<String>> {
    let pkg_dir = resolve_test_package_dir(target_dir, paths)?;
    let linked = ensure_project_sdk_symlink(target_dir, &pkg_dir)?;
    Ok(linked.map(|p| p.to_string_lossy().to_string()))
}

fn default_config_ts() -> String {
    let projects_block = if cfg!(target_os = "macos") {
        r#"  projects: [
    { name: 'chromium', use: { engine: 'chromium' } },
    { name: 'webkit', use: { engine: 'webkit' } },
  ],"#
    } else {
        r#"  projects: [
    { name: 'chromium', use: { engine: 'chromium' } },
  ],"#
    };

    format!(
        r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  workers: 4,
  retries: 0,
  expect: {{
    timeout: 5000,
  }},
  use: {{
    // baseURL: 'http://localhost:3000',
    viewport: {{ width: 1280, height: 800 }},
  }},
{projects_block}
}});
"#
    )
}

fn default_example_spec_ts() -> &'static str {
    r#"import { test, expect } from '@playright/test';

test('renders example page heading', async ({ page }) => {
  await page.goto('https://example.com');
  await expect(page).toHaveTitle(/Example Domain/);
  await expect(page.getByRole('heading', { name: 'Example Domain' })).toBeVisible();
});
"#
}

fn dir_contains_specs(dir: &Path) -> bool {
    let mut found = Vec::new();
    collect_spec_files(dir, &mut found);
    !found.is_empty()
}

fn collect_spec_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(
            name,
            "node_modules" | ".git" | "target" | "dist" | ".next" | ".playright" | "test-results"
        ) {
            continue;
        }
        if p.is_dir() {
            collect_spec_files(&p, out);
        } else if name.ends_with(".spec.ts")
            || name.ends_with(".test.ts")
            || name.ends_with(".spec.mts")
            || name.ends_with(".test.mts")
            || name.ends_with(".spec.js")
            || name.ends_with(".test.js")
        {
            out.push(p);
        }
    }
}

fn rewrite_playwright_imports(input: &str) -> String {
    input
        .replace("from '@playwright/test'", "from '@playright/test'")
        .replace("from \"@playwright/test\"", "from \"@playright/test\"")
        .replace("import('@playwright/test')", "import('@playright/test')")
        .replace("import(\"@playwright/test\")", "import(\"@playright/test\")")
        .replace("require('@playwright/test')", "require('@playright/test')")
        .replace("require(\"@playwright/test\")", "require(\"@playright/test\")")
}

fn translate_playwright_config(raw: &str) -> String {
    let mut s = rewrite_playwright_imports(raw);
    s = s
        .replace(
            "import { defineConfig, devices } from '@playright/test'",
            "import { defineConfig } from '@playright/test'",
        )
        .replace(
            "import { defineConfig, devices } from \"@playright/test\"",
            "import { defineConfig } from \"@playright/test\"",
        )
        .replace("...devices['Desktop Chrome']", "engine: 'chromium'")
        .replace("...devices[\"Desktop Chrome\"]", "engine: 'chromium'")
        .replace("...devices['Desktop Safari']", "engine: 'webkit'")
        .replace("...devices[\"Desktop Safari\"]", "engine: 'webkit'")
        .replace("...devices['Desktop Firefox']", "engine: 'chromium'")
        .replace("...devices[\"Desktop Firefox\"]", "engine: 'chromium'");
    s
}
