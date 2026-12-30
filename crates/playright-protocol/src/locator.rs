use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{EngineKind, MouseButton, ViewportConfig};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "match_kind", rename_all = "snake_case")]
pub enum StringMatcher {
    Exact { value: String },
    Substring { value: String },
    Regex { source: String, flags: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct LocatorChain {
    pub steps: Vec<LocatorStep>,
}

impl StringMatcher {
    fn describe(&self) -> String {
        match self {
            Self::Exact { value } | Self::Substring { value } => {
                serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
            }
            Self::Regex { source, flags } => format!("/{source}/{flags}"),
        }
    }

    /// Literal text carried by the matcher, if any (regexes carry none worth comparing).
    fn literal(&self) -> Option<&str> {
        match self {
            Self::Exact { value } | Self::Substring { value } => Some(value),
            Self::Regex { .. } => None,
        }
    }
}

impl LocatorChain {
    /// Human-readable form of the chain, in the SDK's own vocabulary
    /// (`getByRole("button", { name: "Save" }).first()`).
    pub fn describe(&self) -> String {
        let parts: Vec<String> = self
            .steps
            .iter()
            .map(|step| match step {
                LocatorStep::Css { selector } => {
                    format!("locator({})", serde_json::to_string(selector).unwrap_or_default())
                }
                LocatorStep::XPath { expression } => format!(
                    "locator({})",
                    serde_json::to_string(&format!("xpath={expression}")).unwrap_or_default()
                ),
                LocatorStep::Role { role, name, .. } => match name {
                    Some(n) => format!("getByRole(\"{role}\", {{ name: {} }})", n.describe()),
                    None => format!("getByRole(\"{role}\")"),
                },
                LocatorStep::Text { matcher, .. } => format!("getByText({})", matcher.describe()),
                LocatorStep::Label { matcher, .. } => format!("getByLabel({})", matcher.describe()),
                LocatorStep::Placeholder { matcher, .. } => {
                    format!("getByPlaceholder({})", matcher.describe())
                }
                LocatorStep::AltText { matcher, .. } => format!("getByAltText({})", matcher.describe()),
                LocatorStep::Title { matcher, .. } => format!("getByTitle({})", matcher.describe()),
                LocatorStep::TestId { matcher, .. } => format!("getByTestId({})", matcher.describe()),
                LocatorStep::Filter { has_text, has_not_text, has, has_not, visible } => {
                    let mut opts = Vec::new();
                    if let Some(m) = has_text {
                        opts.push(format!("hasText: {}", m.describe()));
                    }
                    if let Some(m) = has_not_text {
                        opts.push(format!("hasNotText: {}", m.describe()));
                    }
                    if let Some(c) = has {
                        opts.push(format!("has: {}", c.describe()));
                    }
                    if let Some(c) = has_not {
                        opts.push(format!("hasNot: {}", c.describe()));
                    }
                    if let Some(v) = visible {
                        opts.push(format!("visible: {v}"));
                    }
                    format!("filter({{ {} }})", opts.join(", "))
                }
                LocatorStep::And { other } => format!("and({})", other.describe()),
                LocatorStep::Or { other } => format!("or({})", other.describe()),
                LocatorStep::Nth { index: 0 } => "first()".to_string(),
                LocatorStep::Nth { index: -1 } => "last()".to_string(),
                LocatorStep::Nth { index } => format!("nth({index})"),
                LocatorStep::EnterFrame => "contentFrame()".to_string(),
            })
            .collect();
        if parts.is_empty() {
            "locator()".to_string()
        } else {
            parts.join(".")
        }
    }

    /// The words a person would recognise the target by (names, texts, ids), for suggesting
    /// near matches when the locator finds nothing.
    pub fn search_phrase(&self) -> String {
        let mut words: Vec<String> = Vec::new();
        for step in &self.steps {
            match step {
                LocatorStep::Role { role, name, .. } => {
                    if let Some(text) = name.as_ref().and_then(StringMatcher::literal) {
                        words.push(text.to_string());
                    }
                    words.push(role.clone());
                }
                LocatorStep::Text { matcher, .. }
                | LocatorStep::Label { matcher, .. }
                | LocatorStep::Placeholder { matcher, .. }
                | LocatorStep::AltText { matcher, .. }
                | LocatorStep::Title { matcher, .. }
                | LocatorStep::TestId { matcher, .. } => {
                    if let Some(text) = matcher.literal() {
                        words.push(text.to_string());
                    }
                }
                LocatorStep::Filter { has_text: Some(m), .. } => {
                    if let Some(text) = m.literal() {
                        words.push(text.to_string());
                    }
                }
                LocatorStep::Css { selector } => words.push(selector.clone()),
                _ => {}
            }
        }
        words.join(" ")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocatorStep {
    Css {
        selector: String,
    },
    XPath {
        expression: String,
    },
    Role {
        role: String,
        #[serde(default)]
        name: Option<StringMatcher>,
        #[serde(default)]
        exact: bool,
        #[serde(default)]
        checked: Option<bool>,
        #[serde(default)]
        disabled: Option<bool>,
        #[serde(default)]
        level: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pressed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expanded: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected: Option<bool>,
        /// Also match elements outside the accessibility tree (`display: none`, `aria-hidden`…).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_hidden: bool,
    },
    Text {
        matcher: StringMatcher,
        #[serde(default)]
        exact: bool,
    },
    Label {
        matcher: StringMatcher,
        #[serde(default)]
        exact: bool,
    },
    Placeholder {
        matcher: StringMatcher,
        #[serde(default)]
        exact: bool,
    },
    AltText {
        matcher: StringMatcher,
        #[serde(default)]
        exact: bool,
    },
    Title {
        matcher: StringMatcher,
        #[serde(default)]
        exact: bool,
    },
    TestId {
        matcher: StringMatcher,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attribute: Option<String>,
    },
    Filter {
        #[serde(default)]
        has_text: Option<StringMatcher>,
        #[serde(default)]
        has_not_text: Option<StringMatcher>,
        #[serde(default)]
        has: Option<Box<LocatorChain>>,
        #[serde(default)]
        has_not: Option<Box<LocatorChain>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visible: Option<bool>,
    },
    And {
        other: Box<LocatorChain>,
    },
    Or {
        other: Box<LocatorChain>,
    },
    Nth {
        index: i32,
    },
    EnterFrame,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ActionPosition {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LocatorActionKind {
    Click {
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_one")]
        click_count: u8,
        #[serde(default)]
        delay_ms: u64,
        #[serde(default)]
        force: bool,
        /// Keys held during the click (`Alt`, `Control`, `ControlOrMeta`, `Meta`, `Shift`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
        #[serde(default)]
        trial: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<ActionPosition>,
    },
    Fill {
        value: String,
        #[serde(default)]
        force: bool,
    },
    Clear,
    Press {
        key: String,
    },
    PressSequentially {
        text: String,
        #[serde(default)]
        delay_ms: u64,
    },
    SelectOption {
        #[serde(default)]
        values: Vec<String>,
        #[serde(default)]
        specs: Vec<SelectOptionSpec>,
        #[serde(default)]
        force: bool,
    },
    Check {
        #[serde(default)]
        force: bool,
        #[serde(default)]
        trial: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<ActionPosition>,
    },
    Uncheck {
        #[serde(default)]
        force: bool,
        #[serde(default)]
        trial: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<ActionPosition>,
    },
    Hover {
        #[serde(default)]
        force: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
        #[serde(default)]
        trial: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<ActionPosition>,
    },
    Focus,
    Blur,
    Tap {
        #[serde(default)]
        force: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
        #[serde(default)]
        trial: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<ActionPosition>,
    },
    SelectText {
        #[serde(default)]
        force: bool,
    },
    Highlight,
    ScrollIntoView,
    SetInputFiles {
        files: Vec<String>,
    },
    DragTo {
        target: LocatorChain,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        trial: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_position: Option<ActionPosition>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_position: Option<ActionPosition>,
    },
}

fn default_one() -> u8 {
    1
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotImageType {
    #[default]
    Png,
    Jpeg,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ScreenshotClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotAnimations {
    #[default]
    Allow,
    Disabled,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotCaret {
    #[default]
    Hide,
    Initial,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScreenshotScale {
    #[default]
    Device,
    Css,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "query", rename_all = "snake_case")]
pub enum LocatorQueryKind {
    TextContent,
    InnerText,
    InputValue,
    GetAttribute {
        name: String,
    },
    IsVisible,
    IsEnabled,
    IsEditable,
    IsChecked,
    Count,
    BoundingBox,
    PageContent,
    PageUrl,
    PageTitle,
    Screenshot {
        #[serde(default)]
        full_page: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip: Option<ScreenshotClip>,
        #[serde(default, rename = "type")]
        image_type: ScreenshotImageType,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quality: Option<u8>,
        #[serde(default)]
        omit_background: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mask: Vec<LocatorChain>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mask_color: Option<String>,
        #[serde(default)]
        animations: ScreenshotAnimations,
        #[serde(default)]
        caret: ScreenshotCaret,
        #[serde(default)]
        scale: ScreenshotScale,
        /// Optional stylesheet text injected for the duration of the screenshot (capped <= 1 MiB).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        style: Option<String>,
        /// Internal tracing hint: only the JPEG bytes are needed for a viewport frame.
        #[serde(default)]
        trace_frame: bool,
    },
    /// The single match's aria tree as YAML, as Playwright's `locator.ariaSnapshot()` prints it.
    AriaSnapshot,
    /// Runs `expression` (a JS function source) as `fn(element, arg)` on the single match.
    Evaluate {
        expression: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arg: Option<serde_json::Value>,
    },
    /// Runs `expression` as `fn(elements[], arg)` on every match, without waiting.
    EvaluateAll {
        expression: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arg: Option<serde_json::Value>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "assert", rename_all = "snake_case")]
pub enum LocatorAssertionKind {
    ToBeVisible,
    ToBeHidden,
    ToBeEnabled,
    ToBeDisabled,
    ToBeChecked {
        checked: bool,
    },
    ToBeFocused,
    ToHaveText {
        expected: Vec<StringMatcher>,
        #[serde(default)]
        use_inner_text: bool,
        #[serde(default)]
        ignore_case: bool,
        #[serde(default)]
        match_all: bool,
    },
    ToContainText {
        expected: Vec<StringMatcher>,
        #[serde(default)]
        ignore_case: bool,
        #[serde(default)]
        match_all: bool,
        #[serde(default)]
        use_inner_text: bool,
    },
    ToHaveValue {
        expected: StringMatcher,
    },
    ToHaveAttribute {
        name: String,
        #[serde(default)]
        expected: Option<StringMatcher>,
        #[serde(default)]
        ignore_case: bool,
    },
    ToHaveClass {
        expected: Vec<StringMatcher>,
        #[serde(default)]
        match_all: bool,
    },
    ToHaveCount {
        count: usize,
    },
    /// Playwright's `toMatchAriaSnapshot`: `template` is the parsed YAML template (the shape of
    /// Playwright's `AriaTemplateNode`), `expected` its source, for the failure message.
    ToMatchAriaSnapshot {
        template: serde_json::Value,
        #[serde(default)]
        expected: String,
    },
    /// `<input>` / `<textarea>` without a value, or any other element without text content.
    ToBeEmpty,
    /// `attached: false` is Playwright's `toBeAttached({ attached: false })` (a detached match).
    ToBeAttached {
        #[serde(default = "default_true")]
        attached: bool,
    },
    /// `editable: false` asserts read-only (disabled or `readonly`).
    ToBeEditable {
        #[serde(default = "default_true")]
        editable: bool,
    },
    ToHaveId {
        expected: StringMatcher,
    },
    /// Selected option values of a `<select multiple>`, in order.
    ToHaveValues {
        expected: Vec<StringMatcher>,
    },
    ToHaveAccessibleName {
        expected: StringMatcher,
        #[serde(default)]
        ignore_case: bool,
    },
    ToHaveAccessibleDescription {
        expected: StringMatcher,
        #[serde(default)]
        ignore_case: bool,
    },
    ToHaveAccessibleErrorMessage {
        expected: StringMatcher,
        #[serde(default)]
        ignore_case: bool,
    },
    ToHaveRole {
        role: String,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SelectOptionSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "assert", rename_all = "snake_case")]
pub enum PageAssertionKind {
    ToHaveUrl { expected: StringMatcher },
    ToHaveTitle { expected: StringMatcher },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GeolocationSpec {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpCredentialsSpec {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// `"unauthorized"` (default) or `"always"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<String>,
}

impl std::fmt::Debug for HttpCredentialsSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpCredentialsSpec")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("origin", &self.origin)
            .field("send", &self.send)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxySpec {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl std::fmt::Debug for ProxySpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySpec")
            .field("server", &self.server)
            .field("bypass", &self.bypass)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

fn validate_proxy_host(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if host.starts_with('[') && host.ends_with(']') {
        let inner = &host[1..host.len() - 1];
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn validate_proxy_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn split_host_and_optional_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if authority.is_empty() {
        return None;
    }
    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = &authority[..=close];
        let rest = &authority[close + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port = rest.strip_prefix(':')?;
        return Some((host, Some(port)));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return None;
        }
        return Some((host, Some(port)));
    }
    Some((authority, None))
}

/// Validates per-context `proxy` settings (`server`, `bypass`, `username`, `password`).
pub fn validate_proxy_spec(proxy: &ProxySpec) -> Result<(), String> {
    let server = &proxy.server;
    if server.is_empty() || server.len() > 2048 {
        return Err("proxy.server: must be a non-empty string up to 2048 bytes".to_string());
    }
    if server
        .chars()
        .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(
            "proxy.server: must not contain whitespace, CR, LF, NUL, or control characters"
                .to_string(),
        );
    }
    if let Some((scheme, rest)) = server.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        if !matches!(scheme_lower.as_str(), "http" | "https" | "socks5") {
            return Err(format!(
                "proxy.server: unsupported scheme \"{scheme}\" (expected http://, https://, socks5://, or host:port)"
            ));
        }
        if rest.contains('/')
            || rest.contains('?')
            || rest.contains('#')
            || rest.contains('@')
            || rest.contains(';')
            || rest.contains(',')
        {
            return Err(
                "proxy.server: must be scheme://host[:port] without path, query, userinfo, or rule delimiters"
                    .to_string(),
            );
        }
        let Some((host, port_opt)) = split_host_and_optional_port(rest) else {
            return Err("proxy.server: invalid host/port syntax".to_string());
        };
        if !validate_proxy_host(host) {
            return Err("proxy.server: invalid host".to_string());
        }
        if let Some(port) = port_opt {
            if !validate_proxy_port(port) {
                return Err("proxy.server: invalid port".to_string());
            }
        }
    } else {
        if server.contains('/')
            || server.contains('?')
            || server.contains('#')
            || server.contains('@')
            || server.contains(';')
            || server.contains(',')
        {
            return Err(
                "proxy.server: expected http://, https://, socks5://, or host:port".to_string(),
            );
        }
        let Some((host, Some(port))) = split_host_and_optional_port(server) else {
            return Err(
                "proxy.server: expected http://, https://, socks5://, or host:port".to_string(),
            );
        };
        if !validate_proxy_host(host) || !validate_proxy_port(port) {
            return Err("proxy.server: invalid host:port".to_string());
        }
    }

    if let Some(ref bypass) = proxy.bypass {
        if bypass.len() > 4096 {
            return Err("proxy.bypass: exceeds maximum length of 4096 bytes".to_string());
        }
        if bypass.chars().any(char::is_control) {
            return Err(
                "proxy.bypass: must not contain CR, LF, NUL, or control characters".to_string(),
            );
        }
    }
    if let Some(ref user) = proxy.username {
        if user.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err("proxy.username: must not contain CR, LF, or NUL characters".to_string());
        }
    }
    if let Some(ref pass) = proxy.password {
        if pass.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err("proxy.password: must not contain CR, LF, or NUL characters".to_string());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VideoSizeSpec {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecordVideoSpec {
    pub dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<VideoSizeSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceWorkersPolicy {
    #[default]
    Allow,
    Block,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseContextOpts {
    #[serde(default)]
    pub engine: Option<EngineKind>,
    #[serde(default)]
    pub viewport: Option<ViewportConfig>,
    #[serde(default)]
    pub color_scheme: Option<String>,
    #[serde(default)]
    pub reduced_motion: Option<String>,
    #[serde(default)]
    pub forced_colors: Option<String>,
    #[serde(default)]
    pub contrast: Option<String>,
    #[serde(default)]
    pub device_scale_factor: Option<f64>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub timezone_id: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub as_profile: Option<String>,
    #[serde(default)]
    pub ignore_https_errors: bool,
    #[serde(default)]
    pub offline: bool,
    #[serde(default)]
    pub geolocation: Option<GeolocationSpec>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub is_mobile: bool,
    #[serde(default)]
    pub has_touch: bool,
    #[serde(default)]
    pub http_credentials: Option<HttpCredentialsSpec>,
    #[serde(default = "default_true")]
    pub javascript_enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    #[serde(default = "default_true")]
    pub accept_downloads: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_video: Option<RecordVideoSpec>,
    #[serde(default)]
    pub bypass_csp: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_workers: Option<String>,
    #[serde(default)]
    pub use_default_context: bool,
    #[serde(default)]
    pub no_viewport: bool,
}

impl Default for LeaseContextOpts {
    fn default() -> Self {
        Self {
            engine: None,
            viewport: None,
            color_scheme: None,
            reduced_motion: None,
            forced_colors: None,
            contrast: None,
            device_scale_factor: None,
            locale: None,
            timezone_id: None,
            extra_headers: BTreeMap::new(),
            as_profile: None,
            ignore_https_errors: false,
            offline: false,
            geolocation: None,
            user_agent: None,
            is_mobile: false,
            has_touch: false,
            http_credentials: None,
            javascript_enabled: true,
            permissions: Vec::new(),
            accept_downloads: true,
            proxy: None,
            record_video: None,
            bypass_csp: false,
            service_workers: None,
            use_default_context: false,
            no_viewport: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterceptedRequestPayload {
    pub intercept_id: String,
    pub url: String,
    pub method: String,
    pub resource_type: String,
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub post_data: Option<String>,
    /// Origin of the frame that issued the request, when it is not the main frame (WebKit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_origin: Option<String>,
    /// Network request ID (CDP `networkId`) linking `route.request()` with `page.on('request')`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Frame ID that issued the intercepted request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    /// URL of the frame that issued the intercepted request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterceptedDialogPayload {
    pub dialog_id: String,
    pub dialog_type: String,
    pub message: String,
    #[serde(default)]
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterceptedFileChooserPayload {
    pub chooser_id: String,
    pub is_multiple: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_node_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChooserPayloadFile {
    pub name: String,
    pub mime_type: String,
    pub base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerTargetInfo {
    pub worker_id: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExposedBindingCallPayload {
    pub call_id: String,
    pub name: String,
    #[serde(default)]
    pub args: Vec<serde_json::Value>,
    #[serde(default)]
    pub is_main_frame: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieInputSpec {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(default)]
    pub http_only: Option<bool>,
    #[serde(default)]
    pub secure: Option<bool>,
    #[serde(default)]
    pub same_site: Option<String>,
}

/// Identifies a specific cookie to delete without wiping untouched cookies in the context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CookieDeleteSpec {
    pub name: String,
    pub domain: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "resolution", rename_all = "snake_case")]
pub enum RouteResolution {
    Fulfill {
        status: u16,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body_base64: Option<String>,
    },
    Abort {
        #[serde(default)]
        error_reason: Option<String>,
    },
    Continue {
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        headers: Option<BTreeMap<String, String>>,
        #[serde(default)]
        post_data_base64: Option<String>,
    },
}

fn deserialize_some_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginStorageEntrySpec {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedDbIndexSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path_array: Option<Vec<String>>,
    #[serde(default)]
    pub multi_entry: bool,
    #[serde(default)]
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedDbRecordSpec {
    #[serde(
        default,
        deserialize_with = "deserialize_some_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub key: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "deserialize_some_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub key_encoded: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "deserialize_some_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "deserialize_some_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub value_encoded: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedDbStoreSpec {
    pub name: String,
    #[serde(default)]
    pub auto_increment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path_array: Option<Vec<String>>,
    #[serde(default)]
    pub records: Vec<IndexedDbRecordSpec>,
    #[serde(default)]
    pub indexes: Vec<IndexedDbIndexSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedDbDatabaseSpec {
    pub name: String,
    pub version: u64,
    #[serde(default)]
    pub stores: Vec<IndexedDbStoreSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginStorageSeedSpec {
    pub origin: String,
    #[serde(default)]
    pub local_storage: Vec<OriginStorageEntrySpec>,
    #[serde(default, rename = "indexedDB", skip_serializing_if = "Vec::is_empty")]
    pub indexed_db: Vec<IndexedDbDatabaseSpec>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_have_role_serde_roundtrip() {
        let a = LocatorAssertionKind::ToHaveRole { role: "button".into() };
        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(json, serde_json::json!({ "assert": "to_have_role", "role": "button" }));
        let back: LocatorAssertionKind = serde_json::from_value(json).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn to_have_accessible_error_message_serde_roundtrip() {
        let a = LocatorAssertionKind::ToHaveAccessibleErrorMessage {
            expected: StringMatcher::Exact { value: "Invalid email".into() },
            ignore_case: true,
        };
        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "assert": "to_have_accessible_error_message",
                "expected": { "match_kind": "exact", "value": "Invalid email" },
                "ignore_case": true
            })
        );
        let back: LocatorAssertionKind = serde_json::from_value(json).unwrap();
        assert_eq!(back, a);

        // `ignore_case` defaults to false when omitted.
        let minimal = serde_json::json!({
            "assert": "to_have_accessible_error_message",
            "expected": { "match_kind": "regex", "source": "err", "flags": "i" }
        });
        let parsed: LocatorAssertionKind = serde_json::from_value(minimal).unwrap();
        assert_eq!(
            parsed,
            LocatorAssertionKind::ToHaveAccessibleErrorMessage {
                expected: StringMatcher::Regex { source: "err".into(), flags: "i".into() },
                ignore_case: false,
            }
        );
    }

    #[test]
    fn origin_storage_seed_indexeddb_serde_roundtrip() {
        let raw = serde_json::json!({
            "origin": "https://app.example.com",
            "localStorage": [{ "name": "theme", "value": "dark" }],
            "indexedDB": [{
                "name": "firebaseLocalStorageDb",
                "version": 1,
                "stores": [{
                    "name": "firebaseLocalStorage",
                    "autoIncrement": false,
                    "keyPath": "fbase_key",
                    "records": [
                        { "value": { "fbase_key": "user", "token": "abc" } },
                        { "key": "null-entry", "value": null }
                    ],
                    "indexes": [{
                        "name": "by_email",
                        "keyPathArray": ["tenant", "email"],
                        "multiEntry": false,
                        "unique": true
                    }]
                }]
            }]
        });
        let spec: OriginStorageSeedSpec = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(spec.indexed_db.len(), 1);
        assert_eq!(spec.indexed_db[0].stores[0].records[1].value, Some(serde_json::Value::Null));
        let back = serde_json::to_value(&spec).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn exposed_binding_call_payload_serde_roundtrip() {
        let payload = ExposedBindingCallPayload {
            call_id: "cdp-bind-1".into(),
            name: "add".into(),
            args: vec![serde_json::json!(2), serde_json::json!(3)],
            is_main_frame: true,
            frame_url: Some("https://example.com/".into()),
            frame_name: None,
        };
        let json = serde_json::to_value(&payload).unwrap();
        let back: ExposedBindingCallPayload = serde_json::from_value(json).unwrap();
        assert_eq!(back, payload);
    }

    #[test]
    fn service_workers_policy_and_lease_context_opts_serde_roundtrip() {
        assert_eq!(ServiceWorkersPolicy::default(), ServiceWorkersPolicy::Allow);
        assert_eq!(
            serde_json::to_value(ServiceWorkersPolicy::Allow).unwrap(),
            serde_json::json!("allow")
        );
        assert_eq!(
            serde_json::to_value(ServiceWorkersPolicy::Block).unwrap(),
            serde_json::json!("block")
        );
        assert_eq!(
            serde_json::from_value::<ServiceWorkersPolicy>(serde_json::json!("block")).unwrap(),
            ServiceWorkersPolicy::Block
        );

        let minimal: LeaseContextOpts = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!minimal.bypass_csp);
        assert_eq!(minimal.service_workers, None);
        assert!(!minimal.use_default_context);
        assert!(!minimal.no_viewport);
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert!(minimal_json.get("service_workers").is_none());

        let opts = LeaseContextOpts {
            bypass_csp: true,
            service_workers: Some("block".to_string()),
            use_default_context: true,
            no_viewport: true,
            ..Default::default()
        };
        let json = serde_json::to_value(&opts).unwrap();
        assert_eq!(json["bypass_csp"], serde_json::json!(true));
        assert_eq!(json["service_workers"], serde_json::json!("block"));
        assert_eq!(json["use_default_context"], serde_json::json!(true));
        assert_eq!(json["no_viewport"], serde_json::json!(true));
        let back: LeaseContextOpts = serde_json::from_value(json).unwrap();
        assert!(back.bypass_csp);
        assert_eq!(back.service_workers.as_deref(), Some("block"));
        assert!(back.use_default_context);
        assert!(back.no_viewport);
    }
}
