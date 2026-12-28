use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use playright_daemon::config::RuntimePaths;
use serde::{Deserialize, Serialize};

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
        "playright.config.cts",
        "playright.config.js",
        "playright.config.mjs",
        "playright.config.cjs",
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
    let mut has_bare_playwright_imports = false;
    let mut has_playwright_signals = false;
    {
        let mut candidate_files = Vec::new();
        collect_source_files(&target_dir, &mut candidate_files);

        for path in candidate_files {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            if uses_bare_playwright_package(&content) {
                has_bare_playwright_imports = true;
                has_playwright_signals = true;
                if transform.runs_imports() {
                    warnings.push(CodemodWarning {
                        file: path.to_string_lossy().to_string(),
                        line: 1,
                        pattern: "from 'playwright'".to_string(),
                        message: "Direct `playwright` package imports found; kept `playwright` dependency (prefer `@crewkit/playright` test fixtures).".to_string(),
                    });
                }
            }
            let rewritten = rewrite_config_imports(&rewrite_playwright_imports(&content));
            if rewritten != content {
                has_playwright_signals = true;
                if transform.runs_imports() {
                    collect_unsupported_warnings(&path, &content, &mut warnings);
                    if !dry_run {
                        std::fs::write(&path, rewritten)?;
                    }
                    updated_specs.push(path.to_string_lossy().to_string());
                }
            } else if transform.runs_imports() && content.contains("@crewkit/playright") {
                collect_unsupported_warnings(&path, &content, &mut warnings);
            }
        }
    }

    let mut created_config = None;
    if transform.runs_config() {
        let has_out_cfg = [
            "playright.config.ts",
            "playright.config.mts",
            "playright.config.cts",
            "playright.config.js",
            "playright.config.mjs",
            "playright.config.cjs",
        ]
        .iter()
        .any(|name| target_dir.join(name).exists());
        if !has_out_cfg {
            for (legacy, out_name) in [
                ("playwright.config.ts", "playright.config.ts"),
                ("playwright.config.mts", "playright.config.mts"),
                ("playwright.config.cts", "playright.config.ts"),
                ("playwright.config.mjs", "playright.config.mjs"),
                ("playwright.config.js", "playright.config.ts"),
                ("playwright.config.cjs", "playright.config.ts"),
            ] {
                let legacy_path = target_dir.join(legacy);
                if legacy_path.exists() {
                    has_playwright_signals = true;
                    let raw = std::fs::read_to_string(&legacy_path)?;
                    collect_unsupported_warnings(&legacy_path, &raw, &mut warnings);
                    // Only a preset the config really uses: commented-out projects are common.
                    let firefox_line = mask_js_comments(&raw)
                        .lines()
                        .position(|l| l.contains("Desktop Firefox"));
                    if let Some(idx) = firefox_line {
                        warnings.push(CodemodWarning {
                            file: legacy_path.to_string_lossy().to_string(),
                            line: idx + 1,
                            pattern: "Desktop Firefox".to_string(),
                            message: "Firefox is not supported; mapped Desktop Firefox preset to engine: 'chromium'.".to_string(),
                        });
                    }
                    let translated = translate_playwright_config(&raw);
                    let out_cfg = target_dir.join(out_name);
                    if !dry_run {
                        std::fs::write(&out_cfg, translated)?;
                        if !keep_playwright {
                            let _ = std::fs::remove_file(&legacy_path);
                        }
                    }
                    created_config = Some(out_cfg.to_string_lossy().to_string());
                    break;
                }
            }
        }
    }

    let updated_package_json = if transform.runs_package_json() {
        rewrite_package_json(
            &target_dir,
            keep_playwright,
            has_playwright_signals || !updated_specs.is_empty() || created_config.is_some(),
            has_bare_playwright_imports,
            dry_run,
        )?
    } else {
        None
    };

    let mut updated_workflows = Vec::new();
    let mut updated_gitignore = None;
    if transform.runs_ci() {
        updated_workflows = rewrite_ci_workflows(&target_dir, dry_run)?;
        updated_gitignore = update_gitignore(&target_dir, dry_run)?;
    }

    let linked_sdk = if dry_run || transform == CodemodTransform::Ci {
        None
    } else {
        match link_local_sdk(&target_dir, paths) {
            Ok(linked) => linked,
            Err(err) => {
                warnings.push(CodemodWarning {
                    file: target_dir.join("node_modules").to_string_lossy().to_string(),
                    line: 1,
                    pattern: "link_local_sdk".to_string(),
                    message: format!("Could not link local @crewkit/playright SDK: {err}"),
                });
                None
            }
        }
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
    const PATTERNS: [(&str, &str); 3] = [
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
    ];

    for (idx, line) in mask_js_comments(content).lines().enumerate() {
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

/// `src` with the text of every `//` and `/* */` comment replaced by spaces, newlines kept, so
/// line numbers still hold. Quotes and template literals are skipped over, so a `//` inside a
/// URL string is not taken for a comment. Used for detection only: never written back.
fn mask_js_comments(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            out.push_str("  ");
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                out.push(if chars[i] == '\n' { '\n' } else { ' ' });
                i += 1;
            }
            if i < chars.len() {
                out.push_str("  ");
                i += 2;
            }
        } else if c == '\'' || c == '"' || c == '`' {
            out.push(c);
            i += 1;
            while i < chars.len() && chars[i] != c {
                // A plain quote cannot span lines: stop there rather than swallow the file.
                if chars[i] == '\n' && c != '`' {
                    break;
                }
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(chars[i]);
                    i += 1;
                }
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i] == c {
                out.push(c);
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn is_cmd_boundary_before(s: &str, idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = s[..idx].chars().next_back().unwrap_or(' ');
    prev.is_whitespace() || matches!(prev, '"' | '\'' | '&' | '|' | ';' | '=' | '(' | ':')
}

fn token_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '&' | '|' | ';' | ')') {
            break;
        }
        i += 1;
    }
    i
}

fn rewrite_playwright_command_line(raw: &str, ci_mode: bool) -> String {
    let mut out = raw.to_string();

    // First rewrite any explicit `--config=playwright.config.*` / `-c playwright.config.*`
    out = out
        .replace("--config=playwright.config.", "--config=playright.config.")
        .replace("--config playwright.config.", "--config playright.config.")
        .replace("-c playwright.config.", "-c playright.config.");

    const PREFIXES: &[&str] = &["npx ", "bunx ", "pnpm exec ", "pnpm ", "yarn ", ""];
    let mut result = String::with_capacity(out.len() + 32);
    let mut i = 0usize;

    while i < out.len() {
        let rest = &out[i..];
        let mut matched = false;
        if is_cmd_boundary_before(&out, i) {
            for &prefix in PREFIXES {
                if !rest.starts_with(prefix) {
                    continue;
                }
                let after_prefix = &rest[prefix.len()..];
                if let Some(after_pw) = after_prefix.strip_prefix("playwright ") {
                    let after_pw_trimmed = after_pw.trim_start_matches(' ');
                    let ws_after_pw = after_pw.len() - after_pw_trimmed.len();
                    let sub_end = token_end(after_pw_trimmed, 0);
                    let subcmd = &after_pw_trimmed[..sub_end];
                    if subcmd == "install-deps" {
                        let consumed = prefix.len() + "playwright ".len() + ws_after_pw + sub_end;
                        result.push_str("echo \"playright: no OS deps required\"");
                        i += consumed;
                        matched = true;
                        break;
                    } else if subcmd == "install" {
                        let mut scan = sub_end;
                        let mut browser = "chromium";
                        while scan < after_pw_trimmed.len() {
                            let ws_start = scan;
                            while scan < after_pw_trimmed.len()
                                && after_pw_trimmed.as_bytes()[scan] == b' '
                            {
                                scan += 1;
                            }
                            if scan == ws_start || scan >= after_pw_trimmed.len() {
                                scan = ws_start;
                                break;
                            }
                            let tok_e = token_end(after_pw_trimmed, scan);
                            let tok = &after_pw_trimmed[scan..tok_e];
                            if matches!(
                                tok,
                                "--with-deps"
                                    | "--only-shell"
                                    | "--force"
                                    | "--dry-run"
                                    | "chromium"
                                    | "chromium-headless-shell"
                                    | "chrome"
                                    | "webkit"
                                    | "firefox"
                                    | "msedge"
                            ) {
                                if tok == "webkit" {
                                    browser = "webkit";
                                } else if tok == "chrome-headless-shell" || tok == "chromium-headless-shell" {
                                    browser = "chrome-headless-shell";
                                } else if tok == "chromium" || tok == "chrome" {
                                    browser = "chromium";
                                }
                                scan = tok_e;
                            } else {
                                scan = ws_start;
                                break;
                            }
                        }
                        let consumed = prefix.len() + "playwright ".len() + ws_after_pw + scan;
                        if ci_mode {
                            if prefix.starts_with("bunx") {
                                result.push_str("bunx @crewkit/playright install ");
                            } else {
                                result.push_str("npx @crewkit/playright install ");
                            }
                        } else {
                            result.push_str("playright install ");
                        }
                        result.push_str(browser);
                        i += consumed;
                        matched = true;
                        break;
                    } else if subcmd == "test" {
                        let consumed = prefix.len() + "playwright ".len() + ws_after_pw + sub_end;
                        if ci_mode {
                            if prefix.starts_with("bunx") {
                                result.push_str("bunx @crewkit/playright test");
                            } else {
                                result.push_str("npx @crewkit/playright test");
                            }
                        } else {
                            result.push_str("playright test");
                        }
                        i += consumed;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let ch = out[i..].chars().next().unwrap();
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

fn rewrite_package_script(script: &str) -> String {
    rewrite_playwright_command_line(script, false)
}

fn detect_json_indent(raw: &str) -> &'static [u8] {
    for line in raw.lines().skip(1) {
        if line.starts_with('\t') {
            return b"\t";
        }
        let spaces = line.bytes().take_while(|&b| b == b' ').count();
        if spaces >= 4 {
            return b"    ";
        }
        if spaces == 2 {
            return b"  ";
        }
    }
    b"  "
}

/// Order-preserving JSON AST used exclusively for `package.json` rewrites so key ordering
/// (e.g. `"exports": { "types", "import", "default" }`) stays intact without needing global
/// `serde_json/preserve_order`.
#[derive(Debug, Clone)]
enum OrderedJson {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    String(String),
    Array(Vec<OrderedJson>),
    Object(Vec<(String, OrderedJson)>),
}

impl OrderedJson {
    fn as_object(&self) -> Option<&[(String, OrderedJson)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn as_object_mut(&mut self) -> Option<&mut Vec<(String, OrderedJson)>> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

fn obj_get<'a>(entries: &'a [(String, OrderedJson)], key: &str) -> Option<&'a OrderedJson> {
    entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn obj_get_mut<'a>(
    entries: &'a mut [(String, OrderedJson)],
    key: &str,
) -> Option<&'a mut OrderedJson> {
    entries.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn obj_contains_key(entries: &[(String, OrderedJson)], key: &str) -> bool {
    entries.iter().any(|(k, _)| k == key)
}

fn obj_remove(entries: &mut Vec<(String, OrderedJson)>, key: &str) -> bool {
    if let Some(pos) = entries.iter().position(|(k, _)| k == key) {
        entries.remove(pos);
        true
    } else {
        false
    }
}

fn obj_insert_or_update(entries: &mut Vec<(String, OrderedJson)>, key: String, val: OrderedJson) {
    if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| k == &key) {
        *existing = val;
    } else {
        entries.push((key, val));
    }
}

impl Serialize for OrderedJson {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Int(n) => serializer.serialize_i64(*n),
            Self::UInt(n) => serializer.serialize_u64(*n),
            Self::Float(f) => serializer.serialize_f64(*f),
            Self::String(s) => serializer.serialize_str(s),
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedJsonVisitor;
        impl<'de> serde::de::Visitor<'de> for OrderedJsonVisitor {
            type Value = OrderedJson;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any valid JSON value")
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(OrderedJson::Null)
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(OrderedJson::Bool(v))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Int(v))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OrderedJson::UInt(v))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Float(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OrderedJson::String(v.to_string()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(OrderedJson::String(v))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(el) = seq.next_element()? {
                    items.push(el);
                }
                Ok(OrderedJson::Array(items))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, OrderedJson>()? {
                    obj_insert_or_update(&mut entries, k, v);
                }
                Ok(OrderedJson::Object(entries))
            }
        }
        deserializer.deserialize_any(OrderedJsonVisitor)
    }
}

fn format_json_preserving_indent(val: &OrderedJson, raw: &str) -> anyhow::Result<String> {
    let indent = detect_json_indent(raw);
    let mut buf = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(indent);
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    serde::Serialize::serialize(val, &mut ser)?;
    let mut s = String::from_utf8(buf)?;
    s.push('\n');
    Ok(s)
}

fn rewrite_package_json(
    target_dir: &Path,
    keep_playwright: bool,
    has_playwright_signals: bool,
    has_bare_playwright_imports: bool,
    dry_run: bool,
) -> anyhow::Result<Option<String>> {
    let pkg_path = target_dir.join("package.json");
    if !pkg_path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&pkg_path)?;
    let Ok(mut val) = serde_json::from_str::<OrderedJson>(&raw) else {
        return Ok(None);
    };
    let Some(obj) = val.as_object_mut() else {
        return Ok(None);
    };

    let mut changed = false;
    let crew_in_deps = obj_get(obj, "dependencies")
        .and_then(OrderedJson::as_object)
        .is_some_and(|m| obj_contains_key(m, "@crewkit/playright"));
    let crew_in_dev = obj_get(obj, "devDependencies")
        .and_then(OrderedJson::as_object)
        .is_some_and(|m| obj_contains_key(m, "@crewkit/playright"));

    let pw_test_in_deps = obj_get(obj, "dependencies")
        .and_then(OrderedJson::as_object)
        .is_some_and(|m| obj_contains_key(m, "@playwright/test"));
    let pw_test_in_dev = obj_get(obj, "devDependencies")
        .and_then(OrderedJson::as_object)
        .is_some_and(|m| obj_contains_key(m, "@playwright/test"));
    let has_pw_pkg = pw_test_in_deps
        || pw_test_in_dev
        || obj_get(obj, "dependencies")
            .and_then(OrderedJson::as_object)
            .is_some_and(|m| obj_contains_key(m, "playwright"))
        || obj_get(obj, "devDependencies")
            .and_then(OrderedJson::as_object)
            .is_some_and(|m| obj_contains_key(m, "playwright"));

    let desired_ver = format!("^{}", env!("CARGO_PKG_VERSION"));

    if !keep_playwright {
        for dep_key in ["devDependencies", "dependencies"] {
            if let Some(deps) = obj_get_mut(obj, dep_key).and_then(OrderedJson::as_object_mut) {
                if obj_remove(deps, "@playwright/test") {
                    changed = true;
                }
                if !has_bare_playwright_imports && obj_remove(deps, "playwright") {
                    changed = true;
                }
            }
        }
    }

    let mut script_changed = false;
    if let Some(scripts) = obj_get_mut(obj, "scripts").and_then(OrderedJson::as_object_mut) {
        for (_, script_val) in scripts.iter_mut() {
            if let Some(orig) = script_val.as_str() {
                let next = rewrite_package_script(orig);
                if next != orig {
                    *script_val = OrderedJson::String(next);
                    changed = true;
                    script_changed = true;
                }
            }
        }
    }

    if !crew_in_deps
        && !crew_in_dev
        && (has_playwright_signals || has_pw_pkg || script_changed)
    {
        let target_key = if pw_test_in_deps && !pw_test_in_dev {
            "dependencies"
        } else {
            "devDependencies"
        };
        if !obj_contains_key(obj, target_key) {
            obj.push((target_key.to_string(), OrderedJson::Object(Vec::new())));
        }
        if let Some(deps_obj) = obj_get_mut(obj, target_key).and_then(OrderedJson::as_object_mut) {
            obj_insert_or_update(
                deps_obj,
                "@crewkit/playright".to_string(),
                OrderedJson::String(desired_ver),
            );
            changed = true;
        }
    }

    if !changed {
        return Ok(None);
    }
    if !dry_run {
        let formatted = format_json_preserving_indent(&val, &raw)?;
        std::fs::write(&pkg_path, formatted)?;
    }
    Ok(Some(pkg_path.to_string_lossy().to_string()))
}

fn rewrite_workflow_content(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        lines.push(rewrite_playwright_command_line(line, true));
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
    let existing: Vec<String> = raw
        .lines()
        .map(|l| l.trim().trim_start_matches('/').to_string())
        .collect();
    let mut additions = Vec::new();
    if !existing.iter().any(|l| l == ".playright/" || l == ".playright") {
        additions.push(".playright/");
    }
    if !existing
        .iter()
        .any(|l| l == "test-results/" || l == "test-results")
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
    viewport: {{ width: 1280, height: 720 }},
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
            || name.ends_with(".spec.cts")
            || name.ends_with(".test.cts")
            || name.ends_with(".spec.tsx")
            || name.ends_with(".test.tsx")
            || name.ends_with(".spec.js")
            || name.ends_with(".test.js")
            || name.ends_with(".spec.mjs")
            || name.ends_with(".test.mjs")
            || name.ends_with(".spec.cjs")
            || name.ends_with(".test.cjs")
            || name.ends_with(".spec.jsx")
            || name.ends_with(".test.jsx")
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

fn uses_bare_playwright_package(input: &str) -> bool {
    [
        "from 'playwright'",
        "from \"playwright\"",
        "import 'playwright'",
        "import \"playwright\"",
        "import('playwright')",
        "import(\"playwright\")",
        "require('playwright')",
        "require(\"playwright\")",
    ]
    .iter()
    .any(|pat| input.contains(pat))
}

/// Points relative imports of the Playwright config (`'../playwright.config'`, often used to
/// share `STORAGE_STATE` or a base URL) at the migrated `playright.config` file, with the
/// extension the migration gives it.
fn rewrite_config_imports(input: &str) -> String {
    const NEEDLE: &str = "/playwright.config";
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(NEEDLE) {
        let at = cursor + rel;
        let after = at + NEEDLE.len();
        // The specifier must be a quoted relative path: `'./…`, `'../…`, `"../../…`.
        let before = &input[..at + 1];
        let quote_pos = before.rfind(['\'', '"', '`']);
        let rest = &input[after..];
        let ext_len = [".ts", ".mts", ".cts", ".mjs", ".cjs", ".js", ""]
            .iter()
            .find(|e| {
                rest.starts_with(**e)
                    && rest[e.len()..].starts_with(['\'', '"', '`'])
            })
            .map(|e| e.len());
        // The closing quote must be the opening one (no slicing: a multi-byte character or the
        // end of input may follow the needle).
        let closing = ext_len.and_then(|len| rest[len..].chars().next());
        let relative = quote_pos.is_some_and(|q| {
            let spec = &input[q + 1..at + 1];
            (spec.starts_with("./") || spec.starts_with("../"))
                && !spec.contains(char::is_whitespace)
                && input[q..].chars().next() == closing
        });
        match (ext_len, relative) {
            (Some(len), true) => {
                let ext = &rest[..len];
                // Same mapping as the config file itself.
                let new_ext = match ext {
                    ".cts" | ".js" | ".cjs" => "",
                    other => other,
                };
                out.push_str(&input[cursor..at]);
                out.push_str("/playright.config");
                out.push_str(new_ext);
                cursor = after + len;
            }
            _ => {
                out.push_str(&input[cursor..after]);
                cursor = after;
            }
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn rewrite_playwright_imports(input: &str) -> String {
    let mut s = input
        .replace("@playwright/test/test", "@crewkit/playright/test")
        .replace("from '@playwright/test'", "from '@crewkit/playright'")
        .replace("from \"@playwright/test\"", "from \"@crewkit/playright\"")
        .replace("import '@playwright/test'", "import '@crewkit/playright'")
        .replace("import \"@playwright/test\"", "import \"@crewkit/playright\"")
        .replace("import('@playwright/test')", "import('@crewkit/playright')")
        .replace("import(\"@playwright/test\")", "import(\"@crewkit/playright\")")
        .replace("require('@playwright/test')", "require('@crewkit/playright')")
        .replace("require(\"@playwright/test\")", "require(\"@crewkit/playright\")")
        .replace(
            "require.resolve('@playwright/test')",
            "require.resolve('@crewkit/playright')",
        )
        .replace(
            "require.resolve(\"@playwright/test\")",
            "require.resolve(\"@crewkit/playright\")",
        );

    // Collapse spaced/multiline dynamic `import( '@playwright/test' )` / `require( '@playwright/test' )`
    for (needle_q, repl_q) in [
        ("'@playwright/test'", "'@crewkit/playright'"),
        ("\"@playwright/test\"", "\"@crewkit/playright\""),
    ] {
        let mut out = String::with_capacity(s.len());
        let mut cursor = 0usize;
        while let Some(rel_idx) = s[cursor..].find(needle_q) {
            let abs_idx = cursor + rel_idx;
            let before = &s[..abs_idx];
            let trimmed_before = before.trim_end();
            let is_module_call_or_from = trimmed_before.ends_with("from")
                || trimmed_before.ends_with("import")
                || trimmed_before.ends_with("import(")
                || trimmed_before.ends_with("require(")
                || trimmed_before.ends_with("require.resolve(");
            if is_module_call_or_from {
                out.push_str(&s[cursor..abs_idx]);
                out.push_str(repl_q);
                cursor = abs_idx + needle_q.len();
            } else {
                out.push_str(&s[cursor..abs_idx + needle_q.len()]);
                cursor = abs_idx + needle_q.len();
            }
        }
        out.push_str(&s[cursor..]);
        s = out;
    }
    s
}

fn convert_cjs_destructure_aliases(lhs: &str) -> String {
    let trimmed = lhs.trim();
    if let Some(inner) = trimmed.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
        let parts: Vec<String> = inner
            .split(',')
            .map(|seg| seg.trim())
            .filter(|seg| !seg.is_empty())
            .map(|seg| {
                if let Some((orig, alias)) = seg.split_once(':') {
                    format!("{} as {}", orig.trim(), alias.trim())
                } else {
                    seg.to_string()
                }
            })
            .collect();
        format!("{{ {} }}", parts.join(", "))
    } else {
        trimmed.to_string()
    }
}

fn collapse_multiline_require_decl(raw: &str) -> String {
    let mut s = raw.to_string();
    for needle in [
        "require('@crewkit/playright')",
        "require(\"@crewkit/playright\")",
    ] {
        while let Some(req_idx) = s.find(needle) {
            // Search backwards on a small slice for `const ` / `let ` / `var ` containing newlines
            let prefix = &s[..req_idx];
            let decl_start = ["const ", "let ", "var "]
                .iter()
                .filter_map(|kw| prefix.rfind(kw))
                .max();
            let Some(ds) = decl_start else {
                break;
            };
            let span = &s[ds..req_idx];
            if !span.contains('\n') || !span.contains('=') || span.contains(';') {
                break;
            }
            let collapsed_span = span
                .lines()
                .map(|l| l.trim())
                .collect::<Vec<_>>()
                .join(" ");
            let mut next = String::with_capacity(s.len());
            next.push_str(&s[..ds]);
            next.push_str(&collapsed_span);
            next.push_str(&s[req_idx..]);
            s = next;
        }
    }
    s
}

fn translate_playwright_config(raw: &str) -> String {
    let s0 = collapse_multiline_require_decl(&rewrite_playwright_imports(raw));

    // Convert CommonJS config imports/exports when migrating playwright.config.{js,cjs} -> playright.config.ts
    let mut converted_lines = Vec::new();
    for line in s0.lines() {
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
                    let lhs_t = lhs.trim();
                    if lhs_t.starts_with('{') && lhs_t.ends_with('}') {
                        converted_lines.push(format!(
                            "{indent}import {} from '@crewkit/playright';",
                            convert_cjs_destructure_aliases(lhs_t)
                        ));
                    } else {
                        converted_lines.push(format!(
                            "{indent}import * as {lhs_t} from '@crewkit/playright';"
                        ));
                    }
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
    let mut s = converted_lines.join("\n");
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

    let needs_cjs_shim = s.contains("export default")
        && (s.contains("require(") || s.contains("__dirname") || s.contains("__filename"))
        && !s.contains("__prCreateRequire");
    if needs_cjs_shim {
        let shim = "\
import { createRequire as __prCreateRequire } from 'node:module';
import { fileURLToPath as __prFileURLToPath } from 'node:url';
import __prPath from 'node:path';
const require = __prCreateRequire(import.meta.url);
const __filename = __prFileURLToPath(import.meta.url);
const __dirname = __prPath.dirname(__filename);
";
        s = format!("{shim}{s}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_masking_keeps_code_strings_and_lines() {
        let src = "const a = 'http://x'; // Desktop Firefox\n/* Desktop\n Firefox */ b(\"//no\");\n";
        let masked = mask_js_comments(src);
        assert_eq!(masked.lines().count(), src.lines().count());
        assert!(masked.contains("'http://x'"));
        assert!(masked.contains("b(\"//no\");"));
        assert!(!masked.contains("Firefox"));
    }

    #[test]
    fn config_import_rewrite_never_panics_on_odd_endings() {
        for input in [
            "import c from './playwright.config",
            "import c from './playwright.config\u{2019};",
            "const p = './playwright.config\u{e9}';",
        ] {
            let _ = rewrite_config_imports(input);
        }
        assert_eq!(
            rewrite_config_imports("import c from './playwright.config\u{2019};"),
            "import c from './playwright.config\u{2019};"
        );
    }

    #[test]
    fn relative_config_imports_follow_the_migrated_config() {
        let src = "import { STORAGE_STATE } from '../playwright.config';\n\
                   import cfg from \"./playwright.config.ts\";\n\
                   const c = require('../../playwright.config.js');\n\
                   import x from 'playwright.config';\n\
                   // see ../playwright.config for details\n";
        let out = rewrite_config_imports(src);
        assert!(out.contains("from '../playright.config';"), "{out}");
        assert!(out.contains("from \"./playright.config.ts\";"), "{out}");
        assert!(out.contains("require('../../playright.config');"), "{out}");
        assert!(out.contains("from 'playwright.config';"), "bare specifier kept: {out}");
        assert!(out.contains("see ../playwright.config for"), "comment kept: {out}");
    }

    #[test]
    fn commented_out_firefox_project_raises_no_warning() {
        let src = "projects: [\n  { name: 'chromium', use: { ...devices['Desktop Chrome'] } },\n  // {\n  //   use: { ...devices['Desktop Firefox'] },\n  // },\n  /* firefox.launch( */\n]\n";
        let mut warnings = Vec::new();
        collect_unsupported_warnings(Path::new("cfg.ts"), src, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!mask_js_comments(src).contains("Desktop Firefox"));
        let live = "projects: [{ use: { ...devices['Desktop Firefox'] } }]\n";
        assert!(mask_js_comments(live).contains("Desktop Firefox"));
    }

    #[test]
    fn context_tracing_raises_no_unsupported_warning() {
        let src = "await context.tracing.start({ screenshots: true, snapshots: true });\n\
                   await context.tracing.stop({ path: 'trace.zip' });\n";
        let mut warnings = Vec::new();
        collect_unsupported_warnings(Path::new("trace.spec.ts"), src, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn ordered_json_preserves_exports_condition_order() {
        let raw = "{\n  \"name\": \"demo\",\n  \"exports\": {\n    \".\": {\n      \"types\": \"./dist/index.d.ts\",\n      \"import\": \"./dist/index.js\",\n      \"default\": \"./dist/index.js\"\n    }\n  },\n  \"scripts\": {\n    \"test\": \"playwright test\"\n  }\n}\n";
        let val: OrderedJson = serde_json::from_str(raw).expect("parse");
        let out = format_json_preserving_indent(&val, raw).expect("format");
        let i_types = out.find("\"types\"").unwrap();
        let i_import = out.find("\"import\"").unwrap();
        let i_default = out.find("\"default\"").unwrap();
        assert!(i_types < i_import && i_import < i_default, "{out}");
    }
}
