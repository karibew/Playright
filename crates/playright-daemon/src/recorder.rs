#[derive(Debug, Clone)]
pub enum RecordedActionKind {
    Goto { url: String },
    Click { locator_ts: String },
    DblClick { locator_ts: String },
    Fill { locator_ts: String, value: String },
    Type { locator_ts: String, text: String },
    Press { locator_ts: Option<String>, key: String },
    Select { locator_ts: String, value: String },
    Check { locator_ts: String, checked: bool },
    Upload { locator_ts: String, files: Vec<String> },
    NavigateHistory { action: &'static str },
    WaitText { text: String },
    WaitUrl { url_glob: String },
}

#[derive(Debug, Clone)]
pub struct ActionLogEntry {
    pub kind: RecordedActionKind,
    pub url_before: String,
    pub url_after: String,
}

pub fn compile_exported_test(
    test_name: &str,
    auth_profile: Option<&str>,
    raw_entries: &[ActionLogEntry],
    final_heading: Option<&str>,
    include_assertions: bool,
) -> (String, usize) {
    // Collapse consecutive fills on the same locator into the last value
    let mut entries: Vec<ActionLogEntry> = Vec::with_capacity(raw_entries.len());
    for item in raw_entries {
        if let (
            Some(prev),
            RecordedActionKind::Fill {
                locator_ts: cur_loc,
                ..
            },
        ) = (entries.last_mut(), &item.kind)
        {
            if let RecordedActionKind::Fill {
                locator_ts: prev_loc,
                ..
            } = &prev.kind
            {
                if prev_loc == cur_loc {
                    *prev = item.clone();
                    continue;
                }
            }
        }
        entries.push(item.clone());
    }

    let mut out = String::from("import { test, expect } from '@crewkit/playright';\n\n");
    if let Some(profile) = auth_profile {
        out.push_str(&format!(
            "test.use({{ as: {} }});\n\n",
            ts_str(profile)
        ));
    }

    out.push_str(&format!("test({}, async ({{ page }}) => {{\n", ts_str(test_name)));

    let mut had_final_wait = false;
    for (idx, entry) in entries.iter().enumerate() {
        let is_last = idx + 1 == entries.len();
        match &entry.kind {
            RecordedActionKind::Goto { url } => {
                out.push_str(&format!("  await page.goto({});\n", ts_str(url)));
                if include_assertions && is_last {
                    had_final_wait = false;
                }
            }
            RecordedActionKind::Click { locator_ts } => {
                out.push_str(&format!("  await {locator_ts}.click();\n"));
            }
            RecordedActionKind::DblClick { locator_ts } => {
                out.push_str(&format!("  await {locator_ts}.dblclick();\n"));
            }
            RecordedActionKind::Fill { locator_ts, value } => {
                out.push_str(&format!(
                    "  await {locator_ts}.fill({});\n",
                    ts_str(value)
                ));
            }
            RecordedActionKind::Type { locator_ts, text } => {
                out.push_str(&format!(
                    "  await {locator_ts}.pressSequentially({});\n",
                    ts_str(text)
                ));
            }
            RecordedActionKind::Press { locator_ts, key } => {
                if let Some(loc) = locator_ts {
                    out.push_str(&format!(
                        "  await {loc}.press({});\n",
                        ts_str(key)
                    ));
                } else {
                    out.push_str(&format!("  await page.keyboard.press({});\n", ts_str(key)));
                }
            }
            RecordedActionKind::Select { locator_ts, value } => {
                out.push_str(&format!(
                    "  await {locator_ts}.selectOption({});\n",
                    ts_str(value)
                ));
            }
            RecordedActionKind::Check {
                locator_ts,
                checked,
            } => {
                let method = if *checked { "check" } else { "uncheck" };
                out.push_str(&format!("  await {locator_ts}.{method}();\n"));
            }
            RecordedActionKind::Upload { locator_ts, files } => {
                let json_files = serde_json::to_string(files).unwrap_or_else(|_| "[]".to_string());
                out.push_str(&format!("  await {locator_ts}.setInputFiles({json_files});\n"));
            }
            RecordedActionKind::NavigateHistory { action } => {
                out.push_str(&format!("  await page.{action}();\n"));
            }
            RecordedActionKind::WaitText { text } => {
                out.push_str(&format!(
                    "  await expect(page.getByText({}).first()).toBeVisible();\n",
                    ts_str(text)
                ));
                if is_last {
                    had_final_wait = true;
                }
            }
            RecordedActionKind::WaitUrl { url_glob } => {
                let re_pat = glob_to_regex_literal(url_glob);
                out.push_str(&format!("  await expect(page).toHaveURL({re_pat});\n"));
                if is_last {
                    had_final_wait = true;
                }
            }
        }

        if include_assertions
            && matches!(
                entry.kind,
                RecordedActionKind::Click { .. } | RecordedActionKind::Press { .. }
            )
            && entry.url_after != entry.url_before
            && !entry.url_after.is_empty()
            && entry.url_after != "about:blank"
        {
            if let Some(re) = url_path_regex(&entry.url_after) {
                out.push_str(&format!("  await expect(page).toHaveURL({re});\n"));
            }
        }
    }

    if include_assertions && !had_final_wait {
        if let Some(heading) = final_heading.map(str::trim).filter(|s| !s.is_empty()) {
            out.push_str(&format!(
                "  await expect(page.getByText({}).first()).toBeVisible();\n",
                ts_str(heading)
            ));
        }
    }

    out.push_str("});\n");
    (out, entries.len())
}

fn ts_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn url_path_regex(url: &str) -> Option<String> {
    let without_scheme = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url);
    let path_start = without_scheme.find('/')?;
    let path = without_scheme[path_start..]
        .split(['?', '#'])
        .next()
        .unwrap_or("/");
    if path == "/" || path.is_empty() {
        return None;
    }
    let escaped = escape_regex_slashes(path);
    Some(format!("/{escaped}/"))
}

fn glob_to_regex_literal(glob: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && chars.get(i + 1) == Some(&'*') && chars.get(i + 2) == Some(&'/') {
            out.push_str(r"(?:.*\/)?");
            i += 3;
        } else if chars[i] == '*' && chars.get(i + 1) == Some(&'*') {
            out.push_str(".*");
            i += 2;
        } else if chars[i] == '*' {
            out.push_str("[^/]*");
            i += 1;
        } else if chars[i] == '?' {
            out.push('.');
            i += 1;
        } else {
            let c = chars[i];
            if matches!(
                c,
                '/' | '.' | '+' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
            ) {
                out.push('\\');
            }
            out.push(c);
            i += 1;
        }
    }
    format!("/^{out}$/")
}

fn escape_regex_slashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '/' | '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_regex_handles_double_star_slash_and_anchors() {
        assert_eq!(glob_to_regex_literal("**/dashboard"), r"/^(?:.*\/)?dashboard$/");
        assert_eq!(
            glob_to_regex_literal("http://localhost:3000/**"),
            r"/^http:\/\/localhost:3000\/.*$/"
        );
    }
}
