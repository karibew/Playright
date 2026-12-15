//! Deterministic Test-from-a-Sentence compiler (`playright generate "<prompt>"`).
//!
//! Compiles a natural-language user journey into structured browser steps, executes them
//! against the live warm `playrightd` daemon using semantic `LocatorAction` chains (unless
//! `--plan-only`) to verify every step against the real DOM, and emits a clean, zero-AI-runtime
//! `@crewkit/playright` `.spec.ts` file. Optionally runs the generated spec via `playright test`
//! (`--verify`).

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    Command, EngineKind, LocatorActionKind, LocatorChain, LocatorStep, MouseButton, OpenOpts,
    ResponseStatus, StringMatcher, WaitOpts,
};
use serde::Serialize;

use crate::client::send_command;
use crate::explore_cmd::{js_string_literal, validate_http_url};

pub struct GenerateOpts {
    pub prompt: String,
    pub url: Option<String>,
    pub as_profile: Option<String>,
    pub engine: Option<EngineKind>,
    pub output: Option<PathBuf>,
    pub name: Option<String>,
    pub plan_only: bool,
    pub verify: bool,
    pub timeout_ms: Option<u64>,
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PlannedStep {
    Open { url: String },
    Click { target: String },
    Fill { target: String, value: String },
    Check { target: String },
    Select { target: String, value: String },
    WaitText { text: String },
    AssertText { text: String },
    AssertUrl { pattern: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerateResult {
    pub prompt: String,
    pub title: String,
    pub plan_only: bool,
    pub executed_live: bool,
    pub steps: Vec<PlannedStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    pub spec_code: String,
}

/// Extract quoted strings (`"..."` or `'...'` at token boundaries) from a clause in order.
fn extract_quoted(clause: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = clause.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let q = chars[i];
        let prev_is_word = i > 0 && chars[i - 1].is_alphanumeric();
        if q == '"' || (q == '\'' && !prev_is_word) {
            let mut buf = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    buf.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    break;
                }
                buf.push(chars[i]);
                i += 1;
            }
            if !buf.is_empty() {
                out.push(buf);
            }
        }
        i += 1;
    }
    out
}

/// Return the clause with all quoted spans replaced by spaces so preposition checks (`in`/`into`)
/// never match words inside quoted targets (e.g. `"Sign in email"`).
fn strip_quoted_spans(clause: &str) -> String {
    let chars: Vec<char> = clause.chars().collect();
    let mut out = String::with_capacity(clause.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        let prev_is_word = i > 0 && chars[i - 1].is_alphanumeric();
        if ch == '"' || (ch == '\'' && !prev_is_word) {
            out.push(' ');
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == ch {
                    break;
                }
                i += 1;
            }
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

/// Split a natural-language prompt into ordered action clauses, respecting escaped quotes
/// and apostrophes inside words (`user's`).
fn split_clauses(prompt: &str) -> Vec<String> {
    let mut raw_parts = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = prompt.chars().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        match quote {
            Some(q) => {
                if ch == '\\' && i + 1 < chars.len() {
                    cur.push(ch);
                    cur.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => {
                let prev_is_word = i > 0 && chars[i - 1].is_alphanumeric();
                if ch == '"' || (ch == '\'' && !prev_is_word) {
                    quote = Some(ch);
                    cur.push(ch);
                } else if matches!(ch, ',' | ';' | '\n') {
                    let t = cur.trim();
                    if !t.is_empty() {
                        raw_parts.push(t.to_string());
                    }
                    cur.clear();
                } else {
                    cur.push(ch);
                }
            }
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        raw_parts.push(cur.trim().to_string());
    }

    let mut clauses = Vec::new();
    for part in raw_parts {
        let mut buf = String::new();
        let mut q: Option<char> = None;
        let bytes = part.as_bytes();
        let mut idx = 0;
        let mut prev_ch: Option<char> = None;
        while idx < bytes.len() {
            let ch = part[idx..].chars().next().unwrap();
            if let Some(active) = q {
                if ch == '\\' && idx + 1 < bytes.len() {
                    let next = part[idx + 1..].chars().next().unwrap();
                    buf.push(ch);
                    buf.push(next);
                    idx += 1 + next.len_utf8();
                    prev_ch = Some(next);
                    continue;
                }
                buf.push(ch);
                if ch == active {
                    q = None;
                }
                idx += ch.len_utf8();
                prev_ch = Some(ch);
                continue;
            }
            let prev_is_word = prev_ch.is_some_and(char::is_alphanumeric);
            if ch == '"' || (ch == '\'' && !prev_is_word) {
                q = Some(ch);
                buf.push(ch);
                idx += 1;
                prev_ch = Some(ch);
                continue;
            }
            let rest_lower = part[idx..].to_ascii_lowercase();
            let sep_len = if rest_lower.starts_with(" and then ") {
                Some(10)
            } else if rest_lower.starts_with(" then ") {
                Some(6)
            } else if rest_lower.starts_with(" and ") {
                Some(5)
            } else if rest_lower.starts_with(" puis ") {
                Some(6)
            } else {
                None
            };
            if let Some(len) = sep_len {
                let t = buf.trim();
                if !t.is_empty() {
                    clauses.push(t.to_string());
                }
                buf.clear();
                idx += len;
                prev_ch = Some(' ');
                continue;
            }
            buf.push(ch);
            idx += ch.len_utf8();
            prev_ch = Some(ch);
        }
        if !buf.trim().is_empty() {
            clauses.push(buf.trim().to_string());
        }
    }
    clauses
}

/// Deterministically parse a natural-language prompt into executable browser steps + warnings
/// for any unrecognized clauses.
pub fn parse_prompt_to_steps(prompt: &str, base_url: Option<&str>) -> (Vec<PlannedStep>, Vec<String>) {
    let mut steps = Vec::new();
    let mut warnings = Vec::new();

    if let Some(u) = base_url {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            steps.push(PlannedStep::Open {
                url: trimmed.to_string(),
            });
        }
    }

    for clause in split_clauses(prompt) {
        let lower = clause.to_ascii_lowercase();
        let unquoted_lower = strip_quoted_spans(&clause).to_ascii_lowercase();
        let quoted = extract_quoted(&clause);

        // Open / Navigate / Go to
        if lower.starts_with("open ")
            || lower.starts_with("go to ")
            || lower.starts_with("goto ")
            || lower.starts_with("navigate to ")
            || lower.starts_with("visit ")
            || lower.starts_with("ouvre ")
        {
            if let Some(target_url) = quoted
                .first()
                .cloned()
                .or_else(|| clause.split_whitespace().last().map(ToString::to_string))
            {
                let resolved = if target_url.contains("://") || target_url.starts_with("javascript:") || target_url.starts_with("data:") {
                    target_url
                } else if let Some(b) = base_url {
                    format!("{}/{}", b.trim_end_matches('/'), target_url.trim_start_matches('/'))
                } else {
                    target_url
                };
                steps.push(PlannedStep::Open { url: resolved });
                continue;
            }
        }

        // Fill / Type / Enter
        if (lower.starts_with("fill ")
            || lower.starts_with("type ")
            || lower.starts_with("enter ")
            || lower.starts_with("remplis "))
            && quoted.len() >= 2
        {
            let (target, value) =
                if unquoted_lower.contains(" into ") || unquoted_lower.contains(" in ") {
                    (quoted[1].clone(), quoted[0].clone())
                } else {
                    (quoted[0].clone(), quoted[1].clone())
                };
            steps.push(PlannedStep::Fill { target, value });
            continue;
        }

        // Select
        if (lower.starts_with("select ") || lower.starts_with("choose ")) && quoted.len() >= 2 {
            steps.push(PlannedStep::Select {
                value: quoted[0].clone(),
                target: quoted[1].clone(),
            });
            continue;
        }

        // Check
        if lower.starts_with("check ") || lower.starts_with("toggle ") || lower.starts_with("coche ") {
            if let Some(target) = quoted.first() {
                steps.push(PlannedStep::Check {
                    target: target.clone(),
                });
                continue;
            }
        }

        // Click / Tap
        if lower.starts_with("click ") || lower.starts_with("clique ") || lower.starts_with("tap ") {
            if let Some(target) = quoted.first() {
                steps.push(PlannedStep::Click {
                    target: target.clone(),
                });
                continue;
            }
        }

        // Wait for
        if lower.starts_with("wait for ") || lower.starts_with("wait ") || lower.starts_with("attends ") {
            if let Some(text) = quoted.first() {
                steps.push(PlannedStep::WaitText { text: text.clone() });
                continue;
            }
        }

        // Verify / Expect / Assert
        if lower.starts_with("verify ")
            || lower.starts_with("expect ")
            || lower.starts_with("assert ")
            || lower.starts_with("see ")
            || lower.starts_with("vérifie ")
            || lower.starts_with("verifie ")
        {
            if unquoted_lower.contains("url") {
                if let Some(pat) = quoted
                    .first()
                    .cloned()
                    .or_else(|| clause.split_whitespace().last().map(ToString::to_string))
                {
                    steps.push(PlannedStep::AssertUrl { pattern: pat });
                    continue;
                }
            } else if let Some(text) = quoted.first() {
                steps.push(PlannedStep::AssertText { text: text.clone() });
                continue;
            }
        }

        warnings.push(format!("Unrecognized or unquoted clause skipped: `{clause}`"));
    }

    (steps, warnings)
}

fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Build the exact semantic `LocatorChain` matching `render_generated_spec` for live execution.
fn click_locator_chain(target: &str) -> LocatorChain {
    let m = StringMatcher::Substring {
        value: target.to_string(),
    };
    LocatorChain {
        steps: vec![
            LocatorStep::Role {
                role: "button".to_string(),
                name: Some(m.clone()),
                exact: false,
                checked: None,
                disabled: None,
                level: None,
                pressed: None,
                expanded: None,
                selected: None,
                include_hidden: false,
            },
            LocatorStep::Or {
                other: Box::new(LocatorChain {
                    steps: vec![LocatorStep::Role {
                        role: "link".to_string(),
                        name: Some(m.clone()),
                        exact: false,
                        checked: None,
                        disabled: None,
                        level: None,
                        pressed: None,
                        expanded: None,
                        selected: None,
                        include_hidden: false,
                    }],
                }),
            },
            LocatorStep::Or {
                other: Box::new(LocatorChain {
                    steps: vec![LocatorStep::Text {
                        matcher: m,
                        exact: false,
                    }],
                }),
            },
            LocatorStep::Nth { index: 0 },
        ],
    }
}

fn field_locator_chain(target: &str) -> LocatorChain {
    let m = StringMatcher::Substring {
        value: target.to_string(),
    };
    LocatorChain {
        steps: vec![
            LocatorStep::Label {
                matcher: m.clone(),
                exact: false,
            },
            LocatorStep::Or {
                other: Box::new(LocatorChain {
                    steps: vec![LocatorStep::Placeholder {
                        matcher: m,
                        exact: false,
                    }],
                }),
            },
            LocatorStep::Nth { index: 0 },
        ],
    }
}

pub fn render_generated_spec(title: &str, as_profile: Option<&str>, steps: &[PlannedStep]) -> String {
    let mut out = String::new();
    out.push_str("import { expect, test } from '@crewkit/playright';\n\n");
    if let Some(profile) = as_profile {
        out.push_str(&format!(
            "test.use({{ as: {} }});\n\n",
            js_string_literal(profile)
        ));
    }
    out.push_str(&format!(
        "test({}, async ({{ page }}) => {{\n",
        js_string_literal(title)
    ));

    for step in steps {
        match step {
            PlannedStep::Open { url } => {
                out.push_str(&format!("  await page.goto({});\n", js_string_literal(url)));
            }
            PlannedStep::Click { target } => {
                let lit = js_string_literal(target);
                out.push_str(&format!(
                    "  await page.getByRole('button', {{ name: {lit} }}).or(page.getByRole('link', {{ name: {lit} }})).or(page.getByText({lit})).first().click();\n"
                ));
            }
            PlannedStep::Fill { target, value } => {
                let t = js_string_literal(target);
                let v = js_string_literal(value);
                out.push_str(&format!(
                    "  await page.getByLabel({t}).or(page.getByPlaceholder({t})).first().fill({v});\n"
                ));
            }
            PlannedStep::Check { target } => {
                let t = js_string_literal(target);
                out.push_str(&format!(
                    "  await page.getByLabel({t}).or(page.getByPlaceholder({t})).first().check();\n"
                ));
            }
            PlannedStep::Select { target, value } => {
                let t = js_string_literal(target);
                let v = js_string_literal(value);
                out.push_str(&format!(
                    "  await page.getByLabel({t}).or(page.getByPlaceholder({t})).first().selectOption({v});\n"
                ));
            }
            PlannedStep::WaitText { text } | PlannedStep::AssertText { text } => {
                out.push_str(&format!(
                    "  await expect(page.getByText({}).first()).toBeVisible();\n",
                    js_string_literal(text)
                ));
            }
            PlannedStep::AssertUrl { pattern } => {
                let escaped_regex = escape_regex_literal(pattern);
                out.push_str(&format!(
                    "  await expect(page).toHaveURL(new RegExp({}));\n",
                    js_string_literal(&escaped_regex)
                ));
            }
        }
    }

    out.push_str("});\n");
    out
}

pub async fn run_generate_command(paths: &RuntimePaths, opts: GenerateOpts) -> Result<i32> {
    if opts.prompt.trim().is_empty() {
        anyhow::bail!("prompt must not be empty");
    }
    if opts.verify && opts.output.is_none() {
        anyhow::bail!("--verify requires -o / --output <path.spec.ts>");
    }
    if let Some(ref u) = opts.url {
        validate_http_url(u).with_context(|| "invalid --url")?;
    }

    let (steps, warnings) = parse_prompt_to_steps(&opts.prompt, opts.url.as_deref());
    if steps.is_empty() {
        anyhow::bail!(
            "could not parse any browser steps from prompt; use quoted targets, e.g. `open \"http://localhost:3000\", fill \"Email\" with \"a@b.com\", click \"Sign in\", verify \"Dashboard\"`"
        );
    }

    // Validate EVERY PlannedStep::Open URL against http:// / https:// before touching the daemon
    for step in &steps {
        if let PlannedStep::Open { url } = step {
            validate_http_url(url).with_context(|| format!("unsafe or invalid URL in prompt `{url}`"))?;
        }
    }

    if !opts.json {
        for w in &warnings {
            eprintln!("[playright generate] warning: {w}");
        }
    }

    let title = opts
        .name
        .clone()
        .unwrap_or_else(|| opts.prompt.chars().take(72).collect());

    let mut executed_live = false;
    if !opts.plan_only {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let session_id = format!("gen-{}-{ts}", std::process::id());
        let mut first_open = true;

        let exec_res: Result<()> = async {
            for step in &steps {
                let cmd = match step {
                    PlannedStep::Open { url } => {
                        let as_p = if first_open {
                            first_open = false;
                            opts.as_profile.clone()
                        } else {
                            None
                        };
                        Command::Open(OpenOpts {
                            url: url.clone(),
                            engine: opts.engine,
                            as_profile: as_p,
                            viewport: None,
                            snap: false,
                            strict_settle: false,
                            timeout_ms: opts.timeout_ms,
                            wait_until: None,
                        })
                    }
                    PlannedStep::Click { target } => Command::LocatorAction {
                        locator: click_locator_chain(target),
                        action: LocatorActionKind::Click {
                            button: MouseButton::Left,
                            click_count: 1,
                            force: false,
                            modifiers: Vec::new(),
                        },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::Fill { target, value } => Command::LocatorAction {
                        locator: field_locator_chain(target),
                        action: LocatorActionKind::Fill {
                            value: value.clone(),
                        },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::Check { target } => Command::LocatorAction {
                        locator: field_locator_chain(target),
                        action: LocatorActionKind::Check { force: false },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::Select { target, value } => Command::LocatorAction {
                        locator: field_locator_chain(target),
                        action: LocatorActionKind::SelectOption {
                            values: vec![value.clone()],
                            specs: Vec::new(),
                        },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::WaitText { text } | PlannedStep::AssertText { text } => {
                        Command::Wait(WaitOpts {
                            text: Some(text.clone()),
                            url: None,
                            selector: None,
                            ms: None,
                            timeout_ms: opts.timeout_ms,
                        })
                    }
                    PlannedStep::AssertUrl { pattern } => Command::Wait(WaitOpts {
                        text: None,
                        url: Some(format!("*{pattern}*")),
                        selector: None,
                        ms: None,
                        timeout_ms: opts.timeout_ms,
                    }),
                };

                let resp = send_command(paths, &session_id, cmd, true)
                    .await
                    .with_context(|| format!("live verification failed on step {step:?}"))?;
                if resp.status != ResponseStatus::Ok {
                    let msg = resp
                        .error
                        .map(|e| e.message)
                        .unwrap_or_else(|| "step failed".to_string());
                    anyhow::bail!("live verification failed on step {step:?}: {msg}");
                }
            }
            Ok(())
        }
        .await;

        let _ = send_command(
            paths,
            &session_id,
            Command::CloseSession {
                target_session: Some(session_id.clone()),
                all: false,
            },
            false,
        )
        .await;

        exec_res?;
        executed_live = true;
    }

    let spec_code = render_generated_spec(&title, opts.as_profile.as_deref(), &steps);
    let mut output_path = None;
    if let Some(ref out_p) = opts.output {
        if let Some(parent) = out_p.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(out_p, &spec_code)?;
        output_path = Some(out_p.display().to_string());
    }

    if opts.verify {
        let out_p = opts.output.as_ref().expect("validated above");
        let code = crate::test_runner::run_test_command(
            paths,
            crate::test_runner::TestCmdOpts {
                targets: vec![out_p.display().to_string()],
                config: None,
                workers: Some(1),
                grep: None,
                project: None,
                reporter: if opts.json {
                    Some("null".to_string())
                } else {
                    None
                },
                json: false,
                update_snapshots: false,
                retries: None,
                repeat_each: None,
                forbid_only: false,
                engine_override: opts.engine,
                timeout_ms: opts.timeout_ms,
                output_dir: None,
                max_failures: None,
                global_timeout: None,
                grep_invert: None,
                list: false,
                pass_with_no_tests: false,
                fail_on_flaky_tests: false,
                last_failed: false,
                only_changed: None,
                shard: None,
                debug: false,
                audit: None,
                quarantine: false,
                suppress_html_open: true,
                impacted: false,
                impact_base: None,
                impact_map: None,
                mock_mode: None,
                mock_dir: None,
                matrix: None,
            },
        )
        .await?;
        if code != 0 {
            anyhow::bail!(
                "generated spec `{}` failed verification run (exit {code})",
                out_p.display()
            );
        }
    }

    let result = GenerateResult {
        prompt: opts.prompt,
        title,
        plan_only: opts.plan_only,
        executed_live,
        steps,
        warnings,
        output_path: output_path.clone(),
        spec_code: spec_code.clone(),
    };

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if let Some(ref out_p) = output_path {
        println!(
            "Generated deterministic spec at {out_p} ({} step(s){}).",
            result.steps.len(),
            if executed_live {
                ", verified live"
            } else {
                ", plan-only"
            }
        );
    } else {
        println!("{spec_code}");
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_natural_language_prompt_handles_apostrophes_and_escapes_regex_in_url() {
        let prompt = r#"fill "Sign in email" with "alice@acme.com", click "Sign in", verify user's "Dashboard" and verify url "/users?page=1""#;
        let (steps, warnings) = parse_prompt_to_steps(prompt, Some("http://localhost:3000/login"));
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(
            steps,
            vec![
                PlannedStep::Open {
                    url: "http://localhost:3000/login".to_string()
                },
                PlannedStep::Fill {
                    target: "Sign in email".to_string(),
                    value: "alice@acme.com".to_string()
                },
                PlannedStep::Click {
                    target: "Sign in".to_string()
                },
                PlannedStep::AssertText {
                    text: "Dashboard".to_string()
                },
                PlannedStep::AssertUrl {
                    pattern: "/users?page=1".to_string()
                },
            ]
        );

        let spec = render_generated_spec("login\nflow", Some("admin"), &steps);
        assert!(spec.contains("test.use({ as: \"admin\" });"));
        assert!(spec.contains("test(\"login\\nflow\""));
        assert!(spec.contains("await page.goto(\"http://localhost:3000/login\");"));
        assert!(spec.contains("getByLabel(\"Sign in email\")"));
        assert!(spec.contains("toHaveURL(new RegExp(\"/users\\\\?page=1\"))"));
    }

    #[test]
    fn parses_into_order_and_warns_on_unrecognized_clauses() {
        let prompt = r#"type "Apollo" into "Project Name" then do something weird and select "Pro" in "Plan""#;
        let (steps, warnings) = parse_prompt_to_steps(prompt, None);
        assert_eq!(
            steps,
            vec![
                PlannedStep::Fill {
                    target: "Project Name".to_string(),
                    value: "Apollo".to_string()
                },
                PlannedStep::Select {
                    target: "Plan".to_string(),
                    value: "Pro".to_string()
                },
            ]
        );
        assert_eq!(warnings.len(), 1);
    }
}
