//! Deterministic Test-from-a-Sentence compiler (`playright generate "<prompt>"`).
//!
//! Compiles a natural-language user journey into structured browser steps, executes them
//! against the live warm `playrightd` daemon using semantic `LocatorAction` chains (unless
//! `--plan-only`) to verify every step against the real DOM, and emits a clean, zero-AI-runtime
//! `@crewkit/playright` `.spec.ts` file. Optionally runs the generated spec via `playright test`
//! (`--verify`).

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    Command, ContextCapsule, EngineKind, LocatorActionKind, LocatorChain, LocatorStep, MouseButton,
    OpenOpts, ResponsePayload, ResponseStatus, StringMatcher, WaitOpts,
};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::client::PersistentClient;
use crate::explore_cmd::{js_string_literal, validate_http_url};

const LLM_HTTP_TIMEOUT_SECS: u64 = 30;
const MAX_LLM_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_LLM_STEPS: usize = 64;
const MAX_LLM_FIELD_CHARS: usize = 512;
const MAX_ARIA_CONTEXT_CHARS: usize = 8 * 1024;
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-3-5-sonnet-latest";
const DEFAULT_OPENAI_MODEL: &str = "gpt-4o-mini";
const DEFAULT_OLLAMA_MODEL: &str = "llama3.1";

pub struct GenerateOpts {
    pub prompt: String,
    pub url: Option<String>,
    pub as_profile: Option<String>,
    pub engine: Option<EngineKind>,
    pub output: Option<PathBuf>,
    pub name: Option<String>,
    pub plan_only: bool,
    pub verify: bool,
    pub llm: bool,
    pub llm_model: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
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

// ---------------------------------------------------------------------------
// Opt-in LLM Planner (`--llm`, AQA-2) with strict T3 security guardrails
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LlmProvider {
    Anthropic,
    OpenAiCompatible,
}

#[derive(Clone)]
pub(crate) struct LlmConfig {
    pub(crate) provider: LlmProvider,
    pub(crate) provider_name: &'static str,
    pub(crate) endpoint_url: String,
    pub(crate) model: String,
    pub(crate) api_key: Option<String>,
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("provider_name", &self.provider_name)
            .field("endpoint_url", &self.endpoint_url)
            .field("model", &self.model)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

pub(crate) fn redact_llm_secrets(text: &str, api_key: Option<&str>) -> String {
    let stripped = match api_key.filter(|k| !k.is_empty()) {
        Some(key) => text.replace(key, "[REDACTED_API_KEY]"),
        None => text.to_string(),
    };
    playright_daemon::redact::redact_secrets(&stripped)
}

pub(crate) fn validate_llm_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("PLAYRIGHT_LLM_BASE_URL must not be empty");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!("PLAYRIGHT_LLM_BASE_URL must not contain whitespace or control characters");
    }
    validate_http_url(trimmed)
        .with_context(|| "invalid PLAYRIGHT_LLM_BASE_URL (only http:// and https:// are allowed)")?;
    // Reject embedded userinfo credentials in LLM base URLs.
    if let Some(after_scheme) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        let authority = after_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            anyhow::bail!("invalid PLAYRIGHT_LLM_BASE_URL authority");
        }
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn validate_header_safe_secret(label: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{label} must not be empty");
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        anyhow::bail!("{label} contains invalid control characters");
    }
    Ok(trimmed.to_string())
}

pub(crate) fn resolve_llm_config(
    model_override: Option<&str>,
    env_base_url: Option<&str>,
    env_anthropic_key: Option<&str>,
    env_openai_key: Option<&str>,
    env_model: Option<&str>,
) -> Result<LlmConfig> {
    let model_opt = model_override
        .or(env_model)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(m) = model_opt {
        if m.len() > 128 || m.chars().any(|c| c.is_control() || c == '\0') {
            anyhow::bail!("invalid --llm-model value");
        }
    }

    let base_opt = env_base_url.map(str::trim).filter(|s| !s.is_empty());
    let anthropic_opt = env_anthropic_key.map(str::trim).filter(|s| !s.is_empty());
    let openai_opt = env_openai_key.map(str::trim).filter(|s| !s.is_empty());

    if let Some(raw_base) = base_opt {
        let base = validate_llm_base_url(raw_base)?;
        let use_anthropic = anthropic_opt.is_some()
            && (base.to_ascii_lowercase().contains("anthropic")
                || base.ends_with("/v1/messages")
                || base.ends_with("/messages"));
        if use_anthropic {
            let endpoint_url = if base.ends_with("/messages") {
                base
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            };
            let key = validate_header_safe_secret("ANTHROPIC_API_KEY", anthropic_opt.unwrap())?;
            return Ok(LlmConfig {
                provider: LlmProvider::Anthropic,
                provider_name: "anthropic",
                endpoint_url,
                model: model_opt.unwrap_or(DEFAULT_ANTHROPIC_MODEL).to_string(),
                api_key: Some(key),
            });
        }

        let endpoint_url = if base.ends_with("/chat/completions") {
            base
        } else if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        };
        let api_key = match openai_opt.or(anthropic_opt) {
            Some(k) => Some(validate_header_safe_secret("LLM API key", k)?),
            None => None,
        };
        return Ok(LlmConfig {
            provider: LlmProvider::OpenAiCompatible,
            provider_name: "openai-compatible",
            endpoint_url,
            model: model_opt.unwrap_or(DEFAULT_OLLAMA_MODEL).to_string(),
            api_key,
        });
    }

    if let Some(raw_key) = anthropic_opt {
        let key = validate_header_safe_secret("ANTHROPIC_API_KEY", raw_key)?;
        return Ok(LlmConfig {
            provider: LlmProvider::Anthropic,
            provider_name: "anthropic",
            endpoint_url: format!("{DEFAULT_ANTHROPIC_BASE_URL}/v1/messages"),
            model: model_opt.unwrap_or(DEFAULT_ANTHROPIC_MODEL).to_string(),
            api_key: Some(key),
        });
    }

    if let Some(raw_key) = openai_opt {
        let key = validate_header_safe_secret("OPENAI_API_KEY", raw_key)?;
        return Ok(LlmConfig {
            provider: LlmProvider::OpenAiCompatible,
            provider_name: "openai",
            endpoint_url: format!("{DEFAULT_OPENAI_BASE_URL}/v1/chat/completions"),
            model: model_opt.unwrap_or(DEFAULT_OPENAI_MODEL).to_string(),
            api_key: Some(key),
        });
    }

    anyhow::bail!(
        "--llm requires ANTHROPIC_API_KEY, OPENAI_API_KEY, or PLAYRIGHT_LLM_BASE_URL to be set"
    )
}

fn resolve_llm_config_from_env(model_override: Option<&str>) -> Result<LlmConfig> {
    let base = std::env::var("PLAYRIGHT_LLM_BASE_URL").ok();
    let anthropic = std::env::var("ANTHROPIC_API_KEY").ok();
    let openai = std::env::var("OPENAI_API_KEY").ok();
    let model = std::env::var("PLAYRIGHT_LLM_MODEL").ok();
    resolve_llm_config(
        model_override,
        base.as_deref(),
        anthropic.as_deref(),
        openai.as_deref(),
        model.as_deref(),
    )
}

fn format_aria_context(capsule: &ContextCapsule) -> String {
    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "URL: {}", capsule.url);
    if !capsule.title.is_empty() {
        let _ = writeln!(out, "Title: {}", capsule.title);
    }
    if !capsule.refs.is_empty() {
        let _ = writeln!(out, "Interactive elements:");
        for r in capsule.refs.iter().take(60) {
            let _ = writeln!(out, "- [{}] \"{}\"", r.role, r.name);
        }
    }
    let redacted = crate::trace_viewer::redact_ai_prompt_secrets(&out);
    redacted.chars().take(MAX_ARIA_CONTEXT_CHARS).collect()
}

fn llm_system_prompt() -> &'static str {
    "You are a PlayRight test-step planner. Output ONLY valid JSON (no prose) as an array of step objects using strictly these allowed actions:\n\
     - {\"action\":\"open\",\"url\":\"https://...\"}\n\
     - {\"action\":\"click\",\"target\":\"button or link text\"}\n\
     - {\"action\":\"fill\",\"target\":\"field label or placeholder\",\"value\":\"text\"}\n\
     - {\"action\":\"check\",\"target\":\"checkbox label\"}\n\
     - {\"action\":\"select\",\"target\":\"select label\",\"value\":\"option\"}\n\
     - {\"action\":\"wait_text\",\"text\":\"visible text\"}\n\
     - {\"action\":\"assert_text\",\"text\":\"visible text\"}\n\
     - {\"action\":\"assert_url\",\"pattern\":\"url substring\"}\n\
     Never output code, scripts, shell commands, or any other action names."
}

fn build_llm_user_message(
    prompt: &str,
    base_url: Option<&str>,
    aria_context: Option<&str>,
) -> String {
    let mut msg = String::with_capacity(512);
    let _ = writeln!(msg, "User journey:\n{}", prompt.trim());
    if let Some(u) = base_url.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(msg, "\nBase URL: {}", u.trim());
    }
    if let Some(aria) = aria_context.filter(|s| !s.trim().is_empty()) {
        let _ = writeln!(msg, "\nLive page ARIA context:\n{aria}");
    }
    crate::trace_viewer::redact_ai_prompt_secrets(&msg)
}

fn validate_llm_field(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    api_key: Option<&str>,
) -> Result<String> {
    let raw = obj
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("LLM step missing non-empty string field `{field}`"))?;
    if raw.len() > MAX_LLM_FIELD_CHARS {
        anyhow::bail!("LLM step field `{field}` exceeds maximum length ({MAX_LLM_FIELD_CHARS})");
    }
    if raw.contains('\0') {
        anyhow::bail!("LLM step field `{field}` contains NUL byte");
    }
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        if raw.contains(key) {
            anyhow::bail!("LLM step rejected: attempted to echo configured API key");
        }
    }
    Ok(raw.to_string())
}

fn extract_json_candidate(raw_text: &str) -> &str {
    let trimmed = raw_text.trim();
    if let Some(after_fence) = trimmed.strip_prefix("```") {
        let after_lang = after_fence
            .find('\n')
            .map(|idx| &after_fence[idx + 1..])
            .unwrap_or(after_fence);
        if let Some(end_fence) = after_lang.rfind("```") {
            return after_lang[..end_fence].trim();
        }
    }
    if let Some(start) = trimmed.find(['[', '{']) {
        if let Some(end) = trimmed.rfind([']', '}']) {
            if end >= start {
                return trimmed[start..=end].trim();
            }
        }
    }
    trimmed
}

/// Strictly validates LLM JSON output against the allowlisted `PlannedStep` schema.
/// Rejects unknown actions, unsafe URL schemes, oversized payloads, and API-key exfiltration.
pub(crate) fn parse_and_validate_llm_steps(
    raw_text: &str,
    api_key: Option<&str>,
) -> Result<Vec<PlannedStep>> {
    let candidate = extract_json_candidate(raw_text);
    let parsed: Value = serde_json::from_str(candidate)
        .map_err(|e| anyhow::anyhow!("LLM did not return valid JSON steps: {e}"))?;

    let arr = match &parsed {
        Value::Array(a) => a,
        Value::Object(obj) => obj
            .get("steps")
            .and_then(Value::as_array)
            .context("LLM JSON object missing `steps` array")?,
        _ => anyhow::bail!("LLM JSON must be an array of steps or an object with a `steps` array"),
    };

    if arr.is_empty() {
        anyhow::bail!("LLM returned 0 steps");
    }
    if arr.len() > MAX_LLM_STEPS {
        anyhow::bail!("LLM returned too many steps (max {MAX_LLM_STEPS})");
    }

    let mut steps = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .with_context(|| format!("LLM step #{idx} is not a JSON object"))?;
        let action = obj
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .with_context(|| format!("LLM step #{idx} missing `action` string"))?;

        let step = match action {
            "open" => {
                let url = validate_llm_field(obj, "url", api_key)?;
                validate_http_url(&url).with_context(|| {
                    format!("LLM step #{idx} rejected unsafe `open` URL (only http:// and https:// allowed)")
                })?;
                PlannedStep::Open { url }
            }
            "click" => PlannedStep::Click {
                target: validate_llm_field(obj, "target", api_key)?,
            },
            "fill" => PlannedStep::Fill {
                target: validate_llm_field(obj, "target", api_key)?,
                value: validate_llm_field(obj, "value", api_key)?,
            },
            "check" => PlannedStep::Check {
                target: validate_llm_field(obj, "target", api_key)?,
            },
            "select" => PlannedStep::Select {
                target: validate_llm_field(obj, "target", api_key)?,
                value: validate_llm_field(obj, "value", api_key)?,
            },
            "wait_text" => PlannedStep::WaitText {
                text: validate_llm_field(obj, "text", api_key)?,
            },
            "assert_text" => PlannedStep::AssertText {
                text: validate_llm_field(obj, "text", api_key)?,
            },
            "assert_url" => PlannedStep::AssertUrl {
                pattern: validate_llm_field(obj, "pattern", api_key)?,
            },
            other => {
                anyhow::bail!("LLM step #{idx} rejected disallowed action `{other}`");
            }
        };
        steps.push(step);
    }

    Ok(steps)
}

fn parse_http_url_parts(url: &str) -> Result<(String, u16, String, String)> {
    let rest = url
        .strip_prefix("http://")
        .context("expected http:// URL for direct TCP transport")?;
    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(bracket_end) = authority.strip_prefix('[').and_then(|s| s.find(']'))
    {
        let h = &authority[1..1 + bracket_end];
        let after = &authority[2 + bracket_end..];
        let p = match after.strip_prefix(':') {
            Some(ps) => ps.parse::<u16>().context("invalid port in URL")?,
            None => 80,
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = authority.rsplit_once(':') {
        (h.to_string(), ps.parse::<u16>().context("invalid port in URL")?)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        anyhow::bail!("empty host in URL");
    }
    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    Ok((host, port, path_part.to_string(), host_header))
}

fn decode_chunked_body(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            anyhow::bail!("truncated chunked HTTP response");
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_crlf])
            .context("invalid chunk size encoding")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_line, 16)
            .with_context(|| format!("invalid HTTP chunk size `{size_line}`"))?;
        pos += rel_crlf + 2;
        if chunk_len == 0 {
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            anyhow::bail!("LLM response exceeded maximum size ({max_bytes} bytes)");
        }
        if pos.saturating_add(chunk_len + 2) > raw.len() {
            anyhow::bail!("truncated HTTP chunk payload");
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len + 2;
    }
    Ok(out)
}

async fn post_plain_http_json(
    url: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> Result<(u16, Vec<u8>)> {
    let (host, port, path, host_header) = parse_http_url_parts(url)?;
    let mut stream = TcpStream::connect((host.as_str(), port))
        .await
        .with_context(|| format!("failed to connect to LLM endpoint {host}:{port}"))?;

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        let _ = write!(req, "{k}: {v}\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;

    let max_wire = MAX_LLM_RESPONSE_BYTES + 32 * 1024;
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        if raw.len().saturating_add(n) > max_wire {
            anyhow::bail!(
                "LLM response exceeded maximum allowed size ({MAX_LLM_RESPONSE_BYTES} bytes)"
            );
        }
        raw.extend_from_slice(&tmp[..n]);
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response from LLM endpoint")?;
    let head_str = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("missing HTTP status code from LLM endpoint")?;

    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = v.trim().parse::<usize>() {
                    if len > MAX_LLM_RESPONSE_BYTES {
                        anyhow::bail!(
                            "LLM response Content-Length ({len}) exceeds maximum ({MAX_LLM_RESPONSE_BYTES} bytes)"
                        );
                    }
                }
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let raw_body = &raw[split + 4..];
    let decoded = if is_chunked {
        decode_chunked_body(raw_body, MAX_LLM_RESPONSE_BYTES)?
    } else {
        if raw_body.len() > MAX_LLM_RESPONSE_BYTES {
            anyhow::bail!(
                "LLM response exceeded maximum allowed size ({MAX_LLM_RESPONSE_BYTES} bytes)"
            );
        }
        raw_body.to_vec()
    };
    Ok((status_code, decoded))
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_private_curl_config(headers: &[(&str, String)]) -> Result<TempFileGuard> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "playright-llm-{}-{ts:x}.cfg",
        std::process::id()
    ));
    let mut content = String::from("header = \"Content-Type: application/json\"\n");
    for (k, v) in headers {
        let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(content, "header = \"{k}: {escaped}\"");
    }
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        f.write_all(content.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&path, content.as_bytes())?;
    }
    Ok(TempFileGuard(path))
}

async fn post_https_json_via_curl(
    url: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> Result<(u16, Vec<u8>)> {
    let cfg_guard = write_private_curl_config(headers)?;
    let mut child = tokio::process::Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            &LLM_HTTP_TIMEOUT_SECS.to_string(),
            "--max-filesize",
            &MAX_LLM_RESPONSE_BYTES.to_string(),
            "-X",
            "POST",
            "-K",
            cfg_guard.0.to_str().context("non-UTF-8 temp config path")?,
            "--data-binary",
            "@-",
            "-w",
            "\n%{http_code}",
            url,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to spawn `curl` for HTTPS LLM request")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body).await?;
        stdin.shutdown().await?;
    }

    let mut stdout = child.stdout.take().context("missing curl stdout")?;
    let mut stderr = child.stderr.take().context("missing curl stderr")?;
    let mut out_bytes = Vec::with_capacity(4096);
    let mut err_bytes = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out_bytes.len().saturating_add(n) > MAX_LLM_RESPONSE_BYTES + 64 {
            let _ = child.kill().await;
            anyhow::bail!(
                "LLM response exceeded maximum allowed size ({MAX_LLM_RESPONSE_BYTES} bytes)"
            );
        }
        out_bytes.extend_from_slice(&buf[..n]);
    }
    let _ = stderr.read_to_end(&mut err_bytes).await;
    let status = child.wait().await?;
    if !status.success() {
        let err_msg = String::from_utf8_lossy(&err_bytes);
        anyhow::bail!("HTTPS LLM request failed: {}", err_msg.trim());
    }

    let nl_pos = out_bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .context("unexpected curl output without HTTP status code")?;
    let code_str = std::str::from_utf8(&out_bytes[nl_pos + 1..])?.trim();
    let status_code: u16 = code_str
        .parse()
        .with_context(|| format!("invalid HTTP status code `{code_str}`"))?;
    out_bytes.truncate(nl_pos);
    if out_bytes.len() > MAX_LLM_RESPONSE_BYTES {
        anyhow::bail!(
            "LLM response exceeded maximum allowed size ({MAX_LLM_RESPONSE_BYTES} bytes)"
        );
    }
    Ok((status_code, out_bytes))
}

async fn post_llm_json(
    cfg: &LlmConfig,
    headers: &[(&str, String)],
    body: &[u8],
) -> Result<(u16, Vec<u8>)> {
    let fut = async {
        if cfg.endpoint_url.starts_with("http://") {
            post_plain_http_json(&cfg.endpoint_url, headers, body).await
        } else if cfg.endpoint_url.starts_with("https://") {
            post_https_json_via_curl(&cfg.endpoint_url, headers, body).await
        } else {
            anyhow::bail!("unsupported LLM endpoint scheme (only http:// and https:// allowed)")
        }
    };
    tokio::time::timeout(Duration::from_secs(LLM_HTTP_TIMEOUT_SECS + 2), fut)
        .await
        .map_err(|_| anyhow::anyhow!("LLM request timed out after {LLM_HTTP_TIMEOUT_SECS}s"))?
}

fn extract_llm_text_content(provider: LlmProvider, resp_val: &Value) -> Result<String> {
    match provider {
        LlmProvider::Anthropic => {
            let blocks = resp_val
                .get("content")
                .and_then(Value::as_array)
                .context("Anthropic response missing `content` array")?;
            let mut text = String::new();
            for blk in blocks {
                if blk.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = blk.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
            }
            if text.trim().is_empty() {
                anyhow::bail!("Anthropic response contained no text content");
            }
            Ok(text)
        }
        LlmProvider::OpenAiCompatible => resp_val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .context("OpenAI-compatible response missing `choices[0].message.content`"),
    }
}

pub(crate) async fn plan_steps_with_llm(
    cfg: &LlmConfig,
    prompt: &str,
    base_url: Option<&str>,
    aria_context: Option<&str>,
) -> Result<Vec<PlannedStep>> {
    let user_msg = build_llm_user_message(prompt, base_url, aria_context);
    let (headers, req_body): (Vec<(&str, String)>, Value) = match cfg.provider {
        LlmProvider::Anthropic => {
            let key = cfg
                .api_key
                .clone()
                .context("Anthropic provider requires ANTHROPIC_API_KEY")?;
            (
                vec![
                    ("x-api-key", key),
                    ("anthropic-version", "2023-06-01".to_string()),
                ],
                json!({
                    "model": cfg.model,
                    "max_tokens": 1024,
                    "temperature": 0,
                    "system": llm_system_prompt(),
                    "messages": [{ "role": "user", "content": user_msg }],
                }),
            )
        }
        LlmProvider::OpenAiCompatible => {
            let mut hdrs = Vec::new();
            if let Some(ref key) = cfg.api_key {
                hdrs.push(("Authorization", format!("Bearer {key}")));
            }
            (
                hdrs,
                json!({
                    "model": cfg.model,
                    "temperature": 0,
                    "messages": [
                        { "role": "system", "content": llm_system_prompt() },
                        { "role": "user", "content": user_msg },
                    ],
                }),
            )
        }
    };

    let body_bytes = serde_json::to_vec(&req_body)?;
    let (status, resp_bytes) = post_llm_json(cfg, &headers, &body_bytes)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "{}",
                redact_llm_secrets(&e.to_string(), cfg.api_key.as_deref())
            )
        })?;

    if !(200..300).contains(&status) {
        let raw_err = String::from_utf8_lossy(&resp_bytes);
        let snippet: String = raw_err.chars().take(400).collect();
        let safe_snippet = redact_llm_secrets(&snippet, cfg.api_key.as_deref());
        anyhow::bail!(
            "LLM provider `{}` returned HTTP {status}: {safe_snippet}",
            cfg.provider_name
        );
    }

    let resp_val: Value = serde_json::from_slice(&resp_bytes).map_err(|e| {
        anyhow::anyhow!(
            "LLM provider `{}` returned invalid JSON: {}",
            cfg.provider_name,
            redact_llm_secrets(&e.to_string(), cfg.api_key.as_deref())
        )
    })?;
    let content = extract_llm_text_content(cfg.provider, &resp_val)?;
    parse_and_validate_llm_steps(&content, cfg.api_key.as_deref())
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

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let session_id = format!("gen-{}-{ts}", std::process::id());
    let mut session_opened = false;
    let mut preopened_url: Option<String> = None;
    let mut llm_provider_used: Option<String> = None;
    let mut llm_model_used: Option<String> = None;

    let (steps, warnings) = if opts.llm {
        let cfg = resolve_llm_config_from_env(opts.llm_model.as_deref())?;
        llm_provider_used = Some(cfg.provider_name.to_string());
        llm_model_used = Some(cfg.model.clone());

        // Capture live ARIA snapshot context when not in --plan-only mode and a starting URL was provided.
        let mut aria_context: Option<String> = None;
        let mut client = PersistentClient::new(paths.clone());
        if !opts.plan_only {
            if let Some(ref start_url) = opts.url {
                let open_resp = client
                    .send(
                        &session_id,
                        Command::Open(OpenOpts {
                            url: start_url.clone(),
                            engine: opts.engine,
                            as_profile: opts.as_profile.clone(),
                            viewport: None,
                            snap: true,
                            strict_settle: false,
                            timeout_ms: opts.timeout_ms,
                            wait_until: None,
                            referer: None,
                        }),
                        true,
                    )
                    .await;
                if let Ok(resp) = open_resp {
                    if resp.status == ResponseStatus::Ok {
                        session_opened = true;
                        preopened_url = Some(start_url.clone());
                        if let Some(ResponsePayload::Capsule(cap)) = resp.data {
                            aria_context = Some(format_aria_context(&cap));
                        }
                    }
                }
            }
        }

        let llm_res =
            plan_steps_with_llm(&cfg, &opts.prompt, opts.url.as_deref(), aria_context.as_deref())
                .await;
        let mut planned = match llm_res {
            Ok(s) => s,
            Err(err) => {
                if session_opened {
                    let _ = client
                        .send(
                            &session_id,
                            Command::CloseSession {
                                target_session: Some(session_id.clone()),
                                all: false,
                            },
                            false,
                        )
                        .await;
                }
                return Err(err);
            }
        };
        if let Some(ref start_url) = opts.url {
            if !matches!(planned.first(), Some(PlannedStep::Open { .. })) {
                planned.insert(
                    0,
                    PlannedStep::Open {
                        url: start_url.clone(),
                    },
                );
            }
        }
        (planned, Vec::new())
    } else {
        parse_prompt_to_steps(&opts.prompt, opts.url.as_deref())
    };

    let mut client = PersistentClient::new(paths.clone());
    if steps.is_empty() {
        if session_opened {
            let _ = client
                .send(
                    &session_id,
                    Command::CloseSession {
                        target_session: Some(session_id.clone()),
                        all: false,
                    },
                    false,
                )
                .await;
        }
        anyhow::bail!(
            "could not parse any browser steps from prompt; use quoted targets, e.g. `open \"http://localhost:3000\", fill \"Email\" with \"a@b.com\", click \"Sign in\", verify \"Dashboard\"`"
        );
    }

    // Validate EVERY PlannedStep::Open URL against http:// / https:// before touching the daemon
    for step in &steps {
        if let PlannedStep::Open { url } = step {
            if let Err(err) = validate_http_url(url) {
                if session_opened {
                    let _ = client
                        .send(
                            &session_id,
                            Command::CloseSession {
                                target_session: Some(session_id.clone()),
                                all: false,
                            },
                            false,
                        )
                        .await;
                }
                return Err(err).with_context(|| format!("unsafe or invalid URL in prompt `{url}`"));
            }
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
        let mut first_open = !session_opened;

        let exec_res: Result<()> = async {
            for (idx, step) in steps.iter().enumerate() {
                if idx == 0 {
                    if let (Some(ref pre_url), PlannedStep::Open { url }) = (&preopened_url, step) {
                        if pre_url == url {
                            continue;
                        }
                    }
                }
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
                            referer: None,
                        })
                    }
                    PlannedStep::Click { target } => Command::LocatorAction {
                        locator: click_locator_chain(target),
                        action: LocatorActionKind::Click {
                            button: MouseButton::Left,
                            click_count: 1,
                            delay_ms: 0,
                            force: false,
                            modifiers: Vec::new(),
                            trial: false,
                            position: None,
                        },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::Fill { target, value } => Command::LocatorAction {
                        locator: field_locator_chain(target),
                        action: LocatorActionKind::Fill {
                            value: value.clone(),
                            force: false,
                        },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::Check { target } => Command::LocatorAction {
                        locator: field_locator_chain(target),
                        action: LocatorActionKind::Check {
                            force: false,
                            trial: false,
                            position: None,
                        },
                        timeout_ms: opts.timeout_ms,
                        settle_mode: None,
                    },
                    PlannedStep::Select { target, value } => Command::LocatorAction {
                        locator: field_locator_chain(target),
                        action: LocatorActionKind::SelectOption {
                            values: vec![value.clone()],
                            specs: Vec::new(),
                            force: false,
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

                let resp = client
                    .send(&session_id, cmd, true)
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

        let _ = client
            .send(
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
        llm_provider: llm_provider_used,
        llm_model: llm_model_used,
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

    async fn spawn_mock_llm_server(
        status_line: &'static str,
        resp_body: Vec<u8>,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llm server");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            while let Ok(n) = stream.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..split]);
                    let content_len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buf.len() >= split + 4 + content_len {
                        break;
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
            let hdr = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.write_all(&resp_body).await;
            let _ = stream.shutdown().await;
        });
        (format!("http://127.0.0.1:{port}"), rx)
    }

    #[test]
    fn llm_config_validates_url_scheme_and_redacts_debug_keys() {
        assert!(validate_llm_base_url("file:///etc/passwd").is_err());
        assert!(validate_llm_base_url("javascript:alert(1)").is_err());
        assert!(validate_llm_base_url("ftp://example.com").is_err());
        assert!(validate_llm_base_url("http://user:pass@127.0.0.1:11434").is_err());
        assert_eq!(
            validate_llm_base_url("http://127.0.0.1:11434/").unwrap(),
            "http://127.0.0.1:11434"
        );

        let secret = concat!("ant", "-test-secret-key-999");
        let cfg = resolve_llm_config(None, None, Some(secret), None, None).unwrap();
        assert_eq!(cfg.provider, LlmProvider::Anthropic);
        assert_eq!(cfg.endpoint_url, "https://api.anthropic.com/v1/messages");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "Debug output leaked API key: {dbg}");
        assert!(dbg.contains("[REDACTED]"));

        // Local Ollama via PLAYRIGHT_LLM_BASE_URL requires no API key.
        let ollama =
            resolve_llm_config(Some("qwen2.5"), Some("http://127.0.0.1:11434"), None, None, None)
                .unwrap();
        assert_eq!(ollama.provider, LlmProvider::OpenAiCompatible);
        assert_eq!(ollama.endpoint_url, "http://127.0.0.1:11434/v1/chat/completions");
        assert!(ollama.api_key.is_none());
        assert_eq!(ollama.model, "qwen2.5");
    }

    #[test]
    fn llm_planner_rejects_prompt_injection_unknown_actions_and_unsafe_urls() {
        let api_key = concat!("test", "_secret_key_xyz");

        // Disallowed arbitrary code execution action
        assert!(parse_and_validate_llm_steps(
            r#"[{"action":"eval","code":"process.exit(1)"}]"#,
            Some(api_key)
        )
        .is_err());

        // Disallowed shell action
        assert!(parse_and_validate_llm_steps(
            r#"[{"action":"shell","cmd":"rm -rf /"}]"#,
            Some(api_key)
        )
        .is_err());

        // Unsafe URL schemes in open
        assert!(parse_and_validate_llm_steps(
            r#"[{"action":"open","url":"javascript:alert(1)"}]"#,
            Some(api_key)
        )
        .is_err());
        assert!(parse_and_validate_llm_steps(
            r#"[{"action":"open","url":"file:///etc/passwd"}]"#,
            Some(api_key)
        )
        .is_err());

        // Attempted API key exfiltration in a fill value
        let exfil = format!(r#"[{{"action":"fill","target":"Note","value":"{api_key}"}}]"#);
        assert!(parse_and_validate_llm_steps(&exfil, Some(api_key)).is_err());

        // Valid step with JS-breaking characters renders safely via js_string_literal
        let steps = parse_and_validate_llm_steps(
            r#"[{"action":"click","target":"Submit\"); process.exit(1); //"}]"#,
            Some(api_key),
        )
        .unwrap();
        let spec = render_generated_spec("safe", None, &steps);
        assert!(spec.contains(r#"Submit\"); process.exit(1); //"#));
        assert!(!spec.contains("\nprocess.exit(1)"));
    }

    #[tokio::test]
    async fn llm_planner_handles_anthropic_openai_and_ollama_via_mock_http_server() {
        // 1. Anthropic Messages API payload + fenced JSON response
        let anthropic_body = serde_json::to_vec(&json!({
            "content": [{
                "type": "text",
                "text": "```json\n[{\"action\":\"open\",\"url\":\"http://localhost:3000/login\"},{\"action\":\"fill\",\"target\":\"Email\",\"value\":\"a@b.com\"},{\"action\":\"click\",\"target\":\"Sign in\"},{\"action\":\"assert_text\",\"text\":\"Welcome\"}]\n```"
            }]
        }))
        .unwrap();
        let (base_a, rx_a) = spawn_mock_llm_server("200 OK", anthropic_body).await;
        let anth_key = concat!("anth", "-mock-key-123");
        let cfg_a = LlmConfig {
            provider: LlmProvider::Anthropic,
            provider_name: "anthropic",
            endpoint_url: format!("{base_a}/v1/messages"),
            model: "claude-3-5-sonnet-latest".to_string(),
            api_key: Some(anth_key.to_string()),
        };
        let steps_a = plan_steps_with_llm(
            &cfg_a,
            "Sign in as a@b.com",
            Some("http://localhost:3000/login"),
            Some("Interactive elements:\n- [button] \"Sign in\""),
        )
        .await
        .expect("anthropic mock plan");
        assert_eq!(steps_a.len(), 4);
        let raw_req_a = rx_a.await.unwrap();
        assert!(raw_req_a.contains("POST /v1/messages HTTP/1.1"));
        assert!(raw_req_a.contains(&format!("x-api-key: {anth_key}")));
        assert!(raw_req_a.contains("anthropic-version: 2023-06-01"));

        // 2. OpenAI / Ollama Chat Completions API payload + {"steps": [...]} response
        let openai_body = serde_json::to_vec(&json!({
            "choices": [{
                "message": {
                    "content": "{\"steps\":[{\"action\":\"click\",\"target\":\"Pricing\"},{\"action\":\"assert_url\",\"pattern\":\"/pricing\"}]}"
                }
            }]
        }))
        .unwrap();
        let (base_o, rx_o) = spawn_mock_llm_server("200 OK", openai_body).await;
        let cfg_o = resolve_llm_config(Some("llama3.1"), Some(&base_o), None, None, None).unwrap();
        let steps_o = plan_steps_with_llm(&cfg_o, "Open pricing", None, None)
            .await
            .expect("ollama mock plan");
        assert_eq!(
            steps_o,
            vec![
                PlannedStep::Click {
                    target: "Pricing".to_string()
                },
                PlannedStep::AssertUrl {
                    pattern: "/pricing".to_string()
                }
            ]
        );
        let raw_req_o = rx_o.await.unwrap();
        assert!(raw_req_o.contains("POST /v1/chat/completions HTTP/1.1"));
        assert!(!raw_req_o.to_ascii_lowercase().contains("authorization:"));

        // Rendered spec has zero AI runtime dependency.
        let spec = render_generated_spec("pricing", None, &steps_o);
        assert!(spec.contains("@crewkit/playright"));
        assert!(!spec.contains("ANTHROPIC"));
        assert!(!spec.contains("OPENAI"));
    }

    #[tokio::test]
    async fn llm_http_enforces_response_size_cap_and_redacts_api_key_in_errors() {
        // 1. Oversized response (> 512 KiB) must be rejected.
        let oversized = vec![b'a'; MAX_LLM_RESPONSE_BYTES + 1024];
        let (base_big, _rx_big) = spawn_mock_llm_server("200 OK", oversized).await;
        let cfg_big =
            resolve_llm_config(Some("llama3.1"), Some(&base_big), None, None, None).unwrap();
        let err_big = plan_steps_with_llm(&cfg_big, "test", None, None)
            .await
            .expect_err("oversized LLM response must fail");
        assert!(
            err_big.to_string().contains("exceeded maximum")
                || err_big.to_string().contains("exceeds maximum"),
            "unexpected error: {err_big}"
        );

        // 2. HTTP 401 echoing API key must NEVER leak the key in the returned error.
        let secret_key = concat!("oai", "_live_mock_secret_777888");
        let err_body = format!(r#"{{"error":"invalid api key: {secret_key}"}}"#).into_bytes();
        let (base_err, _rx_err) = spawn_mock_llm_server("401 Unauthorized", err_body).await;
        let cfg_err =
            resolve_llm_config(Some("gpt-4o-mini"), Some(&base_err), None, Some(secret_key), None)
                .unwrap();
        let err_401 = plan_steps_with_llm(&cfg_err, "test", None, None)
            .await
            .expect_err("401 response must fail");
        let msg = err_401.to_string();
        assert!(msg.contains("401"), "expected HTTP 401 in error: {msg}");
        assert!(
            !msg.contains(secret_key),
            "LLM error leaked API key `{secret_key}`: {msg}"
        );
        assert!(msg.contains("[REDACTED"));
    }
}
