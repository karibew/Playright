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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LocatorActionKind {
    Click {
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_one")]
        click_count: u8,
        #[serde(default)]
        force: bool,
    },
    Fill {
        value: String,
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
    },
    Check {
        #[serde(default)]
        force: bool,
    },
    Uncheck {
        #[serde(default)]
        force: bool,
    },
    Hover {
        #[serde(default)]
        force: bool,
    },
    Focus,
    ScrollIntoView,
    SetInputFiles {
        files: Vec<String>,
    },
    DragTo {
        target: LocatorChain,
        #[serde(default)]
        force: bool,
    },
}

fn default_one() -> u8 {
    1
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
    IsChecked,
    Count,
    BoundingBox,
    PageContent,
    PageUrl,
    PageTitle,
    Screenshot {
        #[serde(default)]
        full_page: bool,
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
    },
    ToHaveValue {
        expected: StringMatcher,
    },
    ToHaveAttribute {
        name: String,
        #[serde(default)]
        expected: Option<StringMatcher>,
    },
    ToHaveClass {
        expected: Vec<StringMatcher>,
        #[serde(default)]
        match_all: bool,
    },
    ToHaveCount {
        count: usize,
    },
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

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LeaseContextOpts {
    #[serde(default)]
    pub engine: Option<EngineKind>,
    #[serde(default)]
    pub viewport: Option<ViewportConfig>,
    #[serde(default)]
    pub color_scheme: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub timezone_id: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub as_profile: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginStorageEntrySpec {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginStorageSeedSpec {
    pub origin: String,
    #[serde(default)]
    pub local_storage: Vec<OriginStorageEntrySpec>,
}
