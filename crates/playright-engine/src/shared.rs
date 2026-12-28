//! Engine-agnostic helpers shared across `playright-cdp` and `playright-webkit`.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use playright_protocol::{
    ErrorCode, LocatorAssertionKind, LocatorChain, LocatorQueryKind, PageAssertionKind,
};
use serde_json::{json, Value};

use crate::dom_js::{
    build_set_content_js, build_wait_for_raf_js, CAPTURE_PAGE_STATE_JS, EXTRACT_OVERLAY_JS,
    SET_CONTENT_TIMEOUT_MARKER,
};
use crate::locator_js::{
    build_assert_locator_js, build_assert_page_once_js, build_bounding_boxes_js,
    build_query_locator_js, build_resolve_strict_locator_sync_js,
};
use crate::{
    ActionPointResult, AssertionOutcome, ElementBoundingBox, EngineError, EnginePage,
    FormFieldDraft, LocatorMode, OriginStorageSnapshot, ScrollSnapshot,
};

/// Parses `(width, height)` from a PNG IHDR chunk without decoding pixels.
pub fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

/// Parses `(width, height)` from a WebP (`RIFF....WEBP`) container header (`VP8X`, `VP8L`, or
/// `VP8 `) without decoding pixels.
pub fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let chunk = &bytes[12..16];
    match chunk {
        // Extended WebP (`VP8X`): 24-bit LE (width - 1) at offset 24, (height - 1) at offset 27.
        b"VP8X" => {
            let w = 1 + (u32::from(bytes[24])
                | (u32::from(bytes[25]) << 8)
                | (u32::from(bytes[26]) << 16));
            let h = 1 + (u32::from(bytes[27])
                | (u32::from(bytes[28]) << 8)
                | (u32::from(bytes[29]) << 16));
            Some((w, h))
        }
        // Lossless WebP (`VP8L`): signature byte 0x2f at offset 20, followed by 14-bit w-1, 14-bit h-1.
        b"VP8L" if bytes[20] == 0x2f => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            Some((w, h))
        }
        // Lossy WebP (`VP8 `): keyframe start code 0x9d 0x01 0x2a at offset 23..26, 14-bit LE dims at 26..30.
        b"VP8 " if bytes[23] == 0x9d && bytes[24] == 0x01 && bytes[25] == 0x2a => {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

/// Shared CSS media emulation state used by both Chromium (`Emulation.setEmulatedMedia`)
/// and WebKit (`media_emulation_shim.js`).
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct MediaEmulationState {
    pub media: Option<String>,
    pub color_scheme: Option<String>,
    pub reduced_motion: Option<String>,
    pub forced_colors: Option<String>,
    pub contrast: Option<String>,
}

impl MediaEmulationState {
    /// Applies partial updates where `None` leaves a dimension unchanged and `Some("null")`
    /// clears it back to browser default.
    pub fn apply(
        &mut self,
        media: Option<&str>,
        color_scheme: Option<&str>,
        reduced_motion: Option<&str>,
        forced_colors: Option<&str>,
        contrast: Option<&str>,
    ) {
        let slots = [
            (&mut self.media, media),
            (&mut self.color_scheme, color_scheme),
            (&mut self.reduced_motion, reduced_motion),
            (&mut self.forced_colors, forced_colors),
            (&mut self.contrast, contrast),
        ];
        for (slot, incoming) in slots {
            match incoming {
                Some("null") => *slot = None,
                Some(v) => *slot = Some(v.to_string()),
                None => {}
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.media.is_some()
            || self.color_scheme.is_some()
            || self.reduced_motion.is_some()
            || self.forced_colors.is_some()
            || self.contrast.is_some()
    }

    pub fn has_css_feature_overrides(&self) -> bool {
        self.reduced_motion.is_some() || self.forced_colors.is_some() || self.contrast.is_some()
    }

    pub fn cdp_params(&self) -> Value {
        let mut features = Vec::new();
        for (name, value) in [
            ("prefers-color-scheme", &self.color_scheme),
            ("prefers-reduced-motion", &self.reduced_motion),
            ("forced-colors", &self.forced_colors),
            ("prefers-contrast", &self.contrast),
        ] {
            if let Some(v) = value {
                features.push(json!({ "name": name, "value": v }));
            }
        }
        json!({ "media": self.media.clone().unwrap_or_default(), "features": features })
    }
}

/// Error returned when a glob pattern has invalid syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobError(pub String);

impl std::fmt::Display for GlobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GlobError {}

const MAX_GLOB_PATTERN_BYTES: usize = 4096;
const MAX_GLOB_BRACE_DEPTH: usize = 16;
const MAX_GLOB_BRACE_EXPANSIONS: usize = 256;
const MAX_GLOB_TOKENS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobToken {
    Literal(char),
    AnyChar,
    AnySeq,
    /// Matches `/` or `/.../` (zero or more path segments for `/**/`).
    SlashStarSlash,
    /// Matches empty or `.../` (leading `**/`).
    LeadingStarSlash,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

/// Zero-dependency linear-time glob matcher compatible with default `globset::Glob`
/// semantics (`*`, `**`, `/**/`, `?`, `[abc]`/`[!abc]`/`[^abc]`/`[a-z]`, `{a,b}`, `\` escapes).
#[derive(Debug, Clone)]
pub struct GlobMatcher {
    variants: Vec<Vec<GlobToken>>,
}

impl GlobMatcher {
    pub fn new(pattern: &str) -> Result<Self, GlobError> {
        if pattern.len() > MAX_GLOB_PATTERN_BYTES {
            return Err(GlobError(format!(
                "glob pattern exceeds maximum length ({MAX_GLOB_PATTERN_BYTES} bytes)"
            )));
        }
        let expanded = expand_glob_braces_bounded(pattern, 0)?;
        let mut variants = Vec::with_capacity(expanded.len());
        let mut total_tokens = 0usize;
        for pat in expanded {
            let toks = compile_glob_tokens(&pat)?;
            total_tokens = total_tokens.saturating_add(toks.len());
            if total_tokens > MAX_GLOB_TOKENS * 8 {
                return Err(GlobError(format!(
                    "glob pattern exceeds maximum compiled complexity ({} tokens)",
                    MAX_GLOB_TOKENS * 8
                )));
            }
            variants.push(toks);
        }
        Ok(Self { variants })
    }

    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        self.variants
            .iter()
            .any(|tokens| match_glob_tokens(tokens, &chars))
    }
}

/// Zero-dependency collection of compiled [`GlobMatcher`] patterns matching if any pattern matches.
#[derive(Debug, Clone, Default)]
pub struct GlobSetMatcher {
    matchers: Vec<GlobMatcher>,
}

impl GlobSetMatcher {
    pub fn empty() -> Self {
        Self {
            matchers: Vec::new(),
        }
    }

    pub fn from_patterns<S: AsRef<str>>(patterns: &[S]) -> Result<Self, GlobError> {
        let mut matchers = Vec::with_capacity(patterns.len());
        for pat in patterns {
            matchers.push(GlobMatcher::new(pat.as_ref())?);
        }
        Ok(Self { matchers })
    }

    /// Compiles valid patterns and silently skips malformed patterns (matching settle ignore lists).
    pub fn from_patterns_lossy<S: AsRef<str>>(patterns: &[S]) -> Self {
        let matchers = patterns
            .iter()
            .filter_map(|pat| GlobMatcher::new(pat.as_ref()).ok())
            .collect();
        Self { matchers }
    }

    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }

    pub fn is_match(&self, text: &str) -> bool {
        if self.matchers.is_empty() {
            return false;
        }
        let chars: Vec<char> = text.chars().collect();
        self.matchers.iter().any(|m| {
            m.variants
                .iter()
                .any(|tokens| match_glob_tokens(tokens, &chars))
        })
    }
}

fn expand_glob_braces_bounded(pattern: &str, brace_depth: usize) -> Result<Vec<String>, GlobError> {
    if brace_depth > MAX_GLOB_BRACE_DEPTH {
        return Err(GlobError(format!(
            "glob pattern exceeds maximum brace nesting depth ({MAX_GLOB_BRACE_DEPTH})"
        )));
    }
    if pattern.len() > MAX_GLOB_PATTERN_BYTES {
        return Err(GlobError(format!(
            "glob pattern exceeds maximum length ({MAX_GLOB_PATTERN_BYTES} bytes)"
        )));
    }

    // Iteratively scan sibling top-level literal segments and `{a,b}` groups so wide patterns
    // like `{a}{b}{c}...` never recurse on `&suffix` (only nested `{a,{b,c}}` recurses, bounded
    // by `MAX_GLOB_BRACE_DEPTH`).
    let chars: Vec<char> = pattern.chars().collect();
    let len = chars.len();
    let mut acc: Vec<String> = vec![String::new()];
    let mut lit_buf = String::new();
    let mut i = 0usize;
    let mut in_class = false;
    let mut class_first = false;
    let mut class_neg_checked = false;

    let flush_lit = |acc: &mut [String], lit: &mut String| -> Result<(), GlobError> {
        if lit.is_empty() {
            return Ok(());
        }
        for s in acc.iter_mut() {
            if s.len().saturating_add(lit.len()) > MAX_GLOB_PATTERN_BYTES {
                return Err(GlobError(format!(
                    "expanded glob pattern exceeds maximum length ({MAX_GLOB_PATTERN_BYTES} bytes)"
                )));
            }
            s.push_str(lit);
        }
        lit.clear();
        Ok(())
    };

    while i < len {
        let ch = chars[i];
        if ch == '\\' {
            lit_buf.push('\\');
            if i + 1 < len {
                lit_buf.push(chars[i + 1]);
                i += 2;
            } else {
                i += 1;
            }
            if in_class {
                class_first = false;
                class_neg_checked = true;
            }
            continue;
        }
        if in_class {
            lit_buf.push(ch);
            if !class_neg_checked && (ch == '!' || ch == '^') {
                class_neg_checked = true;
                // Leading `]` right after `[!` / `[^` is still a literal `]`.
                class_first = true;
            } else if ch == ']' && !class_first {
                in_class = false;
                class_first = false;
                class_neg_checked = false;
            } else {
                class_first = false;
                class_neg_checked = true;
            }
            i += 1;
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                class_first = true;
                class_neg_checked = false;
                lit_buf.push('[');
                i += 1;
            }
            '}' => {
                return Err(GlobError(format!(
                    "unmatched '}}' in glob pattern `{pattern}`"
                )));
            }
            '{' => {
                flush_lit(&mut acc, &mut lit_buf)?;
                // Locate matching `}` while splitting top-level commas inside this group.
                let group_start = i + 1;
                let mut depth = 1usize;
                let mut j = group_start;
                let mut sub_in_class = false;
                let mut sub_class_first = false;
                let mut sub_class_neg_checked = false;
                let mut commas: Vec<usize> = Vec::new();
                let mut close_idx: Option<usize> = None;

                while j < len {
                    let c = chars[j];
                    if c == '\\' {
                        j = (j + 2).min(len);
                        if sub_in_class {
                            sub_class_first = false;
                            sub_class_neg_checked = true;
                        }
                        continue;
                    }
                    if sub_in_class {
                        if !sub_class_neg_checked && (c == '!' || c == '^') {
                            sub_class_neg_checked = true;
                            sub_class_first = true;
                        } else if c == ']' && !sub_class_first {
                            sub_in_class = false;
                            sub_class_first = false;
                            sub_class_neg_checked = false;
                        } else {
                            sub_class_first = false;
                            sub_class_neg_checked = true;
                        }
                        j += 1;
                        continue;
                    }
                    match c {
                        '[' => {
                            sub_in_class = true;
                            sub_class_first = true;
                            sub_class_neg_checked = false;
                        }
                        '{' => {
                            depth += 1;
                            if brace_depth + depth > MAX_GLOB_BRACE_DEPTH {
                                return Err(GlobError(format!(
                                    "glob pattern exceeds maximum brace nesting depth ({MAX_GLOB_BRACE_DEPTH})"
                                )));
                            }
                        }
                        ',' if depth == 1 => commas.push(j),
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                close_idx = Some(j);
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }

                let Some(end) = close_idx else {
                    return Err(GlobError(format!(
                        "unclosed '{{' in glob pattern `{pattern}`"
                    )));
                };

                let mut alt_variants: Vec<String> = Vec::new();
                let mut seg_start = group_start;
                for comma in commas {
                    let part: String = chars[seg_start..comma].iter().collect();
                    let expanded_part = expand_glob_braces_bounded(&part, brace_depth + 1)?;
                    if alt_variants.len().saturating_add(expanded_part.len())
                        > MAX_GLOB_BRACE_EXPANSIONS
                    {
                        return Err(GlobError(format!(
                            "glob pattern `{pattern}` exceeds maximum brace expansions ({MAX_GLOB_BRACE_EXPANSIONS})"
                        )));
                    }
                    alt_variants.extend(expanded_part);
                    seg_start = comma + 1;
                }
                let last_part: String = chars[seg_start..end].iter().collect();
                let expanded_last = expand_glob_braces_bounded(&last_part, brace_depth + 1)?;
                if alt_variants.len().saturating_add(expanded_last.len()) > MAX_GLOB_BRACE_EXPANSIONS
                {
                    return Err(GlobError(format!(
                        "glob pattern `{pattern}` exceeds maximum brace expansions ({MAX_GLOB_BRACE_EXPANSIONS})"
                    )));
                }
                alt_variants.extend(expanded_last);

                let next_cap = acc.len().saturating_mul(alt_variants.len());
                if next_cap > MAX_GLOB_BRACE_EXPANSIONS {
                    return Err(GlobError(format!(
                        "glob pattern `{pattern}` exceeds maximum brace expansions ({MAX_GLOB_BRACE_EXPANSIONS})"
                    )));
                }
                let mut next_acc = Vec::with_capacity(next_cap);
                for prefix in &acc {
                    for alt in &alt_variants {
                        if prefix.len().saturating_add(alt.len()) > MAX_GLOB_PATTERN_BYTES {
                            return Err(GlobError(format!(
                                "expanded glob pattern exceeds maximum length ({MAX_GLOB_PATTERN_BYTES} bytes)"
                            )));
                        }
                        let mut combined = String::with_capacity(prefix.len() + alt.len());
                        combined.push_str(prefix);
                        combined.push_str(alt);
                        next_acc.push(combined);
                    }
                }
                acc = next_acc;
                i = end + 1;
            }
            _ => {
                lit_buf.push(ch);
                i += 1;
            }
        }
    }

    flush_lit(&mut acc, &mut lit_buf)?;
    Ok(acc)
}

fn compile_glob_tokens(pattern: &str) -> Result<Vec<GlobToken>, GlobError> {
    let chars: Vec<char> = pattern.chars().collect();
    let len = chars.len();
    let mut tokens: Vec<GlobToken> = Vec::new();
    let mut i = 0;

    while i < len {
        match chars[i] {
            '\\' => {
                if i + 1 >= len {
                    return Err(GlobError(format!(
                        "trailing escape '\\' in glob pattern `{pattern}`"
                    )));
                }
                tokens.push(GlobToken::Literal(chars[i + 1]));
                i += 2;
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                i += 1;
            }
            '/' if i + 3 < len
                && chars[i + 1] == '*'
                && chars[i + 2] == '*'
                && chars[i + 3] == '/' =>
            {
                let mut next = i + 4;
                // Collapse repeated `/**/**/` into a single `/**/`.
                while next + 2 < len
                    && chars[next] == '*'
                    && chars[next + 1] == '*'
                    && chars[next + 2] == '/'
                {
                    next += 3;
                }
                tokens.push(GlobToken::SlashStarSlash);
                i = next;
            }
            '/' if i + 3 == len && chars[i + 1] == '*' && chars[i + 2] == '*' => {
                // `/**` requires the leading `/` before matching the remainder (matching `globset`).
                tokens.push(GlobToken::Literal('/'));
                tokens.push(GlobToken::AnySeq);
                i = len;
            }
            '*' => {
                if i == 0 && i + 2 < len && chars[i + 1] == '*' && chars[i + 2] == '/' {
                    let mut next = i + 3;
                    while next + 2 < len
                        && chars[next] == '*'
                        && chars[next + 1] == '*'
                        && chars[next + 2] == '/'
                    {
                        next += 3;
                    }
                    tokens.push(GlobToken::LeadingStarSlash);
                    i = next;
                } else {
                    while i < len && chars[i] == '*' {
                        i += 1;
                    }
                    if !matches!(tokens.last(), Some(GlobToken::AnySeq)) {
                        tokens.push(GlobToken::AnySeq);
                    }
                }
            }
            '[' => {
                i += 1;
                if i >= len {
                    return Err(GlobError(format!(
                        "unclosed character class '[' in glob pattern `{pattern}`"
                    )));
                }
                let negated = if chars[i] == '!' || chars[i] == '^' {
                    i += 1;
                    true
                } else {
                    false
                };
                let mut ranges: Vec<(char, char)> = Vec::new();
                let mut closed = false;
                let mut first = true;
                while i < len {
                    if chars[i] == ']' && !first {
                        closed = true;
                        i += 1;
                        break;
                    }
                    first = false;
                    let start_c = if chars[i] == '\\' {
                        if i + 1 >= len {
                            return Err(GlobError(format!(
                                "unclosed character class '[' in glob pattern `{pattern}`"
                            )));
                        }
                        let c = chars[i + 1];
                        i += 2;
                        c
                    } else {
                        let c = chars[i];
                        i += 1;
                        c
                    };
                    if i + 1 < len && chars[i] == '-' && chars[i + 1] != ']' {
                        i += 1;
                        let end_c = if chars[i] == '\\' {
                            if i + 1 >= len {
                                return Err(GlobError(format!(
                                    "unclosed character class '[' in glob pattern `{pattern}`"
                                )));
                            }
                            let c = chars[i + 1];
                            i += 2;
                            c
                        } else {
                            let c = chars[i];
                            i += 1;
                            c
                        };
                        if start_c > end_c {
                            return Err(GlobError(format!(
                                "invalid character range '{start_c}-{end_c}' in glob pattern `{pattern}`"
                            )));
                        }
                        ranges.push((start_c, end_c));
                    } else {
                        ranges.push((start_c, start_c));
                    }
                }
                if !closed {
                    return Err(GlobError(format!(
                        "unclosed character class '[' in glob pattern `{pattern}`"
                    )));
                }
                tokens.push(GlobToken::Class { negated, ranges });
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
        if tokens.len() > MAX_GLOB_TOKENS {
            return Err(GlobError(format!(
                "glob pattern exceeds maximum token count ({MAX_GLOB_TOKENS})"
            )));
        }
    }

    Ok(tokens)
}

fn match_glob_tokens(tokens: &[GlobToken], chars: &[char]) -> bool {
    let n = chars.len();
    let mut dp = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    dp[0] = true;

    for token in tokens {
        next.fill(false);
        match token {
            GlobToken::Literal(expected) => {
                for j in 0..n {
                    if dp[j] && chars[j] == *expected {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::AnyChar => {
                for j in 0..n {
                    if dp[j] {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Class { negated, ranges } => {
                for j in 0..n {
                    if dp[j] {
                        let in_range = ranges
                            .iter()
                            .any(|&(lo, hi)| chars[j] >= lo && chars[j] <= hi);
                        if in_range != *negated {
                            next[j + 1] = true;
                        }
                    }
                }
            }
            GlobToken::AnySeq => {
                let mut seen = false;
                for j in 0..=n {
                    if dp[j] {
                        seen = true;
                    }
                    if seen {
                        next[j] = true;
                    }
                }
            }
            GlobToken::LeadingStarSlash => {
                let mut seen = false;
                for j in 0..=n {
                    if dp[j] {
                        next[j] = true;
                        seen = true;
                    }
                    if seen && j < n && chars[j] == '/' {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::SlashStarSlash => {
                let mut seen_slash = false;
                for j in 0..n {
                    if dp[j] && chars[j] == '/' {
                        next[j + 1] = true;
                        seen_slash = true;
                    } else if seen_slash && chars[j] == '/' {
                        next[j + 1] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut dp, &mut next);
    }

    dp[n]
}

/// Thread-safe single-entry cache for compiled settle ignore-pattern matchers (`GlobSetMatcher`),
/// eliminating per-tick recompilation when `ignore_patterns` is unchanged across settle ticks.
pub struct CachedPatternMatcher<T> {
    inner: Mutex<Option<(Vec<String>, T)>>,
}

impl<T> Default for CachedPatternMatcher<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> CachedPatternMatcher<T> {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// Runs `use_matcher` with the cached compiled matcher for `patterns`, compiling via `build`
    /// only when `patterns` differs from the cached list.
    pub fn with_matcher<R>(
        &self,
        patterns: &[String],
        build: impl FnOnce(&[String]) -> T,
        use_matcher: impl FnOnce(&T) -> R,
    ) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let needs_rebuild = match guard.as_ref() {
            Some((cached, _)) => cached.as_slice() != patterns,
            None => true,
        };
        if needs_rebuild {
            *guard = Some((patterns.to_vec(), build(patterns)));
        }
        let (_, matcher) = guard.as_ref().expect("just populated");
        use_matcher(matcher)
    }

    /// Returns a cloned copy of the cached compiled matcher (e.g. `Arc<GlobSet>`) so callers
    /// can hold it across `.await` points without holding the sync mutex.
    pub fn get_or_build(&self, patterns: &[String], build: impl FnOnce(&[String]) -> T) -> T
    where
        T: Clone,
    {
        self.with_matcher(patterns, build, Clone::clone)
    }
}

/// Shared `EnginePage::capture_page_state` implementation backed by `eval_internal_json`.
pub async fn capture_page_state_via_page<P: EnginePage + ?Sized>(
    page: &P,
) -> Result<(Vec<OriginStorageSnapshot>, ScrollSnapshot, Vec<FormFieldDraft>, bool), EngineError> {
    let val = page.eval_internal_json(CAPTURE_PAGE_STATE_JS, false).await?;
    let origin = val["origin"].as_str().unwrap_or_default().to_string();
    let local_storage: BTreeMap<String, String> =
        serde_json::from_value(val["local_storage"].clone()).unwrap_or_default();
    let session_storage: BTreeMap<String, String> =
        serde_json::from_value(val["session_storage"].clone()).unwrap_or_default();

    let mut origins = Vec::new();
    if !origin.is_empty()
        && origin != "null"
        && (!local_storage.is_empty() || !session_storage.is_empty())
    {
        origins.push(OriginStorageSnapshot {
            origin,
            local_storage,
            session_storage,
        });
    }

    let scroll = ScrollSnapshot {
        window_x: val["window_x"].as_f64().unwrap_or(0.0),
        window_y: val["window_y"].as_f64().unwrap_or(0.0),
    };
    let drafts: Vec<FormFieldDraft> =
        serde_json::from_value(val["form_drafts"].clone()).unwrap_or_default();
    let dirty_warn = val["dirty_live_state_warning"].as_bool().unwrap_or(false);
    Ok((origins, scroll, drafts, dirty_warn))
}

/// Shared `EnginePage::extract_framework_overlay` implementation backed by `eval_internal_json`.
pub async fn extract_framework_overlay_via_page<P: EnginePage + ?Sized>(
    page: &P,
) -> Result<Option<(String, String)>, EngineError> {
    let val = page.eval_internal_json(EXTRACT_OVERLAY_JS, false).await?;
    if val.is_null() {
        return Ok(None);
    }
    let framework = val["framework"].as_str().unwrap_or("unknown").to_string();
    let message = val["message"].as_str().unwrap_or_default().to_string();
    if message.is_empty() {
        Ok(None)
    } else {
        Ok(Some((framework, message)))
    }
}

/// Shared `EnginePage::locator_bounding_boxes` implementation backed by `eval_internal_json`.
pub async fn locator_bounding_boxes_via_page<P: EnginePage + ?Sized>(
    page: &P,
    chains: &[LocatorChain],
) -> Result<Vec<Option<ElementBoundingBox>>, EngineError> {
    if chains.is_empty() {
        return Ok(Vec::new());
    }
    let script = build_bounding_boxes_js(chains);
    let val = page.eval_internal_json(&script, false).await?;
    let boxes: Vec<Option<ElementBoundingBox>> =
        serde_json::from_value(val).unwrap_or_else(|_| vec![None; chains.len()]);
    Ok(boxes)
}

/// Shared `EnginePage::wait_for_raf` helper handling both JS-enabled and JS-disabled pages.
pub async fn wait_for_raf_via_page<P: EnginePage + ?Sized>(
    page: &P,
    javascript_enabled: bool,
    count: u8,
) -> Result<(), EngineError> {
    if !javascript_enabled {
        tokio::time::sleep(Duration::from_millis((count as u64 * 16).max(16))).await;
        return Ok(());
    }
    let js = build_wait_for_raf_js(count);
    let _ = page.eval_internal_json(&js, true).await?;
    Ok(())
}

/// Shared `page.setContent(html, wait_until, timeout_ms)` driver for both CDP and WebKit.
pub async fn set_content_via_eval<FEval, FutEval, FReady, FutReady>(
    javascript_enabled: bool,
    html: &str,
    wait_until: &str,
    timeout_ms: u64,
    mut eval_page_with_timeout: FEval,
    mut eval_ready_state: FReady,
) -> Result<(), EngineError>
where
    FEval: FnMut(String, u64) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
    FReady: FnMut() -> FutReady,
    FutReady: Future<Output = Result<Value, EngineError>>,
{
    let effective_timeout = if timeout_ms == 0 { 300_000 } else { timeout_ms };
    if !javascript_enabled {
        let script = build_set_content_js(html, "commit", 0);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_timeout);
        eval_page_with_timeout(script, effective_timeout.saturating_add(500)).await?;
        if wait_until != "commit" {
            loop {
                if let Ok(rs) = eval_ready_state().await {
                    let state = rs.as_str().unwrap_or("");
                    let ready = if wait_until == "domcontentloaded" {
                        state == "interactive" || state == "complete"
                    } else {
                        state == "complete"
                    };
                    if ready {
                        break;
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(EngineError::coded(
                        ErrorCode::NavigationTimeout,
                        format!("page.setContent timed out after {timeout_ms}ms"),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        return Ok(());
    }

    let script = build_set_content_js(html, wait_until, timeout_ms);
    let outer_ms = effective_timeout.saturating_add(500);
    let res = tokio::time::timeout(
        Duration::from_millis(outer_ms),
        eval_page_with_timeout(script, outer_ms),
    )
    .await;
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => {
            let msg = err.to_string();
            if msg.contains(SET_CONTENT_TIMEOUT_MARKER)
                || msg.contains("JavaScript evaluation timed out")
            {
                Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    format!("page.setContent timed out after {timeout_ms}ms"),
                    true,
                ))
            } else {
                Err(err)
            }
        }
        Err(_) => Err(EngineError::coded(
            ErrorCode::NavigationTimeout,
            format!("page.setContent timed out after {timeout_ms}ms"),
            true,
        )),
    }
}

/// Formats a `strict_violation` JSON payload from `locator_js` into an `EngineError`.
pub fn strict_violation_error(val: &Value) -> EngineError {
    let count = val["count"].as_u64().unwrap_or(2);
    let previews = val["previews"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    EngineError::coded(
        ErrorCode::StrictModeViolation,
        format!("strict mode violation: locator matched {count} elements ({previews})"),
        false,
    )
}

/// Parses a `resolve_strict_locator` JSON payload into [`ActionPointResult`], invoking
/// `fetch_backend_node_id` only when the status is `"ready"`.
pub async fn parse_strict_locator_action_value<F, Fut>(
    val: &Value,
    fetch_backend_node_id: F,
) -> Result<ActionPointResult, EngineError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<i64>>,
{
    match val["status"].as_str().unwrap_or("not_found") {
        "ready" => Ok(ActionPointResult::Ready {
            x: val["x"].as_f64().unwrap_or(0.0),
            y: val["y"].as_f64().unwrap_or(0.0),
            backend_node_id: fetch_backend_node_id().await,
        }),
        "strict_violation" => Err(strict_violation_error(val)),
        "not_visible" => Ok(ActionPointResult::NotVisible),
        "disabled" => Ok(ActionPointResult::Disabled),
        "obscured" => Ok(ActionPointResult::Obscured {
            blocker: val["blocker"].as_str().unwrap_or("unknown").to_string(),
        }),
        _ => Ok(ActionPointResult::NotFound),
    }
}

/// Shared JS-disabled polling loop for `resolve_strict_locator_for_action`.
pub async fn poll_strict_locator_js_disabled<FEval, FutEval>(
    chain: &LocatorChain,
    mode: LocatorMode,
    timeout_ms: u64,
    position: Option<(f64, f64)>,
    is_nav_interrupted: fn(&EngineError) -> bool,
    mut eval_internal: FEval,
) -> Result<Option<Value>, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
{
    let script = build_resolve_strict_locator_sync_js(chain, mode, position);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_val = json!({ "status": "not_found" });
    loop {
        match eval_internal(script.clone()).await {
            Ok(v) => {
                let st = v["status"].as_str().unwrap_or("not_found");
                if st == "ready" || st == "strict_violation" || timeout_ms == 0 {
                    return Ok(Some(v));
                }
                last_val = v;
            }
            Err(err) if is_nav_interrupted(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(None);
                }
            }
            Err(err) => return Err(err),
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Some(last_val));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Shared fallback when a `query_locator` evaluation is interrupted by a navigation at deadline.
pub fn locator_query_nav_interrupted(
    query: &LocatorQueryKind,
    err: EngineError,
) -> Result<Value, EngineError> {
    match query {
        LocatorQueryKind::Count => Ok(json!(0)),
        LocatorQueryKind::IsVisible
        | LocatorQueryKind::IsEnabled
        | LocatorQueryKind::IsChecked => Ok(Value::Bool(false)),
        _ => Err(EngineError::coded(
            ErrorCode::ElementNotFound,
            format!("locator query interrupted across navigation: {err}"),
            true,
        )),
    }
}

/// Shared post-processing of `build_query_locator_js` JSON responses.
pub fn parse_locator_query_value(
    query: &LocatorQueryKind,
    val: Value,
) -> Result<Value, EngineError> {
    if matches!(
        query,
        LocatorQueryKind::PageUrl
            | LocatorQueryKind::PageTitle
            | LocatorQueryKind::PageContent
            | LocatorQueryKind::Count
    ) {
        return Ok(val);
    }
    if val["strict_violation"].as_bool().unwrap_or(false) {
        return Err(strict_violation_error(&val));
    }
    if val["not_found"].as_bool().unwrap_or(false) {
        return Err(EngineError::coded(
            ErrorCode::ElementNotFound,
            "locator matched 0 elements".to_string(),
            true,
        ));
    }
    Ok(val["value"].clone())
}

/// Shared JS-disabled polling loop for `query_locator`.
pub async fn poll_query_locator_js_disabled<FEval, FutEval>(
    chain: Option<&LocatorChain>,
    query: &LocatorQueryKind,
    timeout_ms: u64,
    is_nav_interrupted: fn(&EngineError) -> bool,
    mut eval_script: FEval,
) -> Result<Value, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
{
    let script = build_query_locator_js(chain, query, 0);
    let immediate_only = matches!(
        query,
        LocatorQueryKind::PageUrl
            | LocatorQueryKind::PageTitle
            | LocatorQueryKind::PageContent
            | LocatorQueryKind::Count
            | LocatorQueryKind::EvaluateAll { .. }
    );
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_val = json!({ "not_found": true });
    loop {
        match eval_script(script.clone()).await {
            Ok(v) => {
                if immediate_only
                    || v["ok"].as_bool().unwrap_or(false)
                    || v["strict_violation"].as_bool().unwrap_or(false)
                    || timeout_ms == 0
                {
                    return Ok(v);
                }
                last_val = v;
            }
            Err(err) if is_nav_interrupted(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(last_val);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Parses an assertion JSON object from `locator_js` into [`AssertionOutcome`].
pub fn parse_assertion_outcome(val: &Value) -> AssertionOutcome {
    AssertionOutcome {
        passed: val["passed"].as_bool().unwrap_or(false),
        strict_violation: val["strict_violation"].as_bool().unwrap_or(false),
        message: val["message"]
            .as_str()
            .unwrap_or("assertion failed")
            .to_string(),
        expected: val["expected"].as_str().map(ToString::to_string),
        actual: val["actual"].as_str().map(ToString::to_string),
    }
}

/// Shared JS-disabled polling loop for `eval_locator_assertion`.
pub async fn poll_locator_assertion_js_disabled<FEval, FutEval>(
    chain: &LocatorChain,
    assertion: &LocatorAssertionKind,
    negate: bool,
    timeout_ms: u64,
    is_nav_interrupted: fn(&EngineError) -> bool,
    mut eval_internal: FEval,
) -> Result<AssertionOutcome, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
{
    let script = build_assert_locator_js(chain, assertion, negate, 0);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_val = json!({ "passed": false, "message": "assertion failed" });
    loop {
        match eval_internal(script.clone()).await {
            Ok(v) => {
                if v["passed"].as_bool().unwrap_or(false)
                    || v["fatal"].as_bool().unwrap_or(false)
                    || timeout_ms == 0
                {
                    return Ok(parse_assertion_outcome(&v));
                }
                last_val = v;
            }
            Err(err) if is_nav_interrupted(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(AssertionOutcome {
                        passed: false,
                        strict_violation: false,
                        message: format!("locator assertion timed out across navigation: {err}"),
                        expected: None,
                        actual: None,
                    });
                }
            }
            Err(err) => return Err(err),
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(parse_assertion_outcome(&last_val));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Shared `eval_page_assertion` polling loop for both Chromium and WebKit.
///
/// `check_blank_loading(rs_is_loading)` returns `Ok(true)` if an empty/`about:blank` page is still
/// loading its initial document (WebKit consults `WKWebView.isLoading`; Chromium uses `rs_is_loading`).
/// `fallback_actual()` optionally fetches the current URL/title if every eval errored before deadline.
pub async fn eval_page_assertion_loop<FEval, FutEval, FBlank, FutBlank, FFallback, FutFallback>(
    assertion: &PageAssertionKind,
    negate: bool,
    timeout_ms: u64,
    mut eval_once: FEval,
    mut check_blank_loading: FBlank,
    mut fallback_actual: FFallback,
) -> Result<AssertionOutcome, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
    FBlank: FnMut(bool) -> FutBlank,
    FutBlank: Future<Output = Result<bool, EngineError>>,
    FFallback: FnMut() -> FutFallback,
    FutFallback: Future<Output = Option<String>>,
{
    let script = build_assert_page_once_js(assertion, negate);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_outcome: Option<AssertionOutcome> = None;
    let mut last_actual: Option<String> = None;
    let is_title_assert = matches!(assertion, PageAssertionKind::ToHaveTitle { .. });

    loop {
        match eval_once(script.clone()).await {
            Ok(val) => {
                let mut outcome = parse_assertion_outcome(&val);
                outcome.strict_violation = false;
                if let Some(ref act) = outcome.actual {
                    last_actual = Some(act.clone());
                }

                if negate {
                    let rs = val["rs"].as_str().unwrap_or("complete");
                    let url_now = val["url"].as_str().unwrap_or("");
                    let title_now = val["title"].as_str().unwrap_or("");
                    let has_body = val["hasBody"].as_bool().unwrap_or(true);
                    let has_title_el = val["hasTitleEl"].as_bool().unwrap_or(false);
                    let blank_loading = if url_now.is_empty() || url_now == "about:blank" {
                        check_blank_loading(rs == "loading").await?
                    } else {
                        false
                    };
                    let title_loading = is_title_assert
                        && rs == "loading"
                        && title_now.is_empty()
                        && !has_title_el
                        && !has_body;
                    if blank_loading || title_loading {
                        if tokio::time::Instant::now() < deadline {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                            continue;
                        }
                        return Ok(AssertionOutcome {
                            passed: false,
                            strict_violation: false,
                            message: "page still loading initial document before negated assertion settled"
                                .to_string(),
                            expected: outcome.expected,
                            actual: outcome.actual,
                        });
                    }
                }

                if outcome.passed || tokio::time::Instant::now() >= deadline {
                    return Ok(outcome);
                }
                last_outcome = Some(outcome);
            }
            Err(err) if matches!(err, EngineError::Disconnected(_)) => return Err(err),
            Err(err) => {
                if tokio::time::Instant::now() >= deadline {
                    if let Some(outcome) = last_outcome {
                        return Ok(outcome);
                    }
                    let actual = match last_actual {
                        Some(a) => Some(a),
                        None => fallback_actual().await,
                    };
                    return Ok(AssertionOutcome {
                        passed: false,
                        strict_violation: false,
                        message: format!("page assertion failed: {err}"),
                        expected: None,
                        actual,
                    });
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(last_outcome.unwrap_or_else(|| AssertionOutcome {
                passed: false,
                strict_violation: false,
                message: "page assertion timed out".to_string(),
                expected: None,
                actual: last_actual,
            }));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parses_png_and_webp_header_dimensions() {
        // Minimal 24-byte PNG signature + IHDR for 1280x800
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1280u32.to_be_bytes());
        png.extend_from_slice(&800u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&png), Some((1280, 800)));
        assert_eq!(parse_png_dimensions(b"not a png"), None);

        // VP8X WebP header for 1920x1080
        let mut vp8x = vec![0u8; 30];
        vp8x[0..4].copy_from_slice(b"RIFF");
        vp8x[8..12].copy_from_slice(b"WEBP");
        vp8x[12..16].copy_from_slice(b"VP8X");
        let w1 = 1920u32 - 1;
        let h1 = 1080u32 - 1;
        vp8x[24..27].copy_from_slice(&w1.to_le_bytes()[..3]);
        vp8x[27..30].copy_from_slice(&h1.to_le_bytes()[..3]);
        assert_eq!(parse_webp_dimensions(&vp8x), Some((1920, 1080)));

        // VP8L WebP header for 640x480
        let mut vp8l = vec![0u8; 30];
        vp8l[0..4].copy_from_slice(b"RIFF");
        vp8l[8..12].copy_from_slice(b"WEBP");
        vp8l[12..16].copy_from_slice(b"VP8L");
        vp8l[20] = 0x2f;
        let bits = (640u32 - 1) | ((480u32 - 1) << 14);
        vp8l[21..25].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(parse_webp_dimensions(&vp8l), Some((640, 480)));

        // VP8 (lossy) WebP header for 1280x720
        let mut vp8 = vec![0u8; 30];
        vp8[0..4].copy_from_slice(b"RIFF");
        vp8[8..12].copy_from_slice(b"WEBP");
        vp8[12..16].copy_from_slice(b"VP8 ");
        vp8[23] = 0x9d;
        vp8[24] = 0x01;
        vp8[25] = 0x2a;
        vp8[26..28].copy_from_slice(&1280u16.to_le_bytes());
        vp8[28..30].copy_from_slice(&720u16.to_le_bytes());
        assert_eq!(parse_webp_dimensions(&vp8), Some((1280, 720)));
    }

    #[test]
    fn cached_pattern_matcher_recompiles_only_on_change() {
        let cache = CachedPatternMatcher::new();
        let builds = AtomicUsize::new(0);
        let p1 = vec!["*://sentry.io/*".to_string(), "*/_next/*".to_string()];
        let p2 = vec!["*://posthog.com/*".to_string()];

        let a = cache.get_or_build(&p1, |p| {
            builds.fetch_add(1, Ordering::Relaxed);
            p.len()
        });
        let b = cache.get_or_build(&p1, |p| {
            builds.fetch_add(1, Ordering::Relaxed);
            p.len()
        });
        assert_eq!((a, b), (2, 2));
        assert_eq!(builds.load(Ordering::Relaxed), 1);

        let c = cache.get_or_build(&p2, |p| {
            builds.fetch_add(1, Ordering::Relaxed);
            p.len()
        });
        assert_eq!(c, 1);
        assert_eq!(builds.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn media_emulation_state_applies_and_resets() {
        let mut st = MediaEmulationState::default();
        assert!(!st.is_active());
        st.apply(Some("print"), Some("dark"), Some("reduce"), None, None);
        assert!(st.is_active());
        assert!(st.has_css_feature_overrides());
        assert_eq!(st.media.as_deref(), Some("print"));
        assert_eq!(st.color_scheme.as_deref(), Some("dark"));
        st.apply(Some("null"), None, Some("null"), None, None);
        assert_eq!(st.media, None);
        assert_eq!(st.color_scheme.as_deref(), Some("dark"));
        assert!(!st.has_css_feature_overrides());
    }

    #[test]
    fn glob_matcher_supports_wildcards_doublestar_classes_braces_and_validation() {
        let m = GlobMatcher::new("*://sentry.io/*").unwrap();
        assert!(m.is_match("https://sentry.io/api/123/envelope/"));
        assert!(!m.is_match("https://example.com/api"));

        let dstar = GlobMatcher::new("a/**/b").unwrap();
        assert!(dstar.is_match("a/b"));
        assert!(dstar.is_match("a/x/b"));
        assert!(dstar.is_match("a/x/y/b"));
        assert!(!dstar.is_match("ab"));
        assert!(!dstar.is_match("ax/b"));

        let lead = GlobMatcher::new("**/dashboard").unwrap();
        assert!(lead.is_match("dashboard"));
        assert!(lead.is_match("/dashboard"));
        assert!(lead.is_match("https://app.test/org/dashboard"));
        assert!(!lead.is_match("https://app.test/my-dashboard"));

        let trail = GlobMatcher::new("/api/**").unwrap();
        assert!(!trail.is_match("/api"));
        assert!(trail.is_match("/api/"));
        assert!(trail.is_match("/api/v1/users"));
        assert!(!trail.is_match("/apiv1"));

        let root_star = GlobMatcher::new("/**").unwrap();
        assert!(!root_star.is_match(""));
        assert!(root_star.is_match("/"));
        assert!(root_star.is_match("/anything/here"));

        let leading_rbracket = GlobMatcher::new("[]}]").unwrap();
        assert!(leading_rbracket.is_match("]"));
        assert!(leading_rbracket.is_match("}"));
        assert!(!leading_rbracket.is_match("a"));

        let braces = GlobMatcher::new("https://example.com/{login,auth/{ok,done}}?x=?").unwrap();
        assert!(braces.is_match("https://example.com/login?x=1"));
        assert!(braces.is_match("https://example.com/auth/ok?x=a"));
        assert!(braces.is_match("https://example.com/auth/done?x=9"));
        assert!(!braces.is_match("https://example.com/auth/fail?x=1"));
        assert!(!braces.is_match("https://example.com/login?x=12"));

        let cls = GlobMatcher::new("item-[0-9][!a-z]").unwrap();
        assert!(cls.is_match("item-4X"));
        assert!(!cls.is_match("item-4a"));
        assert!(!cls.is_match("item-aX"));

        let escaped = GlobMatcher::new(r"a\*b\?c").unwrap();
        assert!(escaped.is_match("a*b?c"));
        assert!(!escaped.is_match("axbyc"));

        // Invalid syntax & DoS/stack-overflow bounds return Err cleanly.
        assert!(GlobMatcher::new("[unclosed").is_err());
        assert!(GlobMatcher::new("[z-a]").is_err());
        assert!(GlobMatcher::new("{unclosed").is_err());
        assert!(GlobMatcher::new("extra}").is_err());
        assert!(GlobMatcher::new("trailing\\").is_err());
        assert!(GlobMatcher::new(&"{".repeat(5000)).is_err());
        assert!(GlobMatcher::new(&"{a}".repeat(5000)).is_err());
        assert!(GlobMatcher::new(&format!("{}{}", "{".repeat(20), "}".repeat(20))).is_err());
        assert!(GlobMatcher::new(&"{a,b}".repeat(10)).is_err());

        // Set matcher & lossy set matcher.
        let set = GlobSetMatcher::from_patterns(&["/a/*", "/b/**"]).unwrap();
        assert!(set.is_match("/a/1"));
        assert!(!set.is_match("/b"));
        assert!(set.is_match("/b/"));
        assert!(set.is_match("/b/c/d"));
        assert!(!set.is_match("/c/1"));

        let lossy = GlobSetMatcher::from_patterns_lossy(&["[bad", "**/ok"]);
        assert!(lossy.is_match("https://x.test/ok"));
        assert!(!lossy.is_match("https://x.test/no"));
    }
}
