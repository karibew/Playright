pub mod dom_js;
pub mod locator_js;
pub mod process_mem;
pub mod shared;

pub use shared::{
    parse_png_dimensions, parse_webp_dimensions, CachedPatternMatcher, GlobError, GlobMatcher,
    GlobSetMatcher, MediaEmulationState,
};

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;

/// Maximum allowed hold duration (`delay_ms`) for click/dblclick actions: 60 seconds.
pub const MAX_CLICK_DELAY_MS: u64 = 60_000;

/// Private scratch root shared by the engines of this process, if managed.
pub static DOWNLOAD_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

static URL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Number for a new main-frame URL (see `EnginePage::committed_url`). Shared by every page
/// and engine of the daemon, so it keeps growing when a session gets a new page.
pub fn next_url_seq() -> u64 {
    URL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}
pub use playright_protocol::ServiceWorkersPolicy;
use playright_protocol::{
    EngineKind, ErrorCode, GeolocationSpec, HandleArg, HandlePropertyEntry, HttpCredentialsSpec,
    InterceptedRequestPayload, LocatorAssertionKind, LocatorChain, LocatorQueryKind, MouseButton,
    PageAssertionKind, ProxySpec, RemoteHandleDescriptor, RouteResolution, SelectOptionSpec,
    TelemetryEventKind, ViewportConfig,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LifecycleState {
    Active,
    Frozen,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineCapabilities {
    pub supports_backend_node_id: bool,
    pub supports_freeze_lifecycle: bool,
    pub supports_network_body: bool,
    pub supports_network_interception: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineHealth {
    pub alive: bool,
    pub pid: Option<u32>,
    pub tree_rss_bytes: u64,
    pub prewarmed_count: usize,
}

fn default_true() -> bool {
    true
}

/// Init script installed when `serviceWorkers: "block"` is enabled on a browser context.
/// Captures core globals at init time, patches both `ServiceWorkerContainer.prototype.register`
/// (non-configurable, non-writable) and `navigator.serviceWorker.register` to reject with a
/// `SecurityError` `DOMException`, and wraps `HTMLIFrameElement.prototype.contentWindow` and
/// `contentDocument` getters so synchronous `about:blank` iframes are patched before page JS can
/// access their `ServiceWorkerContainer.prototype.register`. Safely no-ops in non-secure contexts
/// where `navigator.serviceWorker` is undefined.
pub const BLOCK_SERVICE_WORKERS_INIT_SCRIPT: &str = r#"(() => {
  const defineProperty = Object.defineProperty;
  const getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
  const CapturedDOMException = typeof DOMException === 'function' ? DOMException : null;
  const CapturedError = Error;
  const rejectPromise = Promise.reject.bind(Promise);
  const fnCall = Function.prototype.call;
  const applyCall = fnCall.bind(fnCall);
  const patchedWindows = typeof WeakSet === 'function' ? new WeakSet() : null;
  const weakSetHas = patchedWindows ? WeakSet.prototype.has : null;
  const weakSetAdd = patchedWindows ? WeakSet.prototype.add : null;

  const msg = 'Failed to register a ServiceWorker: ServiceWorker registration is blocked by PlayRight (serviceWorkers: "block").';
  const blockedRegister = function register() {
    let err;
    if (CapturedDOMException) {
      err = new CapturedDOMException(msg, 'SecurityError');
    } else {
      err = new CapturedError(msg);
      defineProperty(err, 'name', {
        value: 'SecurityError',
        writable: true,
        enumerable: false,
        configurable: true,
      });
    }
    return rejectPromise(err);
  };

  const defineBlocked = (target) => {
    if (!target) return false;
    try {
      defineProperty(target, 'register', {
        value: blockedRegister,
        writable: false,
        enumerable: true,
        configurable: false,
      });
      return true;
    } catch (_) {
      return false;
    }
  };

  const wrapIframePrototype = (win) => {
    try {
      const IFrameCtor = win.HTMLIFrameElement;
      const iframeProto = IFrameCtor && IFrameCtor.prototype;
      if (!iframeProto) return;

      const cwDesc = getOwnPropertyDescriptor(iframeProto, 'contentWindow');
      if (cwDesc && typeof cwDesc.get === 'function') {
        const origGetContentWindow = cwDesc.get;
        defineProperty(iframeProto, 'contentWindow', {
          get: function contentWindow() {
            const childWin = applyCall(origGetContentWindow, this);
            if (childWin) {
              try {
                patchWindow(childWin);
              } catch (_) {}
            }
            return childWin;
          },
          set: cwDesc.set,
          enumerable: cwDesc.enumerable,
          configurable: cwDesc.configurable,
        });
      }

      const cdDesc = getOwnPropertyDescriptor(iframeProto, 'contentDocument');
      if (cdDesc && typeof cdDesc.get === 'function') {
        const origGetContentDocument = cdDesc.get;
        defineProperty(iframeProto, 'contentDocument', {
          get: function contentDocument() {
            const doc = applyCall(origGetContentDocument, this);
            if (doc) {
              try {
                const childWin = doc.defaultView;
                if (childWin) patchWindow(childWin);
              } catch (_) {}
            }
            return doc;
          },
          set: cdDesc.set,
          enumerable: cdDesc.enumerable,
          configurable: cdDesc.configurable,
        });
      }
    } catch (_) {}
  };

  const patchWindow = (win) => {
    if (!win) return;
    let key;
    try {
      void win.document;
      const winObj = win.Object;
      key = winObj && (typeof winObj === 'object' || typeof winObj === 'function') ? winObj : win;
    } catch (_) {
      return;
    }
    if (patchedWindows) {
      try {
        if (applyCall(weakSetHas, patchedWindows, key)) return;
        applyCall(weakSetAdd, patchedWindows, key);
      } catch (_) {}
    }
    try {
      const SWC = win.ServiceWorkerContainer;
      if (SWC && SWC.prototype) {
        defineBlocked(SWC.prototype);
      }
    } catch (_) {}
    try {
      const nav = win.navigator;
      if (nav && nav.serviceWorker) {
        defineBlocked(nav.serviceWorker);
      }
    } catch (_) {}
    wrapIframePrototype(win);
  };

  try {
    if (typeof window !== 'undefined') {
      patchWindow(window);
    }
  } catch (_) {}
})();"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextOptions {
    pub viewport: ViewportConfig,
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub ignore_https_errors: bool,
    #[serde(default)]
    pub is_mobile: bool,
    #[serde(default)]
    pub has_touch: bool,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub http_credentials: Option<HttpCredentialsSpec>,
    #[serde(default = "default_true")]
    pub javascript_enabled: bool,
    #[serde(default = "default_true")]
    pub accept_downloads: bool,
    #[serde(default)]
    pub offline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxySpec>,
    #[serde(default)]
    pub bypass_csp: bool,
    #[serde(default)]
    pub service_workers: ServiceWorkersPolicy,
    #[serde(default)]
    pub use_default_context: bool,
    #[serde(default)]
    pub no_viewport: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookieRecord {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub domain: String,
    pub path: String,
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub same_site: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginStorageSnapshot {
    pub origin: String,
    pub local_storage: BTreeMap<String, String>,
    pub session_storage: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScrollSnapshot {
    pub window_x: f64,
    pub window_y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormFieldDraft {
    pub selector: String,
    pub value: Option<String>,
    pub checked: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HibernatedTabState {
    pub schema_version: u16,
    pub session_id: String,
    pub tab_id: String,
    pub engine: EngineKind,
    pub url: String,
    pub title: String,
    pub viewport: ViewportConfig,
    pub auth_profile: Option<String>,
    pub cookies: Vec<CookieRecord>,
    pub origin_storage: Vec<OriginStorageSnapshot>,
    pub scroll_state: ScrollSnapshot,
    pub form_drafts: Vec<FormFieldDraft>,
    pub extra_headers: BTreeMap<String, String>,
    pub last_raw_screenshot_path: Option<String>,
    pub last_som_screenshot_path: Option<String>,
    pub dirty_live_state_warning: bool,
    pub hibernated_at_unix_ms: u64,
    /// The `@N` table the caller last saw, so a daemon restart can still tell whether a ref
    /// names the same control after the page is rebuilt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<HibernatedRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HibernatedRef {
    pub ref_id: u32,
    pub role: String,
    pub name: String,
    pub fallback_css: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveElementRaw {
    pub role: String,
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub placeholder: Option<String>,
    pub disabled: bool,
    #[serde(default)]
    pub checked: Option<bool>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub fallback_css: String,
    #[serde(default)]
    pub backend_node_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ActionPointResult {
    Ready {
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
    },
    NotFound,
    /// The target designates several controls (a bare `role=button` with many buttons).
    Ambiguous {
        #[serde(default)]
        count: u32,
    },
    NotVisible,
    Disabled,
    NotStable,
    Obscured {
        blocker: String,
    },
}

/// Keyboard actions need a focus target without pointer scrolling or hit testing;
/// `Attached` only requires DOM attachment (e.g. hidden `<input type="file">`).
#[derive(Debug, Clone, Copy)]
pub enum LocatorMode {
    Pointer { force: bool },
    /// Pointer hover: requires visible, stable, and unobscured, but does NOT reject disabled elements (#205).
    Hover,
    Keyboard,
    Attached,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CaptureOptions {
    #[serde(default)]
    pub full_page: bool,
    #[serde(default)]
    pub omit_background: bool,
}

#[derive(Debug, Clone)]
pub enum CapturedFrame {
    Png {
        bytes: Vec<u8>,
        width: u32,
        height: u32,
        css_width: u32,
        css_height: u32,
    },
    Rgba8 {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        css_width: u32,
        css_height: u32,
    },
}

/// Zero-copy borrowed RGBA8 frame view backed by an engine-owned buffer (such as a locked
/// POSIX SHM ring slot in WebKit). Valid only for the duration of the visitor callback in
/// [`EnginePage::capture_rgba_zero_copy`].
#[derive(Debug, Clone, Copy)]
pub struct BorrowedRgbaFrame<'a> {
    pub pixels: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub css_width: u32,
    pub css_height: u32,
}

/// Higher-ranked visitor closure invoked with a zero-copy [`BorrowedRgbaFrame`] in
/// [`EnginePage::capture_rgba_zero_copy`].
pub type BorrowedRgbaVisitor =
    Box<dyn for<'a> FnOnce(BorrowedRgbaFrame<'a>) -> Result<(), EngineError> + Send + 'static>;

/// A single JPEG frame produced by a push screencast (CDP `Page.startScreencast`).
#[derive(Debug, Clone)]
pub struct ScreencastFrame {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone)]
pub struct NavigationOutcome {
    pub final_url: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct SettleStateSnapshot {
    pub tracked_in_flight: usize,
    pub last_dom_mutation_ms: f64,
    pub now_ms: f64,
    pub pending_descriptions: Vec<String>,
    /// Running finite (non-infinite, <= 2.5s) CSS/WAAPI animations — short entrance effects.
    pub finite_animations_running: usize,
}

#[derive(Debug, Clone)]
pub struct AssertionOutcome {
    pub passed: bool,
    pub strict_violation: bool,
    pub message: String,
    pub expected: Option<String>,
    pub actual: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementBoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum EngineRawEvent {
    Telemetry(TelemetryEventKind),
    FrameNavigated { url: String },
    TargetCrashed { reason: String },
    /// The main frame was asked to load a new document (a link, a form, `location.assign`).
    /// Reported by engines whose events reach [`EnginePage::subscribe_events`] in order with
    /// their RPC replies (WebKit); Chromium's [`NavigationSignals`] reads its CDP stream directly.
    MainFrameNavigationRequested,
    /// The main frame committed the requested document.
    MainFrameNavigationCommitted { url: String },
    /// The requested navigation ended without a new document (failed, became a download).
    MainFrameNavigationEnded,
}

/// Playwright's signal barrier around one input action (`waitForSignalsCreatedBy`): created
/// before the action, awaited after it.
#[async_trait]
pub trait NavigationSignals: Send {
    /// One round-trip to the page (Playwright's `inputActionEpilogue`); then, if the main frame
    /// requested a navigation since the barrier was created, wait until it commits, ends without
    /// a new document, or the page goes away. Returns the URL committed meanwhile, if any.
    ///
    /// Fails with `NavigationTimeout` when the navigation is still pending at `deadline`, as
    /// Playwright fails the action ("waiting for scheduled navigations to finish").
    async fn wait(self: Box<Self>, deadline: tokio::time::Instant) -> Result<Option<String>, EngineError>;
}

/// Arms Playwright's hit target check (`setupHitTargetInterceptor`) on the element the last
/// `resolve_strict_locator_for_action` found (`window.__pr_loc_target`, in the world of
/// `eval_internal_json`): the first event of the coming click must land on that element (or
/// in it), or on the ancestor the actionability check found taking the click for it
/// (`window.__pr_loc_hit`). Otherwise the page moved something under the point between the
/// check and the click, and every event of the click is blocked, so that it can be retried.
///
/// Beyond Playwright, which judges the first event only: when a later event of the click (the
/// `mouseup` of a `mousedown` that reached the element) lands elsewhere because the page moved
/// the element in between, the click never happened on it. Its events go through as in
/// Playwright, and the answer is `split <element>`, so the click is retried (once, see
/// `act_on_hit_target`).
/// An element the page replaced, or one still in place, is not a split: the click reached it.
/// Answers `installed`, or `notconnected` when the element is gone.
pub const HIT_GUARD_INSTALL_JS: &str = r#"(() => {
  const previous = window.__pr_hit_guard;
  if (previous) previous.stop();
  let el = window.__pr_loc_target;
  if (!el || !el.isConnected) return 'notconnected';
  if (!el.matches('input, textarea, select') && !el.isContentEditable) {
    el = el.closest('button, [role=button], a, [role=link]') || el;
  }
  const taker = window.__pr_loc_hit;
  const alt = taker && taker.isConnected ? taker : null;
  const win = el.ownerDocument.defaultView || window;
  const types = ['touchstart', 'touchend', 'pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click', 'auxclick', 'dblclick', 'contextmenu'];
  const describe = (n) => {
    if (!n || n.nodeType !== 1) return 'another element';
    let s = '<' + n.localName;
    if (n.id) s += ' id="' + n.id + '"';
    const cls = typeof n.className === 'string' ? n.className.trim() : '';
    if (cls) s += ' class="' + cls.slice(0, 60) + '"';
    return s + '>';
  };
  const before = el.getBoundingClientRect();
  // Moved, not hidden: an element hidden by its own press (a menu item acting on mousedown)
  // has no box, and was clicked.
  const moved = () => {
    const now = el.getBoundingClientRect();
    if (now.width === 0 && now.height === 0) return false;
    return Math.abs(now.left - before.left) > 0.5 || Math.abs(now.top - before.top) > 0.5;
  };
  let result;
  let split;
  // Once a click reached the element (the first of a double click), the click happened.
  let clicked = false;
  const onEvent = (e) => {
    if (!e.isTrusted) return;
    const path = e.composedPath();
    const onTarget = path.includes(el) || (alt && path.includes(alt));
    if (result === undefined) {
      result = onTarget ? 'done' : describe(path[0]);
    } else if (result === 'done' && !onTarget && !clicked && el.isConnected && moved()) {
      split = 'split ' + describe(path[0]);
    }
    if (onTarget && (e.type === 'click' || e.type === 'auxclick' || e.type === 'contextmenu')) clicked = true;
    if (result !== 'done') {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
    }
  };
  for (const t of types) win.addEventListener(t, onEvent, { capture: true, passive: false });
  const guard = {
    stop() {
      for (const t of types) win.removeEventListener(t, onEvent, { capture: true });
      if (window.__pr_hit_guard === guard) window.__pr_hit_guard = null;
      if (result === undefined) return 'done';
      return result === 'done' && split ? split : result;
    },
  };
  window.__pr_hit_guard = guard;
  return 'installed';
})()"#;

/// Removes the hit target guard: `done`, a description of the element the click landed on, or
/// `split ` and the element the rest of a click the page moved its element under landed on.
pub const HIT_GUARD_STOP_JS: &str =
    "(() => { const g = window.__pr_hit_guard; return g ? g.stop() : 'done'; })()";

/// Whether a click's events reached the element it was aimed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Reached,
    /// They landed on this other element, and were blocked.
    Missed(String),
}

impl HitTarget {
    /// From the answer of [`HIT_GUARD_STOP_JS`]. A failed evaluation means the click did something
    /// (a navigation replaced the document, a dialog holds the page): reached.
    pub fn from_stop(answer: Result<serde_json::Value, EngineError>) -> Self {
        match answer {
            Ok(serde_json::Value::String(s)) if s != "done" => HitTarget::Missed(s),
            _ => HitTarget::Reached,
        }
    }
}

/// Longest wait to learn whether a click reached its element. A page still busy then (its own
/// scripts after the click) is taken as reached: the click is not retried.
pub const HIT_GUARD_STOP_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// An armed hit target guard (see [`EnginePage::guard_hit_target`]).
#[async_trait]
pub trait HitGuard: Send {
    /// Removes the guard once the click was sent, and tells whether it reached its element.
    async fn finish(self: Box<Self>) -> HitTarget;
}

/// What one engine event means for the main-frame navigation an input action requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavigationSignal {
    Requested,
    Committed(String),
    /// No new document after all (failed, aborted, a download), or the page went away.
    Ended,
}

/// The waiting half of [`NavigationSignals::wait`], once the epilogue round-trip is back: reads
/// the events that came in meanwhile, then, while a requested navigation is pending, waits
/// for it to commit or end. Like Playwright's barrier, the first commit or end releases every
/// navigation requested so far.
pub async fn await_requested_navigation<E: Clone>(
    rx: &mut broadcast::Receiver<E>,
    deadline: tokio::time::Instant,
    mut classify: impl FnMut(&E) -> Option<NavigationSignal> + Send,
) -> Result<Option<String>, EngineError> {
    let mut pending = false;
    let mut committed = None;
    let mut apply = |signal: Option<NavigationSignal>, pending: &mut bool| match signal {
        Some(NavigationSignal::Requested) => *pending = true,
        Some(NavigationSignal::Committed(url)) => {
            *pending = false;
            committed = Some(url);
        }
        Some(NavigationSignal::Ended) => *pending = false,
        None => {}
    };
    loop {
        match rx.try_recv() {
            Ok(ev) => apply(classify(&ev), &mut pending),
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }
    while pending {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(ev)) => apply(classify(&ev), &mut pending),
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            // The page is gone: nothing left to wait for.
            Ok(Err(broadcast::error::RecvError::Closed)) => break,
            Err(_) => {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    "waiting for scheduled navigations to finish: the action ran, then the \
                     navigation it started did not commit in time",
                    false,
                ))
            }
        }
    }
    Ok(committed)
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{code:?}: {message}")]
    Coded {
        code: ErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("engine disconnected: {0}")]
    Disconnected(String),
    #[error("engine internal error: {0}")]
    Internal(String),
}

impl EngineError {
    pub fn coded(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self::Coded {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Coded { code, .. } => *code,
            Self::Disconnected(_) => ErrorCode::EngineDisconnected,
            Self::Internal(_) => ErrorCode::EngineUnavailable,
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            Self::Coded { retryable, .. } => *retryable,
            Self::Disconnected(_) => true,
            Self::Internal(_) => false,
        }
    }
}

/// A browser context discovered on an externally connected CDP browser, along with its
/// already-open pages attached as `(EngineContext, current_url)` pairs.
pub struct DiscoveredEngineContext {
    pub browser_context_id: String,
    pub is_default: bool,
    pub pages: Vec<(Box<dyn EngineContext>, String)>,
}

#[async_trait]
pub trait BrowserEngine: Send + Sync {
    fn kind(&self) -> EngineKind;
    fn capabilities(&self) -> EngineCapabilities;
    fn browser_version(&self) -> Option<String> {
        None
    }
    fn is_external_cdp(&self) -> bool {
        false
    }
    fn mark_shutting_down(&self) {}
    async fn discover_existing_contexts(&self) -> Result<Vec<DiscoveredEngineContext>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "discovering existing browser contexts is only supported on Chromium CDP connections",
            false,
        ))
    }
    async fn health_check(&self) -> Result<EngineHealth, EngineError>;
    async fn claim_context(&self, opts: ContextOptions) -> Result<Box<dyn EngineContext>, EngineError>;
    async fn shutdown(&self) -> Result<(), EngineError>;

    /// `browser.newBrowserCDPSession()`: opens a browser-level raw CDP session (`sessionId: None`).
    /// Chromium only; other engines reject with `ErrorCode::UnsupportedByEngine`.
    async fn browser_cdp_session_attach(&self) -> Result<String, EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// Sends a browser-level CDP command (`sessionId: None`) on an attached browser CDP session.
    async fn browser_cdp_session_send(
        &self,
        _cdp_session_id: &str,
        _method: &str,
        _params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// Polls browser-level CDP events (`sessionId: None`) after `after_seq`, waiting up to `timeout_ms`.
    async fn browser_cdp_session_poll(
        &self,
        _cdp_session_id: &str,
        _after_seq: u64,
        _timeout_ms: u64,
    ) -> Result<(Vec<serde_json::Value>, bool), EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// Detaches a browser-level CDP session.
    async fn browser_cdp_session_detach(&self, _cdp_session_id: &str) -> Result<(), EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// `browser.startTracing()`: starts CDP browser tracing (`Tracing.start`). Chromium only.
    async fn browser_start_tracing(
        &self,
        _screenshots: bool,
        _categories: Option<Vec<String>>,
    ) -> Result<(), EngineError> {
        Err(browser_tracing_unsupported())
    }

    /// `browser.stopTracing()`: stops CDP browser tracing (`Tracing.end`) and returns JSON trace bytes.
    async fn browser_stop_tracing(&self) -> Result<Vec<u8>, EngineError> {
        Err(browser_tracing_unsupported())
    }
}

#[async_trait]
pub trait EngineContext: Send + Sync {
    fn context_id(&self) -> &str;
    async fn primary_page(&self) -> Result<Box<dyn EnginePage>, EngineError>;
    async fn set_cookies(&self, cookies: Vec<CookieRecord>) -> Result<(), EngineError>;
    async fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError>;
    async fn add_init_script(&self, script: &str) -> Result<(), EngineError>;
    async fn seed_storage_origins(
        &self,
        origins: Vec<(String, Vec<(String, String)>)>,
    ) -> Result<(), EngineError>;
    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError>;
    async fn clear_cookies(&self) -> Result<(), EngineError>;
    /// Deletes only the specified cookies (by exact name, domain, path) without wiping untouched cookies.
    async fn delete_cookies(
        &self,
        _cookies: Vec<playright_protocol::CookieDeleteSpec>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "filtered cookie deletion is not supported by this engine".to_string(),
            false,
        ))
    }
    /// `context.grantPermissions(permissions, { origin })`; names are validated by the caller.
    async fn grant_permissions(
        &self,
        _permissions: &[String],
        _origin: Option<&str>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.grantPermissions() is not supported by this engine".to_string(),
            false,
        ))
    }
    /// `context.clearPermissions()`.
    async fn clear_permissions(&self) -> Result<(), EngineError> {
        Ok(())
    }
    /// `context.setOffline(offline)`.
    async fn set_offline(&self, _offline: bool) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.setOffline() is not supported by this engine".to_string(),
            false,
        ))
    }
    /// `context.setGeolocation(geolocation)` (`None` clears the override).
    async fn set_geolocation(&self, _geolocation: Option<GeolocationSpec>) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.setGeolocation() is not supported by this engine".to_string(),
            false,
        ))
    }
    /// `context.setHTTPCredentials(httpCredentials)` (`None` clears the credentials).
    async fn set_http_credentials(
        &self,
        _http_credentials: Option<HttpCredentialsSpec>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.setHTTPCredentials() is not supported by this engine".to_string(),
            false,
        ))
    }
    async fn new_page_context(&self) -> Result<Box<dyn EngineContext>, EngineError>;
    async fn claim_popup_context(&self, timeout_ms: u64) -> Result<Option<Box<dyn EngineContext>>, EngineError>;
    async fn dispose(&self) -> Result<(), EngineError>;
}

#[async_trait]
pub trait EnginePage: Send + Sync {
    fn page_id(&self) -> &str;
    async fn navigate(&self, url: &str, timeout_ms: u64) -> Result<NavigationOutcome, EngineError>;
    /// Navigates the main frame to `url` with an optional HTTP `Referer` header.
    async fn navigate_with_referer(
        &self,
        url: &str,
        _referer: Option<&str>,
        timeout_ms: u64,
    ) -> Result<NavigationOutcome, EngineError> {
        self.navigate(url, timeout_ms).await
    }
    /// `page.setContent(html, { timeout, waitUntil })`: replaces the current document's HTML
    /// markup and waits for `"commit"`, `"domcontentloaded"`, or `"load"`.
    async fn set_content(
        &self,
        html: &str,
        wait_until: &str,
        timeout_ms: u64,
    ) -> Result<(), EngineError>;
    /// Navigates back in history. Returns `true` when an HTTP cross-document navigation
    /// occurred (`false` for history boundary, same-document `#hash`/`pushState`, BFCache, or
    /// non-HTTP documents).
    async fn go_back(&self, timeout_ms: u64) -> Result<bool, EngineError>;
    /// Navigates forward in history. Returns `true` when an HTTP cross-document navigation
    /// occurred (`false` for history boundary, same-document `#hash`/`pushState`, BFCache, or
    /// non-HTTP documents).
    async fn go_forward(&self, timeout_ms: u64) -> Result<bool, EngineError>;
    async fn reload(&self, timeout_ms: u64) -> Result<(), EngineError>;
    async fn set_viewport(&self, viewport: ViewportConfig) -> Result<(), EngineError>;
    async fn set_lifecycle_state(&self, state: LifecycleState) -> Result<(), EngineError>;

    async fn current_url(&self) -> Result<String, EngineError>;
    async fn current_title(&self) -> Result<String, EngineError>;
    async fn eval_json(&self, script: &str, await_promise: bool) -> Result<serde_json::Value, EngineError>;
    async fn eval_internal_json(
        &self,
        script: &str,
        await_promise: bool,
    ) -> Result<serde_json::Value, EngineError> {
        self.eval_json(script, await_promise).await
    }
    async fn set_allow_popups(&self, _enabled: bool) -> Result<(), EngineError> {
        Ok(())
    }
    async fn add_page_init_script(&self, script: &str) -> Result<(), EngineError>;
    /// `page.setExtraHTTPHeaders(headers)`: sets page-scoped extra HTTP headers overlaid on top
    /// of context-level extra headers for this page (and its OOPIFs) without affecting sibling tabs.
    async fn set_extra_headers(
        &self,
        _headers: BTreeMap<String, String>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "page.setExtraHTTPHeaders() is not supported by this engine".to_string(),
            false,
        ))
    }

    async fn extract_interactive(
        &self,
        full_page: bool,
        max_badges: usize,
    ) -> Result<Vec<InteractiveElementRaw>, EngineError>;

    async fn check_actionability(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        role_name: Option<(&str, &str)>,
        text_query: Option<&str>,
        force: bool,
        timeout_ms: u64,
    ) -> Result<ActionPointResult, EngineError>;

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), EngineError>;
    /// Cancel a download in progress (`download_id` as reported by its `Download` telemetry).
    async fn cancel_download(&self, _download_id: &str) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "download.cancel() is not supported by this engine".to_string(),
            false,
        ))
    }
    /// Hold exactly these modifier keys (`Alt`, `Control`, `Meta`, `Shift`): pressing the missing
    /// ones, releasing the others. Mouse events carry them until the next call; `&[]` releases all.
    async fn set_modifiers(&self, _modifiers: &[String]) -> Result<(), EngineError> {
        Ok(())
    }
    /// The modifier keys held now (canonical names), so an action can put them back afterwards.
    async fn held_modifiers(&self) -> Vec<String> {
        Vec::new()
    }
    /// `page.mouse.move(x, y, { steps })`: `steps` evenly spaced moves from the pointer's last
    /// position, with the held buttons reported on each (a drag while one is down).
    async fn mouse_move_steps(&self, x: f64, y: f64, steps: u32) -> Result<(), EngineError>;
    /// `page.mouse.down()`: press at the pointer's last position and keep the button held.
    async fn mouse_down(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError>;
    /// `page.mouse.up()`: release a button at the pointer's last position.
    async fn mouse_up(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError>;
    /// `page.mouse.wheel(deltaX, deltaY)`: a wheel event at the pointer's last position, deltas
    /// in CSS pixels. The scroll it causes may land after this returns, as in Playwright.
    async fn mouse_wheel(&self, delta_x: f64, delta_y: f64) -> Result<(), EngineError>;
    async fn mouse_click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
    ) -> Result<(), EngineError>;
    /// Dispatches `click_count` click(s) at `(x, y)`, holding `delay_ms` between each `mousedown`
    /// and `mouseup` (clamped to [`MAX_CLICK_DELAY_MS`]).
    async fn mouse_click_with_delay(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
        delay_ms: u64,
    ) -> Result<(), EngineError> {
        let delay_ms = delay_ms.min(MAX_CLICK_DELAY_MS);
        if delay_ms == 0 {
            return self.mouse_click(x, y, button, click_count).await;
        }
        self.mouse_move(x, y).await?;
        for count in 1..=click_count.max(1) {
            self.mouse_down(button, count).await?;
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            self.mouse_up(button, count).await?;
        }
        Ok(())
    }
    /// Dispatches `click_count` click(s) at `(x, y)`, holding `delay_ms` between each `mousedown`
    /// and `mouseup`, bounded by `deadline` and guaranteeing `mouse_up` runs even if `deadline`
    /// expires mid-hold.
    async fn mouse_click_with_delay_deadline(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
        delay_ms: u64,
        deadline: tokio::time::Instant,
    ) -> Result<(), EngineError> {
        let delay_ms = delay_ms.min(MAX_CLICK_DELAY_MS);
        if delay_ms == 0 {
            return self.mouse_click(x, y, button, click_count).await;
        }
        self.mouse_move(x, y).await?;
        for count in 1..=click_count.max(1) {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::SettleTimeout,
                    format!("click timed out before press {count}"),
                    true,
                ));
            }
            self.mouse_down(button, count).await?;
            let hold_end = now + std::time::Duration::from_millis(delay_ms);
            let timed_out = if hold_end > deadline {
                tokio::time::sleep_until(deadline).await;
                true
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                false
            };
            let up_res = self.mouse_up(button, count).await;
            if timed_out {
                return Err(EngineError::coded(
                    ErrorCode::SettleTimeout,
                    format!("click timed out during {delay_ms}ms hold"),
                    true,
                ));
            }
            up_res?;
        }
        Ok(())
    }
    /// `locator.tap()`: dispatches a single-point touch tap (`touchStart` + `touchEnd`) at
    /// `(x, y)` in CSS pixels, carrying the currently held modifier keys. Chromium only.
    async fn touchscreen_tap(&self, _x: f64, _y: f64) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "touchscreen tap is not supported by this engine".to_string(),
            false,
        ))
    }

    async fn fill_target(
        &self,
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        value: &str,
        clear: bool,
    ) -> Result<(), EngineError>;
    /// Fills a target input/textarea/contenteditable element; when `force == true`, focuses the
    /// element directly without dispatching a pointer click that could hit a covering overlay.
    #[allow(clippy::too_many_arguments)]
    async fn fill_target_with_force(
        &self,
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        value: &str,
        clear: bool,
        _force: bool,
    ) -> Result<(), EngineError> {
        self.fill_target(x, y, backend_node_id, fallback_css, value, clear)
            .await
    }

    async fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), EngineError>;
    async fn key_press(&self, key_chord: &str) -> Result<(), EngineError>;
    async fn key_down(&self, key: &str) -> Result<(), EngineError>;
    async fn key_up(&self, key: &str) -> Result<(), EngineError>;
    async fn insert_text(&self, text: &str) -> Result<(), EngineError>;

    async fn select_options(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        specs: &[SelectOptionSpec],
        fallback_values: &[String],
    ) -> Result<Vec<String>, EngineError>;

    async fn set_checked(
        &self,
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        checked: bool,
    ) -> Result<(), EngineError>;

    async fn set_input_files(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        files: Vec<PathBuf>,
    ) -> Result<(), EngineError>;

    async fn capture_frame(&self, opts: CaptureOptions) -> Result<CapturedFrame, EngineError>;
    /// Optional zero-copy RGBA8 capture fast-path (e.g. WebKit POSIX SHM locked slot).
    /// Engines that support borrowing raw RGBA8 bytes invoke `visitor` while holding the
    /// underlying slot lock (typically on a blocking worker) and return `Ok(true)`.
    /// Engines without zero-copy raw RGBA8 capture return `Ok(false)` without invoking `visitor`,
    /// signaling callers to fall back to [`EnginePage::capture_frame`].
    async fn capture_rgba_zero_copy(
        &self,
        _opts: CaptureOptions,
        _visitor: BorrowedRgbaVisitor,
    ) -> Result<bool, EngineError> {
        Ok(false)
    }
    /// Optional native WebP screenshot fast-path (e.g. Chromium CDP `Page.captureScreenshot`
    /// with `format: "webp"`), returning `(webp_bytes, width, height)` without PNG->RGBA->WebP
    /// re-encoding. Engines without native WebP capture return `Ok(None)`.
    async fn capture_frame_webp(
        &self,
        _opts: CaptureOptions,
        _quality: u8,
    ) -> Result<Option<(Vec<u8>, u32, u32)>, EngineError> {
        Ok(None)
    }
    /// Native viewport JPEG for tracing, already base64 encoded. Engines without native
    /// encoding use the regular capture_frame and image conversion path.
    async fn capture_trace_jpeg(&self, _quality: u8) -> Result<Option<String>, EngineError> {
        Ok(None)
    }
    async fn capture_page_state(
        &self,
    ) -> Result<(Vec<OriginStorageSnapshot>, ScrollSnapshot, Vec<FormFieldDraft>, bool), EngineError>
    {
        shared::capture_page_state_via_page(self).await
    }
    async fn extract_framework_overlay(&self) -> Result<Option<(String, String)>, EngineError> {
        shared::extract_framework_overlay_via_page(self).await
    }
    async fn wait_for_raf(&self, count: u8) -> Result<(), EngineError>;
    async fn settle_probe(&self, ignore_patterns: &[String]) -> Result<SettleStateSnapshot, EngineError>;
    fn subscribe_events(&self) -> broadcast::Receiver<EngineRawEvent>;
    /// URL of the main frame after its latest navigation (a new document, or a History API /
    /// fragment change), numbered by `next_url_seq`. Engines record it where they read events
    /// in order with command replies, so it already holds every navigation that happened
    /// before a reply that just came in. `None` before the first navigation.
    async fn committed_url(&self) -> Option<(String, u64)> {
        None
    }
    /// Start watching for main-frame navigations requested by the input action about to run.
    fn navigation_signals(&self) -> Box<dyn NavigationSignals + '_>;
    /// Arms [`HIT_GUARD_INSTALL_JS`] before a click; `None` when the element is gone.
    async fn guard_hit_target(&self) -> Result<Option<Box<dyn HitGuard + '_>>, EngineError>;

    /// HTTP status of the current main document; `None` for non-HTTP documents or when the
    /// engine cannot tell.
    async fn document_http_status(&self) -> Option<u16> {
        const JS: &str = "(() => { const n = performance.getEntriesByType('navigation')[0]; \
                          return n && typeof n.responseStatus === 'number' && n.responseStatus > 0 \
                          ? n.responseStatus : null; })()";
        let val = self.eval_internal_json(JS, false).await.ok()?;
        val.as_u64().and_then(|v| u16::try_from(v).ok())
    }

    /// Whether the resolved action target is a credential field (see
    /// [`dom_js::SECRET_FIELD_FN_JS`]). Errors must be treated as "secret" by callers.
    async fn target_is_secret(
        &self,
        _backend_node_id: Option<i64>,
        _fallback_css: Option<&str>,
    ) -> Result<bool, EngineError> {
        Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "secret-field classification is not available on this engine".to_string(),
            false,
        ))
    }

    /// Whether the currently focused element (piercing open shadow roots and same-origin frames)
    /// is a credential field or an opaque host whose inner focus cannot be inspected (closed
    /// shadow root / cross-origin frame).
    ///
    /// Default implementation uses the strict fail-closed JS check (WebKit); Chromium overrides
    /// this with CDP `DOM.describeNode({ objectId, depth: 0, pierce: true })` to detect closed
    /// shadow roots precisely without over-redacting ordinary `div[tabindex]` or `<body>`.
    async fn focused_field_is_secret(&self, after_press: bool) -> Result<bool, EngineError> {
        let js = if after_press {
            dom_js::focused_field_is_secret_after_press_js()
        } else {
            dom_js::focused_field_is_secret_js()
        };
        let val = self.eval_internal_json(&js, false).await?;
        val.as_bool().ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                "focused secret-field classification returned no verdict".to_string(),
                false,
            )
        })
    }

    /// Full body of a response seen by this page: `(body, is_base64)`.
    async fn response_body(&self, _request_id: &str) -> Result<(String, bool), EngineError> {
        Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "response bodies are not available on this engine".to_string(),
            false,
        ))
    }

    /// CSS media emulation; `Some("null")` resets a dimension, `None` leaves it unchanged.
    async fn emulate_media(
        &self,
        _media: Option<&str>,
        _color_scheme: Option<&str>,
        _reduced_motion: Option<&str>,
        _forced_colors: Option<&str>,
        _contrast: Option<&str>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "media emulation is not available on this engine".to_string(),
            false,
        ))
    }

    /// `browserContext.newCDPSession(page)`: attaches a raw protocol session of its own to this
    /// page's target and returns its id. Chromium only.
    async fn cdp_session_attach(&self) -> Result<String, EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// Sends `method` on a session this page attached; the reply's `result` object.
    async fn cdp_session_send(
        &self,
        _cdp_session_id: &str,
        _method: &str,
        _params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// Events of a session this page attached with a sequence number above `after_seq` (those
    /// at or below are dropped as delivered), waiting up to `timeout_ms` for one. Returns
    /// `(events, detached)`, each event `{ "seq", "method", "params" }`.
    async fn cdp_session_poll(
        &self,
        _cdp_session_id: &str,
        _after_seq: u64,
        _timeout_ms: u64,
    ) -> Result<(Vec<serde_json::Value>, bool), EngineError> {
        Err(cdp_sessions_unsupported())
    }

    async fn cdp_session_detach(&self, _cdp_session_id: &str) -> Result<(), EngineError> {
        Err(cdp_sessions_unsupported())
    }

    /// Render the page to a PDF document (`page.pdf()`). Chromium only; other engines reject
    /// with `ErrorCode::UnsupportedByEngine`.
    async fn print_to_pdf(&self, _opts: &playright_protocol::PdfOpts) -> Result<Vec<u8>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "page.pdf() is only supported on Chromium".to_string(),
            false,
        ))
    }

    /// Starts a push screencast stream (e.g. CDP `Page.startScreencast`) yielding JPEG frames.
    /// Engines that do not support push screencast return `Ok(None)` and the daemon uses
    /// periodic `capture_frame` polling instead.
    async fn start_screencast(
        &self,
        _max_width: u32,
        _max_height: u32,
        _quality: u8,
    ) -> Result<Option<tokio::sync::mpsc::Receiver<ScreencastFrame>>, EngineError> {
        Ok(None)
    }

    /// Stops any active push screencast on this page.
    async fn stop_screencast(&self) -> Result<(), EngineError> {
        Ok(())
    }

    // Phase 2 engine-side locator, assertion, visual prep, and interception APIs
    async fn apply_emulation(
        &self,
        color_scheme: Option<&str>,
        locale: Option<&str>,
        timezone_id: Option<&str>,
    ) -> Result<(), EngineError>;

    async fn resolve_strict_locator_for_action(
        &self,
        chain: &LocatorChain,
        mode: LocatorMode,
        timeout_ms: u64,
        position: Option<(f64, f64)>,
    ) -> Result<ActionPointResult, EngineError>;

    async fn query_locator(
        &self,
        chain: Option<&LocatorChain>,
        query: &LocatorQueryKind,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, EngineError>;

    async fn eval_locator_assertion(
        &self,
        chain: &LocatorChain,
        assertion: &LocatorAssertionKind,
        negate: bool,
        timeout_ms: u64,
    ) -> Result<AssertionOutcome, EngineError>;

    async fn eval_page_assertion(
        &self,
        assertion: &PageAssertionKind,
        negate: bool,
        timeout_ms: u64,
    ) -> Result<AssertionOutcome, EngineError>;

    async fn locator_bounding_boxes(
        &self,
        chains: &[LocatorChain],
    ) -> Result<Vec<Option<ElementBoundingBox>>, EngineError> {
        shared::locator_bounding_boxes_via_page(self, chains).await
    }

    /// Returns bounding boxes for every visible element matching any chain in `chains`.
    async fn locator_all_bounding_boxes(
        &self,
        chains: &[LocatorChain],
        full_page: bool,
    ) -> Result<Vec<ElementBoundingBox>, EngineError> {
        if chains.is_empty() {
            return Ok(Vec::new());
        }
        let script = locator_js::build_all_bounding_boxes_js(chains, full_page);
        let val = self.eval_internal_json(&script, false).await?;
        let boxes: Vec<ElementBoundingBox> = serde_json::from_value(val).unwrap_or_default();
        Ok(boxes)
    }

    async fn extract_resilient_ts_locator(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<Option<String>, EngineError>;

    async fn set_fetch_patterns(&self, patterns: Vec<String>) -> Result<(), EngineError>;

    async fn poll_route_intercept(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedRequestPayload>, EngineError>;

    async fn resolve_route_intercept(
        &self,
        intercept_id: &str,
        resolution: RouteResolution,
    ) -> Result<(), EngineError>;

    async fn mouse_drag(
        &self,
        sx: f64,
        sy: f64,
        tx: f64,
        ty: f64,
        steps: u8,
    ) -> Result<(), EngineError>;

    async fn set_dialog_interception(&self, enabled: bool) -> Result<(), EngineError>;

    async fn poll_dialog(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<playright_protocol::InterceptedDialogPayload>, EngineError>;

    async fn resolve_dialog(
        &self,
        dialog_id: &str,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), EngineError>;

    /// `page.on('filechooser')` / `waitForEvent('filechooser')`: enable or disable file chooser
    /// dialog interception (Chromium only).
    async fn set_file_chooser_interception(&self, _enabled: bool) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "filechooser interception is only supported on Chromium".to_string(),
            false,
        ))
    }

    /// Wait up to `timeout_ms` for an intercepted file chooser event.
    async fn poll_file_chooser(
        &self,
        _timeout_ms: u64,
    ) -> Result<Option<playright_protocol::InterceptedFileChooserPayload>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "filechooser interception is only supported on Chromium".to_string(),
            false,
        ))
    }

    /// Supply files (paths or in-memory payloads) to an intercepted file chooser.
    async fn resolve_file_chooser(
        &self,
        _chooser_id: &str,
        _files: Vec<PathBuf>,
        _payloads: Vec<playright_protocol::FileChooserPayloadFile>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "filechooser interception is only supported on Chromium".to_string(),
            false,
        ))
    }

    /// `page.exposeFunction` / `page.exposeBinding`: registers a Promise-returning `window[name]`
    /// function that forwards calls back to the SDK.
    async fn expose_binding(&self, _name: &str) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "exposeBinding() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Wait up to `timeout_ms` for an exposed binding invocation on this page.
    async fn poll_exposed_binding(
        &self,
        _timeout_ms: u64,
    ) -> Result<Option<playright_protocol::ExposedBindingCallPayload>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "exposeBinding() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Settle the Promise for a previously polled exposed binding invocation (`call_id`).
    async fn resolve_exposed_binding(
        &self,
        _call_id: &str,
        _result: Option<serde_json::Value>,
        _has_result: bool,
        _error: Option<&str>,
        _error_stack: Option<&str>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "exposeBinding() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Brings the page to the front (activates the tab).
    async fn bring_to_front(&self) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "page.bringToFront() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Dedicated WebWorkers currently attached to this page.
    async fn list_workers(&self) -> Result<Vec<playright_protocol::WorkerTargetInfo>, EngineError> {
        Ok(Vec::new())
    }

    /// Service workers currently active in this page's browser context.
    async fn list_service_workers(
        &self,
    ) -> Result<Vec<playright_protocol::WorkerTargetInfo>, EngineError> {
        Ok(Vec::new())
    }

    /// Evaluates a JavaScript expression inside a dedicated or service worker (`worker.evaluate`).
    async fn eval_in_worker(
        &self,
        _worker_id: &str,
        _expression: &str,
        _await_promise: bool,
    ) -> Result<serde_json::Value, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "worker.evaluate() is only supported on Chromium".to_string(),
            false,
        ))
    }

    /// Lists all live frames of the page (main frame + same-origin + cross-origin iframes).
    async fn list_frames(&self) -> Result<Vec<playright_protocol::FrameInfo>, EngineError> {
        Ok(Vec::new())
    }

    /// Evaluates a JavaScript expression inside a specific frame (including cross-origin iframes).
    async fn eval_in_frame(
        &self,
        _frame_id: &str,
        _expression: &str,
        _await_promise: bool,
        _timeout_ms: Option<u64>,
    ) -> Result<serde_json::Value, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "frame.evaluate() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Evaluates a JavaScript expression strictly in the frame's main world (never falling back
    /// to an isolated world). Used by `page.clock` / `context.clock` to patch `Date`/timers in
    /// already-loaded iframes and OOPIFs.
    async fn eval_in_frame_main_world(
        &self,
        frame_id: &str,
        expression: &str,
        await_promise: bool,
        timeout_ms: Option<u64>,
    ) -> Result<serde_json::Value, EngineError> {
        self.eval_in_frame(frame_id, expression, await_promise, timeout_ms)
            .await
    }

    /// Navigates a specific frame to `url` and waits until `wait_until` (`load` | `domcontentloaded` | `commit` | `networkidle`).
    /// Returns the final URL of the frame.
    async fn navigate_frame(
        &self,
        _frame_id: &str,
        _url: &str,
        _wait_until: Option<&str>,
        _timeout_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "frame.goto() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Navigates a specific frame to `url` with an optional HTTP `Referer` header.
    async fn navigate_frame_with_referer(
        &self,
        frame_id: &str,
        url: &str,
        _referer: Option<&str>,
        wait_until: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        self.navigate_frame(frame_id, url, wait_until, timeout_ms)
            .await
    }

    /// Waits for a specific frame to reach `state` (`load` | `domcontentloaded` | `networkidle`).
    async fn wait_for_frame_load_state(
        &self,
        _frame_id: &str,
        _state: &str,
        _timeout_ms: Option<u64>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "frame.waitForLoadState() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Evaluates a JS expression or function (with optional handle/value arguments) and returns
    /// either a `RemoteHandleDescriptor` JSON value (`return_by_value == false`) or
    /// `{ "value": <json>, "undefined": bool }` (`return_by_value == true`).
    async fn eval_handle(
        &self,
        _expression: &str,
        _args: &[HandleArg],
        _return_by_value: bool,
        _await_promise: bool,
        _frame_id: Option<&str>,
        _timeout_ms: Option<u64>,
    ) -> Result<serde_json::Value, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "evaluateHandle() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Invokes `function_declaration` with `this` bound to `handle_id` and `args` as arguments.
    /// Returns either a `RemoteHandleDescriptor` JSON value (`return_by_value == false`) or
    /// `{ "value": <json>, "undefined": bool }` (`return_by_value == true`).
    async fn call_on_handle(
        &self,
        _handle_id: &str,
        _function_declaration: &str,
        _args: &[HandleArg],
        _return_by_value: bool,
        _await_promise: bool,
        _timeout_ms: Option<u64>,
    ) -> Result<serde_json::Value, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "JSHandle.evaluate() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Returns own enumerable properties of `handle_id` as `Vec<HandlePropertyEntry>`.
    async fn get_handle_properties(
        &self,
        _handle_id: &str,
    ) -> Result<Vec<HandlePropertyEntry>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "JSHandle.getProperties() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Releases a previously allocated remote handle.
    async fn release_handle(&self, _handle_id: &str) -> Result<(), EngineError> {
        Ok(())
    }

    /// Queries a single DOM element as a `RemoteHandleDescriptor` (or `None` if not found).
    async fn query_handle(
        &self,
        _selector: &str,
        _parent_handle_id: Option<&str>,
        _frame_id: Option<&str>,
        _locator: Option<&LocatorChain>,
    ) -> Result<Option<RemoteHandleDescriptor>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "page.$() is not supported by this engine".to_string(),
            false,
        ))
    }

    /// Queries all matching DOM elements as `Vec<RemoteHandleDescriptor>`.
    async fn query_handles(
        &self,
        _selector: &str,
        _parent_handle_id: Option<&str>,
        _frame_id: Option<&str>,
        _locator: Option<&LocatorChain>,
    ) -> Result<Vec<RemoteHandleDescriptor>, EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "page.$$() is not supported by this engine".to_string(),
            false,
        ))
    }
}

fn cdp_sessions_unsupported() -> EngineError {
    EngineError::coded(
        ErrorCode::UnsupportedByEngine,
        "CDP sessions are only available on Chromium".to_string(),
        false,
    )
}

fn browser_tracing_unsupported() -> EngineError {
    EngineError::coded(
        ErrorCode::UnsupportedByEngine,
        "browser tracing (startTracing/stopTracing) is only available on Chromium".to_string(),
        false,
    )
}

/// Modifier names Playwright accepts, resolved the way its `ensureModifiers` does: exact names
/// (`Alt`, `Control`, `Meta`, `Shift`, `ControlOrMeta`), `ControlOrMeta` being `Meta` on macOS.
/// Anything else is an `Unknown modifier` error. Returns the canonical names, deduplicated, in
/// the fixed press order (Alt, Control, Meta, Shift).
pub fn resolve_modifiers(names: &[String]) -> Result<Vec<&'static str>, EngineError> {
    let mut held = [false; 4];
    for n in names {
        let idx = match n.as_str() {
            "Alt" => 0,
            "Control" => 1,
            "Meta" => 2,
            "Shift" => 3,
            "ControlOrMeta" => {
                if cfg!(target_os = "macos") {
                    2
                } else {
                    1
                }
            }
            other => {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("Unknown modifier {other}"),
                    false,
                ))
            }
        };
        held[idx] = true;
    }
    Ok(["Alt", "Control", "Meta", "Shift"]
        .into_iter()
        .zip(held)
        .filter_map(|(n, h)| h.then_some(n))
        .collect())
}

/// CDP/engine modifier bitmask for a single modifier token (case-insensitive):
/// `Alt` = 1, `Control` = 2, `Meta` = 4, `Shift` = 8, `ControlOrMeta` = Meta on macOS / Control
/// elsewhere. Returns `0` for any unrecognized token.
pub fn modifier_bit_for_token(token: &str) -> u32 {
    match token.to_ascii_lowercase().as_str() {
        "alt" | "altleft" | "altright" | "option" | "altgraph" | "altgr" => 1,
        "control" | "controlleft" | "controlright" | "ctrl" => 2,
        "meta" | "metaleft" | "metaright" | "cmd" | "command" => 4,
        "shift" | "shiftleft" | "shiftright" => 8,
        "controlormeta" => {
            if cfg!(target_os = "macos") {
                4
            } else {
                2
            }
        }
        _ => 0,
    }
}

/// Parsed keyboard chord (`Shift+A`, `ControlOrMeta+v`, `Shift++`, `Enter`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedKeyChord<'a> {
    /// Final key token (e.g. `"A"`, `"+"`, `"Enter"`).
    pub key: &'a str,
    /// Bitmask of recognized modifiers (Alt=1, Control=2, Meta=4, Shift=8).
    pub modifiers: u32,
    /// True if any modifier token before the final `+` was not a recognized modifier name.
    pub has_unknown_modifier: bool,
}

impl<'a> ParsedKeyChord<'a> {
    pub fn has_alt(self) -> bool {
        self.modifiers & 1 != 0
    }
    pub fn has_control(self) -> bool {
        self.modifiers & 2 != 0
    }
    pub fn has_meta(self) -> bool {
        self.modifiers & 4 != 0
    }
    pub fn has_shift(self) -> bool {
        self.modifiers & 8 != 0
    }
}

/// Single chord parser shared between the engine (`key_press`) and the recorder (`is_character_key`)
/// so both agree on modifier tokens, `Shift++`, and unknown modifiers.
pub fn parse_key_chord(key_chord: &str) -> ParsedKeyChord<'_> {
    let (mods_raw, key) = if key_chord == "+" {
        ("", "+")
    } else if let Some(prefix) = key_chord.strip_suffix("++") {
        (prefix, "+")
    } else if let Some((prefix, tail)) = key_chord.rsplit_once('+') {
        (prefix, tail)
    } else {
        ("", key_chord)
    };
    let mut modifiers = 0u32;
    let mut has_unknown_modifier = false;
    for m in mods_raw.split('+').filter(|m| !m.is_empty()) {
        let bit = modifier_bit_for_token(m);
        if bit == 0 {
            has_unknown_modifier = true;
        } else {
            modifiers |= bit;
        }
    }
    ParsedKeyChord {
        key,
        modifiers,
        has_unknown_modifier,
    }
}

#[cfg(test)]
mod modifier_tests {
    use super::{parse_key_chord, resolve_modifiers};

    #[test]
    fn resolves_like_playwright() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(resolve_modifiers(&v(&["Shift", "Alt", "Shift"])).unwrap(), vec!["Alt", "Shift"]);
        let expect = if cfg!(target_os = "macos") { "Meta" } else { "Control" };
        assert_eq!(resolve_modifiers(&v(&["ControlOrMeta"])).unwrap(), vec![expect]);
        let err = resolve_modifiers(&v(&["meta"])).unwrap_err().to_string();
        assert!(err.contains("Unknown modifier meta"), "{err}");
        assert!(resolve_modifiers(&[]).unwrap().is_empty());
    }

    #[test]
    fn parses_key_chords_consistently() {
        let c = parse_key_chord("Shift++");
        assert_eq!(c.key, "+");
        assert!(c.has_shift() && !c.has_unknown_modifier);

        let c = parse_key_chord("+");
        assert_eq!(c.key, "+");
        assert_eq!(c.modifiers, 0);

        let c = parse_key_chord("ShiftLeft+AltRight+a");
        assert_eq!(c.key, "a");
        assert!(c.has_shift() && c.has_alt() && !c.has_unknown_modifier);

        let c = parse_key_chord("Foo+3");
        assert_eq!(c.key, "3");
        assert!(c.has_unknown_modifier);
    }
}
