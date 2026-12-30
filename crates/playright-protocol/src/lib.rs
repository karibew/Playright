pub mod batch;
pub mod framing;
pub mod locator;

use serde::{Deserialize, Serialize};

pub use batch::{parse_batch_step, BatchStep};
pub use locator::{
    validate_proxy_spec, CookieDeleteSpec, CookieInputSpec, ExposedBindingCallPayload,
    FileChooserPayloadFile, GeolocationSpec, HttpCredentialsSpec, IndexedDbDatabaseSpec,
    IndexedDbIndexSpec, IndexedDbRecordSpec, IndexedDbStoreSpec, InterceptedDialogPayload,
    InterceptedFileChooserPayload, InterceptedRequestPayload, LeaseContextOpts, LocatorActionKind,
    LocatorAssertionKind, LocatorChain, LocatorQueryKind, LocatorStep, OriginStorageEntrySpec,
    OriginStorageSeedSpec, PageAssertionKind, ProxySpec, RecordVideoSpec, RouteResolution,
    ScreenshotAnimations, ScreenshotCaret, ScreenshotClip, ScreenshotImageType, ScreenshotScale,
    SelectOptionSpec, ServiceWorkersPolicy, StringMatcher, VideoSizeSpec, WorkerTargetInfo,
};

pub const PROTOCOL_VERSION: u16 = 1;

/// Maximum UTF-8 byte size allowed for screenshot custom CSS (`style` / `stylePath`): 1 MiB.
pub const MAX_SCREENSHOT_STYLE_BYTES: usize = 1024 * 1024;

/// Rejects CR, LF, and NUL in an HTTP `Referer` header value to prevent header injection.
pub fn validate_referer_header(referer: &str) -> Result<(), &'static str> {
    if referer.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err("invalid referer header: must not contain CR, LF, or NUL characters");
    }
    Ok(())
}

/// Validates HTTP extra header names and values against CRLF/NUL/control injection.
pub fn validate_extra_headers(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    for (k, v) in headers {
        if k.is_empty() || k.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b':') {
            return Err(
                "invalid extra HTTP header name: must be non-empty and must not contain CR, LF, NUL, whitespace, colons, or control characters"
                    .to_string(),
            );
        }
        if v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(format!(
                "invalid extra HTTP header value for '{k}': must not contain CR, LF, or NUL characters"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    #[default]
    Chromium,
    WebKit,
    #[serde(rename = "ios-safari", alias = "ios")]
    IosSafari,
}

impl std::fmt::Display for EngineKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Chromium => write!(f, "chromium"),
            Self::WebKit => write!(f, "webkit"),
            Self::IosSafari => write!(f, "ios-safari"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TabLifecycleState {
    Prewarmed,
    Hot,
    Frozen,
    Cold,
}

impl std::fmt::Display for TabLifecycleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prewarmed => write!(f, "PREWARMED"),
            Self::Hot => write!(f, "HOT"),
            Self::Frozen => write!(f, "FROZEN"),
            Self::Cold => write!(f, "COLD"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    #[default]
    Down,
    Up,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryDirection {
    Back,
    Forward,
    Reload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewportConfig {
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_scale_factor")]
    pub device_scale_factor: f64,
}

fn default_scale_factor() -> f64 {
    1.0
}

impl Default for ViewportConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            device_scale_factor: 1.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub protocol_version: u16,
    pub request_id: u64,
    pub session_id: String,
    #[serde(default)]
    pub client_pid: Option<u32>,
    pub command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponseStatus {
    Ok,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub protocol_version: u16,
    pub request_id: u64,
    pub session_id: String,
    pub status: ResponseStatus,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<ResponsePayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_delta: Option<TelemetryDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
    /// Total console/network events recorded for the session (set by `console` / `network`),
    /// so an empty filtered list can be told apart from an empty stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_total_recorded: Option<usize>,
    /// URL of the session's main frame after its latest navigation (a new document, or a
    /// history / fragment change), with that navigation's sequence number: a client keeps
    /// `page.url()` current without asking, as Playwright does from its navigation events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<PageUrlStamp>,
    /// URLs/routes visited by a leased test context before release (populated on
    /// `ReleaseTestContext` so `worker.ts` does not need a second polling socket for `--impacted`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visited_routes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageUrlStamp {
    pub url: String,
    /// Grows with every navigation of the main frame; a client ignores a stamp it has seen.
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidRequest,
    ProtocolVersionMismatch,
    SessionNotFound,
    SessionBusy,
    EngineUnavailable,
    EngineDisconnected,
    NavigationFailed,
    NavigationTimeout,
    SettleTimeout,
    ElementNotFound,
    ElementNotVisible,
    ElementDisabled,
    ElementObscured,
    ElementNotStable,
    StaleRef,
    StrictModeViolation,
    AssertionFailed,
    VisualDiffFailed,
    ProfileNotFound,
    HibernationRestoreFailed,
    ScriptEvaluationError,
    BatchStepFailed,
    UnsupportedByEngine,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_step_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near_matches: Option<Vec<ElementRefSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "args", rename_all = "snake_case")]
pub enum Command {
    Ping,
    Status,
    Shutdown,
    Open(OpenOpts),
    Snap(SnapOpts),
    Click(ClickOpts),
    Fill(FillOpts),
    Type(TypeOpts),
    Press(PressOpts),
    Select(SelectOpts),
    Check(CheckOpts),
    Hover(HoverOpts),
    Scroll(ScrollOpts),
    Upload(UploadOpts),
    Wait(WaitOpts),
    Eval(EvalOpts),
    NavigateHistory {
        direction: HistoryDirection,
        snap: bool,
        strict_settle: bool,
        timeout_ms: Option<u64>,
        /// As in [`OpenOpts::wait_until`]: `"load"` / `"domcontentloaded"` / `"commit"` skip the
        /// smart settle. Absent: smart settle.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_until: Option<String>,
    },
    BatchDo {
        steps: Vec<BatchStep>,
        snap: bool,
        strict_settle: bool,
        timeout_ms: Option<u64>,
    },
    AuthSave {
        name: String,
    },
    AuthUse {
        name: String,
    },
    AuthList,
    AuthRemove {
        name: String,
    },
    GetConsole {
        errors_only: bool,
        clear: bool,
        limit: usize,
    },
    GetNetwork {
        errors_only: bool,
        clear: bool,
        limit: usize,
        /// Return only events recorded strictly after this sequence number (0 = all).
        #[serde(default)]
        since_seq: u64,
        /// Include `RequestStarted` events (for SDK `page.on('request')` / `waitForRequest`).
        #[serde(default)]
        include_started: bool,
    },
    /// Download lifecycle events (`TelemetryEventKind::Download`) of this session recorded after
    /// `since_seq`; they are not removed.
    GetDownloads {
        #[serde(default)]
        since_seq: u64,
    },
    /// Cancel an in-progress download by its `download_id`.
    CancelDownload {
        download_id: String,
    },
    ListSessions,
    CloseSession {
        target_session: Option<String>,
        all: bool,
    },
    SetPinned {
        pinned: bool,
    },
    LeaseTestContext(Box<LeaseContextOpts>),
    ReleaseTestContext {
        #[serde(default)]
        capture_failure_snap: Option<String>,
        /// Optional flag indicating whether the test attempt failed (inferred as `true` when
        /// `capture_failure_snap` is provided).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed: Option<bool>,
        /// Optional directory for Attempt-0 flight recorder artifacts (`flight-trace.zip` and
        /// `failure-capsule.json`). Derived from `capture_failure_snap`'s parent directory when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flight_output_dir: Option<String>,
        /// Optional explicit destination path for the flight recorder `.zip` trace archive.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flight_trace_path: Option<String>,
        /// Zero-based retry attempt index (`0` = Attempt-0 first failure).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        /// Explicit override to force (`Some(true)`) or suppress (`Some(false)`) Attempt-0
        /// flight recorder materialization on release.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dump_flight_record: Option<bool>,
        /// Optional test title for Attempt-0 flight recorder materialization.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Optional test or fixture failure message when the failure occurred outside a daemon RPC.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_message: Option<String>,
        /// Optional stack trace for the test or fixture failure.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_stack: Option<String>,
    },
    LocatorAction {
        locator: LocatorChain,
        action: LocatorActionKind,
        #[serde(default)]
        timeout_ms: Option<u64>,
        /// What a click, a press or a drag waits for afterwards. Absent or `"smart"` (also
        /// `"load"`): the smart settle. `"none"`: nothing. `"navigation"`: Playwright's wait, a
        /// round-trip to the page and the commit of a main-frame navigation the action started
        /// (clicks and presses only).
        #[serde(default)]
        settle_mode: Option<String>,
    },
    LocatorQuery {
        #[serde(default)]
        locator: Option<LocatorChain>,
        query: LocatorQueryKind,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    AssertLocator {
        locator: LocatorChain,
        assertion: LocatorAssertionKind,
        #[serde(default)]
        negate: bool,
        timeout_ms: u64,
    },
    AssertPage {
        assertion: PageAssertionKind,
        #[serde(default)]
        negate: bool,
        timeout_ms: u64,
    },
    MatchScreenshot {
        #[serde(default)]
        locator: Option<LocatorChain>,
        baseline_path: String,
        /// A Playwright PNG baseline (`<spec>-snapshots/<name>-<project>-<platform>.png`),
        /// compared, never written, while `baseline_path` does not exist yet.
        #[serde(default)]
        playwright_baseline_path: Option<String>,
        artifact_dir: String,
        #[serde(default)]
        update_snapshots: bool,
        #[serde(default = "default_diff_threshold")]
        threshold: f64,
        #[serde(default)]
        max_diff_pixels: Option<u64>,
        #[serde(default)]
        max_diff_pixel_ratio: Option<f64>,
        #[serde(default)]
        mask: Vec<LocatorChain>,
        #[serde(default = "default_true")]
        disable_animations: bool,
        #[serde(default)]
        full_page: bool,
        #[serde(default)]
        negate: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip: Option<ScreenshotClip>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        style: Option<String>,
        #[serde(default)]
        omit_background: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mask_color: Option<String>,
        #[serde(default)]
        caret: ScreenshotCaret,
        #[serde(default)]
        scale: ScreenshotScale,
        /// When false, skips writing `expected`/`actual`/`diff` files on intermediate polling
        /// mismatches (defaults to true for backward wire compatibility).
        #[serde(default = "default_true")]
        save_artifacts: bool,
    },
    SetViewport {
        width: u32,
        height: u32,
    },
    MouseMove {
        x: f64,
        y: f64,
        /// Intermediate `mousemove` events, as in `page.mouse.move(x, y, { steps })`.
        #[serde(default = "default_mouse_steps")]
        steps: u32,
    },
    /// Press a button at the pointer's current position and keep it held
    /// (`page.mouse.down()`); later moves are drags until `MouseUp`.
    MouseDown {
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        click_count: u8,
    },
    /// Release a held button (`page.mouse.up()`).
    MouseUp {
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        click_count: u8,
    },
    /// A wheel event at the pointer's current position (`page.mouse.wheel(deltaX, deltaY)`),
    /// deltas in CSS pixels. It scrolls what is under the pointer unless the page cancels it.
    MouseWheel {
        delta_x: f64,
        delta_y: f64,
    },
    MouseClickAt {
        x: f64,
        y: f64,
        #[serde(default = "default_click_count")]
        click_count: u8,
        #[serde(default)]
        button: MouseButton,
    },
    /// Dispatch a touch tap (`touchstart` + `touchend`) at `(x, y)` (requires `hasTouch: true`) (#211).
    TouchscreenTap { x: f64, y: f64 },
    KeyboardType {
        text: String,
        #[serde(default)]
        delay_ms: u64,
    },
    /// Dispatch a `keydown` event for a single key (or modifier).
    KeyboardDown { key: String },
    /// Dispatch a `keyup` event for a single key (or modifier).
    KeyboardUp { key: String },
    /// Insert text directly into the focused editable element (like IME / paste) without key events.
    KeyboardInsertText { text: String },
    SetNetworkRoutes {
        patterns: Vec<String>,
    },
    PollRouteIntercept {
        timeout_ms: u64,
    },
    ResolveRouteIntercept {
        intercept_id: String,
        resolution: RouteResolution,
    },
    SetDialogInterception {
        enabled: bool,
    },
    PollDialog {
        timeout_ms: u64,
    },
    ResolveDialog {
        dialog_id: String,
        accept: bool,
        #[serde(default)]
        prompt_text: Option<String>,
    },
    SetFileChooserInterception {
        enabled: bool,
    },
    PollFileChooser {
        timeout_ms: u64,
    },
    ResolveFileChooser {
        chooser_id: String,
        #[serde(default)]
        files: Vec<String>,
        #[serde(default)]
        payloads: Vec<FileChooserPayloadFile>,
    },
    /// `page.exposeFunction` / `page.exposeBinding`: registers a Promise-returning `window[name]`
    /// binding on the page (for the current document and all future documents/frames).
    ExposeBinding {
        name: String,
    },
    /// Wait up to `timeout_ms` for an exposed binding invocation on this page.
    PollExposedBinding {
        timeout_ms: u64,
    },
    /// Settle the page-side Promise for a previously polled exposed binding call (`call_id`).
    ResolveExposedBinding {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
        #[serde(default)]
        has_result: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_stack: Option<String>,
    },
    BringToFront,
    ListWorkers,
    ListServiceWorkers,
    EvalInWorker {
        worker_id: String,
        expression: String,
        #[serde(default)]
        await_promise: bool,
    },
    /// Lists all live frames of the page (main frame, same-origin and cross-origin iframes).
    ListFrames,
    /// Frame lifecycle events (`frame_attached`, `frame_navigated`, `frame_detached`) recorded
    /// after `since_seq`.
    GetFrameEvents {
        #[serde(default)]
        since_seq: u64,
    },
    /// Evaluates a JavaScript expression inside a specific frame (including cross-origin iframes).
    EvalInFrame {
        frame_id: String,
        expression: String,
        #[serde(default)]
        await_promise: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(default)]
        main_world: bool,
    },
    /// Navigates a specific frame (`frame.goto(url)`).
    NavigateFrame {
        frame_id: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_until: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        referer: Option<String>,
    },
    /// Waits for a specific frame to reach a load state (`load`, `domcontentloaded`, `networkidle`).
    WaitForFrameLoadState {
        frame_id: String,
        #[serde(default)]
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    ContextNewPage,
    WaitForPopup {
        timeout_ms: u64,
    },
    ContextGetCookies {
        #[serde(default)]
        urls: Vec<String>,
    },
    ContextAddCookies {
        cookies: Vec<CookieInputSpec>,
    },
    ContextClearCookies,
    ContextDeleteCookies {
        cookies: Vec<CookieDeleteSpec>,
    },
    ContextGrantPermissions {
        permissions: Vec<String>,
        #[serde(default)]
        origin: Option<String>,
    },
    ContextClearPermissions,
    ContextSetOffline {
        offline: bool,
    },
    ContextSetGeolocation {
        #[serde(default)]
        geolocation: Option<GeolocationSpec>,
    },
    ContextSetHttpCredentials {
        #[serde(default)]
        http_credentials: Option<HttpCredentialsSpec>,
    },
    ContextSetExtraHeaders {
        headers: std::collections::BTreeMap<String, String>,
    },
    PageSetExtraHeaders {
        headers: std::collections::BTreeMap<String, String>,
    },
    ContextAddInitScript {
        script: String,
        #[serde(default)]
        page_only: bool,
    },
    ContextSeedStorageOrigins {
        origins: Vec<OriginStorageSeedSpec>,
    },
    /// Full body of a response observed in this session (`request_id` from a network event).
    ResponseBody {
        request_id: String,
    },
    /// Waits for a document load state: `load`, `domcontentloaded` or `networkidle`.
    WaitForLoadState {
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// CSS media emulation. `None` leaves a dimension unchanged; the string `"null"` resets it.
    EmulateMedia {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color_scheme: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reduced_motion: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forced_colors: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        contrast: Option<String>,
    },
    /// `browserContext.newCDPSession(page)`: attaches a raw protocol session of its own to the
    /// page's target (Chromium only). Replies `{ "cdp_session_id": … }`.
    CdpSessionAttach,
    /// `cdpSession.send(method, params)` on a session this page attached. Replies the result.
    CdpSessionSend {
        cdp_session_id: String,
        method: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
    },
    /// Events of a CDP session with a sequence number above `after_seq` (those at or below it
    /// are acknowledged and dropped), waiting up to `timeout_ms` for one. Replies
    /// `{ "events": [{ "seq", "method", "params" }], "detached": bool }`.
    CdpSessionPoll {
        cdp_session_id: String,
        #[serde(default)]
        after_seq: u64,
        #[serde(default)]
        timeout_ms: u64,
    },
    /// `cdpSession.detach()`.
    CdpSessionDetach {
        cdp_session_id: String,
    },
    /// `browser.newBrowserCDPSession()`: opens a browser-level raw CDP session (`sessionId: None`,
    /// Chromium only; WebKit rejects with `UnsupportedByEngine`). Replies `{ "cdp_session_id": … }`.
    BrowserCdpSessionAttach {
        #[serde(default)]
        engine: EngineKind,
    },
    /// `browserCdpSession.send(method, params)` on the browser connection (`sessionId: None`).
    BrowserCdpSessionSend {
        #[serde(default)]
        engine: EngineKind,
        cdp_session_id: String,
        method: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
    },
    /// Polls browser-level CDP events (`sessionId: None`) for a browser CDP session.
    BrowserCdpSessionPoll {
        #[serde(default)]
        engine: EngineKind,
        cdp_session_id: String,
        #[serde(default)]
        after_seq: u64,
        #[serde(default)]
        timeout_ms: u64,
    },
    /// Detaches a browser-level CDP session.
    BrowserCdpSessionDetach {
        #[serde(default)]
        engine: EngineKind,
        cdp_session_id: String,
    },
    /// `browser.startTracing(page?, options?)`: starts Chromium CDP `Tracing.start` (Chromium only).
    BrowserStartTracing {
        #[serde(default)]
        engine: EngineKind,
        #[serde(default)]
        screenshots: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        categories: Option<Vec<String>>,
    },
    /// `browser.stopTracing()`: ends Chromium CDP tracing (`Tracing.end`) and returns `{ "base64": … }`.
    BrowserStopTracing {
        #[serde(default)]
        engine: EngineKind,
    },
    /// `page.pdf(options)`: renders the current page as a PDF (Chromium only; WebKit rejects
    /// with `ErrorCode::UnsupportedByEngine`). Replies `{ "base64": … }`.
    PagePdf(PdfOpts),
    /// `page.setContent(html, { timeout?, waitUntil? })`: replaces the current document's HTML
    /// markup and waits for the requested load state (`"load"`, `"domcontentloaded"`, `"commit"`,
    /// `"networkidle"`, or `"smart"`).
    SetContent(SetContentOpts),
    /// Stops and finalizes video recording for this page session, returning `{ "path": ... }`
    /// (or `null` when video recording was not active).
    StopVideo,
    ContextStorageState {
        #[serde(default)]
        indexed_db: bool,
    },
    ExportTest {
        #[serde(default)]
        output_path: Option<String>,
        #[serde(default)]
        test_name: Option<String>,
        #[serde(default = "default_true")]
        include_assertions: bool,
    },
    DiffEngines(DiffEnginesOpts),
    SetEngine {
        engine: EngineKind,
    },
    /// Evaluates a JS expression/function and returns either a `RemoteHandleDescriptor`
    /// (`return_by_value: false`) or `{ "value": <json>, "undefined": bool }` (`return_by_value: true`).
    EvalHandle {
        expression: String,
        #[serde(default)]
        args: Vec<HandleArg>,
        #[serde(default)]
        return_by_value: bool,
        #[serde(default = "default_true")]
        await_promise: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Calls `function_declaration` with `this` bound to `handle_id` and `args` as arguments.
    CallOnHandle {
        handle_id: String,
        function_declaration: String,
        #[serde(default)]
        args: Vec<HandleArg>,
        #[serde(default)]
        return_by_value: bool,
        #[serde(default = "default_true")]
        await_promise: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Returns own enumerable properties of `handle_id` as `Vec<HandlePropertyEntry>`.
    GetHandleProperties {
        handle_id: String,
    },
    /// Releases a previously allocated remote handle.
    ReleaseHandle {
        handle_id: String,
    },
    /// Queries a single DOM element (by CSS/Playwright selector or `LocatorChain`) as an `ElementHandle`.
    QueryHandle {
        #[serde(default)]
        selector: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_handle_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locator: Option<LocatorChain>,
    },
    /// Queries all matching DOM elements (by CSS/Playwright selector or `LocatorChain`) as `ElementHandle`s.
    QueryHandles {
        #[serde(default)]
        selector: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_handle_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locator: Option<LocatorChain>,
    },
    /// Materializes the session's in-memory Black-Box Flight Recorder into a `show-trace`-compatible
    /// `.zip` bundle + redacted JSON AI Failure Capsule (`0600` permissions, `retention-v1` tracked).
    #[serde(alias = "dump_flight_trace")]
    ExportFlightRecord(ExportFlightRecordOpts),
    /// Discovers existing browser contexts and open page targets on an externally connected CDP
    /// browser (`chromium.connectOverCDP`), installing each discovered page as a daemon session.
    DiscoverCdpContexts,
}

/// Options for [`Command::ExportFlightRecord`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExportFlightRecordOpts {
    /// Target directory where `trace.zip` and `failure-capsule.json` are written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// Optional explicit destination path for the `show-trace`-compatible `.zip` bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_path: Option<String>,
    /// Optional explicit destination path for the redacted JSON AI Failure Capsule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capsule_path: Option<String>,
    /// Optional human-readable test or trace title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Retry attempt index (defaults to `0` for Attempt-0 first failure).
    #[serde(default)]
    pub attempt: u32,
    /// Optional failure summary when the failure originated outside a daemon RPC error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_message: Option<String>,
    /// Optional stack trace when the failure originated outside a daemon RPC error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stack: Option<String>,
    /// Capture a live bounded DOM/ARIA/WebP snapshot from the HOT page if available (default `true`).
    #[serde(default = "default_true")]
    pub capture_final_state: bool,
}

impl Default for ExportFlightRecordOpts {
    fn default() -> Self {
        Self {
            output_dir: None,
            trace_path: None,
            capsule_path: None,
            title: None,
            attempt: 0,
            failure_message: None,
            failure_stack: None,
            capture_final_state: true,
        }
    }
}

/// An argument passed to `EvalHandle` or `CallOnHandle`: a JSON value, a remote handle ID, or `undefined`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandleArg {
    Value { value: serde_json::Value },
    Handle { handle_id: String },
    Undefined,
}

/// Wire description of a live remote `JSHandle` or `ElementHandle` allocated in a browser page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RemoteHandleDescriptor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle_id: Option<String>,
    #[serde(default)]
    pub is_element: bool,
    #[serde(default)]
    pub js_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    #[serde(default)]
    pub preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unserializable_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
}

/// A single own property entry returned by `GetHandleProperties`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HandlePropertyEntry {
    pub name: String,
    pub descriptor: RemoteHandleDescriptor,
}

fn default_diff_threshold() -> f64 {
    0.1
}

fn default_engine_diff_threshold() -> f64 {
    0.15
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiffEnginesOpts {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub as_profile: Option<String>,
    #[serde(default)]
    pub viewport: Option<ViewportConfig>,
    #[serde(default = "default_engine_diff_threshold")]
    pub threshold: f64,
    #[serde(default)]
    pub out_dir: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenOpts {
    pub url: String,
    #[serde(default)]
    pub engine: Option<EngineKind>,
    #[serde(default)]
    pub as_profile: Option<String>,
    #[serde(default)]
    pub viewport: Option<ViewportConfig>,
    #[serde(default = "default_true")]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// `"load"` / `"domcontentloaded"` / `"commit"`: return once the document has loaded,
    /// without the smart settle (network quiet + DOM quiet). Absent: smart settle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_until: Option<String>,
    /// Optional HTTP `Referer` header sent on the navigation request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PdfMargin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PdfOpts {
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub display_header_footer: Option<bool>,
    #[serde(default)]
    pub header_template: Option<String>,
    #[serde(default)]
    pub footer_template: Option<String>,
    #[serde(default)]
    pub print_background: Option<bool>,
    #[serde(default)]
    pub landscape: Option<bool>,
    #[serde(default)]
    pub page_ranges: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub width: Option<String>,
    #[serde(default)]
    pub height: Option<String>,
    #[serde(default)]
    pub margin: Option<PdfMargin>,
    #[serde(default)]
    pub prefer_css_page_size: Option<bool>,
    #[serde(default)]
    pub outline: Option<bool>,
    #[serde(default)]
    pub tagged: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SetContentOpts {
    pub html: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// `"load"`, `"domcontentloaded"`, `"commit"`, `"networkidle"`, or `"smart"`.
    /// Absent: smart settle (the SDK sends `"load"` in navigation settle mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_until: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SnapOpts {
    #[serde(default)]
    pub full_page: bool,
    #[serde(default)]
    pub raw_only: bool,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub out_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClickOpts {
    pub target: String,
    #[serde(default)]
    pub button: MouseButton,
    #[serde(default = "default_click_count")]
    pub click_count: u8,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn default_click_count() -> u8 {
    1
}

fn default_mouse_steps() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FillOpts {
    pub target: String,
    pub value: String,
    #[serde(default = "default_true")]
    pub clear: bool,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TypeOpts {
    pub target: String,
    pub text: String,
    #[serde(default)]
    pub delay_ms: u64,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PressOpts {
    pub key: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// `"navigation"`: Playwright's wait instead of the smart settle (see
    /// [`Command::LocatorAction`]). Absent: smart settle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SelectOpts {
    pub target: String,
    pub value: String,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheckOpts {
    pub target: String,
    #[serde(default = "default_true")]
    pub checked: bool,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HoverOpts {
    pub target: String,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub strict_settle: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScrollOpts {
    #[serde(default)]
    pub direction: ScrollDirection,
    #[serde(default = "default_scroll_px")]
    pub pixels: i32,
    #[serde(default)]
    pub to_target: Option<String>,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn default_scroll_px() -> i32 {
    480
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UploadOpts {
    pub target: String,
    pub files: Vec<String>,
    #[serde(default)]
    pub snap: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WaitOpts {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub ms: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EvalOpts {
    pub expression: String,
    /// Upper bound for the evaluation, including a promise it returns. Absent: engine default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ResponsePayload {
    Pong,
    Status(DaemonStatus),
    Capsule(ContextCapsule),
    EvalResult(serde_json::Value),
    AuthList(Vec<AuthProfileSummary>),
    TelemetryList(Vec<TelemetryEvent>),
    Sessions(Vec<SessionSummary>),
    Ack {
        message: String,
    },
    LeaseCreated {
        session_id: String,
        /// The viewport the leased page emulates (absent from older daemons).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewport: Option<ViewportConfig>,
        /// Target `.webm` video file path when `record_video` is enabled for this page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        video_path: Option<String>,
        /// Browser engine version string (e.g. `"134.0.6998.35"`), used by `browser.version()`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser_version: Option<String>,
    },
    QueryResult(serde_json::Value),
    RouteIntercepted(Option<InterceptedRequestPayload>),
    DialogIntercepted(Option<InterceptedDialogPayload>),
    ExportedTest {
        code: String,
        output_path: Option<String>,
        step_count: usize,
    },
    EngineDiff(EngineDiffCapsule),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementLayoutDrift {
    pub ref_id: u32,
    pub role: String,
    pub name: String,
    pub dx: f64,
    pub dy: f64,
    pub dw: f64,
    pub dh: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineDiffCapsule {
    pub session_id: String,
    pub url: String,
    pub viewport: ViewportConfig,
    pub threshold: f64,
    pub within_threshold: bool,
    pub diff_pixels: u64,
    pub total_pixels: u64,
    pub divergence_pct: f64,
    pub chromium_frame_path: String,
    pub webkit_frame_path: String,
    pub diff_frame_path: String,
    pub layout_shifts: Vec<ElementLayoutDrift>,
    pub chromium_errors: Vec<TelemetryEventKind>,
    pub webkit_errors: Vec<TelemetryEventKind>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextCapsule {
    pub session_id: String,
    pub engine: EngineKind,
    pub state: TabLifecycleState,
    pub elapsed_ms: u64,
    pub rehydrated: bool,
    pub dirty_live_state_warning: bool,
    pub settled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settle_warning: Option<String>,
    pub url: String,
    pub title: String,
    /// HTTP status of the main document, when the engine reports one (absent for non-HTTP
    /// documents such as `data:` or `about:blank`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_path: Option<String>,
    /// Unannotated companion of `frame_path` (same capture, no Set-of-Mark overlays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_frame_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport_height: Option<u32>,
    pub refs: Vec<ElementRefSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_steps_completed: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementRefSummary {
    pub ref_id: u32,
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_id: Option<String>,
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetryDelta {
    pub events: Vec<TelemetryEvent>,
    pub total_dropped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryEvent {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub kind: TelemetryEventKind,
}

impl TelemetryEvent {
    /// The event without request/response headers and post data. Those carry cookies,
    /// `Authorization` and form passwords: they are served only on explicit request
    /// (`get_network`, i.e. `request.headers()`), never in failure windows, capsules or reports.
    pub fn without_network_detail(mut self) -> Self {
        self.kind = self.kind.without_network_detail();
        self
    }
}

impl TelemetryEventKind {
    /// The event kind without request/response headers and post data. Those carry cookies,
    /// `Authorization` and form passwords: they are served only on explicit request
    /// (`get_network`, i.e. `request.headers()`), never in failure windows, capsules or reports.
    pub fn without_network_detail(mut self) -> Self {
        match &mut self {
            TelemetryEventKind::HttpFailure { detail, .. }
            | TelemetryEventKind::HttpRequest { detail, .. }
            | TelemetryEventKind::RequestStarted { detail, .. }
            | TelemetryEventKind::RequestFailed { detail, .. } => {
                detail.request_headers.clear();
                detail.response_headers.clear();
                detail.post_data = None;
            }
            TelemetryEventKind::RequestHeadersUpdated {
                request_headers, ..
            } => {
                request_headers.clear();
            }
            _ => {}
        }
        self
    }
}

/// Timing breakdown for a network request, matching Playwright's `request.timing()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkTiming {
    pub start_time: f64,
    pub domain_lookup_start: f64,
    pub domain_lookup_end: f64,
    pub connect_start: f64,
    pub secure_connection_start: f64,
    pub connect_end: f64,
    pub request_start: f64,
    pub response_start: f64,
    pub response_end: f64,
}

/// Byte size breakdown for a network request/response, matching Playwright's `request.sizes()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSizes {
    pub request_body_size: u64,
    pub request_headers_size: u64,
    pub response_body_size: u64,
    pub response_headers_size: u64,
}

/// TLS security details for an HTTPS response, matching Playwright's `response.securityDetails()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSecurityDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<f64>,
}

/// Extended Playwright network metadata (`frame`, redirect chain, timing, sizes, TLS, serverAddr).
/// Stored behind `Option<Box<...>>` on [`NetworkDetail`] so non-network telemetry enum variants stay small.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkDetailExtra {
    /// Engine frame identifier that initiated the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    /// URL of the frame that initiated the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_url: Option<String>,
    /// Previous request ID in a redirect chain (`request.redirectedFrom()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirected_from_request_id: Option<String>,
    /// Timing breakdown (`request.timing()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<NetworkTiming>,
    /// Size breakdown (`request.sizes()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizes: Option<NetworkSizes>,
    /// True if served from a Service Worker (`response.fromServiceWorker()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_service_worker: Option<bool>,
    /// Negotiated HTTP protocol version (e.g. `"HTTP/1.1"`, `"HTTP/2.0"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_version: Option<String>,
    /// Remote server IP address (`response.serverAddr()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_ip: Option<String>,
    /// Remote server TCP port (`response.serverAddr()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    /// TLS certificate/protocol details (`response.securityDetails()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_details: Option<NetworkSecurityDetails>,
    /// True once authoritative wire request headers (e.g. CDP `requestWillBeSentExtraInfo`)
    /// have been merged into `detail.request_headers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_headers_complete: Option<bool>,
}

/// Request/response details of a network telemetry event, bounded by the engines (at most 100
/// headers, 4 KB per value, 64 KB of post data): what `request.headers()`, `request.postData()`,
/// `response.headers()` and `response.statusText()` read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkDetail {
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub request_headers: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub response_headers: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_data: Option<String>,
    /// Origin of the (sub)frame that reported the request; absent for the main frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_origin: Option<String>,
    /// Extended network metadata (`frame`, redirect chain, timing, sizes, TLS, serverAddr).
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Box<NetworkDetailExtra>>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn deserialize_some_json_value<'de, D>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// Source location of a console call (`url`, 0-based `line_number` and `column_number`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleLocation {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub line_number: u32,
    #[serde(default)]
    pub column_number: u32,
}

/// A single argument passed to `console.*(...)`, serialized for `ConsoleMessage.args()`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConsoleArg {
    /// JSON value when the argument could be serialized (primitives, plain objects, arrays).
    /// Absent for `undefined` or unserializable values (functions, symbols, DOM nodes, circular objects).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some_json_value"
    )]
    pub value: Option<serde_json::Value>,
    /// Human-readable preview/description (e.g. `"foo"`, `"42"`, `"undefined"`, `"Object"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// True when the value is not JSON-serializable (e.g. `Symbol`, function, circular object, DOM node).
    #[serde(default, skip_serializing_if = "is_false")]
    pub unserializable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TelemetryEventKind {
    ConsoleError {
        message: String,
        /// Origin of the (sub)frame that reported it; absent for the main frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_origin: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<ConsoleArg>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<ConsoleLocation>,
    },
    ConsoleWarn {
        message: String,
        /// Origin of the (sub)frame that reported it; absent for the main frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_origin: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<ConsoleArg>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<ConsoleLocation>,
    },
    ConsoleInfo {
        level: String,
        message: String,
        /// Origin of the (sub)frame that reported it; absent for the main frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_origin: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<ConsoleArg>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<ConsoleLocation>,
    },
    UncaughtError {
        message: String,
        /// Origin of the (sub)frame that reported it; absent for the main frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_origin: Option<String>,
    },
    HttpFailure {
        method: String,
        url: String,
        status: u16,
        body_preview: Option<String>,
        /// Engine handle for fetching the full body with `Command::ResponseBody`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(flatten, default)]
        detail: NetworkDetail,
    },
    HttpRequest {
        method: String,
        url: String,
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(flatten, default)]
        detail: NetworkDetail,
    },
    /// Emitted when a request is issued, before any response arrives.
    RequestStarted {
        method: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource_type: Option<String>,
        #[serde(flatten, default)]
        detail: NetworkDetail,
    },
    /// Internal in-place update carrying authoritative wire request headers from CDP
    /// `Network.requestWillBeSentExtraInfo` so slow requests expose `cookie` before response arrival.
    RequestHeadersUpdated {
        request_id: String,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        request_headers: std::collections::BTreeMap<String, String>,
    },
    RequestFailed {
        method: String,
        url: String,
        error_text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(flatten, default)]
        detail: NetworkDetail,
    },
    FrameworkErrorOverlay {
        framework: String,
        message: String,
    },
    Dialog {
        dialog_type: String,
        message: String,
    },
    /// One step in a download's life. `state` is `started`, `completed`, `canceled` or `failed`;
    /// `path` (the stored file) is set on `completed`, `error` on `failed`.
    Download {
        download_id: String,
        url: String,
        suggested_filename: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A subframe was attached to the page.
    FrameAttached {
        frame_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_frame_id: Option<String>,
        #[serde(default)]
        name: String,
        #[serde(default)]
        url: String,
    },
    /// A frame (main frame or subframe) navigated to a new URL.
    FrameNavigated {
        frame_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_frame_id: Option<String>,
        #[serde(default)]
        name: String,
        url: String,
    },
    /// A subframe was detached (removed) from the page.
    FrameDetached {
        frame_id: String,
    },
}

/// Snapshot metadata for one frame in a page's frame tree (main frame, same-origin or cross-origin).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameInfo {
    pub frame_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_frame_id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub is_main: bool,
    #[serde(default)]
    pub detached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthProfileSummary {
    pub name: String,
    pub origin_hint: String,
    pub created_at_unix_ms: u64,
    pub cookie_count: usize,
    pub origin_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub engine: EngineKind,
    pub state: TabLifecycleState,
    pub pinned: bool,
    pub url: String,
    pub title: String,
    pub idle_secs: u64,
    pub auth_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_frame_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub daemon_pid: u32,
    pub uptime_secs: u64,
    pub daemon_rss_bytes: u64,
    pub chromium_pid: Option<u32>,
    pub chromium_tree_rss_bytes: u64,
    #[serde(default)]
    pub webkit_pid: Option<u32>,
    #[serde(default)]
    pub webkit_tree_rss_bytes: u64,
    pub total_rss_bytes: u64,
    pub hot_tabs: usize,
    pub frozen_tabs: usize,
    pub cold_tabs: usize,
    pub prewarmed_contexts: usize,
    pub max_hot_tabs: usize,
    #[serde(default)]
    pub active_worker_leases: u32,
    #[serde(default)]
    pub active_web_server_leases: u32,
    #[serde(default)]
    pub headed: bool,
    #[serde(default)]
    pub daemon_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_info: Option<DaemonLaunchInfo>,
}

/// Summary of the launch-time Chromium options the running daemon was configured with,
/// used by `playright test` to detect launch-option mismatches against a shared daemon.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonLaunchInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default)]
    pub headless: bool,
    #[serde(default)]
    pub devtools: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_bypass: Option<String>,
    #[serde(default)]
    pub has_custom_env: bool,
    #[serde(default)]
    pub has_ignore_default_args: bool,
    /// When the daemon was started by `browserType.launchServer()`, identifies the engine it
    /// serves (`chromium` | `webkit`) so `browserType.connect()` fails fast on mismatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_engine: Option<EngineKind>,
}

/// Validates a session identifier against path traversal and control characters.
pub fn validate_session_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 64 {
        return Err("session_id must be 1..=64 ASCII characters".to_string());
    }
    if id == "." || id == ".." || id.contains("..") {
        return Err(format!("invalid session_id '{id}': '..' is not allowed"));
    }
    let mut chars = id.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !first_ok || !rest_ok {
        return Err(format!(
            "invalid session_id '{id}': must match ^[a-zA-Z0-9][a-zA-Z0-9._-]{{0,63}}$"
        ));
    }
    Ok(())
}

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "token", "access_token", "id_token", "refresh_token", "magic", "code", "key", "api_key",
    "apikey", "secret", "sig", "signature", "auth", "password", "passwd", "jwt", "otp",
    "session_token", "state", "invite", "invitation", "voucher", "coupon",
];

/// True for URL query / fragment parameter names whose value is a credential (`token`,
/// `code`, `*_key`, `accessToken`, `user[token]`…). Shared by output redaction and by the test
/// exporter.
pub fn is_sensitive_query_key(key: &str) -> bool {
    // `%74oken` is `token`.
    let mut decoded = String::with_capacity(key.len());
    let bytes = key.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                decoded.push(char::from((h * 16 + l) as u8));
                i += 3;
                continue;
            }
        }
        decoded.push(char::from(bytes[i]));
        i += 1;
    }
    let k = decoded.to_ascii_lowercase();
    if SENSITIVE_QUERY_KEYS.contains(&k.as_str())
        || ["_token", "_secret", "_key", "-token", "-signature", "-credential"]
            .iter()
            .any(|suffix| k.ends_with(suffix))
    {
        return true;
    }
    // camelCase, bracketed and dotted spellings: compare on letters and digits only.
    let squashed: String = k.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    // `token` only as the last word (`accessToken`, `user[token]`), so that a counter such as
    // `tokens=3` or `tokenizer=…` stays readable.
    squashed.ends_with("token")
        || [
            "secret", "password", "passwd", "jwt", "sessid", "sessionid", "oobcode", "signature", "apikey",
            "credential", "hmac", "codeverifier", "samlresponse", "samlrequest",
        ]
        .iter()
        .any(|needle| squashed.contains(needle))
        || matches!(squashed.as_str(), "sid" | "ticket" | "pwd" | "session" | "otp" | "pin" | "passcode" | "pincode")
        // One-time codes under a compound name (`code` alone is often a plain parameter).
        || [
            "verification", "otp", "confirmation", "auth", "security", "access", "login", "reset", "invite",
            "activation", "onetime", "mfa", "twofactor", "2fa", "sms", "email", "recovery", "backup",
        ]
        .iter()
        .any(|prefix| squashed.strip_suffix("code").is_some_and(|head| head.ends_with(prefix)))
}

#[cfg(test)]
mod protocol_validation_tests {
    use super::*;

    #[test]
    fn validates_session_ids() {
        assert!(validate_session_id("default").is_ok());
        assert!(validate_session_id("tty-123_abc.v2").is_ok());
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id(".hidden").is_err());
        assert!(validate_session_id("..").is_err());
        assert!(validate_session_id("foo/../bar").is_err());
        assert!(validate_session_id("foo/bar").is_err());
        assert!(validate_session_id("a..b").is_err());
        assert!(validate_session_id(&"a".repeat(65)).is_err());
    }
}

#[cfg(test)]
mod frame_origin_tests {
    use super::*;

    /// The WebKit helper tags what a subframe reports with the frame's origin: it must survive
    /// the trip into the protocol (a subframe's console line or request is not the page's own).
    #[test]
    fn subframe_events_keep_their_frame_origin() {
        let console: TelemetryEventKind = serde_json::from_value(serde_json::json!({
            "type": "console_error", "message": "boom", "frame_origin": "http://other.test:81"
        }))
        .unwrap();
        assert!(matches!(&console, TelemetryEventKind::ConsoleError { frame_origin: Some(o), .. } if o == "http://other.test:81"));
        let request: TelemetryEventKind = serde_json::from_value(serde_json::json!({
            "type": "http_request", "method": "GET", "url": "http://x/", "status": 200,
            "frame_origin": "http://other.test:81"
        }))
        .unwrap();
        match &request {
            TelemetryEventKind::HttpRequest { detail, .. } => assert_eq!(detail.frame_origin.as_deref(), Some("http://other.test:81")),
            other => panic!("unexpected {other:?}"),
        }
        let main: TelemetryEventKind = serde_json::from_value(serde_json::json!({ "type": "console_warn", "message": "m" })).unwrap();
        assert!(matches!(&main, TelemetryEventKind::ConsoleWarn { frame_origin: None, .. }));
        let route: InterceptedRequestPayload = serde_json::from_value(serde_json::json!({
            "intercept_id": "r1", "url": "http://x/", "method": "GET", "resource_type": "fetch", "headers": {},
            "frame_origin": "http://other.test:81"
        }))
        .unwrap();
        assert_eq!(route.frame_origin.as_deref(), Some("http://other.test:81"));
    }

    #[test]
    fn telemetry_event_kind_without_network_detail_strips_all_network_variants() {
        let mut req_headers = std::collections::BTreeMap::new();
        req_headers.insert("authorization".to_string(), "Bearer SECRET".to_string());
        req_headers.insert("cookie".to_string(), "sess=SECRET".to_string());
        let mut resp_headers = std::collections::BTreeMap::new();
        resp_headers.insert("set-cookie".to_string(), "sid=SECRET".to_string());
        let make_detail = || NetworkDetail {
            request_headers: req_headers.clone(),
            response_headers: resp_headers.clone(),
            status_text: Some("Unauthorized".to_string()),
            post_data: Some("password=SECRET".to_string()),
            frame_origin: Some("http://sub.test".to_string()),
            extra: None,
        };

        let http_failure = TelemetryEventKind::HttpFailure {
            method: "POST".to_string(),
            url: "http://x/api".to_string(),
            status: 401,
            body_preview: Some("denied".to_string()),
            request_id: Some("r1".to_string()),
            detail: make_detail(),
        }
        .without_network_detail();
        match http_failure {
            TelemetryEventKind::HttpFailure {
                status,
                body_preview,
                detail,
                ..
            } => {
                assert_eq!(status, 401);
                assert_eq!(body_preview.as_deref(), Some("denied"));
                assert!(detail.request_headers.is_empty());
                assert!(detail.response_headers.is_empty());
                assert!(detail.post_data.is_none());
                assert_eq!(detail.frame_origin.as_deref(), Some("http://sub.test"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let http_request = TelemetryEventKind::HttpRequest {
            method: "GET".to_string(),
            url: "http://x/ok".to_string(),
            status: 200,
            request_id: Some("r2".to_string()),
            detail: make_detail(),
        }
        .without_network_detail();
        match http_request {
            TelemetryEventKind::HttpRequest { detail, .. } => {
                assert!(detail.request_headers.is_empty());
                assert!(detail.response_headers.is_empty());
                assert!(detail.post_data.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }

        let req_started = TelemetryEventKind::RequestStarted {
            method: "POST".to_string(),
            url: "http://x/start".to_string(),
            request_id: Some("r3".to_string()),
            resource_type: Some("fetch".to_string()),
            detail: make_detail(),
        }
        .without_network_detail();
        match req_started {
            TelemetryEventKind::RequestStarted { detail, .. } => {
                assert!(detail.request_headers.is_empty());
                assert!(detail.response_headers.is_empty());
                assert!(detail.post_data.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }

        let req_failed = TelemetryEventKind::RequestFailed {
            method: "POST".to_string(),
            url: "http://x/fail".to_string(),
            error_text: "net::ERR_FAILED".to_string(),
            request_id: Some("r4".to_string()),
            detail: make_detail(),
        }
        .without_network_detail();
        match req_failed {
            TelemetryEventKind::RequestFailed { detail, .. } => {
                assert!(detail.request_headers.is_empty());
                assert!(detail.response_headers.is_empty());
                assert!(detail.post_data.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }

        let headers_updated = TelemetryEventKind::RequestHeadersUpdated {
            request_id: "r5".to_string(),
            request_headers: req_headers.clone(),
        }
        .without_network_detail();
        match headers_updated {
            TelemetryEventKind::RequestHeadersUpdated {
                request_id,
                request_headers,
            } => {
                assert_eq!(request_id, "r5");
                assert!(request_headers.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }

        let console_err = TelemetryEventKind::ConsoleError {
            message: "boom".to_string(),
            frame_origin: None,
            args: Vec::new(),
            location: None,
        }
        .without_network_detail();
        assert!(matches!(
            console_err,
            TelemetryEventKind::ConsoleError { message, .. } if message == "boom"
        ));
    }

    #[test]
    fn daemon_status_defaults_active_leases_for_backward_compat() {
        let old_json = serde_json::json!({
            "daemon_pid": 42,
            "uptime_secs": 10,
            "daemon_rss_bytes": 100,
            "chromium_pid": null,
            "chromium_tree_rss_bytes": 0,
            "total_rss_bytes": 100,
            "hot_tabs": 0,
            "frozen_tabs": 0,
            "cold_tabs": 0,
            "prewarmed_contexts": 0,
            "max_hot_tabs": 4,
            "daemon_version": "1.7.0"
        });
        let st: DaemonStatus = serde_json::from_value(old_json).unwrap();
        assert_eq!(st.active_worker_leases, 0);
        assert_eq!(st.active_web_server_leases, 0);
        assert_eq!(st.daemon_version, "1.7.0");
    }

    #[test]
    fn request_started_roundtrip_and_redaction() {
        let ev: TelemetryEvent = TelemetryEvent {
            seq: 7,
            timestamp_ms: 123,
            kind: serde_json::from_value(serde_json::json!({
                "type": "request_started",
                "method": "POST",
                "url": "http://x/api",
                "request_id": "r-1",
                "resource_type": "fetch",
                "request_headers": { "authorization": "Bearer secret" },
                "post_data": "secret-body",
                "frame_origin": "http://sub.test"
            }))
            .unwrap(),
        };
        let stripped = ev.without_network_detail();
        match stripped.kind {
            TelemetryEventKind::RequestStarted {
                method,
                url,
                request_id,
                resource_type,
                detail,
            } => {
                assert_eq!(method, "POST");
                assert_eq!(url, "http://x/api");
                assert_eq!(request_id.as_deref(), Some("r-1"));
                assert_eq!(resource_type.as_deref(), Some("fetch"));
                assert!(detail.request_headers.is_empty());
                assert!(detail.post_data.is_none());
                assert_eq!(detail.frame_origin.as_deref(), Some("http://sub.test"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let cmd: Command = serde_json::from_value(serde_json::json!({
            "type": "get_network",
            "args": {
                "errors_only": false,
                "clear": false,
                "limit": 50
            }
        }))
        .unwrap();
        assert!(matches!(
            cmd,
            Command::GetNetwork {
                since_seq: 0,
                include_started: false,
                ..
            }
        ));
    }

    #[test]
    fn emulate_media_contrast_roundtrip_and_default() {
        let with_contrast: Command = serde_json::from_value(serde_json::json!({
            "type": "emulate_media",
            "args": {
                "contrast": "more"
            }
        }))
        .unwrap();
        assert!(matches!(
            with_contrast,
            Command::EmulateMedia {
                media: None,
                color_scheme: None,
                reduced_motion: None,
                forced_colors: None,
                contrast: Some(ref c),
            } if c == "more"
        ));

        let without_contrast: Command = serde_json::from_value(serde_json::json!({
            "type": "emulate_media",
            "args": {
                "color_scheme": "dark"
            }
        }))
        .unwrap();
        assert!(matches!(
            without_contrast,
            Command::EmulateMedia {
                color_scheme: Some(ref cs),
                contrast: None,
                ..
            } if cs == "dark"
        ));

        let reset_contrast: Command = serde_json::from_value(serde_json::json!({
            "type": "emulate_media",
            "args": {
                "contrast": "null"
            }
        }))
        .unwrap();
        assert!(matches!(
            reset_contrast,
            Command::EmulateMedia {
                contrast: Some(ref c),
                ..
            } if c == "null"
        ));
    }

    #[test]
    fn console_args_and_location_roundtrip() {
        let ev = TelemetryEventKind::ConsoleInfo {
            level: "log".to_string(),
            message: "hi 42 null undefined".to_string(),
            frame_origin: None,
            args: vec![
                ConsoleArg {
                    value: Some(serde_json::json!("hi")),
                    preview: Some("hi".to_string()),
                    unserializable: false,
                },
                ConsoleArg {
                    value: Some(serde_json::json!({ "a": 1, "b": [2, 3] })),
                    preview: Some("Object".to_string()),
                    unserializable: false,
                },
                ConsoleArg {
                    value: Some(serde_json::Value::Null),
                    preview: Some("null".to_string()),
                    unserializable: false,
                },
                ConsoleArg {
                    value: None,
                    preview: Some("undefined".to_string()),
                    unserializable: false,
                },
                ConsoleArg {
                    value: None,
                    preview: Some("function fn() {}".to_string()),
                    unserializable: true,
                },
            ],
            location: Some(ConsoleLocation {
                url: "http://127.0.0.1:8080/app.js".to_string(),
                line_number: 12,
                column_number: 4,
            }),
        };

        // JSON round-trip preserves null vs undefined
        let json_val = serde_json::to_value(&ev).unwrap();
        let from_json: TelemetryEventKind = serde_json::from_value(json_val).unwrap();
        match from_json {
            TelemetryEventKind::ConsoleInfo { args, location, .. } => {
                assert_eq!(args.len(), 5);
                assert_eq!(args[0].value, Some(serde_json::json!("hi")));
                assert_eq!(args[1].value, Some(serde_json::json!({ "a": 1, "b": [2, 3] })));
                assert_eq!(args[2].value, Some(serde_json::Value::Null));
                assert!(!args[2].unserializable);
                assert_eq!(args[3].value, None);
                assert!(!args[3].unserializable);
                assert_eq!(args[4].value, None);
                assert!(args[4].unserializable);
                assert_eq!(
                    location,
                    Some(ConsoleLocation {
                        url: "http://127.0.0.1:8080/app.js".to_string(),
                        line_number: 12,
                        column_number: 4,
                    })
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        // MessagePack round-trip
        let mp = rmp_serde::to_vec_named(&ev).unwrap();
        let from_mp: TelemetryEventKind = rmp_serde::from_slice(&mp).unwrap();
        match from_mp {
            TelemetryEventKind::ConsoleInfo { args, location, .. } => {
                assert_eq!(args.len(), 5);
                assert_eq!(args[2].value, Some(serde_json::Value::Null));
                assert_eq!(args[3].value, None);
                assert_eq!(location.unwrap().line_number, 12);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn flight_recorder_protocol_roundtrip_and_compat() {
        // Legacy ReleaseTestContext with empty args and single-field args still deserialize cleanly.
        let legacy_empty: Command = serde_json::from_value(serde_json::json!({
            "type": "release_test_context",
            "args": {}
        }))
        .unwrap();
        assert!(matches!(
            legacy_empty,
            Command::ReleaseTestContext {
                capture_failure_snap: None,
                failed: None,
                flight_output_dir: None,
                flight_trace_path: None,
                attempt: None,
                dump_flight_record: None,
                title: None,
                failure_message: None,
                failure_stack: None,
            }
        ));

        let legacy_snap: Command = serde_json::from_value(serde_json::json!({
            "type": "release_test_context",
            "args": { "capture_failure_snap": "/tmp/out/failure-som.webp" }
        }))
        .unwrap();
        assert!(matches!(
            legacy_snap,
            Command::ReleaseTestContext {
                capture_failure_snap: Some(ref p),
                failed: None,
                ..
            } if p == "/tmp/out/failure-som.webp"
        ));

        // ExportFlightRecord JSON + alias + MessagePack roundtrip
        let alias_cmd: Command = serde_json::from_value(serde_json::json!({
            "type": "dump_flight_trace",
            "args": { "output_dir": "/tmp/flight", "title": "login spec" }
        }))
        .unwrap();
        match &alias_cmd {
            Command::ExportFlightRecord(opts) => {
                assert_eq!(opts.output_dir.as_deref(), Some("/tmp/flight"));
                assert_eq!(opts.title.as_deref(), Some("login spec"));
                assert_eq!(opts.attempt, 0);
                assert!(opts.capture_final_state);
            }
            other => panic!("unexpected {other:?}"),
        }

        let mp = rmp_serde::to_vec_named(&alias_cmd).unwrap();
        let decoded_mp: Command = rmp_serde::from_slice(&mp).unwrap();
        assert!(matches!(decoded_mp, Command::ExportFlightRecord(_)));
    }

    #[test]
    fn rpc_response_visited_routes_omitted_when_empty_and_roundtrips() {
        let empty = RpcResponse {
            protocol_version: PROTOCOL_VERSION,
            request_id: 1,
            session_id: "test-1".to_string(),
            status: ResponseStatus::Ok,
            elapsed_ms: 5,
            data: Some(ResponsePayload::TelemetryList(Vec::new())),
            telemetry_delta: None,
            error: None,
            telemetry_total_recorded: None,
            page_url: None,
            visited_routes: Vec::new(),
        };
        let empty_val = serde_json::to_value(&empty).unwrap();
        assert!(empty_val.get("visited_routes").is_none());
        let decoded_empty: RpcResponse = serde_json::from_value(empty_val).unwrap();
        assert!(decoded_empty.visited_routes.is_empty());

        let populated = RpcResponse {
            visited_routes: vec!["/login".to_string(), "/dashboard".to_string()],
            ..empty
        };
        let json = serde_json::to_string(&populated).unwrap();
        let from_json: RpcResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(from_json.visited_routes, vec!["/login", "/dashboard"]);

        let mp = rmp_serde::to_vec_named(&populated).unwrap();
        let from_mp: RpcResponse = rmp_serde::from_slice(&mp).unwrap();
        assert_eq!(from_mp.visited_routes, vec!["/login", "/dashboard"]);
    }

    #[test]
    fn validate_referer_header_rejects_crlf_and_nul() {
        assert!(validate_referer_header("https://example.com/path?a=1").is_ok());
        assert!(validate_referer_header("").is_ok());
        assert!(validate_referer_header("https://example.com/\r\nX-Evil: 1").is_err());
        assert!(validate_referer_header("https://example.com/\nX-Evil: 1").is_err());
        assert!(validate_referer_header("https://example.com/\r").is_err());
        assert!(validate_referer_header("https://example.com/\0bad").is_err());
    }

    #[test]
    fn validate_extra_headers_and_page_set_extra_headers_wire_roundtrip() {
        let mut ok = std::collections::BTreeMap::new();
        ok.insert("X-Custom-Header".to_string(), "value with spaces".to_string());
        ok.insert("Accept-Language".to_string(), "en-US,en;q=0.9".to_string());
        assert!(validate_extra_headers(&ok).is_ok());

        for (k, v) in [
            ("", "v"),
            ("X-Bad\r\nInject", "v"),
            ("X-Bad\nName", "v"),
            ("X-Bad\0Name", "v"),
            ("X-Bad Name", "v"),
            ("X-Bad:Name", "v"),
            ("X-Ok", "val\r\nEvil: 1"),
            ("X-Ok", "val\nEvil: 1"),
            ("X-Ok", "val\r"),
            ("X-Ok", "val\0nul"),
        ] {
            let mut bad = std::collections::BTreeMap::new();
            bad.insert(k.to_string(), v.to_string());
            assert!(
                validate_extra_headers(&bad).is_err(),
                "expected error for header ({k:?}, {v:?})"
            );
        }

        let cmd = Command::PageSetExtraHeaders { headers: ok.clone() };
        let json_val = serde_json::to_value(&cmd).unwrap();
        assert_eq!(json_val["type"], "page_set_extra_headers");
        assert_eq!(json_val["args"]["headers"]["X-Custom-Header"], "value with spaces");
        let back: Command = serde_json::from_value(json_val).unwrap();
        match back {
            Command::PageSetExtraHeaders { headers } => assert_eq!(headers, ok),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn validate_proxy_spec_and_redacts_passwords_in_debug() {
        for ok in [
            "http://127.0.0.1:8080",
            "https://proxy.example.com:8443",
            "socks5://127.0.0.1:1080",
            "http://[::1]:3128",
            "127.0.0.1:8888",
            "proxy.internal:3128",
            "[::1]:8080",
        ] {
            let spec = ProxySpec {
                server: ok.to_string(),
                bypass: Some(".example.com, localhost, <-loopback>".to_string()),
                username: Some("proxy-user".to_string()),
                password: Some("SUPER_SECRET_PROXY_PASS".to_string()),
            };
            assert!(validate_proxy_spec(&spec).is_ok(), "expected valid: {ok}");
            let dbg = format!("{spec:?}");
            assert!(!dbg.contains("SUPER_SECRET_PROXY_PASS"), "password leaked in Debug: {dbg}");
            assert!(dbg.contains("[REDACTED]"));
        }

        for bad in [
            "",
            "ftp://127.0.0.1:21",
            "javascript:alert(1)",
            "http://127.0.0.1:8080\r\nX-Inject: 1",
            "http://127.0.0.1:8080\n",
            "http://127.0.0.1:8080\0",
            "http://127.0.0.1:8080 extra",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1:8080/path",
            "http://127.0.0.1:8080;http://evil:80",
            "onlyhost",
        ] {
            let spec = ProxySpec {
                server: bad.to_string(),
                bypass: None,
                username: None,
                password: None,
            };
            assert!(validate_proxy_spec(&spec).is_err(), "expected invalid: {bad:?}");
        }

        let bad_bypass = ProxySpec {
            server: "http://127.0.0.1:8080".to_string(),
            bypass: Some("localhost\r\nX-Inject: 1".to_string()),
            username: None,
            password: None,
        };
        assert!(validate_proxy_spec(&bad_bypass).is_err());

        let creds = HttpCredentialsSpec {
            username: "alice".to_string(),
            password: "TOP_SECRET_HTTP_PASS".to_string(),
            origin: Some("http://example.com".to_string()),
            send: Some("always".to_string()),
        };
        let creds_dbg = format!("{creds:?}");
        assert!(!creds_dbg.contains("TOP_SECRET_HTTP_PASS"));
        assert!(creds_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn discover_cdp_contexts_and_server_engine_roundtrip() {
        let cmd = Command::DiscoverCdpContexts;
        let val = serde_json::to_value(&cmd).unwrap();
        assert_eq!(val["type"], "discover_cdp_contexts");
        let back: Command = serde_json::from_value(val).unwrap();
        assert!(matches!(back, Command::DiscoverCdpContexts));

        let info = DaemonLaunchInfo {
            server_engine: Some(EngineKind::Chromium),
            ..DaemonLaunchInfo::default()
        };
        let info_val = serde_json::to_value(&info).unwrap();
        assert_eq!(info_val["server_engine"], "chromium");
        let info_back: DaemonLaunchInfo = serde_json::from_value(info_val).unwrap();
        assert_eq!(info_back.server_engine, Some(EngineKind::Chromium));

        let legacy: DaemonLaunchInfo = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(legacy.server_engine, None);
    }
}
