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

pub use playright_engine::dom_js::{focused_field_is_secret_js, SECRET_FIELD_FN_JS};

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

    // Collapse consecutive fills on the same locator into the last value
    let mut entries: Vec<ActionLogEntry> = Vec::with_capacity(trusted.len());
    for item in trusted {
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

/// Locator recorded for a key typed with no explicit target.
pub const FOCUS_LOCATOR_TS: &str = "page.locator(\":focus\")";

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

/// Copies `url` through `escape`, replacing every credential by `on_secret(NAME, value)`.
/// Returns the rewritten text and whether anything was replaced.
fn rewrite_url_credentials(
    url: &str,
    escape: &dyn Fn(&str) -> String,
    on_secret: &mut dyn FnMut(&str, &str) -> String,
) -> (String, bool) {
    // Only hierarchical URLs have these parts; `data:`, `about:`, `blob:`… are copied as is.
    let lower = url.trim_start().to_ascii_lowercase();
    if ["data:", "about:", "blob:", "javascript:", "mailto:"].iter().any(|scheme| lower.starts_with(scheme)) {
        return (escape(url), false);
    }
    let mut out = String::new();
    let mut found = false;
    fn param(
        out: &mut String,
        found: &mut bool,
        piece: &str,
        escape: &dyn Fn(&str) -> String,
        on_secret: &mut dyn FnMut(&str, &str) -> String,
    ) {
        match piece.split_once('=') {
            Some((key, value)) if url_param_is_credential(key, value) => {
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

    // scheme://[userinfo@]host
    let mut rest = url;
    if let Some(pos) = url.find("://") {
        let after = &url[pos + 3..];
        let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let authority = &after[..authority_end];
        out.push_str(&escape(&url[..pos + 3]));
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
    for (i, segment) in rest[..path_end].split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        for (j, part) in segment.split(';').enumerate() {
            if j > 0 {
                out.push(';');
                param(&mut out, &mut found, part, escape, on_secret);
            } else if is_opaque_token(part) {
                found = true;
                out.push_str(&on_secret("PATH", part));
            } else {
                out.push_str(&escape(part));
            }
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
        // A hash route whose last segment ends in base64 padding is a path too, not `key=value`.
        let route = piece.split_once('=').is_none_or(|(key, _)| key.contains('/'));
        if in_fragment && route {
            // A bare token as the fragment (`#<token>`), or a hash route (`#/reset/<token>`).
            for (i, segment) in piece.split('/').enumerate() {
                if i > 0 {
                    out.push('/');
                }
                if is_opaque_token(segment) {
                    found = true;
                    out.push_str(&on_secret("FRAGMENT", segment));
                } else if segment.trim_end_matches('=').contains('=') {
                    // `#/access_token=…`: a parameter inside the route.
                    param(&mut out, &mut found, segment, escape, on_secret);
                } else {
                    out.push_str(&escape(segment));
                }
            }
        } else {
            param(&mut out, &mut found, piece, escape, on_secret);
        }
    }
    (out, found)
}

/// A path segment, fragment or parameter value that looks like a token rather than a word, a
/// slug or a resource id: long, mixing letters and digits, not shaped like a UUID (commonly a
/// record id) and not a lower-case slug of short words (`iphone-15-pro-max-256gb`).
fn is_opaque_token(text: &str) -> bool {
    // Record ids: a UUID, or a 24-digit lower-case hex id (MongoDB ObjectId).
    let uuid_shaped = (text.len() == 36
        && text.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        || (text.len() == 24 && text.chars().all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f')));
    // A slug: several short parts, each a word, a number, or a number glued to a short unit.
    let parts: Vec<&str> = text.split(['-', '_', '.']).collect();
    let word_like = |part: &str| {
        let switches = part
            .as_bytes()
            .windows(2)
            .filter(|w| w[0].is_ascii_digit() != w[1].is_ascii_digit())
            .count();
        part.len() <= 12 && switches <= 1
    };
    // …in lower case, with real words among them: `ab12-cd34-ef56-gh78` is a code.
    let words = parts.iter().filter(|part| part.len() >= 3 && part.chars().all(|c| c.is_ascii_lowercase())).count();
    let slug = parts.len() >= 3
        && words >= 2
        && !text.chars().any(|c| c.is_ascii_uppercase())
        && parts.iter().all(|part| word_like(part));
    // Base64 padding is not part of the token's shape.
    let text = text.trim_end_matches('=').trim_end_matches("%3D").trim_end_matches("%3d");
    text.len() >= 16
        && !uuid_shaped
        && !slug
        && text.chars().any(|c| c.is_ascii_digit())
        && text.chars().any(|c| c.is_ascii_alphabetic())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '%' | '+'))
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
fn url_param_is_credential(key: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let key = percent_decode_lossy(key);
    if !playright_protocol::is_sensitive_query_key(&key) {
        // Whatever the name, a value shaped like a token is one (`?invite=…`, `?t=…`).
        if is_opaque_token(value) {
            return true;
        }
        let decoded = percent_decode_lossy(value);
        return decoded != value
            && decoded.contains('=')
            && decoded
                .split(['?', '&', '#', ';'])
                .filter_map(|piece| piece.split_once('='))
                .any(|(k, v)| url_param_is_credential(k, v));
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
    let escaped = path
        .split('/')
        .map(|segment| {
            let name = segment.split(';').next().unwrap_or(segment);
            if is_opaque_token(name) { "[^/]+".to_string() } else { escape_regex_slashes(name) }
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
            "data:text/html,<a href=\"https://x@y/\">a</a>",
            "https://shop.test/orders/65a1b2c3d4e5f6a7b8c9d0e1",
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
}
