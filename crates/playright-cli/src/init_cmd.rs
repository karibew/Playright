use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use playright_daemon::config::RuntimePaths;
use serde::Serialize;
use serde_json::{Map, Value};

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
struct CodemodWarning {
    file: String,
    line: usize,
    pattern: String,
    message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodemodReport {
    directory: String,
    transform: String,
    dry_run: bool,
    created_config: Option<String>,
    updated_specs: Vec<String>,
    updated_package_json: Option<String>,
    updated_workflows: Vec<String>,
    updated_gitignore: Option<String>,
    linked_sdk: Option<String>,
    warnings: Vec<CodemodWarning>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodemodTransform {
    All,
    Imports,
    Config,
    PackageJson,
    Ci,
}

impl CodemodTransform {
    fn as_str(self) -> &'static str {
        match self {
            CodemodTransform::All => "playwright-to-playright",
            CodemodTransform::Imports => "imports",
            CodemodTransform::Config => "config",
            CodemodTransform::PackageJson => "package-json",
            CodemodTransform::Ci => "ci",
        }
    }

    fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "playwright-to-playright" | "all" => Some(CodemodTransform::All),
            "imports" | "specs" => Some(CodemodTransform::Imports),
            "config" => Some(CodemodTransform::Config),
            "package-json" | "package" | "pkg" => Some(CodemodTransform::PackageJson),
            "ci" | "workflows" | "github-actions" => Some(CodemodTransform::Ci),
            _ => None,
        }
    }

    fn runs_imports(self) -> bool {
        matches!(self, CodemodTransform::All | CodemodTransform::Imports)
    }

    fn runs_config(self) -> bool {
        matches!(self, CodemodTransform::All | CodemodTransform::Config)
    }

    fn runs_package_json(self) -> bool {
        matches!(self, CodemodTransform::All | CodemodTransform::PackageJson)
    }

    fn runs_ci(self) -> bool {
        matches!(self, CodemodTransform::All | CodemodTransform::Ci)
    }
}

pub fn run_init(
    paths: &RuntimePaths,
    yes: bool,
    dir: Option<&str>,
    json_out: bool,
) -> anyhow::Result<()> {
    let target_dir = resolve_target_dir(dir)?;
    if !yes && !json_out && std::io::stdin().is_terminal() {
        eprint!("Initialize PlayRight in {}? [Y/n] ", target_dir.display());
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_ok() {
            let trimmed = line.trim();
            if trimmed.starts_with('n') || trimmed.starts_with('N') {
                anyhow::bail!("aborted playright init");
            }
        }
    }
    std::fs::create_dir_all(&target_dir)?;

    let detected_test_sub = ["tests", "e2e", "test", "__tests__"]
        .into_iter()
        .find(|sub| dir_contains_specs(&target_dir.join(sub)));

    let mut created_config = None;
    let has_config = [
        "playright.config.ts",
        "playright.config.mts",
        "playright.config.js",
        "playright.config.mjs",
    ]
    .iter()
    .any(|name| target_dir.join(name).exists());

    if !has_config {
        let cfg_path = target_dir.join("playright.config.ts");
        let cfg_test_dir = format!("./{}", detected_test_sub.unwrap_or("tests"));
        std::fs::write(&cfg_path, default_config_ts(&cfg_test_dir))?;
        created_config = Some(cfg_path.to_string_lossy().to_string());
    }

    let mut created_example = None;
    if detected_test_sub.is_none() {
        let tests_dir = target_dir.join("tests");
        std::fs::create_dir_all(&tests_dir)?;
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
    keep_playwright: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    run_codemod(
        paths,
        Some("playwright-to-playright"),
        None,
        dir,
        dry_run,
        keep_playwright,
        json_out,
    )
}

pub fn run_codemod(
    paths: &RuntimePaths,
    transform_or_dir: Option<&str>,
    explicit_path: Option<&str>,
    dir_flag: Option<&str>,
    dry_run: bool,
    keep_playwright: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    let (transform, dir_arg) = match transform_or_dir {
        Some(raw) => {
            if let Some(t) = CodemodTransform::from_name(raw) {
                (t, dir_flag.or(explicit_path))
            } else if explicit_path.is_none() {
                (CodemodTransform::All, dir_flag.or(Some(raw)))
            } else {
                anyhow::bail!(
                    "unknown codemod transform '{raw}': expected playwright-to-playright, imports, config, package-json, or ci"
                );
            }
        }
        None => (CodemodTransform::All, dir_flag.or(explicit_path)),
    };

    let target_dir = resolve_target_dir(dir_arg)?;
    if !target_dir.exists() {
        anyhow::bail!("directory does not exist: {}", target_dir.display());
    }

    let mut updated_specs = Vec::new();
    let mut warnings = Vec::new();
    if transform.runs_imports() {
        let mut candidate_files = Vec::new();
        collect_source_files(&target_dir, &mut candidate_files);

        for path in candidate_files {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            collect_unsupported_warnings(&path, &content, &mut warnings);
            let rewritten = rewrite_playwright_imports(&content);
            if rewritten != content {
                if !dry_run {
                    std::fs::write(&path, rewritten)?;
                }
                updated_specs.push(path.to_string_lossy().to_string());
            }
        }
    }

    let mut created_config = None;
    if transform.runs_config() {
        let has_out_cfg = [
            "playright.config.ts",
            "playright.config.mts",
            "playright.config.js",
            "playright.config.mjs",
        ]
        .iter()
        .any(|name| target_dir.join(name).exists());
        if !has_out_cfg {
            for (legacy, out_name) in [
                ("playwright.config.ts", "playright.config.ts"),
                ("playwright.config.mts", "playright.config.mts"),
                ("playwright.config.mjs", "playright.config.mjs"),
                ("playwright.config.js", "playright.config.ts"),
                ("playwright.config.cjs", "playright.config.ts"),
            ] {
                let legacy_path = target_dir.join(legacy);
                if legacy_path.exists() {
                    let raw = std::fs::read_to_string(&legacy_path)?;
                    let translated = translate_playwright_config(&raw);
                    let out_cfg = target_dir.join(out_name);
                    if !dry_run {
                        std::fs::write(&out_cfg, translated)?;
                    }
                    created_config = Some(out_cfg.to_string_lossy().to_string());
                    break;
                }
            }
        }
    }

    let updated_package_json = if transform.runs_package_json() {
        rewrite_package_json(&target_dir, keep_playwright, dry_run)?
    } else {
        None
    };

    let mut updated_workflows = Vec::new();
    let mut updated_gitignore = None;
    if transform.runs_ci() {
        updated_workflows = rewrite_ci_workflows(&target_dir, dry_run)?;
        updated_gitignore = update_gitignore(&target_dir, dry_run)?;
    }

    let linked_sdk = if dry_run {
        None
    } else {
        link_local_sdk(&target_dir, paths)?
    };

    let report = CodemodReport {
        directory: target_dir.to_string_lossy().to_string(),
        transform: transform.as_str().to_string(),
        dry_run,
        created_config,
        updated_specs,
        updated_package_json,
        updated_workflows,
        updated_gitignore,
        linked_sdk,
        warnings,
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let prefix = if dry_run { "[dry-run] " } else { "" };
        println!(
            "[playright] {prefix}codemod ({}) {}",
            report.transform, report.directory
        );
        if let Some(ref c) = report.created_config {
            println!("  + config:    {c}");
        }
        if let Some(ref p) = report.updated_package_json {
            println!("  ~ pkg:       {p}");
        }
        for s in &report.updated_specs {
            println!("  ~ spec:      {s}");
        }
        for w in &report.updated_workflows {
            println!("  ~ workflow:  {w}");
        }
        if let Some(ref g) = report.updated_gitignore {
            println!("  ~ ignore:    {g}");
        }
        if report.created_config.is_none()
            && report.updated_specs.is_empty()
            && report.updated_package_json.is_none()
            && report.updated_workflows.is_empty()
            && report.updated_gitignore.is_none()
        {
            println!("  (no files needed updates)");
        }
        if let Some(ref sdk) = report.linked_sdk {
            println!("  + sdk:       {sdk}");
        }
        for warn in &report.warnings {
            println!(
                "  ! warn:      {}:{} ({}) - {}",
                warn.file, warn.line, warn.pattern, warn.message
            );
        }
    }

    Ok(())
}

fn collect_unsupported_warnings(path: &Path, content: &str, warnings: &mut Vec<CodemodWarning>) {
    const PATTERNS: [(&str, &str); 5] = [
        (
            "chromium.launch(",
            "PlayRight manages Chromium automatically via playrightd; prefer @crewkit/playright test fixtures.",
        ),
        (
            "firefox.launch(",
            "Firefox is not supported; configure engine: 'chromium' or 'webkit'.",
        ),
        (
            "webkit.launch(",
            "PlayRight manages WebKit automatically on macOS via playrightd; use engine: 'webkit'.",
        ),
        (
            "page.pdf(",
            "page.pdf() is not currently exposed in @crewkit/playright; use page.screenshot().",
        ),
        (
            "context.tracing.",
            "Playwright trace recording APIs are replaced by Agent Failure Capsules (test-results/*-som.webp).",
        ),
    ];

    for (idx, line) in content.lines().enumerate() {
        for (pat, msg) in PATTERNS {
            if line.contains(pat) {
                warnings.push(CodemodWarning {
                    file: path.to_string_lossy().to_string(),
                    line: idx + 1,
                    pattern: pat.to_string(),
                    message: msg.to_string(),
                });
            }
        }
    }
}

fn rewrite_package_script(script: &str) -> String {
    let mut s = script.to_string();
    for pat in [
        "npx playwright install --with-deps",
        "npx playwright install",
        "bunx playwright install --with-deps",
        "bunx playwright install",
        "pnpm exec playwright install --with-deps",
        "pnpm exec playwright install",
        "pnpm playwright install --with-deps",
        "pnpm playwright install",
        "playwright install --with-deps",
        "playwright install",
    ] {
        if s.contains(pat) {
            s = s.replace(pat, "playright install chromium");
        }
    }
    for pat in [
        "npx playwright test",
        "bunx playwright test",
        "pnpm exec playwright test",
        "pnpm playwright test",
        "yarn playwright test",
    ] {
        if s.contains(pat) {
            s = s.replace(pat, "playright test");
        }
    }
    if s == "playwright test" {
        s = "playright test".to_string();
    } else if let Some(rest) = s.strip_prefix("playwright test ") {
        s = format!("playright test {rest}");
    } else if s.contains("&& playwright test") {
        s = s.replace("&& playwright test", "&& playright test");
    }
    s
}

fn rewrite_package_json(
    target_dir: &Path,
    keep_playwright: bool,
    dry_run: bool,
) -> anyhow::Result<Option<String>> {
    let pkg_path = target_dir.join("package.json");
    if !pkg_path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&pkg_path)?;
    let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    let Some(obj) = val.as_object_mut() else {
        return Ok(None);
    };

    let mut changed = false;
    let has_in_deps = obj
        .get("dependencies")
        .and_then(|v| v.as_object())
        .is_some_and(|m| m.contains_key("@crewkit/playright"));
    let has_in_dev = obj
        .get("devDependencies")
        .and_then(|v| v.as_object())
        .is_some_and(|m| m.contains_key("@crewkit/playright"));

    let desired_ver = format!("^{}", env!("CARGO_PKG_VERSION"));

    if !keep_playwright {
        for dep_key in ["devDependencies", "dependencies"] {
            if let Some(deps) = obj.get_mut(dep_key).and_then(|v| v.as_object_mut()) {
                if deps.remove("@playwright/test").is_some() {
                    changed = true;
                }
                if deps.remove("playwright").is_some() {
                    changed = true;
                }
            }
        }
    }

    if !has_in_deps && !has_in_dev {
        let dev_deps = obj
            .entry("devDependencies".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(dev_obj) = dev_deps.as_object_mut() {
            dev_obj.insert("@crewkit/playright".to_string(), Value::String(desired_ver));
            changed = true;
        }
    }

    if let Some(scripts) = obj.get_mut("scripts").and_then(|v| v.as_object_mut()) {
        for (_, script_val) in scripts.iter_mut() {
            if let Some(orig) = script_val.as_str() {
                let next = rewrite_package_script(orig);
                if next != orig {
                    *script_val = Value::String(next);
                    changed = true;
                }
            }
        }
    }

    if !changed {
        return Ok(None);
    }
    if !dry_run {
        let formatted = format!("{}\n", serde_json::to_string_pretty(&val)?);
        std::fs::write(&pkg_path, formatted)?;
    }
    Ok(Some(pkg_path.to_string_lossy().to_string()))
}

fn rewrite_workflow_content(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let mut out = line.to_string();
        for install_pat in [
            "npx playwright install --with-deps",
            "npx playwright install",
            "bunx playwright install --with-deps",
            "bunx playwright install",
            "pnpm exec playwright install --with-deps",
            "pnpm exec playwright install",
            "pnpm playwright install --with-deps",
            "pnpm playwright install",
        ] {
            if let Some(idx) = out.find(install_pat) {
                let prefix = &out[..idx];
                let replacement = if install_pat.starts_with("bunx") {
                    "bunx @crewkit/playright install chromium"
                } else {
                    "npx @crewkit/playright install chromium"
                };
                out = format!("{prefix}{replacement}");
                break;
            }
        }
        for test_pat in [
            "npx playwright test",
            "bunx playwright test",
            "pnpm exec playwright test",
            "pnpm playwright test",
            "yarn playwright test",
        ] {
            if out.contains(test_pat) {
                let replacement = if test_pat.starts_with("bunx") {
                    "bunx @crewkit/playright test"
                } else {
                    "npx @crewkit/playright test"
                };
                out = out.replace(test_pat, replacement);
            }
        }
        lines.push(out);
    }
    let mut joined = lines.join("\n");
    if raw.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn rewrite_ci_workflows(target_dir: &Path, dry_run: bool) -> anyhow::Result<Vec<String>> {
    let workflows_dir = target_dir.join(".github").join("workflows");
    if !workflows_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut updated = Vec::new();
    let entries = std::fs::read_dir(&workflows_dir)?;
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".yml") && !name.ends_with(".yaml") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let rewritten = rewrite_workflow_content(&raw);
        if rewritten != raw {
            if !dry_run {
                std::fs::write(&p, rewritten)?;
            }
            updated.push(p.to_string_lossy().to_string());
        }
    }
    updated.sort();
    Ok(updated)
}

fn update_gitignore(target_dir: &Path, dry_run: bool) -> anyhow::Result<Option<String>> {
    let gi_path = target_dir.join(".gitignore");
    if !gi_path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&gi_path)?;
    let existing: Vec<&str> = raw.lines().map(|l| l.trim()).collect();
    let mut additions = Vec::new();
    if !existing.iter().any(|l| *l == ".playright/" || *l == ".playright") {
        additions.push(".playright/");
    }
    if !existing
        .iter()
        .any(|l| *l == "test-results/" || *l == "test-results")
    {
        additions.push("test-results/");
    }
    if additions.is_empty() {
        return Ok(None);
    }
    if !dry_run {
        let mut next = raw;
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        for item in &additions {
            next.push_str(item);
            next.push('\n');
        }
        std::fs::write(&gi_path, next)?;
    }
    Ok(Some(gi_path.to_string_lossy().to_string()))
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

fn default_config_ts(test_dir: &str) -> String {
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
        r#"import {{ defineConfig }} from '@crewkit/playright';

export default defineConfig({{
  testDir: '{test_dir}',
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
    r#"import { test, expect } from '@crewkit/playright';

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
            || name.ends_with(".spec.mjs")
            || name.ends_with(".test.mjs")
        {
            out.push(p);
        }
    }
}

fn collect_source_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(
            name,
            "node_modules"
                | ".git"
                | "target"
                | "dist"
                | ".next"
                | ".playright"
                | "test-results"
                | "playright-report"
                | "playwright-report"
        ) {
            continue;
        }
        if p.is_dir() {
            collect_source_files(&p, out);
        } else if !name.starts_with("playwright.config.")
            && (name.ends_with(".ts")
                || name.ends_with(".mts")
                || name.ends_with(".cts")
                || name.ends_with(".tsx")
                || name.ends_with(".js")
                || name.ends_with(".mjs")
                || name.ends_with(".cjs")
                || name.ends_with(".jsx"))
        {
            out.push(p);
        }
    }
}

fn rewrite_playwright_imports(input: &str) -> String {
    input
        .replace("from '@playwright/test'", "from '@crewkit/playright'")
        .replace("from \"@playwright/test\"", "from \"@crewkit/playright\"")
        .replace("import('@playwright/test')", "import('@crewkit/playright')")
        .replace("import(\"@playwright/test\")", "import(\"@crewkit/playright\")")
        .replace("require('@playwright/test')", "require('@crewkit/playright')")
        .replace("require(\"@playwright/test\")", "require(\"@crewkit/playright\")")
}

fn translate_playwright_config(raw: &str) -> String {
    let mut s = rewrite_playwright_imports(raw);

    // Convert simple CommonJS config imports/exports when migrating playwright.config.js -> playright.config.ts
    let mut converted_lines = Vec::new();
    for line in s.lines() {
        let t = line.trim();
        if let Some(rest) = t
            .strip_prefix("const ")
            .or_else(|| t.strip_prefix("let "))
            .or_else(|| t.strip_prefix("var "))
        {
            if let Some((lhs, rhs)) = rest.split_once('=') {
                let rhs_t = rhs.trim().trim_end_matches(';').trim();
                if rhs_t == "require('@crewkit/playright')"
                    || rhs_t == "require(\"@crewkit/playright\")"
                {
                    let indent_len = line.len() - line.trim_start().len();
                    let indent = &line[..indent_len];
                    converted_lines.push(format!(
                        "{indent}import {} from '@crewkit/playright';",
                        lhs.trim()
                    ));
                    continue;
                }
            }
        }
        if let Some(rest) = t.strip_prefix("module.exports") {
            let after_op = rest.trim_start();
            if let Some(rhs) = after_op.strip_prefix('=') {
                let indent_len = line.len() - line.trim_start().len();
                let indent = &line[..indent_len];
                converted_lines.push(format!("{indent}export default{}", rhs));
                continue;
            }
        }
        converted_lines.push(line.to_string());
    }
    s = converted_lines.join("\n");
    if raw.ends_with('\n') {
        s.push('\n');
    }

    s = s
        .replace("...devices['Desktop Chrome']", "engine: 'chromium'")
        .replace("...devices[\"Desktop Chrome\"]", "engine: 'chromium'")
        .replace("...devices['Desktop Safari']", "engine: 'webkit'")
        .replace("...devices[\"Desktop Safari\"]", "engine: 'webkit'")
        .replace("...devices['Desktop Firefox']", "engine: 'chromium'")
        .replace("...devices[\"Desktop Firefox\"]", "engine: 'chromium'")
        .replace("...devices['Desktop Edge']", "engine: 'chromium'")
        .replace("...devices[\"Desktop Edge\"]", "engine: 'chromium'");

    let body_uses_devices = s.contains("devices[") || s.contains("devices.");
    if !body_uses_devices {
        s = s
            .replace(
                "import { defineConfig, devices } from '@crewkit/playright'",
                "import { defineConfig } from '@crewkit/playright'",
            )
            .replace(
                "import { defineConfig, devices } from \"@crewkit/playright\"",
                "import { defineConfig } from \"@crewkit/playright\"",
            )
            .replace(
                "import { devices, defineConfig } from '@crewkit/playright'",
                "import { defineConfig } from '@crewkit/playright'",
            )
            .replace(
                "import { devices, defineConfig } from \"@crewkit/playright\"",
                "import { defineConfig } from \"@crewkit/playright\"",
            );
    }
    s
}
