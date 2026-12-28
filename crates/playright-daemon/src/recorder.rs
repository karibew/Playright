#[derive(Debug, Clone)]
pub enum RecordedActionKind {
    Goto { url: String },
    Click { locator_ts: String },
    DblClick { locator_ts: String },
    /// `secret`: the field holds a credential; `value` is then empty and never recorded.
    Fill { locator_ts: String, value: String, secret: bool },
    Type { locator_ts: String, text: String, secret: bool },
    Press { locator_ts: Option<String>, key: String },
    Select { locator_ts: String, value: String, secret: bool },
    Check { locator_ts: String, checked: bool },
    Upload { locator_ts: String, files: Vec<String> },
    NavigateHistory { action: &'static str },
    WaitText { text: String },
    WaitUrl { url_glob: String },
}

impl RecordedActionKind {
    /// The locator expression this action is written with, if it has one.
    pub fn locator(&self) -> Option<&str> {
        match self {
            Self::Click { locator_ts }
            | Self::DblClick { locator_ts }
            | Self::Fill { locator_ts, .. }
            | Self::Type { locator_ts, .. }
            | Self::Select { locator_ts, .. }
            | Self::Check { locator_ts, .. }
            | Self::Upload { locator_ts, .. } => Some(locator_ts),
            Self::Press { locator_ts, .. } => locator_ts.as_deref(),
            Self::Goto { .. } | Self::NavigateHistory { .. } | Self::WaitText { .. } | Self::WaitUrl { .. } => None,
        }
    }
}

pub use playright_engine::dom_js::{
    focused_field_is_secret_after_press_js, focused_field_is_secret_js, SECRET_FIELD_FN_JS,
};

/// Environment variable that supplies the `index`-th (0-based) secret of an exported test.
fn secret_env_name(index: usize) -> String {
    if index == 0 {
        "PLAYRIGHT_SECRET".to_string()
    } else {
        format!("PLAYRIGHT_SECRET_{}", index + 1)
    }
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
    // Locator text is produced inside the page under test, which can forge it: an action
    // whose locator is not one of the shapes PlayRight generates is left out of the spec
    // rather than written into it as code.
    let trusted: Vec<&ActionLogEntry> = raw_entries
        .iter()
        .filter(|item| item.kind.locator().is_none_or(is_safe_locator_ts))
        .collect();
    let untrusted = raw_entries.len() - trusted.len();

    // Collapse consecutive fills on the same locator into the last value, preserving secretness
    // if either fill was secret (S-82-10).
    let mut entries: Vec<ActionLogEntry> = Vec::with_capacity(trusted.len());
    for item in trusted {
        if let (
            Some(prev),
            RecordedActionKind::Fill {
                locator_ts: cur_loc,
                value: cur_val,
                secret: cur_secret,
            },
        ) = (entries.last_mut(), &item.kind)
        {
            if let RecordedActionKind::Fill {
                locator_ts: prev_loc,
                secret: prev_secret,
                ..
            } = &prev.kind
            {
                if prev_loc == cur_loc {
                    let secret = *prev_secret || *cur_secret;
                    let mut merged = item.clone();
                    merged.kind = RecordedActionKind::Fill {
                        locator_ts: cur_loc.clone(),
                        value: if secret { String::new() } else { cur_val.clone() },
                        secret,
                    };
                    *prev = merged;
                    continue;
                }
            }
        }
        // Key-by-key entry into a credential field is recorded as one secret `Type` per key:
        // keep a single one, it replays the whole secret.
        if let (
            Some(ActionLogEntry { kind: RecordedActionKind::Type { locator_ts: prev_loc, secret: true, .. }, .. }),
            RecordedActionKind::Type { locator_ts: cur_loc, secret: true, .. },
        ) = (entries.last(), &item.kind)
        {
            if prev_loc == cur_loc {
                continue;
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

    // Secrets are referenced by environment variable, one per distinct field, in order of
    // first use. Their values never reach the generated file.
    let mut secret_fields: Vec<String> = Vec::new();
    let mut entry_secret: Vec<usize> = vec![0; entries.len()];
    for (i, entry) in entries.iter().enumerate() {
        if let RecordedActionKind::Fill { locator_ts, secret: true, .. }
        | RecordedActionKind::Type { locator_ts, secret: true, .. }
        | RecordedActionKind::Select { locator_ts, secret: true, .. } = &entry.kind
        {
            // "Whatever has focus" is not one field: each such entry is its own secret
            // (a password, Tab, then a one-time code must not replay the same value twice).
            let field = if locator_ts == FOCUS_LOCATOR_TS {
                format!("{FOCUS_LOCATOR_TS}#{i}")
            } else {
                locator_ts.clone()
            };
            entry_secret[i] = match secret_fields.iter().position(|l| *l == field) {
                Some(pos) => pos,
                None => {
                    secret_fields.push(field);
                    secret_fields.len() - 1
                }
            };
        }
    }
    let secret_expr =
        |entry_idx: usize| -> String { format!("secret({})", ts_str(&secret_env_name(entry_secret[entry_idx]))) };
    let url_has_secret = entries.iter().any(|e| {
        matches!(&e.kind, RecordedActionKind::Goto { url } if goto_arg(url).starts_with('`'))
    });
    if !secret_fields.is_empty() || url_has_secret {
        out.push_str(
            "// Secret values (passwords, one-time codes, card numbers) are never recorded.\n\
             // Provide them through the environment variables named below.\n\
             function secret(name: string): string {\n  \
               const value = process.env[name];\n  \
               if (!value) throw new Error(`Set ${name} to run this test: secret values are not stored in the spec.`);\n  \
               return value;\n\
             }\n\n",
        );
    }

    out.push_str(&format!("test({}, async ({{ page }}) => {{\n", ts_str(test_name)));

    if untrusted > 0 {
        out.push_str(&format!(
            "  // {untrusted} recorded action(s) left out: their locator was not one PlayRight generates.\n"
        ));
    }
    let mut url_names = UrlSecretNames::default();
    let mut had_final_wait = false;
    for (idx, entry) in entries.iter().enumerate() {
        let is_last = idx + 1 == entries.len();
        match &entry.kind {
            RecordedActionKind::Goto { url } => {
                out.push_str(&format!("  await page.goto({});\n", goto_arg_named(url, &mut url_names)));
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
            RecordedActionKind::Fill { locator_ts, value, secret } => {
                let arg = if *secret { secret_expr(idx) } else { ts_str(value) };
                out.push_str(&format!("  await {locator_ts}.fill({arg});\n"));
            }
            RecordedActionKind::Type { locator_ts, text, secret } => {
                let arg = if *secret { secret_expr(idx) } else { ts_str(text) };
                out.push_str(&format!("  await {locator_ts}.pressSequentially({arg});\n"));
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
            RecordedActionKind::Select { locator_ts, value, secret } => {
                let arg = if *secret { secret_expr(idx) } else { ts_str(value) };
                out.push_str(&format!("  await {locator_ts}.selectOption({arg});\n"));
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
                let re_pat = glob_to_regex_literal(&mask_url_glob_credentials(url_glob));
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
        if let Some(heading) = final_heading
            .map(str::trim)
            .filter(|s| !s.is_empty() && !value_looks_secret(s))
        {
            out.push_str(&format!(
                "  await expect(page.getByText({}).first()).toBeVisible();\n",
                ts_str(heading)
            ));
        }
    }

    out.push_str("});\n");
    (out, entries.len())
}

/// Locator recorded for a key typed with no explicit target (`.last()` selects the deepest
/// focused control when a shadow host and its focused shadow input both match `:focus`).
pub const FOCUS_LOCATOR_TS: &str = "page.locator(\":focus\").last()";

/// Environment variable names handed out for URL credentials across one spec: the same value
/// keeps its name, a different value under the same name gets `_2`, `_3`…
#[derive(Default)]
struct UrlSecretNames {
    seen: Vec<(String, String)>,
}

impl UrlSecretNames {
    fn name_for(&mut self, base: &str, value: &str) -> String {
        let mut n = 1;
        loop {
            let name = if n == 1 { base.to_string() } else { format!("{base}_{n}") };
            match self.seen.iter().find(|(known, _)| *known == name) {
                Some((_, v)) if v == value => return name,
                Some(_) => n += 1,
                None => {
                    self.seen.push((name.clone(), value.to_string()));
                    return name;
                }
            }
        }
    }
}

/// TypeScript argument for `page.goto`: a plain string, or — when the URL carries credentials
/// (user info, an opaque path segment, a query / matrix / fragment parameter: magic link,
/// OAuth callback, reset link) — a template literal that reads them from the environment
/// (`PLAYRIGHT_URL_<NAME>`), so they are never written to the spec.
fn goto_arg(url: &str) -> String {
    goto_arg_named(url, &mut UrlSecretNames::default())
}

fn goto_arg_named(url: &str, names: &mut UrlSecretNames) -> String {
    let escape = |text: &str| text.replace('\\', "\\\\").replace('`', "\\`").replace("${", "\\${");
    let (out, found) = rewrite_url_credentials(url, &escape, &mut |name, value| {
        format!("${{secret(\"PLAYRIGHT_URL_{}\")}}", names.name_for(name, value))
    });
    if found {
        format!("`{out}`")
    } else {
        ts_str(url)
    }
}

/// A URL glob (`wait --url`) with credential values replaced by `*`.
fn mask_url_glob_credentials(glob: &str) -> String {
    rewrite_url_credentials(glob, &|text| text.to_string(), &mut |_, _| "*".to_string()).0
}

/// A URL with its credentials replaced by `placeholder`, for display.
pub fn redact_url_credentials(url: &str, placeholder: &str) -> String {
    rewrite_url_credentials(url, &|text| text.to_string(), &mut |_, _| placeholder.to_string()).0
}

/// Where the authority (`[userinfo@]host`) of `url` starts: after `://` for any scheme, and
/// for http(s), ws(s) and ftp after the scheme colon and any run of `/` and `\`, which is how
/// a browser reads `https:/u:p@host`, `https:u:p@host` and `https:\\u:p@host`.
fn authority_start(url: &str) -> Option<usize> {
    let lead = url.len() - url.trim_start().len();
    let body = &url[lead..];
    let colon = body.find(':')?;
    let scheme = &body[..colon];
    let special = ["http", "https", "ws", "wss", "ftp"].iter().any(|s| scheme.eq_ignore_ascii_case(s));
    if special {
        let slashes = body[colon + 1..].chars().take_while(|c| matches!(c, '/' | '\\')).count();
        return Some(lead + colon + 1 + slashes);
    }
    url.find("://").map(|pos| pos + 3)
}

/// True if `text` (a filled/typed value or a heading/status toast) contains a secret-prefixed
/// token (`sk_live_…`, `ghp_…`, `AKIA…`), an opaque credential token, or a URL carrying
/// credentials. Used to redact values by shape even in unnamed fields (S-82-3) and to omit
/// secret-bearing toasts from exported `final_heading` assertions (S-82-9).
pub fn value_looks_secret(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let check_tok = |raw: &str| -> bool {
        let tok = raw.trim_matches(|c: char| {
            matches!(c, '.' | ',' | ':' | ';' | '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>')
        });
        if tok.is_empty() {
            return false;
        }
        if has_secret_prefix(tok) || bare_value_is_credential(tok, false) {
            return true;
        }
        if authority_start(tok).is_some() && url_has_credentials_depth(tok, 2) {
            return true;
        }
        if let Some((_, rhs)) = tok.rsplit_once('=') {
            let rhs = rhs.trim_matches(|c: char| matches!(c, '\'' | '"' | ';'));
            if !rhs.is_empty() && (has_secret_prefix(rhs) || bare_value_is_credential(rhs, false)) {
                return true;
            }
        }
        false
    };
    trimmed
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '<' | '>' | '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
                )
        })
        .any(check_tok)
}

fn decode_base64_lossy(input: &str) -> Option<String> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    use base64::Engine as _;

    const LENIENT_B64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let mut clean = Vec::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'=' => break,
            b if b.is_ascii_whitespace() => continue,
            b'-' => clean.push(b'+'),
            b'_' => clean.push(b'/'),
            _ => clean.push(b),
        }
    }
    let decoded = LENIENT_B64.decode(&clean).ok()?;
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

fn url_has_credentials_depth(url: &str, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    rewrite_url_credentials_depth(url, &|s| s.to_string(), &mut |_, _| String::new(), depth).1
}

/// Copies `url` through `escape`, replacing every credential by `on_secret(NAME, value)`.
/// Returns the rewritten text and whether anything was replaced.
fn rewrite_url_credentials(
    url: &str,
    escape: &dyn Fn(&str) -> String,
    on_secret: &mut dyn FnMut(&str, &str) -> String,
) -> (String, bool) {
    rewrite_url_credentials_depth(url, escape, on_secret, 3)
}

fn rewrite_url_credentials_depth(
    url: &str,
    escape: &dyn Fn(&str) -> String,
    on_secret: &mut dyn FnMut(&str, &str) -> String,
    depth: u8,
) -> (String, bool) {
    let trimmed = url.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("about:") || lower.starts_with("mailto:") {
        return (escape(url), false);
    }
    if lower.starts_with("blob:") {
        let lead = url.len() - trimmed.len();
        let prefix = &url[..lead + 5];
        let inner = &url[lead + 5..];
        let (rewritten, found) = if depth > 0 {
            rewrite_url_credentials_depth(inner, escape, on_secret, depth - 1)
        } else {
            (escape(inner), false)
        };
        return (format!("{}{rewritten}", escape(prefix)), found);
    }
    if lower.starts_with("data:") {
        if let Some((header, payload)) = url.split_once(',') {
            let is_b64 = header.to_ascii_lowercase().ends_with(";base64");
            let decoded_payload = percent_decode_lossy(payload);
            let secret = value_looks_secret(payload)
                || (decoded_payload != payload && value_looks_secret(&decoded_payload))
                || (is_b64
                    && decode_base64_lossy(&decoded_payload)
                        .is_some_and(|decoded| value_looks_secret(&decoded)));
            if secret {
                return (format!("{},{}", escape(header), on_secret("DATA", payload)), true);
            }
        }
        return (escape(url), false);
    }
    if lower.starts_with("javascript:") {
        if let Some((scheme, body)) = url.split_once(':') {
            let decoded_body = percent_decode_lossy(body);
            let secret = value_looks_secret(body)
                || (decoded_body != body && value_looks_secret(&decoded_body));
            if secret {
                return (format!("{}:{}", escape(scheme), on_secret("URL", body)), true);
            }
        }
        return (escape(url), false);
    }
    let mut out = String::new();
    let mut found = false;
    fn param(
        out: &mut String,
        found: &mut bool,
        piece: &str,
        credential_context: bool,
        depth: u8,
        escape: &dyn Fn(&str) -> String,
        on_secret: &mut dyn FnMut(&str, &str) -> String,
    ) {
        match piece.split_once('=') {
            Some((key, value)) if url_param_is_credential(key, value, credential_context, depth) => {
                let env_name: String = key
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                    .collect();
                *found = true;
                out.push_str(&escape(key));
                out.push('=');
                out.push_str(&on_secret(&env_name, value));
            }
            _ => out.push_str(&escape(piece)),
        }
    }

    // scheme://[userinfo@]host, and the spellings a browser reads the same way for http(s),
    // ws(s) and ftp (`https:/u:p@host`, `https:u:p@host`, `https:\\u:p@host`).
    let mut rest = url;
    if let Some(auth_start) = authority_start(url) {
        let after = &url[auth_start..];
        let authority_end = after.find(['/', '\\', '?', '#']).unwrap_or(after.len());
        let authority = &after[..authority_end];
        out.push_str(&escape(&url[..auth_start]));
        match authority.rsplit_once('@') {
            Some((userinfo, host)) => {
                found = true;
                out.push_str(&on_secret("USERINFO", userinfo));
                out.push('@');
                out.push_str(&escape(host));
            }
            None => out.push_str(&escape(authority)),
        }
        rest = &after[authority_end..];
    }

    // /path/segments;matrix=params
    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let mut credential_context = false;
    let mut prev_was_credential = false;
    for (i, segment) in rest[..path_end].split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        let mut head_part = "";
        for (j, part) in segment.split(';').enumerate() {
            if j == 0 {
                head_part = part;
            }
            if j > 0 {
                out.push(';');
                param(&mut out, &mut found, part, credential_context, depth, escape, on_secret);
            } else if path_segment_is_credential(credential_context, prev_was_credential, part) {
                found = true;
                out.push_str(&on_secret("PATH", part));
            } else {
                out.push_str(&escape(part));
            }
        }
        if !head_part.is_empty() {
            prev_was_credential = is_credential_route_segment(head_part);
            credential_context |= prev_was_credential;
        }
    }
    rest = &rest[path_end..];

    // ?query&params#fragment
    let mut in_fragment = false;
    while !rest.is_empty() {
        // One separator, then `key[=value]` up to the next separator.
        let sep = rest.chars().next().unwrap_or('?');
        in_fragment |= sep == '#';
        out.push_str(&escape(&rest[..sep.len_utf8()]));
        rest = &rest[sep.len_utf8()..];
        let end = rest.find(['&', '#', ';', '?']).unwrap_or(rest.len());
        let piece = &rest[..end];
        rest = &rest[end..];
        let unpadded = trim_base64_padding(piece);
        let first_seg = piece.split('/').next().unwrap_or("");
        let looks_like_rel_route = piece.contains('/')
            && !first_seg.is_empty()
            && (is_credential_route_segment(first_seg)
                || first_seg
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-' || c == '_'));
        let is_hash_route =
            in_fragment && (piece.starts_with('/') || piece.starts_with("!/") || looks_like_rel_route);
        let is_bare_fragment = in_fragment && !is_hash_route && unpadded.split_once('=').is_none();
        if is_hash_route {
            let mut frag_context = credential_context;
            let mut frag_prev = false;
            for (i, segment) in piece.split('/').enumerate() {
                if i > 0 {
                    out.push('/');
                }
                if path_segment_is_credential(frag_context, frag_prev, segment) {
                    found = true;
                    out.push_str(&on_secret("FRAGMENT", segment));
                } else if trim_base64_padding(segment).contains('=') {
                    // `#/access_token=…`: a parameter inside the route.
                    param(&mut out, &mut found, segment, frag_context, depth, escape, on_secret);
                } else {
                    out.push_str(&escape(segment));
                }
                if !segment.is_empty() && segment != "!" {
                    frag_prev = is_credential_route_segment(segment);
                    frag_context |= frag_prev;
                }
            }
        } else if is_bare_fragment {
            if bare_value_is_credential(piece, credential_context) {
                found = true;
                out.push_str(&on_secret("FRAGMENT", piece));
            } else {
                out.push_str(&escape(piece));
            }
        } else {
            param(&mut out, &mut found, piece, credential_context, depth, escape, on_secret);
        }
    }
    (out, found)
}

fn trim_base64_padding(text: &str) -> &str {
    let mut s = text;
    loop {
        if let Some(next) = s
            .strip_suffix('=')
            .or_else(|| s.strip_suffix("%3D"))
            .or_else(|| s.strip_suffix("%3d"))
        {
            s = next;
        } else {
            return s;
        }
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Classic CUID (`c` + 24 lower-case base36 chars, containing non-hex base36 letters `g..=z`
/// and digits, e.g. `cjld2cjxh0000qzrmn831i7rn`).
fn is_cuid(text: &str) -> bool {
    text.len() == 25
        && text.starts_with('c')
        && text.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && text.chars().any(|c| c.is_ascii_digit())
        && text.chars().any(|c| matches!(c, 'g'..='z'))
}

/// 26-character Crockford Base32 ULID (`01ARZ3NDEKTSV4RRFFQ69G5FAV`).
fn is_ulid(text: &str) -> bool {
    if text.len() != 26 || !matches!(text.as_bytes()[0], b'0'..=b'7') {
        return false;
    }
    let is_crockford_upper = |c: char| c.is_ascii_digit() || (c.is_ascii_uppercase() && !matches!(c, 'I' | 'L' | 'O' | 'U'));
    let is_crockford_lower = |c: char| c.is_ascii_digit() || (c.is_ascii_lowercase() && !matches!(c, 'i' | 'l' | 'o' | 'u'));
    (text.chars().all(is_crockford_upper) || text.chars().all(is_crockford_lower))
        && text.chars().any(|c| c.is_ascii_digit())
        && text.chars().any(|c| c.is_ascii_alphabetic())
}

/// Well-known API / secret / webhook / PAT key prefixes that must always be redacted, even when
/// digit-free or partially wildcarded in a URL glob (`sk_live_*`).
fn has_secret_prefix(text: &str) -> bool {
    const SECRET_PREFIXES: &[&str] = &[
        "sk_live_", "sk_test_", "rk_live_", "rk_test_", "pk_live_", "pk_test_", "whsec_",
        "cs_live_", "cs_test_", "tok_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_",
        "npm_", "shpat_", "shpca_", "shppa_", "shpss_", "glpat-", "xoxb-", "xoxp-", "xoxa-",
        "xoxr-", "xoxs-", "pypi-",
    ];
    for prefix in SECRET_PREFIXES {
        if let Some(rest) = text.strip_prefix(prefix) {
            if rest.contains('*')
                || (rest.len() >= 6
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
            {
                return true;
            }
        }
    }
    if let Some(rest) = text.strip_prefix("AKIA").or_else(|| text.strip_prefix("ASIA")) {
        if rest.contains('*')
            || (rest.len() == 16 && rest.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
        {
            return true;
        }
    }
    false
}

/// Public entity/resource IDs with a single well-known type prefix (`cus_...`, `sub_...`,
/// `org_...`, `user_123456789012`), explicitly excluding secret/API key prefixes.
fn is_prefixed_entity_id(text: &str) -> bool {
    if has_secret_prefix(text) {
        return false;
    }
    const PUBLIC_ENTITY_PREFIXES: &[&str] = &[
        "acct", "acc", "app", "ast", "ba", "bld", "card", "cat", "ch", "chn", "cmt", "col",
        "cus", "cust", "dep", "doc", "dpl", "ent", "env", "evt", "file", "fld", "img", "in",
        "inv", "invoice", "iss", "item", "itm", "job", "mem", "member", "msg", "ntf", "ord",
        "order", "org", "pay", "pi", "plan", "pm", "price", "prj", "prod", "proj", "py", "rec",
        "rel", "req", "row", "run", "seti", "src", "sub", "task", "team", "thr", "tsk", "tx",
        "txn", "user", "usr", "ver", "ws",
    ];
    let Some((prefix, rest)) = text.split_once('_') else {
        return false;
    };
    if rest.contains('_') || !(8..=36).contains(&rest.len()) {
        return false;
    }
    PUBLIC_ENTITY_PREFIXES.contains(&prefix)
        && rest.chars().all(|c| c.is_ascii_alphanumeric())
        && rest.chars().any(|c| c.is_ascii_digit())
}

fn split_camel_kebab(text: &str) -> String {
    let mut acc = String::with_capacity(text.len() + 4);
    for c in text.chars() {
        if c.is_ascii_uppercase()
            && acc
                .chars()
                .last()
                .is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            acc.push('-');
        }
        acc.push(c);
    }
    acc
}

/// Route segments that introduce a capability/verification/reset token in a following segment,
/// query parameter, or fragment.
fn is_credential_route_segment(segment: &str) -> bool {
    const CREDENTIAL_ROUTE_WORDS: &[&str] = &[
        "accept", "access", "activate", "activation", "approve", "auth", "callback", "cb", "claim",
        "confirm", "confirmation", "coupon", "download", "forgot", "gift", "invitation", "invite",
        "join", "key", "link", "login", "magic", "oauth", "onetime", "optout", "otp", "passcode",
        "password", "recover", "recovery", "redeem", "register", "reset", "rsvp", "secret",
        "share", "shared", "sign", "signin", "signup", "sso", "token", "unlock", "unsubscribe",
        "verify", "verification", "voucher",
    ];
    let matches_word = |w: &str| {
        CREDENTIAL_ROUTE_WORDS.contains(&w)
            || (w.len() > 3 && w.ends_with('s') && CREDENTIAL_ROUTE_WORDS.contains(&&w[..w.len() - 1]))
    };
    let kebab = split_camel_kebab(segment);
    let parts: Vec<String> = kebab
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();
    parts.iter().any(|w| matches_word(w))
        || parts
            .windows(2)
            .any(|w| matches_word(&format!("{}{}", w[0], w[1])))
}

fn is_calendar_year(part: &str) -> bool {
    part.len() == 4
        && part.chars().all(|c| c.is_ascii_digit())
        && matches!(part.parse::<u16>(), Ok(1970..=2099))
}

fn is_compact_ymd(part: &str) -> bool {
    if part.len() != 8 || !part.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let y = part[0..4].parse::<u16>().unwrap_or(0);
    let m = part[4..6].parse::<u8>().unwrap_or(0);
    let d = part[6..8].parse::<u8>().unwrap_or(0);
    (1970..=2099).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d)
}

fn has_ascii_vowel(part: &str) -> bool {
    part.bytes()
        .any(|b| matches!(b.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u' | b'y'))
}

fn is_sequential_alpha_run(part: &str) -> bool {
    part.len() >= 4
        && part.bytes().all(|b| b.is_ascii_alphabetic())
        && part
            .as_bytes()
            .windows(2)
            .all(|w| w[1].to_ascii_lowercase() == w[0].to_ascii_lowercase().saturating_add(1))
}

fn strip_known_static_ext(text: &str) -> &str {
    const EXTS: &[&str] = &[
        "html", "htm", "pdf", "png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "ico", "css",
        "js", "mjs", "json", "xml", "txt", "md", "csv", "zip", "gz", "tgz", "mp4", "webm", "mp3",
        "wav", "woff", "woff2", "ttf",
    ];
    if let Some((stem, ext)) = text.rsplit_once('.') {
        if !stem.is_empty() && EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
            return stem;
        }
    }
    text
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlugPartKind {
    Word,
    DateOrYear,
    PureDigits,
    UnitOrVersion,
}

fn classify_slug_part(part: &str) -> Option<SlugPartKind> {
    if part.is_empty() || part.len() > 20 {
        return None;
    }
    if is_calendar_year(part) || is_compact_ymd(part) {
        return Some(SlugPartKind::DateOrYear);
    }
    if (1..=4).contains(&part.len()) && part.chars().all(|c| c.is_ascii_digit()) {
        return Some(SlugPartKind::PureDigits);
    }
    // Common tech tokens with embedded digits (`oauth2`, `arm64`, `k8s`, `i18n`, `sha256`).
    if matches!(
        part.to_ascii_lowercase().as_str(),
        "oauth2" | "web3" | "http2" | "http3" | "arm64" | "aarch64" | "x64" | "x86" | "amd64"
            | "win32" | "win64" | "k8s" | "k3s" | "i18n" | "l10n" | "a11y" | "e2e" | "p2p"
            | "b2b" | "b2c" | "2fa" | "mfa2" | "3d" | "2d" | "s3" | "ec2" | "r2" | "d1" | "mp3"
            | "mp4" | "h264" | "h265" | "av1" | "utf8" | "base64" | "base32" | "sha256" | "sha512"
            | "md5" | "es5" | "es6" | "vue2" | "vue3" | "py3" | "wcag2"
    ) {
        return Some(SlugPartKind::Word);
    }
    // Version token (`v2`, `v0.3.4`, `Q4`)
    if let Some(tail) = part.strip_prefix(['v', 'V', 'q', 'Q']) {
        if !tail.is_empty()
            && tail.len() <= 8
            && tail
                .split('.')
                .all(|n| !n.is_empty() && n.len() <= 3 && n.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(SlugPartKind::UnitOrVersion);
        }
    }
    // Number glued to a short unit (`256gb`, `256GB`, `1st`, `4k`, `1080p`, `2x`)
    let digit_prefix = part.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=4).contains(&digit_prefix) && digit_prefix < part.len() {
        let unit = &part[digit_prefix..];
        if matches!(
            unit.to_ascii_lowercase().as_str(),
            "b" | "kb" | "mb" | "gb" | "tb" | "px" | "pt" | "ms" | "s" | "m" | "h" | "d"
                | "w" | "y" | "hz" | "khz" | "mhz" | "ghz" | "k" | "p" | "x" | "st" | "nd"
                | "rd" | "th" | "bit" | "fps" | "dpi"
        ) {
            return Some(SlugPartKind::UnitOrVersion);
        }
    }
    if matches!(part, "a" | "i" | "A" | "I") {
        return Some(SlugPartKind::Word);
    }
    // Plain word: letters only (all-lowercase, TitleCase, short acronym <= 5 chars, or camelCase
    // with at most 2 `lower -> UPPER` transitions like `useLayoutEffect`), pronounceable for
    // length >= 4, and never a random hex chunk or sequential `abcd`/`efgh` run.
    if (2..=20).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphabetic()) {
        if is_sequential_alpha_run(part) {
            return None;
        }
        let lower = part.to_ascii_lowercase();
        const HEX_ENGLISH_WORDS: &[&str] = &[
            "accede", "beaded", "bedded", "cabbie", "cicada", "dabbed", "decade", "deface",
            "efface", "facade",
        ];
        if part.len() >= 6
            && part.chars().all(|c| c.is_ascii_hexdigit())
            && !HEX_ENGLISH_WORDS.contains(&lower.as_str())
        {
            return None;
        }
        if part.len() >= 4 && !has_ascii_vowel(part) {
            return None;
        }
        let all_lower = part.chars().all(|c| c.is_ascii_lowercase());
        let all_upper = part.chars().all(|c| c.is_ascii_uppercase());
        if all_upper {
            return (part.len() <= 5).then_some(SlugPartKind::Word);
        }
        let lower_to_upper = part
            .as_bytes()
            .windows(2)
            .filter(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            .count();
        if all_lower || lower_to_upper <= 2 {
            return Some(SlugPartKind::Word);
        }
    }
    None
}

/// Human-readable URL slug (including capitalized titles, camelCase topics, extensions, and dates
/// like `2024-01-15-Release-Notes`, `15-01-2024-update`, `iPhone-15-Pro-Max-256GB`,
/// `troubleshooting-v2`), while rejecting segmented codes (`abcd-1234-efgh-5678`,
/// `kola-4821-pita-9304`, `abcde-123-fghij-456`, `xkpq-mnbv-zrtw-123`).
fn is_slug(raw_text: &str) -> bool {
    let text = strip_known_static_ext(raw_text);
    if has_secret_prefix(text) {
        return false;
    }
    let parts: Vec<&str> = text.split(['-', '_']).collect();
    if parts.len() < 2 {
        return false;
    }
    // Purely hex-and-separator strings (`dead-beef-cafe-1234`) are never treated as slugs.
    if text
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c == '-' || c == '_')
    {
        return false;
    }
    let mut kinds = Vec::with_capacity(parts.len());
    for &p in &parts {
        let Some(k) = classify_slug_part(p) else {
            return false;
        };
        kinds.push(k);
    }
    let words_ge3 = parts
        .iter()
        .zip(kinds.iter())
        .filter(|(p, k)| **k == SlugPartKind::Word && p.len() >= 3)
        .count();
    let is_small_num = |s: &str, max: u8| {
        (1..=2).contains(&s.len())
            && s.chars().all(|c| c.is_ascii_digit())
            && s.parse::<u8>().is_ok_and(|v| (1..=max).contains(&v))
    };
    let has_date_triple = parts.windows(3).any(|w| {
        (is_calendar_year(w[0]) && is_small_num(w[1], 12) && is_small_num(w[2], 31))
            || (is_small_num(w[0], 31) && is_small_num(w[1], 12) && is_calendar_year(w[2]))
            || (is_small_num(w[0], 12) && is_small_num(w[1], 31) && is_calendar_year(w[2]))
    });
    let has_date = has_date_triple || kinds.contains(&SlugPartKind::DateOrYear);
    let non_words = kinds.iter().filter(|k| **k != SlugPartKind::Word).count();
    let pure_digits = kinds
        .iter()
        .filter(|k| **k == SlugPartKind::PureDigits)
        .count();

    // Reject uniform fixed-width code blocks (`abcd-1234-efgh-5678`, `kola-4821-pita-9304`).
    let uniform_len = parts.len() >= 3
        && (3..=6).contains(&parts[0].len())
        && parts.iter().all(|p| p.len() == parts[0].len());
    if uniform_len && non_words >= 2 {
        return false;
    }
    if parts.len() >= 4
        && pure_digits >= 2
        && !has_date_triple
        && parts
            .iter()
            .zip(kinds.iter())
            .filter(|(_, k)| **k == SlugPartKind::Word)
            .all(|(p, _)| p.len() <= 5)
    {
        return false;
    }

    if parts.len() == 2 {
        let words_ge5 = parts
            .iter()
            .zip(kinds.iter())
            .filter(|(p, k)| **k == SlugPartKind::Word && p.len() >= 5)
            .count();
        return words_ge3 >= 2 || (words_ge5 >= 1 && (has_date || non_words == 1));
    }
    if has_date {
        words_ge3 >= 1
    } else {
        words_ge3 >= 2
    }
}

fn is_plain_route_step(trimmed: &str) -> bool {
    if matches!(trimmed.to_ascii_lowercase().as_str(), "oauth2" | "webauthn" | "2fa" | "mfa") {
        return true;
    }
    // Semver / release version segments (`v20.10.0`, `v1.2`, `20.10.0`) are plain route steps.
    let ver = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    if ver.contains('.')
        && ver.split('.').count() <= 4
        && ver
            .split('.')
            .all(|n| !n.is_empty() && n.len() <= 4 && n.chars().all(|c| c.is_ascii_digit()))
    {
        return true;
    }
    if let Some(n) = trimmed
        .strip_prefix("step-")
        .or_else(|| trimmed.strip_prefix("step_"))
        .or_else(|| trimmed.strip_prefix("page-"))
        .or_else(|| trimmed.strip_prefix('v'))
    {
        if (1..=2).contains(&n.len()) && n.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// `credential_context`: some EARLIER segment of the path names a capability route
/// (`/invitations/accept/<id>`, `/share/<id>`). `prev_was_credential`: the immediately
/// preceding segment itself was a capability route word (used for short numeric OTPs /
/// short mixed tokens without over-redacting `/shared/projects/12345` or `/sign-up/acme123`).
fn path_segment_is_credential(
    credential_context: bool,
    prev_was_credential: bool,
    segment: &str,
) -> bool {
    if segment.is_empty() {
        return false;
    }
    if has_secret_prefix(segment) {
        return true;
    }
    let trimmed = trim_base64_padding(segment);
    if credential_context {
        if is_plain_route_step(trimmed) || is_slug(trimmed) {
            return false;
        }
        if is_uuid(trimmed) || is_cuid(trimmed) || is_ulid(trimmed) || is_prefixed_entity_id(trimmed) {
            return true;
        }
        let safe_chars = trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '%' | '+'));
        if safe_chars && trimmed.len() >= 16 {
            return true;
        }
        // Numeric OTPs (`/verify/482913`) and short mixed tokens (`/join/Ab9xK2mPq7`) directly
        // after a credential route segment, while keeping `/shared/projects/12345` and
        // `/sign-up/acme123` literal (R-sec-6).
        if prev_was_credential {
            if trimmed.len() >= 4 && trimmed.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
            if safe_chars {
                let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
                let has_upper = trimmed.chars().any(|c| c.is_ascii_uppercase());
                let has_lower = trimmed.chars().any(|c| c.is_ascii_lowercase());
                if trimmed.len() >= 8 && has_upper && has_lower {
                    return true;
                }
                if trimmed.len() >= 6 && has_digit && has_upper && has_lower {
                    return true;
                }
                if trimmed.len() >= 8
                    && has_digit
                    && (has_upper || has_lower)
                    && trimmed.chars().all(|c| c.is_ascii_hexdigit())
                {
                    return true;
                }
                if trimmed.len() >= 10 && has_digit && (has_upper || has_lower) {
                    return true;
                }
            }
        }
    } else if is_uuid(trimmed) || is_cuid(trimmed) || is_ulid(trimmed) || is_prefixed_entity_id(trimmed) {
        return false;
    }
    is_opaque_token(segment, false)
}

fn bare_value_is_credential(text: &str, credential_context: bool) -> bool {
    if has_secret_prefix(text) {
        return true;
    }
    let trimmed = trim_base64_padding(text);
    if is_uuid(trimmed) || is_cuid(trimmed) || is_ulid(trimmed) || is_prefixed_entity_id(trimmed) {
        return credential_context;
    }
    is_opaque_token(text, true)
}

/// A path segment, fragment or parameter value that looks like a token rather than a word, a
/// slug or a public entity ID. `allow_slash` permits standard base64 `/` inside query/fragment
/// values.
fn is_opaque_token(raw_text: &str, allow_slash: bool) -> bool {
    if has_secret_prefix(raw_text) {
        return true;
    }
    let text = trim_base64_padding(raw_text);
    let had_b64_pad = text.len() < raw_text.len();
    if text.len() < 16 || is_uuid(text) || is_slug(text) {
        return false;
    }
    let valid_chars = text.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.' | '~' | '%' | '+')
            || (allow_slash && c == '/')
    });
    if !valid_chars || !text.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if text.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    // Digit-free base64 / mixed-case opaque tokens (`QWxhZGRpbnpvcGVuIHNlc2Ft==`,
    // `AbCdEfGhIjKlMnOpQrStUvWx`), excluding camelCase identifiers (`onAuthStateChanged`).
    let has_upper = text.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = text.chars().any(|c| c.is_ascii_lowercase());
    if had_b64_pad && has_upper && has_lower {
        return true;
    }
    if text.len() >= 20 && has_upper && has_lower && !text.contains(['-', '_']) {
        let lower_to_upper = text
            .as_bytes()
            .windows(2)
            .filter(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            .count();
        let multi_upper_runs = text
            .split(|c: char| !c.is_ascii_uppercase())
            .filter(|run| run.len() >= 2)
            .count();
        if lower_to_upper >= 4 || multi_upper_runs >= 2 || text.contains(['+', '/']) {
            return true;
        }
    }
    false
}

/// True when `locator` is one of the locator expressions PlayRight itself generates:
/// `page.<method>(<string>[, { key: <string|boolean|number> }])`, optionally followed by
/// `.first()`, `.last()` or `.nth(<n>)`. Locator text comes from code that runs inside the
/// page under test, which can forge it: anything else must never be written into a spec,
/// where it would run as code.
pub fn is_safe_locator_ts(locator: &str) -> bool {
    const METHODS: &[&str] = &[
        "locator", "getByRole", "getByText", "getByLabel", "getByPlaceholder", "getByTestId", "getByAltText",
        "getByTitle",
    ];
    let bytes = locator.as_bytes();
    let mut i = 0;
    let eat = |i: &mut usize, lit: &str| -> bool {
        if locator.get(*i..).is_some_and(|rest| rest.starts_with(lit)) {
            *i += lit.len();
            true
        } else {
            false
        }
    };
    let skip_ws = |i: &mut usize| {
        while bytes.get(*i) == Some(&b' ') {
            *i += 1;
        }
    };
    // A quoted string with no way out: escapes are consumed pairwise, raw line breaks refused.
    let string = |i: &mut usize| -> bool {
        let Some(&quote) = bytes.get(*i).filter(|q| matches!(q, b'"' | b'\'')) else {
            return false;
        };
        *i += 1;
        while let Some(&c) = bytes.get(*i) {
            match c {
                b'\\' => *i += 2,
                b'\n' | b'\r' => return false,
                c if c == quote => {
                    *i += 1;
                    return true;
                }
                _ => *i += 1,
            }
        }
        false
    };
    let ident = |i: &mut usize| -> String {
        let start = *i;
        while bytes.get(*i).is_some_and(|c| c.is_ascii_alphabetic()) {
            *i += 1;
        }
        locator.get(start..*i).unwrap_or_default().to_string()
    };
    let number = |i: &mut usize| -> bool {
        let start = *i;
        while bytes.get(*i).is_some_and(|c| c.is_ascii_digit()) {
            *i += 1;
        }
        *i > start
    };

    if !eat(&mut i, "page.") {
        return false;
    }
    if !METHODS.contains(&ident(&mut i).as_str()) || !eat(&mut i, "(") || !string(&mut i) {
        return false;
    }
    skip_ws(&mut i);
    if eat(&mut i, ",") {
        skip_ws(&mut i);
        if !eat(&mut i, "{") {
            return false;
        }
        loop {
            skip_ws(&mut i);
            if ident(&mut i).is_empty() || !eat(&mut i, ":") {
                return false;
            }
            skip_ws(&mut i);
            if !(string(&mut i) || eat(&mut i, "true") || eat(&mut i, "false") || number(&mut i)) {
                return false;
            }
            skip_ws(&mut i);
            if eat(&mut i, ",") {
                continue;
            }
            if eat(&mut i, "}") {
                break;
            }
            return false;
        }
        skip_ws(&mut i);
    }
    if !eat(&mut i, ")") {
        return false;
    }
    while i < bytes.len() {
        if eat(&mut i, ".first()") || eat(&mut i, ".last()") {
            continue;
        }
        if eat(&mut i, ".nth(") && number(&mut i) && eat(&mut i, ")") {
            continue;
        }
        return false;
    }
    true
}

fn percent_decode_lossy(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether a URL parameter is replaced by an environment lookup in an exported spec. Names
/// that always carry a credential are. Names that often carry ordinary data (`state=closed`,
/// `code=fr`, `key=name`) are kept only when the value is a short plain word; anything else
/// (digits, upper case, long or mixed values) is treated as a credential. A value that itself
/// embeds a URL or query carrying a credential (`next=%2Finvite%3Ftoken%3D…`) is one too.
fn url_param_is_credential(
    key: &str,
    value: &str,
    credential_context: bool,
    depth: u8,
) -> bool {
    if value.is_empty() {
        return false;
    }
    let key = percent_decode_lossy(key);
    if !playright_protocol::is_sensitive_query_key(&key) {
        // Whatever the name, a value shaped like a token is one (`?t=…`), while public entity
        // IDs (`?customer=cus_…`, `?cursor=01ARZ…`, `?id=cjld2…`) stay literal unless the path
        // itself is a capability route (`/invite/accept?id=<cuid>`) or the key names one.
        if bare_value_is_credential(value, false) {
            return true;
        }
        let trimmed = trim_base64_padding(value);
        if (credential_context || is_credential_route_segment(&key))
            && (is_uuid(trimmed) || is_cuid(trimmed) || is_ulid(trimmed) || is_prefixed_entity_id(trimmed))
        {
            return true;
        }
        if depth > 0 {
            if (authority_start(value).is_some() || value.starts_with('/'))
                && url_has_credentials_depth(value, depth - 1)
            {
                return true;
            }
            let decoded = percent_decode_lossy(value);
            if decoded != value
                && (authority_start(&decoded).is_some()
                    || decoded.starts_with('/')
                    || decoded.contains('='))
                && url_has_credentials_depth(&decoded, depth - 1)
            {
                return true;
            }
        }
        return false;
    }
    let k = key.to_ascii_lowercase();
    let often_plain = matches!(k.as_str(), "state" | "code" | "key" | "auth" | "magic" | "sid" | "ticket" | "session" | "pin");
    if !often_plain {
        return true;
    }
    let letters = |f: fn(&char) -> bool| value.chars().all(|c| f(&c));
    let plain_word = (value.len() <= 3 && letters(char::is_ascii_alphabetic))
        || (value.len() <= 10 && letters(char::is_ascii_lowercase));
    !plain_word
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
    // A token in the path (reset or invitation link) is matched, not written down.
    let mut credential_context = false;
    let mut prev_was_credential = false;
    let escaped = path
        .split('/')
        .map(|segment| {
            let (name, has_matrix) = match segment.split_once(';') {
                Some((n, _)) => (n, true),
                None => (segment, false),
            };
            let pat = if path_segment_is_credential(credential_context, prev_was_credential, name) {
                "[^/]+".to_string()
            } else if has_matrix {
                format!("{};[^/]*", escape_regex_slashes(name))
            } else {
                escape_regex_slashes(name)
            };
            if !name.is_empty() {
                prev_was_credential = is_credential_route_segment(name);
                credential_context |= prev_was_credential;
            }
            pat
        })
        .collect::<Vec<_>>()
        .join("\\/");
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

    fn entry(kind: RecordedActionKind) -> ActionLogEntry {
        ActionLogEntry { kind, url_before: String::new(), url_after: String::new() }
    }

    #[test]
    fn credentials_in_a_navigated_url_are_read_from_the_environment() {
        let entries = vec![
            entry(RecordedActionKind::Goto {
                url: "https://app.example.test/cb?code=abc123def456ghi&item=42#access_token=zzz".to_string(),
            }),
            entry(RecordedActionKind::Goto { url: "https://app.example.test/list?page=2".to_string() }),
        ];
        let (code, _) = compile_exported_test("magic", None, &entries, None, false);
        assert!(!code.contains("abc123def456ghi") && !code.contains("zzz"), "{code}");
        assert!(
            code.contains(
                "page.goto(`https://app.example.test/cb?code=${secret(\"PLAYRIGHT_URL_CODE\")}&item=42#access_token=${secret(\"PLAYRIGHT_URL_ACCESS_TOKEN\")}`)"
            ),
            "{code}"
        );
        assert!(code.contains("page.goto(\"https://app.example.test/list?page=2\")"), "{code}");
        // Ordinary values under names that only sometimes carry a credential stay as they are.
        assert_eq!(goto_arg("https://x.test/issues?state=closed&code=fr"), "\"https://x.test/issues?state=closed&code=fr\"");
        assert_eq!(goto_arg("https://x.test/list?key=name"), "\"https://x.test/list?key=name\"");
        assert!(goto_arg("https://x.test/cb?state=9f8a7b6c5d4e3f2a1b0c").contains("PLAYRIGHT_URL_STATE"));
        // Credentials outside the query: user info, a token in the path, matrix parameters, a
        // bare fragment, camelCase or encoded names, and a credential nested in another value.
        for (url, leaked) in [
            ("https://admin:S3cretPw@staging.test/", "S3cretPw"),
            ("https://app.test/reset-password/9f8a7b6c5d4e3f2a", "9f8a7b6c5d4e3f2a"),
            ("https://legacy.test/app;jsessionid=ABC123XYZ", "ABC123XYZ"),
            ("https://app.test/cb#9f8a7b6c5d4e3f2a1b0c", "9f8a7b6c5d4e3f2a1b0c"),
            ("https://app.test/cb?accessToken=eyJabc.def", "eyJabc.def"),
            ("https://app.test/cb?oobCode=XyZ123", "XyZ123"),
            ("https://app.test/cb?%74oken=tok123", "tok123"),
            ("https://app.test/cb?user[token]=tok123", "tok123"),
            ("https://app.test/login?next=%2Finvite%3Ftoken%3DT0Ken99", "T0Ken99"),
            ("https://app.test/v?code=WDJB-MJHT", "WDJB-MJHT"),
        ] {
            let arg = goto_arg(url);
            assert!(arg.starts_with('`') && !arg.contains(leaked), "{url} -> {arg}");
        }
        assert_eq!(
            goto_arg("https://admin:S3cretPw@staging.test/x"),
            "`https://${secret(\"PLAYRIGHT_URL_USERINFO\")}@staging.test/x`"
        );
        // Ordinary paths and record ids are left alone.
        for url in ["https://app.test/orders/3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b/edit", "https://app.test/reset-password/step-2"] {
            assert_eq!(goto_arg(url), ts_str(url));
        }
        assert_eq!(url_path_regex("https://h.test/reset/9f8a7b6c5d4e3f2a/done").unwrap(), "/\\/reset\\/[^/]+\\/done/");
        assert_eq!(mask_url_glob_credentials("https://app.test/cb?token=T0K&x=1"), "https://app.test/cb?token=*&x=1");
        // In doubt it is a credential: a numeric one-time code, a letters-only magic token.
        for url in ["https://x.test/v?code=482913", "https://x.test/v?magic=qwertyuiopasdfgh", "https://x.test/v?key=123456789"] {
            let arg = goto_arg(url);
            assert!(arg.contains("secret(\"PLAYRIGHT_URL_"), "{url} -> {arg}");
            assert!(!arg.contains(url.split('=').nth(1).unwrap()), "{url} -> {arg}");
        }
        assert!(code.contains("function secret(name: string): string"), "{code}");
        // Text that would break out of the template literal is escaped.
        assert_eq!(
            goto_arg("https://x.test/`${a}`?token=t"),
            "`https://x.test/\\`\\${a}\\`?token=${secret(\"PLAYRIGHT_URL_TOKEN\")}`"
        );
    }

    #[test]
    fn forged_locators_never_reach_the_spec() {
        for ok in [
            "page.getByRole(\"button\", { name: \"Save \\\"all\\\"\" })",
            "page.getByText(\"Hi\", { exact: true })",
            "page.locator('body')",
            FOCUS_LOCATOR_TS,
            "page.getByTestId(\"row\").nth(2)",
        ] {
            assert!(is_safe_locator_ts(ok), "{ok}");
        }
        for forged in [
            "page.locator(\"a\"), (await import(\"node:child_process\")).execSync(\"id\"), page.locator(\"a\")",
            "page.locator(\"a\").evaluate(() => fetch(\"//evil.test\"))",
            "page.locator(`${process.env.HOME}`)",
            "page.locator(\"a\" + process.env.X)",
            "page.getByRole(\"button\", { name: process.env.X })",
            "page.locator(\"a\\\")",
            "process.exit(1)",
            "page.locator(\"a\")\n;evil()",
        ] {
            assert!(!is_safe_locator_ts(forged), "{forged}");
        }
        // Truncated input is refused, never a panic.
        for cut in ["page.getByRole(\"a\", { name: \"\\", "page.locator(\"\\", "page.locator(\"é\\é", "page.", ""] {
            assert!(!is_safe_locator_ts(cut), "{cut}");
        }
        let entries = vec![
            entry(RecordedActionKind::Click { locator_ts: "page.locator(\"a\"), evil(), page.locator(\"a\")".to_string() }),
            entry(RecordedActionKind::Click { locator_ts: "page.getByText(\"Go\")".to_string() }),
        ];
        let (code, _) = compile_exported_test("forged", None, &entries, None, false);
        assert!(!code.contains("evil"), "{code}");
        assert!(code.contains("page.getByText(\"Go\").click()") && code.contains("1 recorded action(s) left out"), "{code}");
    }

    #[test]
    fn url_credentials_get_distinct_names_and_slugs_stay_readable() {
        let entries = vec![
            entry(RecordedActionKind::Goto { url: "https://a.test/cb?token=first-one".to_string() }),
            entry(RecordedActionKind::Goto { url: "https://a.test/cb?token=second-one".to_string() }),
            entry(RecordedActionKind::Goto { url: "https://a.test/cb?token=first-one".to_string() }),
        ];
        let (code, _) = compile_exported_test("names", None, &entries, None, false);
        assert_eq!(code.matches("secret(\"PLAYRIGHT_URL_TOKEN\")").count(), 2, "{code}");
        assert_eq!(code.matches("secret(\"PLAYRIGHT_URL_TOKEN_2\")").count(), 1, "{code}");
        for url in [
            "https://blog.test/posts/2024-01-15-release-notes",
            "https://shop.test/products/iphone-15-pro-max-256gb",
            "data:text/html,<a href=\"https://example.test/\">a</a>",
            "https://app.test/list?session=spring&pin=on",
            "about:blank",
        ] {
            assert_eq!(goto_arg(url), ts_str(url), "{url}");
        }
        for (url, leaked) in [
            ("https://app.test/#/reset-password/9f8a7b6c5d4e3f2a1b0c", "9f8a7b6c5d4e3f2a1b0c"),
            ("https://app.test/join?invite=9f8a7b6c5d4e3f2a1b0c", "9f8a7b6c5d4e3f2a1b0c"),
            ("https://meet.test/j/123?pwd=AbCdEf", "AbCdEf"),
            ("https://app.test/cb?SAMLResponse=PHNhbWw", "PHNhbWw"),
            ("https://app.test/cb?code_verifier=abcDEF", "abcDEF"),
            ("https://app.test/v?verification_code=482913", "482913"),
            ("https://app.test/v?otp=482913", "482913"),
            ("https://app.test/#/reset/QWxhZGRpbjpvcGVuIHNlc2FtZQ==", "QWxhZGRpbjpvcGVu"),
            ("https://app.test/reset/QWxhZGRpbjpvcGVuIHNlc2FtZQ==", "QWxhZGRpbjpvcGVu"),
            ("https://app.test/gift/ab12-cd34-ef56-gh78", "ab12-cd34"),
            ("https://a.test/#/access_token=eyJhbGciOiJIUzI1NiJ9.x.y&token_type=Bearer", "eyJhbGci"),
            ("https://app.test/gift/ABCD-1234-EFGH-5678", "ABCD-1234"),
        ] {
            let arg = goto_arg(url);
            assert!(arg.starts_with('`') && !arg.contains(leaked), "{url} -> {arg}");
        }
    }

    #[test]
    fn secrets_typed_into_whatever_has_focus_are_distinct() {
        let focus = FOCUS_LOCATOR_TS.to_string();
        let entries = vec![
            entry(RecordedActionKind::Type { locator_ts: focus.clone(), text: String::new(), secret: true }),
            entry(RecordedActionKind::Press { locator_ts: None, key: "Tab".to_string() }),
            entry(RecordedActionKind::Type { locator_ts: focus, text: String::new(), secret: true }),
        ];
        let (code, _) = compile_exported_test("focus", None, &entries, None, false);
        assert!(code.contains("secret(\"PLAYRIGHT_SECRET\")"), "{code}");
        assert!(code.contains("secret(\"PLAYRIGHT_SECRET_2\")"), "{code}");
    }

    #[test]
    fn secret_fields_are_exported_as_environment_lookups() {
        let pw = "page.getByPlaceholder(\"Password\")".to_string();
        let otp = "page.getByLabel(\"Code\")".to_string();
        let entries = vec![
            entry(RecordedActionKind::Fill {
                locator_ts: "page.getByPlaceholder(\"Email\")".to_string(),
                value: "demo@example.test".to_string(),
                secret: false,
            }),
            entry(RecordedActionKind::Fill { locator_ts: pw.clone(), value: String::new(), secret: true }),
            entry(RecordedActionKind::Type { locator_ts: otp, text: String::new(), secret: true }),
            entry(RecordedActionKind::Click { locator_ts: "page.getByRole(\"button\")".to_string() }),
            entry(RecordedActionKind::Fill { locator_ts: pw, value: String::new(), secret: true }),
        ];
        let (code, _) = compile_exported_test("login", None, &entries, None, false);
        assert!(code.contains(".fill(\"demo@example.test\")"), "{code}");
        assert_eq!(code.matches(".fill(secret(\"PLAYRIGHT_SECRET\"))").count(), 2, "{code}");
        assert!(code.contains(".pressSequentially(secret(\"PLAYRIGHT_SECRET_2\"))"), "{code}");
        assert!(code.contains("function secret(name: string): string"), "{code}");
        assert!(!code.contains(".fill(\"\")"), "{code}");
    }

    #[test]
    fn specs_without_secrets_carry_no_secret_helper() {
        let entries = vec![entry(RecordedActionKind::Fill {
            locator_ts: "page.locator(\"#q\")".to_string(),
            value: "hello".to_string(),
            secret: false,
        })];
        let (code, _) = compile_exported_test("search", None, &entries, None, false);
        assert!(!code.contains("secret("), "{code}");
    }

    #[test]
    fn glob_regex_handles_double_star_slash_and_anchors() {
        assert_eq!(glob_to_regex_literal("**/dashboard"), r"/^(?:.*\/)?dashboard$/");
        assert_eq!(
            glob_to_regex_literal("http://localhost:3000/**"),
            r"/^http:\/\/localhost:3000\/.*$/"
        );
    }

    #[test]
    fn issue_82_url_leaks_are_closed_and_resource_paths_are_not_over_redacted() {
        // Leaks from #82: 24-digit lower-case hex path tokens, lower-case segmented codes,
        // secret API key prefixes in paths, and record-shaped tokens under credential routes.
        for (url, leaked) in [
            ("https://app.test/reset-password/9f8a7b6c5d4e3f2a1b0c9d8e", "9f8a7b6c5d4e3f2a1b0c9d8e"),
            ("https://shop.test/orders/65a1b2c3d4e5f6a7b8c9d0e1", "65a1b2c3d4e5f6a7b8c9d0e1"),
            ("https://app.test/#/magic/65a1b2c3d4e5f6a7b8c9d0e1", "65a1b2c3d4e5f6a7b8c9d0e1"),
            ("https://app.test/join?invite=65a1b2c3d4e5f6a7b8c9d0e1", "65a1b2c3d4e5f6a7b8c9d0e1"),
            ("https://app.test/gift/abcd-1234-efgh-5678", "abcd-1234"),
            ("https://app.test/redeem/kola-4821-pita-9304", "kola-4821"),
            ("https://app.test/v/abcd-1234-efgh-9999", "abcd-1234"),
            ("https://app.test/cb?voucher=abcd-1234-efgh-5678", "abcd-1234"),
            ("https://app.test/hooks/whsec_NffrFeUfNV2Hib1234", "NffrFeUfNV2Hib1234"),
            ("https://app.test/keys/sk_live_51MowQVLkdIwHu7ix", "51MowQVLkdIwHu7ix"),
            ("https://app.test/auth/ghp_1234567890abcdefghij", "1234567890abcdefghij"),
            ("https://app.test/pay/cs_test_a1B2c3D4e5F6g7H8i9J0", "a1B2c3D4e5F6g7H8i9J0"),
            ("https://app.test/reset-password/3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b", "3f2b8c1e"),
            ("https://app.test/invite/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/cb#QWxhZGRpbjpvcGVuIHNlc2FtZQ==", "QWxhZGRpbjpvcGVu"),
            ("https://app.test/cb#YWJjZGVmZ2hpamtsbW5vcA/1234=", "YWJjZGVmZ2hpamtsbW5vcA"),
            ("https://app.test/cb?sig=YWJjZGVmZ2hpamtsbW5vcA/1234=", "YWJjZGVmZ2hpamtsbW5vcA"),
            ("https://app.test/verify/482913", "482913"),
            ("https://app.test/join/Ab9xK2mPq7", "Ab9xK2mPq7"),
            ("https://app.test/sign-in/9f8a7b6c5d4e", "9f8a7b6c5d4e"),
            ("https://app.test/log-in/Ab9xK2mPq7", "Ab9xK2mPq7"),
            ("https://app.test/v/xkpq-mnbv-zrtw-123", "xkpq-mnbv"),
            ("https://app.test/v/abcd-efgh-ijkl-1984", "abcd-efgh"),
            ("https://app.test/v/abcde-123-fghij-456", "abcde-123"),
            ("https://app.test/v/XKPQMN-ZRTWPL-123456", "XKPQMN"),
            ("https://app.test/hooks/whsec_AbCdEfGhIjKlMnOp", "AbCdEfGhIjKlMnOp"),
            ("https://app.test/auth/ghp_AbCdEfGhIjKlMnOpQrStUvWxYz", "AbCdEfGhIjKlMnOp"),
            ("https://app.test/keys/AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
            ("https://app.test/m/AbCdEfGhIjKlMnOpQrStUvWx", "AbCdEfGhIjKlMnOp"),
            ("https://app.test/m/QWxhZGRpbnpvcGVuIHNlc2Ft==", "QWxhZGRpbnpvcGVu"),
        ] {
            let arg = goto_arg(url);
            assert!(
                arg.starts_with('`') && !arg.contains(leaked),
                "expected credential redaction for {url}, got {arg}"
            );
        }

        // Over-redactions from #82 and adversarial review: CUIDs, ULIDs, prefixed entity IDs
        // (including numeric bodies and query/fragment usage), slugs with static extensions,
        // DD-MM-YYYY dates, 4-digit numbers, camelCase, 2-part versioned slugs, and non-secret
        // `/sessions/...` routes must stay literal.
        for url in [
            "https://app.test/users/cjld2cjxh0000qzrmn831i7rn",
            "https://app.test/posts/clh3am1z50000356ml529c2x2/edit",
            "https://app.test/#/projects/cm4abc1230001xyz987654321",
            "https://app.test/events/01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "https://app.test/feed?cursor=01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "https://billing.test/customers/cus_NffrFeUfNV2Hib",
            "https://billing.test/invoices?customer=cus_NffrFeUfNV2Hib&id=cjld2cjxh0000qzrmn831i7rn",
            "https://app.test/users/user_123456789012/profile",
            "https://billing.test/subscriptions/sub_1MowQVLkdIwHu7ixeRlqHVzs",
            "https://app.test/orgs/org_2NNEqL2nrIRdJ194ndJqAHwE/members",
            "https://docs.test/guides/Getting-Started-With-PlayRight-v2",
            "https://docs.test/guides/troubleshooting-v2",
            "https://docs.test/guides/authentication-oauth2",
            "https://docs.test/guides/2024-01-15-guide.html",
            "https://docs.test/hooks/react-19-useLayoutEffect-guide",
            "https://blog.test/posts/build-a-blog-in-2024",
            "https://blog.test/posts/a-decade-of-facade-2024",
            "https://blog.test/posts/15-01-2024-release-notes",
            "https://hw.test/reviews/nvidia-rtx-4090-review",
            "https://conf.test/sessions/2024-keynote-ai",
            "https://support.test/ticket/987654",
            "https://app.test/oauth/authorize",
            "https://app.test/reset-password/complete",
            "https://shop.test/items/iPhone-15-Pro-Max-256GB",
            "https://blog.test/posts/Release-Notes-2024",
            "https://blog.test/posts/2024-01-15-Release-Notes",
            "https://blog.test/posts/report-2024-01-15",
            "https://blog.test/posts/2024-01-15-update",
            "https://blog.test/archive/20240115-Weekly-Digest",
        ] {
            assert_eq!(goto_arg(url), ts_str(url), "over-redacted non-secret URL {url}");
        }

        // Review of #82: an opaque ID is a credential when ANY earlier segment (or a query key)
        // names a capability route, not only the single segment before it.
        for (url, leaked) in [
            ("https://app.test/invitations/accept/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/share/01ARZ3NDEKTSV4RRFFQ69G5FAV", "01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            ("https://app.test/shared/documents/cjld2cjxh0000qzrmn831i7rn/view", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/invite/teams/cus_NffrFeUfNV2Hib", "cus_NffrFeUfNV2Hib"),
            ("https://app.test/download/files/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/claim/01ARZ3NDEKTSV4RRFFQ69G5FAV", "01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            ("https://app.test/approve/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/accept?invite_id=cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/open?shareId=01ARZ3NDEKTSV4RRFFQ69G5FAV", "01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            ("https://app.test/go?download-id=cus_NffrFeUfNV2Hib", "cus_NffrFeUfNV2Hib"),
        ] {
            let arg = goto_arg(url);
            assert!(
                arg.starts_with('`') && !arg.contains(leaked),
                "expected capability-route ID redaction for {url}, got {arg}"
            );
        }

        // Userinfo spelled without the literal `://` is still userinfo to the browser.
        for url in [
            "https:/u1:pw-S3cret@host.test/path",
            "https:u1:pw-S3cret@host.test/path",
            "https:\\\\u1:pw-S3cret@host.test/path",
            "HTTPS:///u1:pw-S3cret@host.test/path",
            "http:\\/u1:pw-S3cret@host.test",
        ] {
            let arg = goto_arg(url);
            assert!(
                arg.starts_with('`') && !arg.contains("pw-S3cret"),
                "userinfo leaked for {url}, got {arg}"
            );
            assert!(!redact_url_credentials(url, "[R]").contains("pw-S3cret"), "display leak for {url}");
        }
        // Not userinfo: no scheme authority, or an at-sign past the authority.
        for url in ["mailto:a@b.test", "https://host.test/a@b", "https://host.test/?e=a@b.co"] {
            assert_eq!(goto_arg(url), ts_str(url), "{url}");
        }

        // Matrix params in `url_path_regex` and partially wildcarded secrets in `wait --url`.
        assert_eq!(
            url_path_regex("https://legacy.test/app;jsessionid=ABC123XYZ/home").unwrap(),
            r"/\/app;[^/]*\/home/"
        );
        assert_eq!(
            mask_url_glob_credentials("https://app.test/keys/sk_live_51Mow*"),
            "https://app.test/keys/*"
        );

        // S-82-4: camelCase routes, plurals/new route words, query/fragment under credential path,
        // and `url_path_regex` after a camelCase redirect.
        for (url, leaked) in [
            ("https://app.test/acceptInvite/3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b", "3f2b8c1e"),
            ("https://app.test/resetPassword/3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b", "3f2b8c1e"),
            ("https://app.test/shares/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/downloads/files/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/vouchers/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/coupons/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/signup/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/register/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/rsvp/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/access/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/link/01ARZ3NDEKTSV4RRFFQ69G5FAV", "01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            ("https://app.test/invite/accept?id=cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/invite#3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b", "3f2b8c1e"),
        ] {
            let arg = goto_arg(url);
            assert!(
                arg.starts_with('`') && !arg.contains(leaked),
                "S-82-4 leak for {url}, got {arg}"
            );
        }
        assert_eq!(
            url_path_regex("https://app.test/magicLink/01ARZ3NDEKTSV4RRFFQ69G5FAV/done").unwrap(),
            r"/\/magicLink\/[^/]+\/done/"
        );

        // R-sec-6 negative controls: semver, plain subpaths under shared/sign-up stay literal.
        for url in [
            "https://nodejs.org/download/release/v20.10.0/",
            "https://app.test/shared/projects/12345",
            "https://app.test/sign-up/acme123",
        ] {
            assert_eq!(goto_arg(url), ts_str(url), "R-sec-6 over-redacted {url}");
        }

        // S-82-7: nested URL credentials in query values (raw and %-encoded) + data:/blob:/javascript:.
        for (url, leaked) in [
            ("https://app.test/login?next=https://admin:S3cret@host.test/home", "S3cret"),
            ("https://app.test/login?next=https%3A%2F%2Fadmin%3AS3cret%40host.test%2Fhome", "S3cret"),
            ("https://app.test/login?next=/invite/cjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("https://app.test/login?next=%2Finvite%2Fcjld2cjxh0000qzrmn831i7rn", "cjld2cjxh0000qzrmn831i7rn"),
            ("blob:https://admin:S3cret@host.test/550e8400-e29b-41d4-a716-446655440000", "S3cret"),
            ("data:text/html,<p>sk_live_51MowQVLkdIwHu7ix</p>", "51MowQVLkdIwHu7ix"),
            // base64 of "key=sk_live_51MowQVLkdIwHu7ix"
            ("data:text/plain;base64,a2V5PXNrX2xpdmVfNTFNb3dRVkxrZEl3SHU3aXg=", "a2V5PXNr"),
            ("javascript:void('sk_live_51MowQVLkdIwHu7ix')", "51MowQVLkdIwHu7ix"),
        ] {
            let arg = goto_arg(url);
            assert!(
                arg.starts_with('`') && !arg.contains(leaked),
                "S-82-7 leak for {url}, got {arg}"
            );
        }
        for url in [
            "about:blank",
            "mailto:a@b.test",
            "data:text/html,<h1>Hello</h1>",
            "blob:https://app.test/550e8400-e29b-41d4-a716-446655440000",
        ] {
            assert_eq!(goto_arg(url), ts_str(url), "S-82-7 over-redacted {url}");
        }
    }

    #[test]
    fn fill_merge_preserves_secret_and_heading_redacts_secrets() {
        // S-82-10: merging a secret fill with a later non-secret fill keeps secret: true.
        let (code, count) = compile_exported_test(
            "merge",
            None,
            &[
                entry(RecordedActionKind::Fill {
                    locator_ts: "page.locator(\"#pw\")".into(),
                    value: String::new(),
                    secret: true,
                }),
                entry(RecordedActionKind::Fill {
                    locator_ts: "page.locator(\"#pw\")".into(),
                    value: "revealed-S3cret!".into(),
                    secret: false,
                }),
            ],
            Some("API key created: sk_live_51MowQVLkdIwHu7ix"),
            true,
        );
        assert_eq!(count, 1);
        assert!(!code.contains("revealed-S3cret!"), "S-82-10 leaked merged fill:\n{code}");
        assert!(code.contains(r#"secret("PLAYRIGHT_SECRET")"#), "{code}");
        // S-82-9: final_heading containing a secret token is omitted.
        assert!(!code.contains("sk_live_"), "S-82-9 leaked secret heading:\n{code}");

        // Normal heading is kept.
        let (ok_code, _) = compile_exported_test("ok", None, &[], Some("Dashboard"), true);
        assert!(ok_code.contains(r#"getByText("Dashboard")"#), "{ok_code}");
    }
}
