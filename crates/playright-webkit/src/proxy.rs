use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use playright_engine::{EngineError, EngineRawEvent, GlobSetMatcher};
use playright_protocol::{
    ErrorCode, HttpCredentialsSpec, InterceptedRequestPayload, NetworkDetail, RouteResolution,
    TelemetryEventKind,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot, watch, Mutex};
use tracing::debug;

use crate::transport::PageRouteSink;

const MAX_HEADER_BLOCK_BYTES: usize = 128 * 1024;
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_BODY_CACHE_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_BODY_CACHE_ENTRIES: usize = 64;
const MAX_TELEMETRY_HEADERS: usize = 100;
const MAX_TELEMETRY_HEADER_VALUE: usize = 4096;
const MAX_TELEMETRY_POST_BYTES: usize = 65536;
const MAX_IN_FLIGHT_ENTRIES: usize = 256;
const MAX_PENDING_ROUTES: usize = 1024;
const ROUTE_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_IDLE_TTL: Duration = Duration::from_secs(15);
const UPSTREAM_POOL_MAX_PER_HOST: usize = 4;
const UPSTREAM_POOL_MAX_TOTAL: usize = 16;
const CONNECT_PEEK_TIMEOUT: Duration = Duration::from_secs(10);
const CROSS_SITE_SETTLE_CAP: Duration = Duration::from_secs(2);

struct PooledUpstream {
    reader: BufReader<TcpStream>,
    last_used: Instant,
}

#[derive(Default)]
struct UpstreamPool {
    by_host: HashMap<(String, u16), Vec<PooledUpstream>>,
    total: usize,
}

impl UpstreamPool {
    fn prune_expired(&mut self, now: Instant) {
        let mut removed = 0usize;
        self.by_host.retain(|_, list| {
            let before = list.len();
            list.retain(|item| now.duration_since(item.last_used) < UPSTREAM_IDLE_TTL);
            removed += before - list.len();
            !list.is_empty()
        });
        self.total = self.total.saturating_sub(removed);
    }

    fn take(&mut self, host: &str, port: u16) -> Option<BufReader<TcpStream>> {
        let now = Instant::now();
        let key = (host.to_string(), port);
        let list = self.by_host.get_mut(&key)?;
        while let Some(item) = list.pop() {
            self.total = self.total.saturating_sub(1);
            if now.duration_since(item.last_used) >= UPSTREAM_IDLE_TTL {
                continue;
            }
            // Probe idle socket without blocking: only a clean idle socket yields WouldBlock.
            // Any unread trailing bytes (Ok(n > 0)), peer EOF (Ok(0)), or error drops the socket.
            let mut probe = [0u8; 1];
            let is_clean_idle = matches!(
                item.reader.get_ref().try_read(&mut probe),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
            );
            if is_clean_idle && item.reader.buffer().is_empty() {
                if list.is_empty() {
                    self.by_host.remove(&key);
                }
                return Some(item.reader);
            }
        }
        self.by_host.remove(&key);
        None
    }

    fn put(&mut self, host: String, port: u16, reader: BufReader<TcpStream>) {
        let now = Instant::now();
        if self.total >= UPSTREAM_POOL_MAX_TOTAL {
            self.prune_expired(now);
        }
        if self.total >= UPSTREAM_POOL_MAX_TOTAL {
            return;
        }
        let list = self.by_host.entry((host, port)).or_default();
        if list.len() >= UPSTREAM_POOL_MAX_PER_HOST {
            return;
        }
        list.push(PooledUpstream {
            reader,
            last_used: now,
        });
        self.total += 1;
    }

    fn clear(&mut self) {
        self.by_host.clear();
        self.total = 0;
    }
}

struct PageRegistration {
    page_id: String,
    events_tx: broadcast::Sender<EngineRawEvent>,
    route_sink: Arc<Mutex<PageRouteSink>>,
    patterns: Vec<String>,
    page_extra_headers: BTreeMap<String, String>,
}

struct InFlightEntry {
    desc: String,
    url: String,
    started_at: Instant,
    cross_site: bool,
}

struct CachedBody {
    bytes: Arc<Vec<u8>>,
    is_text: bool,
    too_large: bool,
}

struct BodyCache {
    order: VecDeque<String>,
    entries: HashMap<String, CachedBody>,
    total_bytes: usize,
}

impl BodyCache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn insert(&mut self, request_id: String, bytes: Arc<Vec<u8>>, content_type: Option<&str>) {
        if bytes.len() > MAX_CACHED_BODY_BYTES {
            self.evict_if_present(&request_id);
            self.evict_for_capacity(0);
            self.order.push_back(request_id.clone());
            self.entries.insert(
                request_id,
                CachedBody {
                    bytes: Arc::new(Vec::new()),
                    is_text: false,
                    too_large: true,
                },
            );
            return;
        }

        let is_text = is_text_content_type(content_type);
        let len = bytes.len();
        self.evict_if_present(&request_id);
        self.evict_for_capacity(len);
        self.order.push_back(request_id.clone());
        self.entries.insert(
            request_id,
            CachedBody {
                bytes,
                is_text,
                too_large: false,
            },
        );
        self.total_bytes += len;
    }

    fn evict_if_present(&mut self, request_id: &str) {
        if let Some(old) = self.entries.remove(request_id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
        }
    }

    fn evict_for_capacity(&mut self, incoming: usize) {
        while self.entries.len() >= MAX_BODY_CACHE_ENTRIES
            || self.total_bytes.saturating_add(incoming) > MAX_BODY_CACHE_TOTAL_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
            }
        }
    }

    fn get(&self, request_id: &str) -> Option<Result<(String, bool), EngineError>> {
        let entry = self.entries.get(request_id)?;
        if entry.too_large {
            return Some(Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "the response body is too large to keep".to_string(),
                false,
            )));
        }
        if entry.is_text {
            if let Ok(s) = std::str::from_utf8(&entry.bytes) {
                return Some(Ok((s.to_string(), false)));
            }
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(entry.bytes.as_slice());
        Some(Ok((b64, true)))
    }
}

const MAX_PENDING_NAV_REFERERS: usize = 32;
const PENDING_NAV_REFERER_TTL: Duration = Duration::from_secs(15);
const MAX_PENDING_REDIRECTS: usize = 128;
const PENDING_REDIRECT_TTL: Duration = Duration::from_secs(10);

struct PendingNavReferer {
    id: u64,
    page_id: Option<String>,
    url: String,
    referer: String,
    created_at: Instant,
}

struct PendingNavPage {
    id: u64,
    page_id: String,
    url: String,
    created_at: Instant,
}

struct PendingRedirectEntry {
    page_id: String,
    target_url: String,
    from_request_id: String,
    created_at: Instant,
}

fn merge_extra_header_maps(
    context_headers: &BTreeMap<String, String>,
    page_headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if page_headers.is_empty() {
        return context_headers.clone();
    }
    let mut merged = context_headers.clone();
    for (k, v) in page_headers {
        let existing_keys: Vec<String> = merged
            .keys()
            .filter(|ek| ek.eq_ignore_ascii_case(k))
            .cloned()
            .collect();
        for ek in existing_keys {
            merged.remove(&ek);
        }
        merged.insert(k.clone(), v.clone());
    }
    merged
}

fn normalize_nav_referer_url(raw: &str) -> String {
    let without_frag = strip_url_fragment(raw);
    if let Some(parsed) = parse_http_url(without_frag) {
        parsed.full_url
    } else {
        without_frag.to_string()
    }
}

/// RFC 3986 §5.2.4 `remove_dot_segments`.
fn remove_dot_segments(input: &str) -> String {
    let mut buf = input;
    let mut output: Vec<&str> = Vec::new();
    while !buf.is_empty() {
        if let Some(rest) = buf.strip_prefix("../") {
            buf = rest;
        } else if let Some(rest) = buf.strip_prefix("./") {
            buf = rest;
        } else if buf.starts_with("/./") {
            buf = &buf[2..];
        } else if buf == "/." {
            buf = "/";
        } else if buf.starts_with("/../") {
            buf = &buf[3..];
            output.pop();
        } else if buf == "/.." {
            buf = "/";
            output.pop();
        } else if buf == "." || buf == ".." {
            buf = "";
        } else {
            let search_from = usize::from(buf.starts_with('/'));
            match buf[search_from..].find('/').map(|i| i + search_from) {
                Some(idx) => {
                    output.push(&buf[..idx]);
                    buf = &buf[idx..];
                }
                None => {
                    output.push(buf);
                    buf = "";
                }
            }
        }
    }
    let joined: String = output.concat();
    if joined.is_empty() {
        "/".to_string()
    } else {
        joined
    }
}

fn normalize_path_and_query(path_and_query: &str) -> String {
    match path_and_query.split_once('?') {
        Some((path, query)) => format!("{}?{query}", remove_dot_segments(path)),
        None => remove_dot_segments(path_and_query),
    }
}

fn resolve_redirect_target_url(base: &ParsedUrl, location: &str) -> Option<String> {
    let raw = strip_url_fragment(location).trim();
    if raw.is_empty() || raw.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return None;
    }
    let is_abs_http = (raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("http://"))
        || (raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://"));
    let resolved = if is_abs_http {
        raw.to_string()
    } else if raw.starts_with("//") {
        format!("{}:{}", base.scheme, raw)
    } else if raw.starts_with('/') {
        format!("{}{}", base.origin, raw)
    } else if raw.starts_with('?') {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        format!("{}{base_path}{raw}", base.origin)
    } else if raw
        .split_once(':')
        .is_some_and(|(s, _)| !s.contains('/') && !s.contains('?') && !s.is_empty())
    {
        // Reject non-http(s) schemes such as `javascript:` or `data:`.
        return None;
    } else {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        let dir = match base_path.rfind('/') {
            Some(idx) => &base_path[..=idx],
            None => "/",
        };
        format!("{}{dir}{raw}", base.origin)
    };
    let parsed = parse_http_url(&resolved)?;
    let norm_pq = normalize_path_and_query(&parsed.path_and_query);
    Some(format!("{}{norm_pq}", parsed.origin))
}

fn record_pending_redirect(
    queue: &mut VecDeque<PendingRedirectEntry>,
    page_id: String,
    target_url: String,
    from_request_id: String,
    now: Instant,
) {
    queue.retain(|e| now.duration_since(e.created_at) <= PENDING_REDIRECT_TTL);
    while queue.len() >= MAX_PENDING_REDIRECTS {
        queue.pop_front();
    }
    queue.push_back(PendingRedirectEntry {
        page_id,
        target_url,
        from_request_id,
        created_at: now,
    });
}

fn take_pending_redirect(
    queue: &mut VecDeque<PendingRedirectEntry>,
    page_id: &str,
    target_url: &str,
    now: Instant,
) -> Option<String> {
    queue.retain(|e| now.duration_since(e.created_at) <= PENDING_REDIRECT_TTL);
    let pos = queue
        .iter()
        .position(|e| e.page_id == page_id && e.target_url == target_url)?;
    queue.remove(pos).map(|e| e.from_request_id)
}

struct ProxyState {
    extra_headers: Arc<BTreeMap<String, String>>,
    user_agent: Option<Arc<str>>,
    accept_language: Option<Arc<str>>,
    http_credentials: Option<Arc<HttpCredentialsSpec>>,
    offline: bool,
    pages: Vec<PageRegistration>,
    pending_routes: HashMap<String, oneshot::Sender<RouteResolution>>,
    in_flight: HashMap<u64, InFlightEntry>,
    body_cache: BodyCache,
    pending_nav_referers: VecDeque<PendingNavReferer>,
    next_nav_referer_id: u64,
    pending_nav_pages: VecDeque<PendingNavPage>,
    next_nav_page_id: u64,
    pending_redirects: VecDeque<PendingRedirectEntry>,
}

pub struct ContextProxy {
    port: u16,
    username: String,
    password: String,
    active: AtomicBool,
    state: Arc<Mutex<ProxyState>>,
    upstream_pool: Arc<Mutex<UpstreamPool>>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ContextProxy {
    pub async fn start(
        extra_headers: BTreeMap<String, String>,
        http_credentials: Option<HttpCredentialsSpec>,
        user_agent: Option<String>,
    ) -> Result<Arc<Self>, EngineError> {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("failed to bind WebKit context proxy on 127.0.0.1:0: {e}"),
                true,
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| EngineError::Internal(format!("proxy local_addr failed: {e}")))?
            .port();

        let username = "pr".to_string();
        let password = generate_random_token();
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
        );

        let state = Arc::new(Mutex::new(ProxyState {
            extra_headers: Arc::new(extra_headers),
            user_agent: user_agent.map(|ua| Arc::<str>::from(sanitize_header_value(&ua))),
            accept_language: None,
            http_credentials: http_credentials.map(Arc::new),
            offline: false,
            pages: Vec::new(),
            pending_routes: HashMap::new(),
            in_flight: HashMap::new(),
            body_cache: BodyCache::new(),
            pending_nav_referers: VecDeque::new(),
            next_nav_referer_id: 1,
            pending_nav_pages: VecDeque::new(),
            next_nav_page_id: 1,
            pending_redirects: VecDeque::new(),
        }));
        let upstream_pool = Arc::new(Mutex::new(UpstreamPool::default()));

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let req_counter = Arc::new(AtomicU64::new(1));
        let route_counter = Arc::new(AtomicU64::new(1));

        let loop_state = Arc::clone(&state);
        let loop_pool = Arc::clone(&upstream_pool);
        let loop_auth = Arc::new(expected_auth);
        let loop_shutdown = shutdown_rx.clone();
        let accept_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let _ = stream.set_nodelay(true);
                                let st = Arc::clone(&loop_state);
                                let pool = Arc::clone(&loop_pool);
                                let auth = Arc::clone(&loop_auth);
                                let rc = Arc::clone(&req_counter);
                                let rtc = Arc::clone(&route_counter);
                                let srx = loop_shutdown.clone();
                                tokio::spawn(async move {
                                    handle_client_connection(stream, st, pool, auth, rc, rtc, srx).await;
                                });
                            }
                            Err(e) => {
                                debug!("webkit proxy accept error: {e}");
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            port,
            username,
            password,
            active: AtomicBool::new(false),
            state,
            upstream_pool,
            shutdown_tx,
            accept_task: Mutex::new(Some(accept_handle)),
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::SeqCst);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub async fn register_page(
        &self,
        page_id: &str,
        events_tx: broadcast::Sender<EngineRawEvent>,
        route_sink: Arc<Mutex<PageRouteSink>>,
    ) {
        let mut st = self.state.lock().await;
        st.pages.retain(|p| p.page_id != page_id);
        st.pages.push(PageRegistration {
            page_id: page_id.to_string(),
            events_tx,
            route_sink,
            patterns: Vec::new(),
            page_extra_headers: BTreeMap::new(),
        });
    }

    pub async fn unregister_page(&self, page_id: &str) {
        let mut st = self.state.lock().await;
        st.pages.retain(|p| p.page_id != page_id);
        st.pending_redirects.retain(|e| e.page_id != page_id);
        st.pending_nav_referers
            .retain(|e| e.page_id.as_deref() != Some(page_id));
        st.pending_nav_pages.retain(|e| e.page_id != page_id);
    }

    pub async fn set_extra_headers(&self, headers: BTreeMap<String, String>) {
        let mut st = self.state.lock().await;
        st.extra_headers = Arc::new(headers);
    }

    pub async fn set_page_extra_headers(&self, page_id: &str, headers: BTreeMap<String, String>) {
        let mut st = self.state.lock().await;
        if let Some(page) = st.pages.iter_mut().find(|p| p.page_id == page_id) {
            page.page_extra_headers = headers;
        }
    }

    pub async fn set_http_credentials(&self, creds: Option<HttpCredentialsSpec>) {
        {
            let mut st = self.state.lock().await;
            st.http_credentials = creds.map(Arc::new);
        }
        self.upstream_pool.lock().await.clear();
    }

    /// Registers a one-shot navigation `Referer` override for `url` so `http://` navigations
    /// through `ContextProxy` carry the requested `Referer` even when `WKWebView` strips or
    /// omits it (e.g. `https://` -> `http://` downgrade or child-frame `window.location.href`).
    pub async fn register_nav_referer(
        &self,
        page_id: Option<&str>,
        url: &str,
        referer: &str,
    ) -> u64 {
        let mut st = self.state.lock().await;
        let now = Instant::now();
        st.pending_nav_referers
            .retain(|entry| now.duration_since(entry.created_at) <= PENDING_NAV_REFERER_TTL);
        while st.pending_nav_referers.len() >= MAX_PENDING_NAV_REFERERS {
            st.pending_nav_referers.pop_front();
        }
        let id = st.next_nav_referer_id;
        st.next_nav_referer_id = st.next_nav_referer_id.wrapping_add(1).max(1);
        st.pending_nav_referers.push_back(PendingNavReferer {
            id,
            page_id: page_id.map(ToString::to_string),
            url: normalize_nav_referer_url(url),
            referer: sanitize_header_value(referer),
            created_at: now,
        });
        id
    }

    pub async fn clear_nav_referer(&self, id: u64) {
        let mut st = self.state.lock().await;
        st.pending_nav_referers.retain(|entry| entry.id != id);
    }

    /// Registers a one-shot pending document navigation page hint so multi-page contexts attribute
    /// `page.goto()` / `reload()` requests (and per-page `extraHTTPHeaders`) to the initiating tab
    /// even when multiple tabs load the same URL.
    pub async fn register_pending_nav_page(&self, page_id: &str, url: &str) -> u64 {
        let mut st = self.state.lock().await;
        let now = Instant::now();
        st.pending_nav_pages
            .retain(|entry| now.duration_since(entry.created_at) <= PENDING_NAV_REFERER_TTL);
        while st.pending_nav_pages.len() >= MAX_PENDING_NAV_REFERERS {
            st.pending_nav_pages.pop_front();
        }
        let id = st.next_nav_page_id;
        st.next_nav_page_id = st.next_nav_page_id.wrapping_add(1).max(1);
        st.pending_nav_pages.push_back(PendingNavPage {
            id,
            page_id: page_id.to_string(),
            url: normalize_nav_referer_url(url),
            created_at: now,
        });
        id
    }

    pub async fn clear_pending_nav_page(&self, id: u64) {
        let mut st = self.state.lock().await;
        st.pending_nav_pages.retain(|entry| entry.id != id);
    }

    pub async fn set_emulated_locale(&self, locale: Option<&str>) {
        let header = locale.and_then(accept_language_for_locale).map(Arc::<str>::from);
        let mut st = self.state.lock().await;
        st.accept_language = header;
    }

    pub async fn set_offline(&self, offline: bool) {
        let mut st = self.state.lock().await;
        st.offline = offline;
    }

    pub async fn set_page_patterns(&self, page_id: &str, patterns: Vec<String>) {
        let mut st = self.state.lock().await;
        if let Some(page) = st.pages.iter_mut().find(|p| p.page_id == page_id) {
            page.patterns = patterns;
        }
    }

    pub async fn resolve_route(&self, intercept_id: &str, resolution: RouteResolution) -> bool {
        let tx = {
            let mut st = self.state.lock().await;
            st.pending_routes.remove(intercept_id)
        };
        if let Some(sender) = tx {
            let _ = sender.send(resolution);
            true
        } else {
            false
        }
    }

    pub async fn get_response_body(&self, request_id: &str) -> Option<Result<(String, bool), EngineError>> {
        let st = self.state.lock().await;
        st.body_cache.get(request_id)
    }

    pub async fn in_flight_descriptions(&self, ignore: &GlobSetMatcher) -> Vec<String> {
        let st = self.state.lock().await;
        let now = Instant::now();
        st.in_flight
            .values()
            .filter(|entry| {
                if entry.cross_site && now.duration_since(entry.started_at) >= CROSS_SITE_SETTLE_CAP {
                    return false;
                }
                !ignore.is_match(&entry.url)
            })
            .map(|entry| entry.desc.clone())
            .collect()
    }

    pub async fn shutdown(&self) {
        self.active.store(false, Ordering::SeqCst);
        let _ = self.shutdown_tx.send(true);
        {
            let mut st = self.state.lock().await;
            for (_, tx) in st.pending_routes.drain() {
                let _ = tx.send(RouteResolution::Abort {
                    error_reason: Some("Context disposed".to_string()),
                });
            }
            st.in_flight.clear();
            st.pages.clear();
            st.pending_redirects.clear();
            st.pending_nav_referers.clear();
            st.pending_nav_pages.clear();
        }
        self.upstream_pool.lock().await.clear();
        let handle = self.accept_task.lock().await.take();
        if let Some(h) = handle {
            let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
        }
    }
}

impl Drop for ContextProxy {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

fn generate_random_token() -> String {
    let mut bytes = [0u8; 32];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read as _;
            f.read_exact(&mut bytes)
        })
        .is_ok();
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let mix = nanos ^ (pid << 64);
        let le = mix.to_le_bytes();
        bytes[..16].copy_from_slice(&le);
        bytes[16..].copy_from_slice(&le);
    }
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn accept_language_for_locale(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('_', "-");
    if let Some((base, _)) = normalized.split_once('-') {
        if !base.is_empty() && !base.eq_ignore_ascii_case(&normalized) {
            return Some(format!("{normalized},{base};q=0.9"));
        }
    }
    Some(normalized)
}

fn is_text_content_type(ct: Option<&str>) -> bool {
    let Some(ct) = ct else {
        return false;
    };
    let lower = ct.to_ascii_lowercase();
    lower.starts_with("text/")
        || lower.contains("json")
        || lower.contains("xml")
        || lower.contains("javascript")
        || lower.contains("ecmascript")
        || lower.contains("x-www-form-urlencoded")
}

#[derive(Debug)]
struct HttpRequestHead {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

#[derive(Debug)]
struct HttpResponseHead {
    version: String,
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
}

struct ParsedUrl {
    scheme: &'static str,
    host: String,
    port: u16,
    path_and_query: String,
    host_header: String,
    origin: String,
    full_url: String,
}

fn is_valid_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn sanitize_header_value(val: &str) -> String {
    if !val.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return val.to_string();
    }
    val.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

fn parse_http_url(raw: &str) -> Option<ParsedUrl> {
    if raw.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return None;
    }
    let (scheme, rest) = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("http://") {
        ("http", &raw[7..])
    } else if raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://") {
        ("https", &raw[8..])
    } else {
        return None;
    };
    let slash_idx = rest.find('/');
    let query_idx = rest.find('?');
    let (authority, path_and_query) = match (slash_idx, query_idx) {
        (Some(s), Some(q)) if q < s => (&rest[..q], format!("/{}", &rest[q..])),
        (Some(s), _) => (&rest[..s], rest[s..].to_string()),
        (None, Some(q)) => (&rest[..q], format!("/{}", &rest[q..])),
        (None, None) => (rest, "/".to_string()),
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (raw_host, port) = split_host_port(authority, default_port)?;
    let host = raw_host.to_ascii_lowercase();
    let host_header = if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let origin = format!("{scheme}://{host_header}");
    let full_url = format!("{origin}{path_and_query}");
    Some(ParsedUrl {
        scheme,
        host,
        port,
        path_and_query,
        host_header,
        origin,
        full_url,
    })
}

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = format!("[{}]", &rest[..end]);
        let after = &rest[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().ok()?
        } else {
            default_port
        };
        return Some((host, port));
    }
    if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Some((h.to_string(), port));
        }
    }
    Some((authority.to_string(), default_port))
}

fn normalize_origin(raw: &str) -> Option<String> {
    parse_http_url(raw.trim()).map(|p| p.origin.to_ascii_lowercase())
}

fn credentials_match_origin(creds: &HttpCredentialsSpec, req_origin: &str) -> bool {
    let Some(ref filter) = creds.origin else {
        return true;
    };
    let expected = normalize_origin(filter)
        .unwrap_or_else(|| filter.trim().trim_end_matches('/').to_ascii_lowercase());
    !expected.is_empty() && expected == req_origin.to_ascii_lowercase()
}

fn basic_auth_header(username: &str, password: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    format!("Basic {encoded}")
}

fn get_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Builds the outgoing request header list for `RouteResolution::Continue { headers: Some(h) }`:
/// - filters invalid header tokens and hop-by-hop proxy auth/connection headers,
/// - preserves incoming `Cookie` headers on same-origin continuations when `next_headers` omits
///   `cookie` (matching Chromium CDP/Playwright) without resurrecting deleted headers,
/// - ensures `Host` is present for the target host.
fn build_continued_headers(
    incoming_headers: &[(String, String)],
    next_headers: std::collections::BTreeMap<String, String>,
    original_host: &str,
    target_host: &str,
) -> Vec<(String, String)> {
    let incoming_cookies: Vec<(String, String)> =
        if target_host.eq_ignore_ascii_case(original_host) {
            incoming_headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("cookie"))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
    let mut next_vec: Vec<(String, String)> = next_headers
        .into_iter()
        .filter(|(k, _)| {
            is_valid_token(k)
                && !k.eq_ignore_ascii_case("proxy-authorization")
                && !k.eq_ignore_ascii_case("proxy-connection")
        })
        .map(|(k, v)| (k, sanitize_header_value(&v)))
        .collect();
    if !has_header(&next_vec, "cookie") {
        next_vec.extend(incoming_cookies);
    }
    if !has_header(&next_vec, "host") {
        next_vec.push(("Host".to_string(), target_host.to_string()));
    }
    next_vec
}

fn apply_route_continue_headers(
    headers: &mut Vec<(String, String)>,
    next_headers: Option<std::collections::BTreeMap<String, String>>,
    original_origin: &str,
    target_origin: &str,
    original_host: &str,
    target_host: &str,
) {
    if let Some(h) = next_headers {
        *headers = build_continued_headers(headers, h, original_host, target_host);
    } else if !target_origin.eq_ignore_ascii_case(original_origin) {
        remove_header(headers, "cookie");
        remove_header(headers, "authorization");
    }
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    let mut replaced = false;
    headers.retain_mut(|(k, v)| {
        if k.eq_ignore_ascii_case(name) {
            if !replaced {
                *v = value.clone();
                replaced = true;
                true
            } else {
                false
            }
        } else {
            true
        }
    });
    if !replaced {
        headers.push((name.to_string(), value));
    }
}

fn remove_header(headers: &mut Vec<(String, String)>, name: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
}

fn headers_to_telemetry_map(headers: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in headers {
        if out.len() >= MAX_TELEMETRY_HEADERS {
            break;
        }
        let lower = k.to_ascii_lowercase();
        let clipped = clip_str(v, MAX_TELEMETRY_HEADER_VALUE);
        if let Some(existing) = out.get_mut(&lower) {
            let sep = if lower == "set-cookie" { "\n" } else { ", " };
            if existing.len() + sep.len() + clipped.len() <= MAX_TELEMETRY_HEADER_VALUE {
                existing.push_str(sep);
                existing.push_str(&clipped);
            }
        } else {
            out.insert(lower, clipped);
        }
    }
    out
}

fn clip_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn post_data_preview(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    let slice = &body[..body.len().min(MAX_TELEMETRY_POST_BYTES)];
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn infer_resource_type(headers: &[(String, String)], url: &str) -> String {
    if get_header(headers, "upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) {
        return "websocket".to_string();
    }
    if let Some(dest) = get_header(headers, "sec-fetch-dest") {
        match dest.to_ascii_lowercase().as_str() {
            "document" | "iframe" | "frame" => return "document".to_string(),
            "style" => return "stylesheet".to_string(),
            "script" | "worker" | "sharedworker" | "serviceworker" => return "script".to_string(),
            "image" => return "image".to_string(),
            "font" => return "font".to_string(),
            "audio" | "video" | "track" => return "media".to_string(),
            "manifest" => return "manifest".to_string(),
            "empty" => {
                if get_header(headers, "accept")
                    .is_some_and(|a| a.to_ascii_lowercase().contains("text/event-stream"))
                {
                    return "eventsource".to_string();
                }
                if get_header(headers, "x-requested-with")
                    .is_some_and(|v| v.eq_ignore_ascii_case("xmlhttprequest"))
                {
                    return "xhr".to_string();
                }
                return "fetch".to_string();
            }
            _ => {}
        }
    }
    if let Some(accept) = get_header(headers, "accept") {
        let lower = accept.to_ascii_lowercase();
        if lower.contains("text/event-stream") {
            return "eventsource".to_string();
        }
        if lower.contains("text/html") {
            return "document".to_string();
        }
        if lower.contains("text/css") {
            return "stylesheet".to_string();
        }
        if lower.starts_with("image/") || lower.contains("image/webp") || lower.contains("image/png") {
            return "image".to_string();
        }
    }
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".css") {
        "stylesheet".to_string()
    } else if path.ends_with(".js") || path.ends_with(".mjs") || path.ends_with(".cjs") {
        "script".to_string()
    } else if path.ends_with(".png")
        || path.ends_with(".jpg")
        || path.ends_with(".jpeg")
        || path.ends_with(".gif")
        || path.ends_with(".webp")
        || path.ends_with(".svg")
        || path.ends_with(".ico")
        || path.ends_with(".avif")
        || path.ends_with(".bmp")
    {
        "image".to_string()
    } else if path.ends_with(".woff")
        || path.ends_with(".woff2")
        || path.ends_with(".ttf")
        || path.ends_with(".otf")
        || path.ends_with(".eot")
    {
        "font".to_string()
    } else if path.ends_with(".mp4")
        || path.ends_with(".webm")
        || path.ends_with(".mp3")
        || path.ends_with(".wav")
        || path.ends_with(".ogg")
    {
        "media".to_string()
    } else if path.ends_with(".html") || path.ends_with(".htm") {
        "document".to_string()
    } else {
        "fetch".to_string()
    }
}

/// Wildcard matcher matching PlayRight's URL route patterns (`*` = any sequence, `?` = any char).
pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    if pattern.is_empty() || pattern == "*" || pattern == "**" {
        return true;
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn status_reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "OK",
    }
}

async fn read_line_limited<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut String,
    max_bytes: usize,
) -> std::io::Result<usize> {
    buf.clear();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_line(buf).await?;
    if n > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "HTTP line exceeds limit",
        ));
    }
    Ok(n)
}

async fn read_request_head<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<Option<HttpRequestHead>> {
    let mut line = String::new();
    let mut total = 0usize;
    loop {
        let remaining = MAX_HEADER_BLOCK_BYTES.saturating_sub(total);
        if remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request line too large",
            ));
        }
        let n = read_line_limited(reader, &mut line, remaining).await?;
        if n == 0 {
            return Ok(None);
        }
        total += n;
        if line != "\r\n" && line != "\n" {
            break;
        }
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.splitn(3, ' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    if !is_valid_token(&method) || target.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed request line",
        ));
    }

    let mut headers = Vec::new();
    loop {
        let remaining = MAX_HEADER_BLOCK_BYTES.saturating_sub(total);
        if remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
        let n = read_line_limited(reader, &mut line, remaining).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF before end of headers",
            ));
        }
        total += n;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    Ok(Some(HttpRequestHead {
        method,
        target,
        version,
        headers,
    }))
}

async fn read_response_head<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<HttpResponseHead> {
    let mut line = String::new();
    let mut total = 0usize;
    let n = read_line_limited(reader, &mut line, MAX_HEADER_BLOCK_BYTES).await?;
    if n == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "upstream closed before status line",
        ));
    }
    total += n;
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.splitn(3, ' ');
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid status code")
        })?;
    let reason = parts
        .next()
        .map(sanitize_header_value)
        .unwrap_or_else(|| status_reason(status).to_string());

    let mut headers = Vec::new();
    loop {
        let remaining = MAX_HEADER_BLOCK_BYTES.saturating_sub(total);
        if remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "response headers too large",
            ));
        }
        let n = read_line_limited(reader, &mut line, remaining).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF before end of response headers",
            ));
        }
        total += n;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    Ok(HttpResponseHead {
        version,
        status,
        reason,
        headers,
    })
}

async fn read_chunked_body<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut line = String::new();
    loop {
        let n = read_line_limited(reader, &mut line, 4096).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF before chunked terminator",
            ));
        }
        let size_str = line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid chunk size")
        })?;
        if size == 0 {
            let mut trailer_total = 0usize;
            loop {
                let remaining = MAX_HEADER_BLOCK_BYTES.saturating_sub(trailer_total);
                if remaining == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "chunked trailers too large",
                    ));
                }
                let tn = read_line_limited(reader, &mut line, remaining).await?;
                if tn == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF in chunked trailers",
                    ));
                }
                trailer_total += tn;
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "chunked body exceeds limit",
            ));
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..]).await?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).await?;
        if crlf != *b"\r\n" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid chunked body CRLF terminator",
            ));
        }
    }
    Ok(out)
}

async fn read_body<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    headers: &[(String, String)],
    max_bytes: usize,
    read_to_eof_if_unsized: bool,
) -> std::io::Result<Vec<u8>> {
    if let Some(te) = get_header(headers, "transfer-encoding") {
        if te.to_ascii_lowercase().contains("chunked") {
            return read_chunked_body(reader, max_bytes).await;
        }
    }
    if let Some(cl) = get_header(headers, "content-length") {
        if let Ok(len) = cl.trim().parse::<usize>() {
            if len > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "body exceeds limit",
                ));
            }
            let mut buf = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut buf).await?;
            }
            return Ok(buf);
        }
    }
    if read_to_eof_if_unsized {
        let mut buf = Vec::new();
        let mut limited = reader.take((max_bytes + 1) as u64);
        limited.read_to_end(&mut buf).await?;
        if buf.len() > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsized body exceeds limit",
            ));
        }
        return Ok(buf);
    }
    Ok(Vec::new())
}

fn looks_like_http_method(prefix: &[u8]) -> bool {
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"DELETE ",
        b"HEAD ",
        b"OPTIONS ",
        b"PATCH ",
        b"TRACE ",
    ];
    METHODS.iter().any(|m| prefix.starts_with(m))
}

#[derive(Clone, Copy, Default)]
struct TelemetryAttribution<'a> {
    preferred_page_id: Option<&'a str>,
    referer: Option<&'a str>,
    origin: Option<&'a str>,
    url: Option<&'a str>,
}

fn strip_url_fragment(raw: &str) -> &str {
    raw.split('#').next().unwrap_or(raw).trim()
}

fn score_page_attribution(
    committed_url: Option<&str>,
    referer: Option<&str>,
    origin: Option<&str>,
    req_url: Option<&str>,
) -> u8 {
    let Some(committed) = committed_url.map(strip_url_fragment).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let committed_origin = normalize_origin(committed);
    if let Some(ref_raw) = referer.map(strip_url_fragment).filter(|s| !s.is_empty()) {
        if committed == ref_raw {
            return 4;
        }
        if let (Some(co), Some(ro)) = (&committed_origin, normalize_origin(ref_raw)) {
            if co == &ro {
                return 3;
            }
        }
    }
    if let Some(orig_raw) = origin.map(str::trim).filter(|s| !s.is_empty()) {
        if let (Some(co), Some(oo)) = (&committed_origin, normalize_origin(orig_raw)) {
            if co == &oo {
                return 2;
            }
        }
    }
    if let Some(url_raw) = req_url.map(strip_url_fragment).filter(|s| !s.is_empty()) {
        if committed == url_raw {
            return 1;
        }
        if let (Some(co), Some(uo)) = (&committed_origin, normalize_origin(url_raw)) {
            if co == &uo {
                return 1;
            }
        }
    }
    0
}

async fn select_attributed_page_scored(
    state: &Arc<Mutex<ProxyState>>,
    route_url_filter: Option<&str>,
    hint: TelemetryAttribution<'_>,
) -> Option<(String, broadcast::Sender<EngineRawEvent>, Arc<Mutex<PageRouteSink>>, u8)> {
    let candidates: Vec<(String, broadcast::Sender<EngineRawEvent>, Arc<Mutex<PageRouteSink>>)> = {
        let st = state.lock().await;
        if let Some(preferred) = hint.preferred_page_id {
            if let Some(p) = st.pages.iter().find(|p| {
                p.page_id == preferred
                    && route_url_filter
                        .is_none_or(|url| p.patterns.iter().any(|pat| wildcard_match(pat, url)))
            }) {
                return Some((
                    p.page_id.clone(),
                    p.events_tx.clone(),
                    Arc::clone(&p.route_sink),
                    5,
                ));
            }
        }
        st.pages
            .iter()
            .filter(|p| {
                route_url_filter.is_none_or(|url| p.patterns.iter().any(|pat| wildcard_match(pat, url)))
            })
            .map(|p| (p.page_id.clone(), p.events_tx.clone(), Arc::clone(&p.route_sink)))
            .collect()
    };

    if candidates.len() <= 1 {
        return candidates
            .into_iter()
            .next()
            .map(|(id, tx, sink)| (id, tx, sink, 1));
    }

    let mut best_idx = 0usize;
    let mut best_score = 0u8;
    let mut best_seq = 0u64;
    for (idx, (_, _, sink)) in candidates.iter().enumerate() {
        let committed = { sink.lock().await.committed_url.clone() };
        let (url_opt, seq) = match committed.as_ref() {
            Some((u, s)) => (Some(u.as_str()), *s),
            None => (None, 0),
        };
        let score = score_page_attribution(url_opt, hint.referer, hint.origin, hint.url);
        if score > best_score || (score == best_score && score > 0 && seq > best_seq) {
            best_score = score;
            best_seq = seq;
            best_idx = idx;
        }
    }

    // M-6: when no Referer/Origin/committed_url matched (e.g. cross-origin document redirect on a
    // second tab), check `pending_redirects` for a unique unexpired entry matching `hint.url`.
    if best_score == 0 {
        if let Some(target_url) = hint.url {
            let unique_redirect_page: Option<String> = {
                let mut st = state.lock().await;
                let now = Instant::now();
                st.pending_redirects
                    .retain(|e| now.duration_since(e.created_at) <= PENDING_REDIRECT_TTL);
                let mut found: Option<String> = None;
                let mut ambiguous = false;
                for e in &st.pending_redirects {
                    if e.target_url == target_url
                        && candidates.iter().any(|(cid, _, _)| cid == &e.page_id)
                    {
                        match &found {
                            None => found = Some(e.page_id.clone()),
                            Some(prev) if prev == &e.page_id => {}
                            Some(_) => {
                                ambiguous = true;
                                break;
                            }
                        }
                    }
                }
                if ambiguous { None } else { found }
            };
            if let Some(pid) = unique_redirect_page {
                if let Some(idx) = candidates.iter().position(|(cid, _, _)| cid == &pid) {
                    best_idx = idx;
                    best_score = 1;
                }
            }
        }
    }

    candidates
        .into_iter()
        .nth(best_idx)
        .map(|(id, tx, sink)| (id, tx, sink, best_score))
}

async fn select_attributed_page(
    state: &Arc<Mutex<ProxyState>>,
    route_url_filter: Option<&str>,
    hint: TelemetryAttribution<'_>,
) -> Option<(String, broadcast::Sender<EngineRawEvent>, Arc<Mutex<PageRouteSink>>)> {
    select_attributed_page_scored(state, route_url_filter, hint)
        .await
        .map(|(id, tx, sink, _)| (id, tx, sink))
}

async fn emit_telemetry_attributed(
    state: &Arc<Mutex<ProxyState>>,
    hint: TelemetryAttribution<'_>,
    kind: TelemetryEventKind,
) {
    // Emit to the single best-attributed registered page so multi-page contexts route telemetry
    // to the issuing page without duplicating `context.on('request'/'response')` N times.
    if let Some((_, tx, _)) = select_attributed_page(state, None, hint).await {
        let _ = tx.send(EngineRawEvent::Telemetry(kind));
    }
}

/// Apply Playwright-compatible CORS headers when a cross-origin request is fulfilled via
/// `route.fulfill(...)` without explicit CORS headers (`#207` parity).
fn apply_cors_fulfill_headers(
    req_method: &str,
    req_headers: &[(String, String)],
    target_origin: &str,
    resp_headers: &mut Vec<(String, String)>,
) {
    let Some(req_origin_raw) = get_header(req_headers, "origin")
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
    else {
        return;
    };
    let req_origin_norm = normalize_origin(req_origin_raw);
    let target_origin_norm = normalize_origin(target_origin);
    if let (Some(ro), Some(to)) = (&req_origin_norm, &target_origin_norm) {
        if ro == to {
            return;
        }
    } else if req_origin_raw.eq_ignore_ascii_case(target_origin) {
        return;
    }

    if !has_header(resp_headers, "access-control-allow-origin") {
        resp_headers.push((
            "Access-Control-Allow-Origin".to_string(),
            sanitize_header_value(req_origin_raw),
        ));
        if !has_header(resp_headers, "access-control-allow-credentials") {
            resp_headers.push((
                "Access-Control-Allow-Credentials".to_string(),
                "true".to_string(),
            ));
        }
        if let Some((_, existing_vary)) = resp_headers
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case("vary"))
        {
            if !existing_vary
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("origin"))
            {
                if existing_vary.trim().is_empty() {
                    *existing_vary = "Origin".to_string();
                } else {
                    existing_vary.push_str(", Origin");
                }
            }
        } else {
            resp_headers.push(("Vary".to_string(), "Origin".to_string()));
        }
    }

    if req_method.eq_ignore_ascii_case("OPTIONS")
        && get_header(req_headers, "access-control-request-method").is_some()
    {
        if !has_header(resp_headers, "access-control-allow-methods") {
            let acrm = get_header(req_headers, "access-control-request-method")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(sanitize_header_value)
                .unwrap_or_else(|| "GET, POST, PUT, PATCH, DELETE, OPTIONS, HEAD".to_string());
            resp_headers.push(("Access-Control-Allow-Methods".to_string(), acrm));
        }
        if !has_header(resp_headers, "access-control-allow-headers") {
            if let Some(acrh) = get_header(req_headers, "access-control-request-headers")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                resp_headers.push((
                    "Access-Control-Allow-Headers".to_string(),
                    sanitize_header_value(acrh),
                ));
            }
        }
    }
}

async fn handle_client_connection(
    mut stream: TcpStream,
    state: Arc<Mutex<ProxyState>>,
    upstream_pool: Arc<Mutex<UpstreamPool>>,
    expected_auth: Arc<String>,
    req_counter: Arc<AtomicU64>,
    route_counter: Arc<AtomicU64>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut reader = BufReader::new(&mut stream);
    let mut conn_authed = false;
    let mut default_authority: Option<String> = None;

    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        let head = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            res = read_request_head(&mut reader) => {
                match res {
                    Ok(Some(h)) => h,
                    Ok(None) | Err(_) => return,
                }
            }
        };

        if !conn_authed {
            let provided = get_header(&head.headers, "proxy-authorization").unwrap_or("");
            if !ct_eq(provided.as_bytes(), expected_auth.as_bytes()) {
                let _ = reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                          Proxy-Authenticate: Basic realm=\"playright\"\r\n\
                          Content-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    )
                    .await;
                return;
            }
            conn_authed = true;
        }

        if head.method.eq_ignore_ascii_case("CONNECT") {
            let authority = head.target.clone();
            let offline = { state.lock().await.offline };
            if offline {
                let connect_url = format!("https://{authority}");
                emit_telemetry_attributed(
                    &state,
                    TelemetryAttribution {
                        url: Some(&connect_url),
                        ..Default::default()
                    },
                    TelemetryEventKind::RequestFailed {
                        method: "CONNECT".to_string(),
                        url: connect_url.clone(),
                        error_text: "net::ERR_INTERNET_DISCONNECTED".to_string(),
                        request_id: None,
                        detail: NetworkDetail::default(),
                    },
                )
                .await;
                let _ = reader
                    .get_mut()
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\n\
                          Content-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    )
                    .await;
                return;
            }

            if reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_err()
            {
                return;
            }
            let _ = reader.get_mut().flush().await;

            // Inspect the first tunneled bytes: plain HTTP inside CONNECT goes through our full
            // interception pipeline; TLS/other protocols are tunneled transparently.
            let peek_bytes = tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                    Vec::new()
                }
                res = tokio::time::timeout(CONNECT_PEEK_TIMEOUT, reader.fill_buf()) => {
                    match res {
                        Ok(Ok(b)) if !b.is_empty() => b[..b.len().min(16)].to_vec(),
                        _ => return,
                    }
                }
            };

            if looks_like_http_method(&peek_bytes) {
                default_authority = Some(authority);
                continue;
            }

            // Passthrough TCP/TLS tunnel (HTTPS / WSS).
            let buffered = reader.buffer().to_vec();
            let buf_len = buffered.len();
            reader.consume(buf_len);
            let client_stream = reader.into_inner();
            let Ok(Ok(mut upstream)) = tokio::time::timeout(
                UPSTREAM_CONNECT_TIMEOUT,
                TcpStream::connect(&authority),
            )
            .await
            else {
                return;
            };
            let _ = upstream.set_nodelay(true);
            if !buffered.is_empty() && upstream.write_all(&buffered).await.is_err() {
                return;
            }
            drop(buffered);
            let _ = tokio::select! {
                biased;
                _ = shutdown_rx.changed() => Ok((0, 0)),
                res = tokio::io::copy_bidirectional(client_stream, &mut upstream) => res,
            };
            return;
        }

        let req_body = tokio::select! {
            biased;
            _ = shutdown_rx.changed() => return,
            res = read_body(&mut reader, &head.headers, MAX_REQUEST_BODY_BYTES, false) => {
                match res {
                    Ok(b) => b,
                    Err(_) => return,
                }
            }
        };

        let ctx = HttpExchangeCtx {
            state: &state,
            upstream_pool: &upstream_pool,
            req_counter: &req_counter,
            route_counter: &route_counter,
            shutdown_rx: &mut shutdown_rx,
            default_authority: default_authority.as_deref(),
        };
        let outcome = handle_http_request(&mut reader, head, req_body, ctx).await;
        match outcome {
            ExchangeOutcome::KeepAlive => continue,
            ExchangeOutcome::Close => return,
            ExchangeOutcome::UpgradeWebSocket(mut upstream, initial_upstream_bytes) => {
                let client_buffered = reader.buffer().to_vec();
                let cblen = client_buffered.len();
                reader.consume(cblen);
                let client_stream = reader.into_inner();
                if !initial_upstream_bytes.is_empty()
                    && client_stream.write_all(&initial_upstream_bytes).await.is_err()
                {
                    return;
                }
                if !client_buffered.is_empty()
                    && upstream.write_all(&client_buffered).await.is_err()
                {
                    return;
                }
                let _ = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => Ok((0, 0)),
                    res = tokio::io::copy_bidirectional(client_stream, &mut upstream) => res,
                };
                return;
            }
        }
    }
}

struct HttpExchangeCtx<'a> {
    state: &'a Arc<Mutex<ProxyState>>,
    upstream_pool: &'a Arc<Mutex<UpstreamPool>>,
    req_counter: &'a Arc<AtomicU64>,
    route_counter: &'a Arc<AtomicU64>,
    shutdown_rx: &'a mut watch::Receiver<bool>,
    default_authority: Option<&'a str>,
}

enum ExchangeOutcome {
    KeepAlive,
    Close,
    UpgradeWebSocket(TcpStream, Vec<u8>),
}

async fn handle_http_request(
    reader: &mut BufReader<&mut TcpStream>,
    head: HttpRequestHead,
    mut body: Vec<u8>,
    ctx: HttpExchangeCtx<'_>,
) -> ExchangeOutcome {
    let mut method = head.method;
    let mut headers = head.headers;
    let client_wants_close = get_header(&headers, "connection")
        .is_some_and(|v| v.to_ascii_lowercase().contains("close"))
        || head.version == "HTTP/1.0";

    // Strip proxy hop-by-hop headers before forwarding or exposing to routes/telemetry.
    remove_header(&mut headers, "proxy-authorization");
    remove_header(&mut headers, "proxy-connection");

    let raw_full_url = if head.target.starts_with("http://") || head.target.starts_with("https://") {
        head.target.clone()
    } else {
        let host_hdr = get_header(&headers, "host")
            .or(ctx.default_authority)
            .unwrap_or("");
        if host_hdr.is_empty() {
            return ExchangeOutcome::Close;
        }
        if head.target.starts_with('/') {
            format!("http://{host_hdr}{}", head.target)
        } else {
            format!("http://{host_hdr}/{}", head.target)
        }
    };

    let Some(mut parsed) = parse_http_url(&raw_full_url) else {
        return ExchangeOutcome::Close;
    };

    let resource_type = infer_resource_type(&headers, &parsed.full_url);
    let is_websocket = resource_type == "websocket";
    let is_doc_get = method.eq_ignore_ascii_case("GET") && resource_type == "document";
    let incoming_referer = get_header(&headers, "referer").map(ToString::to_string);
    let req_origin_hdr = get_header(&headers, "origin").map(ToString::to_string);
    let target_norm = normalize_nav_referer_url(&parsed.full_url);

    // Pop any pending document navigation page hint for this exact URL so multi-page contexts
    // attribute top-level `goto`/`reload` (and page-scoped extraHTTPHeaders) to the initiating tab.
    let pending_nav_page_id: Option<String> = if is_doc_get {
        let mut st = ctx.state.lock().await;
        if st.pending_nav_pages.is_empty() {
            None
        } else {
            let now = Instant::now();
            st.pending_nav_pages
                .retain(|entry| now.duration_since(entry.created_at) <= PENDING_NAV_REFERER_TTL);
            if let Some(pos) = st
                .pending_nav_pages
                .iter()
                .position(|entry| entry.url == target_norm)
            {
                st.pending_nav_pages.remove(pos).map(|e| e.page_id)
            } else {
                None
            }
        }
    } else {
        None
    };

    // Resolve attributed page up front (before injecting page-scoped headers or popping nav referer).
    let initial_attr = select_attributed_page_scored(
        ctx.state,
        None,
        TelemetryAttribution {
            preferred_page_id: pending_nav_page_id.as_deref(),
            referer: incoming_referer.as_deref(),
            origin: req_origin_hdr.as_deref(),
            url: Some(&parsed.full_url),
        },
    )
    .await;
    let mut resolved_page_id = initial_attr.as_ref().map(|(id, _, _, _)| id.clone());
    let attr_score = initial_attr.as_ref().map_or(0, |(_, _, _, s)| *s);

    // Snapshot context-level + page-level network settings under one lock.
    let (effective_headers, user_agent, accept_lang, http_creds, offline, pending_nav_referer) = {
        let mut st = ctx.state.lock().await;
        let nav_referer = if is_doc_get && !st.pending_nav_referers.is_empty() {
            let now = Instant::now();
            st.pending_nav_referers
                .retain(|entry| now.duration_since(entry.created_at) <= PENDING_NAV_REFERER_TTL);
            let pos = st.pending_nav_referers.iter().position(|entry| {
                entry.url == target_norm
                    && (attr_score == 0
                        || entry.page_id.is_none()
                        || entry.page_id.as_deref() == resolved_page_id.as_deref())
            });
            if let Some(idx) = pos {
                let entry = st.pending_nav_referers.remove(idx).unwrap();
                if attr_score == 0 {
                    if let Some(pid) = entry.page_id {
                        resolved_page_id = Some(pid);
                    }
                }
                Some(entry.referer)
            } else {
                None
            }
        } else {
            None
        };
        let page_extra = resolved_page_id.as_deref().and_then(|pid| {
            st.pages
                .iter()
                .find(|p| p.page_id == pid)
                .filter(|p| !p.page_extra_headers.is_empty())
                .map(|p| &p.page_extra_headers)
        });
        let merged_headers = match page_extra {
            Some(page_hdrs) => Arc::new(merge_extra_header_maps(&st.extra_headers, page_hdrs)),
            None => Arc::clone(&st.extra_headers),
        };
        (
            merged_headers,
            st.user_agent.clone(),
            st.accept_language.clone(),
            st.http_credentials.clone(),
            st.offline,
            nav_referer,
        )
    };

    // Inject context custom User-Agent (unless user explicitly set User-Agent in extra_headers).
    if let Some(ref ua) = user_agent {
        let user_set_ua = effective_headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("user-agent"));
        if !user_set_ua {
            set_header(&mut headers, "User-Agent", ua.to_string());
        }
    }

    // Inject emulated Accept-Language (unless user explicitly set Accept-Language in extra_headers).
    if let Some(ref lang) = accept_lang {
        let user_set_accept_lang = effective_headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("accept-language"));
        if !user_set_accept_lang {
            set_header(&mut headers, "Accept-Language", lang.to_string());
        }
    }

    // Inject effective extraHTTPHeaders (context + page overlay; never leaked to JS!).
    for (k, v) in effective_headers.iter() {
        if !is_valid_token(k)
            || k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("proxy-authorization")
            || k.eq_ignore_ascii_case("proxy-connection")
        {
            continue;
        }
        set_header(&mut headers, k, sanitize_header_value(v));
    }

    // Apply one-shot `page.goto({ referer })` / `frame.goto({ referer })` override.
    if let Some(ref nav_ref) = pending_nav_referer {
        if !nav_ref.is_empty() {
            set_header(&mut headers, "Referer", sanitize_header_value(nav_ref));
        }
    }

    // Preemptive httpCredentials when `send == "always"`.
    if let Some(ref creds) = http_creds {
        if creds.send.as_deref() == Some("always")
            && credentials_match_origin(creds, &parsed.origin)
            && !has_header(&headers, "authorization")
        {
            set_header(
                &mut headers,
                "Authorization",
                basic_auth_header(&creds.username, &creds.password),
            );
        }
    }

    let cross_site = get_header(&headers, "sec-fetch-site")
        .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"));
    let req_seq = ctx.req_counter.fetch_add(1, Ordering::Relaxed);
    let request_id = format!("wk-p-{req_seq}");
    let req_referer = get_header(&headers, "referer").map(ToString::to_string);

    // Check route interception patterns across registered pages with Referer/Origin attribution.
    let matched_page = select_attributed_page(
        ctx.state,
        Some(&parsed.full_url),
        TelemetryAttribution {
            preferred_page_id: resolved_page_id.as_deref(),
            referer: req_referer.as_deref(),
            origin: req_origin_hdr.as_deref(),
            url: Some(&parsed.full_url),
        },
    )
    .await;
    if let Some((ref id, _, _)) = matched_page {
        if resolved_page_id.is_none() {
            resolved_page_id = Some(id.clone());
        }
    }
    let matched_sink = matched_page.map(|(_, _, sink)| sink);

    let redirect_page_key = resolved_page_id.as_deref().unwrap_or("").to_string();
    let redirected_from_request_id = {
        let mut st = ctx.state.lock().await;
        take_pending_redirect(
            &mut st.pending_redirects,
            &redirect_page_key,
            &parsed.full_url,
            Instant::now(),
        )
    };

    if let Some(route_sink) = matched_sink {
        let route_seq = ctx.route_counter.fetch_add(1, Ordering::Relaxed);
        let intercept_id = format!("wk-proxy-route-{route_seq}");
        let (tx, rx) = oneshot::channel();
        let can_queue = {
            let mut st = ctx.state.lock().await;
            if st.pending_routes.len() < MAX_PENDING_ROUTES {
                st.pending_routes.insert(intercept_id.clone(), tx);
                true
            } else {
                false
            }
        };

        if can_queue {
            let payload = InterceptedRequestPayload {
                intercept_id: intercept_id.clone(),
                url: parsed.full_url.clone(),
                method: method.clone(),
                resource_type: resource_type.clone(),
                headers: headers_to_telemetry_map(&headers),
                post_data: post_data_preview(&body),
                frame_origin: None,
                request_id: Some(request_id.clone()),
                frame_id: None,
                frame_url: None,
            };
            {
                let mut sink = route_sink.lock().await;
                if sink.intercept_queue.len() >= 2048 {
                    sink.intercept_queue.pop_front();
                }
                sink.intercept_queue.push_back(payload);
                sink.intercept_notify.notify_one();
            }

            let resolution = tokio::select! {
                biased;
                _ = ctx.shutdown_rx.changed() => {
                    ctx.state.lock().await.pending_routes.remove(&intercept_id);
                    return ExchangeOutcome::Close;
                }
                res = tokio::time::timeout(ROUTE_WAIT_TIMEOUT, rx) => {
                    match res {
                        Ok(Ok(r)) => r,
                        _ => {
                            ctx.state.lock().await.pending_routes.remove(&intercept_id);
                            RouteResolution::Continue {
                                url: None,
                                method: None,
                                headers: None,
                                post_data_base64: None,
                            }
                        }
                    }
                }
            };

            match resolution {
                RouteResolution::Fulfill {
                    status,
                    headers: fulfill_headers,
                    body_base64,
                } => {
                    let resp_body = Arc::new(
                        body_base64
                            .as_deref()
                            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
                            .unwrap_or_default(),
                    );
                    let mut resp_headers: Vec<(String, String)> = Vec::new();
                    for (k, v) in fulfill_headers {
                        if !is_valid_token(&k)
                            || k.eq_ignore_ascii_case("content-length")
                            || k.eq_ignore_ascii_case("transfer-encoding")
                            || k.eq_ignore_ascii_case("connection")
                        {
                            continue;
                        }
                        if k.eq_ignore_ascii_case("set-cookie") {
                            for line in v.split('\n') {
                                let clean = sanitize_header_value(line).trim().to_string();
                                if !clean.is_empty() {
                                    resp_headers.push(("Set-Cookie".to_string(), clean));
                                }
                            }
                        } else {
                            resp_headers.push((k, sanitize_header_value(&v)));
                        }
                    }
                    apply_cors_fulfill_headers(&method, &headers, &parsed.origin, &mut resp_headers);
                    let content_type = get_header(&resp_headers, "content-type").map(ToString::to_string);
                    let no_body_status = status == 204 || status == 304 || (100..200).contains(&status);
                    if !no_body_status {
                        resp_headers.push(("Content-Length".to_string(), resp_body.len().to_string()));
                    }
                    let conn_val = if client_wants_close { "close" } else { "keep-alive" };
                    resp_headers.push(("Connection".to_string(), conn_val.to_string()));

                    {
                        let mut st = ctx.state.lock().await;
                        st.body_cache.insert(
                            request_id.clone(),
                            Arc::clone(&resp_body),
                            content_type.as_deref(),
                        );
                    }

                    let req_hdr_map = headers_to_telemetry_map(&headers);
                    let resp_hdr_map = headers_to_telemetry_map(&resp_headers);
                    let post_preview = post_data_preview(&body);
                    let reason = status_reason(status).to_string();
                    let attr = TelemetryAttribution {
                        preferred_page_id: resolved_page_id.as_deref(),
                        referer: req_referer.as_deref(),
                        origin: req_origin_hdr.as_deref(),
                        url: Some(&parsed.full_url),
                    };

                    if (300..400).contains(&status) {
                        if let Some(loc) = get_header(&resp_headers, "location") {
                            if let Some(target_url) = resolve_redirect_target_url(&parsed, loc) {
                                let mut st = ctx.state.lock().await;
                                record_pending_redirect(
                                    &mut st.pending_redirects,
                                    redirect_page_key.clone(),
                                    target_url,
                                    request_id.clone(),
                                    Instant::now(),
                                );
                            }
                        }
                    }

                    emit_telemetry_attributed(
                        ctx.state,
                        attr,
                        TelemetryEventKind::RequestStarted {
                            method: method.clone(),
                            url: parsed.full_url.clone(),
                            request_id: Some(request_id.clone()),
                            resource_type: Some(resource_type.clone()),
                            detail: NetworkDetail {
                                request_headers: req_hdr_map.clone(),
                                post_data: post_preview.clone(),
                                extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
                                    redirected_from_request_id: redirected_from_request_id.clone(),
                                    request_headers_complete: Some(true),
                                    ..playright_protocol::NetworkDetailExtra::default()
                                })),
                                ..NetworkDetail::default()
                            },
                        },
                    )
                    .await;

                    let done_detail = NetworkDetail {
                        request_headers: req_hdr_map,
                        response_headers: resp_hdr_map,
                        status_text: Some(reason.clone()),
                        post_data: post_preview,
                        extra: redirected_from_request_id.clone().map(|rid| {
                            Box::new(playright_protocol::NetworkDetailExtra {
                                redirected_from_request_id: Some(rid),
                                ..playright_protocol::NetworkDetailExtra::default()
                            })
                        }),
                        ..NetworkDetail::default()
                    };
                    if status >= 400 {
                        let preview = if resp_body.is_empty() {
                            None
                        } else {
                            Some(clip_str(&String::from_utf8_lossy(&resp_body), 512))
                        };
                        emit_telemetry_attributed(
                            ctx.state,
                            attr,
                            TelemetryEventKind::HttpFailure {
                                method: method.clone(),
                                url: parsed.full_url.clone(),
                                status,
                                body_preview: preview,
                                request_id: Some(request_id),
                                detail: done_detail,
                            },
                        )
                        .await;
                        emit_telemetry_attributed(
                            ctx.state,
                            attr,
                            TelemetryEventKind::ConsoleError {
                                message: format!(
                                    "Failed to load resource: the server responded with a status of {status}"
                                ),
                                frame_origin: None,
                                args: Vec::new(),
                                location: Some(playright_protocol::ConsoleLocation {
                                    url: parsed.full_url.clone(),
                                    line_number: 0,
                                    column_number: 0,
                                }),
                            },
                        )
                        .await;
                    } else {
                        emit_telemetry_attributed(
                            ctx.state,
                            attr,
                            TelemetryEventKind::HttpRequest {
                                method: method.clone(),
                                url: parsed.full_url.clone(),
                                status,
                                request_id: Some(request_id),
                                detail: done_detail,
                            },
                        )
                        .await;
                    }

                    if write_http_response(
                        reader.get_mut(),
                        status,
                        &reason,
                        &resp_headers,
                        if no_body_status { &[] } else { resp_body.as_slice() },
                    )
                    .await
                    .is_err()
                    {
                        return ExchangeOutcome::Close;
                    }
                    return if client_wants_close {
                        ExchangeOutcome::Close
                    } else {
                        ExchangeOutcome::KeepAlive
                    };
                }
                RouteResolution::Abort { error_reason } => {
                    let req_hdr_map = headers_to_telemetry_map(&headers);
                    let post_preview = post_data_preview(&body);
                    let attr = TelemetryAttribution {
                        preferred_page_id: resolved_page_id.as_deref(),
                        referer: req_referer.as_deref(),
                        origin: req_origin_hdr.as_deref(),
                        url: Some(&parsed.full_url),
                    };
                    emit_telemetry_attributed(
                        ctx.state,
                        attr,
                        TelemetryEventKind::RequestStarted {
                            method: method.clone(),
                            url: parsed.full_url.clone(),
                            request_id: Some(request_id.clone()),
                            resource_type: Some(resource_type),
                            detail: NetworkDetail {
                                request_headers: req_hdr_map.clone(),
                                post_data: post_preview.clone(),
                                extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
                                    redirected_from_request_id: redirected_from_request_id.clone(),
                                    request_headers_complete: Some(true),
                                    ..playright_protocol::NetworkDetailExtra::default()
                                })),
                                ..NetworkDetail::default()
                            },
                        },
                    )
                    .await;
                    let mapped_err = match error_reason.as_deref() {
                        Some("Aborted") => "net::ERR_ABORTED".to_string(),
                        Some("AccessDenied") => "net::ERR_ACCESS_DENIED".to_string(),
                        Some("AddressUnreachable") => "net::ERR_ADDRESS_UNREACHABLE".to_string(),
                        Some("BlockedByClient") => "net::ERR_BLOCKED_BY_CLIENT".to_string(),
                        Some("BlockedByResponse") => "net::ERR_BLOCKED_BY_RESPONSE".to_string(),
                        Some("ConnectionAborted") => "net::ERR_CONNECTION_ABORTED".to_string(),
                        Some("ConnectionClosed") => "net::ERR_CONNECTION_CLOSED".to_string(),
                        Some("ConnectionFailed") => "net::ERR_CONNECTION_FAILED".to_string(),
                        Some("ConnectionRefused") => "net::ERR_CONNECTION_REFUSED".to_string(),
                        Some("ConnectionReset") => "net::ERR_CONNECTION_RESET".to_string(),
                        Some("InternetDisconnected") => "net::ERR_INTERNET_DISCONNECTED".to_string(),
                        Some("NameNotResolved") => "net::ERR_NAME_NOT_RESOLVED".to_string(),
                        Some("TimedOut") => "net::ERR_TIMED_OUT".to_string(),
                        Some("Failed") | None => "net::ERR_FAILED".to_string(),
                        Some(other) => other.to_string(),
                    };
                    emit_telemetry_attributed(
                        ctx.state,
                        attr,
                        TelemetryEventKind::RequestFailed {
                            method,
                            url: parsed.full_url.clone(),
                            error_text: mapped_err,
                            request_id: Some(request_id),
                            detail: NetworkDetail {
                                request_headers: req_hdr_map,
                                post_data: post_preview,
                                extra: redirected_from_request_id.clone().map(|rid| {
                                    Box::new(playright_protocol::NetworkDetailExtra {
                                        redirected_from_request_id: Some(rid),
                                        ..playright_protocol::NetworkDetailExtra::default()
                                    })
                                }),
                                ..NetworkDetail::default()
                            },
                        },
                    )
                    .await;
                    return ExchangeOutcome::Close;
                }
                RouteResolution::Continue {
                    url: next_url,
                    method: next_method,
                    headers: next_headers,
                    post_data_base64,
                } => {
                    let original_origin = parsed.origin.clone();
                    let original_host = parsed.host_header.clone();
                    if let Some(re_parsed) = next_url
                        .as_deref()
                        .and_then(parse_http_url)
                        .filter(|p| p.scheme == "http")
                    {
                        parsed = re_parsed;
                        set_header(&mut headers, "Host", parsed.host_header.clone());
                    }
                    if let Some(m) = next_method.filter(|m| is_valid_token(m)) {
                        method = m;
                    }
                    apply_route_continue_headers(
                        &mut headers,
                        next_headers,
                        &original_origin,
                        &parsed.origin,
                        &original_host,
                        &parsed.host_header,
                    );
                    if let Some(b64) = post_data_base64 {
                        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                            body = decoded;
                        }
                    }
                }
            }
        }
    }

    let req_hdr_map = headers_to_telemetry_map(&headers);
    let post_preview = post_data_preview(&body);
    let attr = TelemetryAttribution {
        preferred_page_id: resolved_page_id.as_deref(),
        referer: req_referer.as_deref(),
        origin: req_origin_hdr.as_deref(),
        url: Some(&parsed.full_url),
    };

    // Offline simulation: fail request before touching upstream.
    if offline {
        emit_telemetry_attributed(
            ctx.state,
            attr,
            TelemetryEventKind::RequestStarted {
                method: method.clone(),
                url: parsed.full_url.clone(),
                request_id: Some(request_id.clone()),
                resource_type: Some(resource_type),
                detail: NetworkDetail {
                    request_headers: req_hdr_map.clone(),
                    post_data: post_preview.clone(),
                    extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
                        redirected_from_request_id: redirected_from_request_id.clone(),
                        request_headers_complete: Some(true),
                        ..playright_protocol::NetworkDetailExtra::default()
                    })),
                    ..NetworkDetail::default()
                },
            },
        )
        .await;
        emit_telemetry_attributed(
            ctx.state,
            attr,
            TelemetryEventKind::RequestFailed {
                method,
                url: parsed.full_url.clone(),
                error_text: "net::ERR_INTERNET_DISCONNECTED".to_string(),
                request_id: Some(request_id),
                detail: NetworkDetail {
                    request_headers: req_hdr_map,
                    post_data: post_preview,
                    extra: redirected_from_request_id.clone().map(|rid| {
                        Box::new(playright_protocol::NetworkDetailExtra {
                            redirected_from_request_id: Some(rid),
                            ..playright_protocol::NetworkDetailExtra::default()
                        })
                    }),
                    ..NetworkDetail::default()
                },
            },
        )
        .await;
        return ExchangeOutcome::Close;
    }

    // Track in-flight for Smart Settle (excluding long-lived streams).
    let track_in_flight = !is_websocket && resource_type != "eventsource";
    if track_in_flight {
        let mut st = ctx.state.lock().await;
        if st.in_flight.len() < MAX_IN_FLIGHT_ENTRIES {
            st.in_flight.insert(
                req_seq,
                InFlightEntry {
                    desc: format!("{} {}", clip_str(&method, 16), clip_str(&parsed.full_url, 2048)),
                    url: parsed.full_url.clone(),
                    started_at: Instant::now(),
                    cross_site,
                },
            );
        }
    }

    emit_telemetry_attributed(
        ctx.state,
        attr,
        TelemetryEventKind::RequestStarted {
            method: method.clone(),
            url: parsed.full_url.clone(),
            request_id: Some(request_id.clone()),
            resource_type: Some(resource_type.clone()),
            detail: NetworkDetail {
                request_headers: req_hdr_map.clone(),
                post_data: post_preview.clone(),
                extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
                    redirected_from_request_id: redirected_from_request_id.clone(),
                    request_headers_complete: Some(true),
                    ..playright_protocol::NetworkDetailExtra::default()
                })),
                ..NetworkDetail::default()
            },
        },
    )
    .await;

    // Forward to upstream (with optional single retry for 401 Basic auth when http_credentials is set).
    let mut attempt = 0u8;
    let upstream_result = loop {
        attempt += 1;
        let fwd = tokio::select! {
            biased;
            changed = ctx.shutdown_rx.changed() => {
                if changed.is_err() || *ctx.shutdown_rx.borrow() {
                    if track_in_flight {
                        ctx.state.lock().await.in_flight.remove(&req_seq);
                    }
                    return ExchangeOutcome::Close;
                }
                Err("net::ERR_ABORTED".to_string())
            }
            res = forward_to_upstream(ctx.upstream_pool, &parsed, &method, &headers, &body, is_websocket) => res,
        };
        match fwd {
            Ok(UpstreamReply::WebSocketUpgrade {
                head: resp_head,
                upstream,
                buffered,
            }) => {
                if track_in_flight {
                    ctx.state.lock().await.in_flight.remove(&req_seq);
                }
                let resp_hdr_map = headers_to_telemetry_map(&resp_head.headers);
                emit_telemetry_attributed(
                    ctx.state,
                    attr,
                    TelemetryEventKind::HttpRequest {
                        method,
                        url: parsed.full_url.clone(),
                        status: resp_head.status,
                        request_id: Some(request_id),
                        detail: NetworkDetail {
                            request_headers: req_hdr_map,
                            response_headers: resp_hdr_map,
                            status_text: Some(resp_head.reason.clone()),
                            post_data: post_preview,
                            ..NetworkDetail::default()
                        },
                    },
                )
                .await;
                if write_http_response_head(
                    reader.get_mut(),
                    resp_head.status,
                    &resp_head.reason,
                    &resp_head.headers,
                )
                .await
                .is_err()
                {
                    return ExchangeOutcome::Close;
                }
                return ExchangeOutcome::UpgradeWebSocket(upstream, buffered);
            }
            Ok(UpstreamReply::EventStream {
                head: resp_head,
                mut upstream_reader,
            }) => {
                if track_in_flight {
                    ctx.state.lock().await.in_flight.remove(&req_seq);
                }
                let resp_hdr_map = headers_to_telemetry_map(&resp_head.headers);
                emit_telemetry_attributed(
                    ctx.state,
                    attr,
                    TelemetryEventKind::HttpRequest {
                        method,
                        url: parsed.full_url.clone(),
                        status: resp_head.status,
                        request_id: Some(request_id),
                        detail: NetworkDetail {
                            request_headers: req_hdr_map,
                            response_headers: resp_hdr_map,
                            status_text: Some(resp_head.reason.clone()),
                            post_data: post_preview,
                            ..NetworkDetail::default()
                        },
                    },
                )
                .await;
                if write_http_response_head(
                    reader.get_mut(),
                    resp_head.status,
                    &resp_head.reason,
                    &resp_head.headers,
                )
                .await
                .is_err()
                {
                    return ExchangeOutcome::Close;
                }
                let client_stream: &mut TcpStream = reader.get_mut();
                let _ = tokio::select! {
                    biased;
                    _ = ctx.shutdown_rx.changed() => Ok(0),
                    res = tokio::io::copy(&mut upstream_reader, client_stream) => res,
                };
                return ExchangeOutcome::Close;
            }
            Ok(UpstreamReply::Complete {
                head: resp_head,
                body: resp_body,
            }) => {
                if attempt == 1
                    && resp_head.status == 401
                    && !has_header(&headers, "authorization")
                {
                    if let Some(ref creds) = http_creds {
                        if creds.send.as_deref() != Some("always")
                            && credentials_match_origin(creds, &parsed.origin)
                        {
                            set_header(
                                &mut headers,
                                "Authorization",
                                basic_auth_header(&creds.username, &creds.password),
                            );
                            continue;
                        }
                    }
                }
                break Ok((resp_head, resp_body));
            }
            Err(e) => break Err(e),
        }
    };

    if track_in_flight {
        ctx.state.lock().await.in_flight.remove(&req_seq);
    }

    match upstream_result {
        Ok((resp_head, resp_body)) => {
            let is_head = method.eq_ignore_ascii_case("HEAD");
            let resp_body = Arc::new(resp_body);
            let content_type =
                get_header(&resp_head.headers, "content-type").map(ToString::to_string);
            {
                let mut st = ctx.state.lock().await;
                st.body_cache.insert(
                    request_id.clone(),
                    Arc::clone(&resp_body),
                    content_type.as_deref(),
                );
            }

            if (300..400).contains(&resp_head.status) {
                if let Some(loc) = get_header(&resp_head.headers, "location") {
                    if let Some(target_url) = resolve_redirect_target_url(&parsed, loc) {
                        let mut st = ctx.state.lock().await;
                        record_pending_redirect(
                            &mut st.pending_redirects,
                            redirect_page_key.clone(),
                            target_url,
                            request_id.clone(),
                            Instant::now(),
                        );
                    }
                }
            }

            let resp_hdr_map = headers_to_telemetry_map(&resp_head.headers);
            let done_detail = NetworkDetail {
                request_headers: req_hdr_map,
                response_headers: resp_hdr_map,
                status_text: Some(resp_head.reason.clone()),
                post_data: post_preview,
                extra: redirected_from_request_id.clone().map(|rid| {
                    Box::new(playright_protocol::NetworkDetailExtra {
                        redirected_from_request_id: Some(rid),
                        ..playright_protocol::NetworkDetailExtra::default()
                    })
                }),
                ..NetworkDetail::default()
            };
            if resp_head.status >= 400 {
                let preview = if resp_body.is_empty() {
                    None
                } else {
                    Some(clip_str(&String::from_utf8_lossy(&resp_body), 512))
                };
                emit_telemetry_attributed(
                    ctx.state,
                    attr,
                    TelemetryEventKind::HttpFailure {
                        method,
                        url: parsed.full_url.clone(),
                        status: resp_head.status,
                        body_preview: preview,
                        request_id: Some(request_id),
                        detail: done_detail,
                    },
                )
                .await;
                emit_telemetry_attributed(
                    ctx.state,
                    attr,
                    TelemetryEventKind::ConsoleError {
                        message: format!(
                            "Failed to load resource: the server responded with a status of {}",
                            resp_head.status
                        ),
                        frame_origin: None,
                        args: Vec::new(),
                        location: Some(playright_protocol::ConsoleLocation {
                            url: parsed.full_url.clone(),
                            line_number: 0,
                            column_number: 0,
                        }),
                    },
                )
                .await;
            } else {
                emit_telemetry_attributed(
                    ctx.state,
                    attr,
                    TelemetryEventKind::HttpRequest {
                        method,
                        url: parsed.full_url.clone(),
                        status: resp_head.status,
                        request_id: Some(request_id),
                        detail: done_detail,
                    },
                )
                .await;
            }

            let no_body_status = resp_head.status == 204
                || resp_head.status == 304
                || (100..200).contains(&resp_head.status);
            let mut out_headers: Vec<(String, String)> = resp_head
                .headers
                .into_iter()
                .filter(|(k, _)| {
                    !k.eq_ignore_ascii_case("transfer-encoding")
                        && !k.eq_ignore_ascii_case("connection")
                        && (is_head || !k.eq_ignore_ascii_case("content-length"))
                })
                .collect();
            if !no_body_status && !is_head {
                out_headers.push(("Content-Length".to_string(), resp_body.len().to_string()));
            }
            let conn_val = if client_wants_close { "close" } else { "keep-alive" };
            out_headers.push(("Connection".to_string(), conn_val.to_string()));

            if write_http_response(
                reader.get_mut(),
                resp_head.status,
                &resp_head.reason,
                &out_headers,
                if no_body_status || is_head { &[] } else { resp_body.as_slice() },
            )
            .await
            .is_err()
            {
                return ExchangeOutcome::Close;
            }
            if client_wants_close {
                ExchangeOutcome::Close
            } else {
                ExchangeOutcome::KeepAlive
            }
        }
        Err(err_msg) => {
            emit_telemetry_attributed(
                ctx.state,
                attr,
                TelemetryEventKind::RequestFailed {
                    method,
                    url: parsed.full_url.clone(),
                    error_text: err_msg,
                    request_id: Some(request_id),
                    detail: NetworkDetail {
                        request_headers: req_hdr_map,
                        post_data: post_preview,
                        extra: redirected_from_request_id.clone().map(|rid| {
                            Box::new(playright_protocol::NetworkDetailExtra {
                                redirected_from_request_id: Some(rid),
                                ..playright_protocol::NetworkDetailExtra::default()
                            })
                        }),
                        ..NetworkDetail::default()
                    },
                },
            )
            .await;
            ExchangeOutcome::Close
        }
    }
}

enum UpstreamReply {
    Complete {
        head: HttpResponseHead,
        body: Vec<u8>,
    },
    WebSocketUpgrade {
        head: HttpResponseHead,
        upstream: TcpStream,
        buffered: Vec<u8>,
    },
    EventStream {
        head: HttpResponseHead,
        upstream_reader: BufReader<TcpStream>,
    },
}

fn is_idempotent_http_method(method: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
        || method.eq_ignore_ascii_case("HEAD")
        || method.eq_ignore_ascii_case("OPTIONS")
        || method.eq_ignore_ascii_case("TRACE")
}

fn is_retryable_pooled_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionAborted
    )
}

async fn forward_to_upstream(
    upstream_pool: &Arc<Mutex<UpstreamPool>>,
    parsed: &ParsedUrl,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    is_websocket: bool,
) -> Result<UpstreamReply, String> {
    let connect_host = parsed
        .host
        .trim_start_matches('[')
        .trim_end_matches(']');

    let mut req_buf = Vec::with_capacity(512 + body.len());
    req_buf.extend_from_slice(method.as_bytes());
    req_buf.push(b' ');
    req_buf.extend_from_slice(parsed.path_and_query.as_bytes());
    req_buf.extend_from_slice(b" HTTP/1.1\r\n");

    let mut wrote_host = false;
    for (k, v) in headers {
        if !is_valid_token(k)
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("proxy-authorization")
            || k.eq_ignore_ascii_case("proxy-connection")
            || (!is_websocket && k.eq_ignore_ascii_case("connection"))
        {
            continue;
        }
        if k.eq_ignore_ascii_case("host") {
            wrote_host = true;
        }
        let clean_v = sanitize_header_value(v);
        req_buf.extend_from_slice(k.as_bytes());
        req_buf.extend_from_slice(b": ");
        req_buf.extend_from_slice(clean_v.as_bytes());
        req_buf.extend_from_slice(b"\r\n");
    }
    if !wrote_host {
        req_buf.extend_from_slice(b"Host: ");
        req_buf.extend_from_slice(parsed.host_header.as_bytes());
        req_buf.extend_from_slice(b"\r\n");
    }
    if !is_websocket {
        req_buf.extend_from_slice(b"Connection: keep-alive\r\n");
    }
    if !body.is_empty()
        || method.eq_ignore_ascii_case("POST")
        || method.eq_ignore_ascii_case("PUT")
        || method.eq_ignore_ascii_case("PATCH")
    {
        req_buf.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    req_buf.extend_from_slice(b"\r\n");
    req_buf.extend_from_slice(body);

    // Try a pooled HTTP/1.1 keep-alive connection first (for non-WebSocket traffic).
    // Automatic retry on a broken pooled socket is strictly restricted to idempotent HTTP
    // methods and transport-level connection-closed errors (never replay POST/PUT/PATCH/DELETE,
    // and never retry InvalidData).
    let can_retry_pooled = is_idempotent_http_method(method);
    let mut tried_pooled = false;
    let (mut upstream_reader, resp_head) = loop {
        let pooled = if !is_websocket && !tried_pooled {
            upstream_pool.lock().await.take(connect_host, parsed.port)
        } else {
            None
        };
        let from_pool = pooled.is_some();
        let mut reader = match pooled {
            Some(r) => {
                tried_pooled = true;
                r
            }
            None => {
                let upstream = tokio::time::timeout(
                    UPSTREAM_CONNECT_TIMEOUT,
                    TcpStream::connect((connect_host, parsed.port)),
                )
                .await
                .map_err(|_| "net::ERR_CONNECTION_TIMED_OUT".to_string())?
                .map_err(|e| format!("net::ERR_CONNECTION_REFUSED: {e}"))?;
                let _ = upstream.set_nodelay(true);
                BufReader::new(upstream)
            }
        };

        if let Err(e) = reader.get_mut().write_all(&req_buf).await {
            if from_pool && can_retry_pooled && is_retryable_pooled_io_error(&e) {
                continue;
            }
            return Err(format!("net::ERR_CONNECTION_RESET: {e}"));
        }
        let _ = reader.get_mut().flush().await;

        let head_res = async {
            let mut h = read_response_head(&mut reader).await?;
            let mut interim_count = 0u8;
            while (100..200).contains(&h.status) && h.status != 101 && interim_count < 8 {
                interim_count += 1;
                h = read_response_head(&mut reader).await?;
            }
            Ok::<HttpResponseHead, std::io::Error>(h)
        }
        .await;

        match head_res {
            Ok(h) => break (reader, h),
            Err(e) if from_pool && can_retry_pooled && is_retryable_pooled_io_error(&e) => continue,
            Err(e) => return Err(format!("net::ERR_EMPTY_RESPONSE: {e}")),
        }
    };

    if resp_head.status == 101 {
        let buffered = upstream_reader.buffer().to_vec();
        let blen = buffered.len();
        upstream_reader.consume(blen);
        let upstream = upstream_reader.into_inner();
        return Ok(UpstreamReply::WebSocketUpgrade {
            head: resp_head,
            upstream,
            buffered,
        });
    }

    let is_sse = get_header(&resp_head.headers, "content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        return Ok(UpstreamReply::EventStream {
            head: resp_head,
            upstream_reader,
        });
    }

    let no_body = method.eq_ignore_ascii_case("HEAD")
        || resp_head.status == 204
        || resp_head.status == 304
        || (100..200).contains(&resp_head.status);
    let te_values: Vec<&str> = resp_head
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
        .map(|(_, v)| v.trim())
        .collect();
    let cl_values: Vec<&str> = resp_head
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.trim())
        .collect();
    let has_te = !te_values.is_empty();
    let has_cl = !cl_values.is_empty();
    let is_chunked = te_values
        .iter()
        .any(|te| te.to_ascii_lowercase().contains("chunked"));
    let has_content_length = cl_values
        .first()
        .is_some_and(|cl| cl.parse::<usize>().is_ok());
    let has_explicit_framing = no_body || is_chunked || has_content_length;

    let resp_body = if no_body {
        Vec::new()
    } else {
        read_body(
            &mut upstream_reader,
            &resp_head.headers,
            MAX_RESPONSE_BODY_BYTES,
            !has_explicit_framing,
        )
        .await
        .map_err(|e| format!("net::ERR_INCOMPLETE_CHUNKED_ENCODING: {e}"))?
    };

    // Strict RFC 9112 pooling guard: never pool ambiguous framing (TE+CL, multiple CL, or
    // non-chunked TE) or any response whose Connection headers contain a `close` token.
    let te_strictly_chunked =
        te_values.len() == 1 && te_values[0].eq_ignore_ascii_case("chunked");
    let single_valid_cl = cl_values.len() == 1 && cl_values[0].parse::<usize>().is_ok();
    let strict_pool_framing = !(has_te && has_cl)
        && cl_values.len() <= 1
        && (!has_te || te_strictly_chunked)
        && (no_body || te_strictly_chunked || single_valid_cl);

    let mut any_conn_close = false;
    let mut any_conn_keep_alive = false;
    for (k, v) in &resp_head.headers {
        if k.eq_ignore_ascii_case("connection") {
            for tok in v.split(',').map(str::trim) {
                if tok.eq_ignore_ascii_case("close") {
                    any_conn_close = true;
                } else if tok.eq_ignore_ascii_case("keep-alive") {
                    any_conn_keep_alive = true;
                }
            }
        }
    }
    let keep_alive_ok =
        !any_conn_close && (resp_head.version != "HTTP/1.0" || any_conn_keep_alive);
    if !is_websocket && strict_pool_framing && keep_alive_ok && upstream_reader.buffer().is_empty() {
        upstream_pool
            .lock()
            .await
            .put(connect_host.to_string(), parsed.port, upstream_reader);
    }

    Ok(UpstreamReply::Complete {
        head: resp_head,
        body: resp_body,
    })
}

async fn write_http_response_head(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(256);
    let clean_reason = sanitize_header_value(reason);
    buf.extend_from_slice(format!("HTTP/1.1 {status} {clean_reason}\r\n").as_bytes());
    for (k, v) in headers {
        if !is_valid_token(k) {
            continue;
        }
        let clean_v = sanitize_header_value(v);
        buf.extend_from_slice(k.as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(clean_v.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }
    buf.extend_from_slice(b"\r\n");
    stream.write_all(&buf).await?;
    stream.flush().await
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(256 + body.len());
    let clean_reason = sanitize_header_value(reason);
    buf.extend_from_slice(format!("HTTP/1.1 {status} {clean_reason}\r\n").as_bytes());
    for (k, v) in headers {
        if !is_valid_token(k) {
            continue;
        }
        let clean_v = sanitize_header_value(v);
        buf.extend_from_slice(k.as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(clean_v.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }
    buf.extend_from_slice(b"\r\n");
    buf.extend_from_slice(body);
    stream.write_all(&buf).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matcher_covers_route_patterns() {
        assert!(wildcard_match("*", "http://127.0.0.1:8080/a/b.png"));
        assert!(wildcard_match("**", "http://127.0.0.1:8080/a/b.png"));
        assert!(wildcard_match("**/*.png", "http://127.0.0.1:8080/img/logo.png"));
        assert!(!wildcard_match("**/*.png", "http://127.0.0.1:8080/img/logo.jpg"));
        assert!(wildcard_match("http://127.0.0.1:*/api/?", "http://127.0.0.1:3000/api/1"));
        assert!(!wildcard_match("http://127.0.0.1:*/api/?", "http://127.0.0.1:3000/api/12"));
    }

    #[test]
    fn parse_url_and_resource_types() {
        let u = parse_http_url("http://127.0.0.1:8080/assets/app.css?v=1").unwrap();
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 8080);
        assert_eq!(u.path_and_query, "/assets/app.css?v=1");
        assert_eq!(u.origin, "http://127.0.0.1:8080");

        let headers = vec![("Sec-Fetch-Dest".to_string(), "image".to_string())];
        assert_eq!(infer_resource_type(&headers, &u.full_url), "image");
        assert_eq!(infer_resource_type(&[], &u.full_url), "stylesheet");
    }

    #[test]
    fn constant_time_eq_and_accept_language() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secrex"));
        assert!(!ct_eq(b"secret", b"sec"));
        assert_eq!(
            accept_language_for_locale("fr_FR").as_deref(),
            Some("fr-FR,fr;q=0.9")
        );
        assert_eq!(accept_language_for_locale("ja").as_deref(), Some("ja"));
    }

    #[test]
    fn cors_fulfill_injects_headers_for_cross_origin_and_respects_overrides() {
        let req_headers = vec![("Origin".to_string(), "http://app.local:3000".to_string())];
        let mut resp_headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        apply_cors_fulfill_headers("GET", &req_headers, "http://api.local:4000", &mut resp_headers);
        assert_eq!(
            get_header(&resp_headers, "access-control-allow-origin"),
            Some("http://app.local:3000")
        );
        assert_eq!(
            get_header(&resp_headers, "access-control-allow-credentials"),
            Some("true")
        );
        assert_eq!(get_header(&resp_headers, "vary"), Some("Origin"));

        // Same-origin requests must not get synthetic CORS headers.
        let mut same_origin_resp = Vec::new();
        apply_cors_fulfill_headers(
            "GET",
            &req_headers,
            "http://app.local:3000",
            &mut same_origin_resp,
        );
        assert!(get_header(&same_origin_resp, "access-control-allow-origin").is_none());

        // Explicit user-provided Access-Control-Allow-Origin must not be overwritten.
        let mut custom_resp = vec![("Access-Control-Allow-Origin".to_string(), "*".to_string())];
        apply_cors_fulfill_headers("GET", &req_headers, "http://api.local:4000", &mut custom_resp);
        assert_eq!(get_header(&custom_resp, "access-control-allow-origin"), Some("*"));
        assert!(get_header(&custom_resp, "access-control-allow-credentials").is_none());
    }

    #[test]
    fn cors_fulfill_handles_options_preflight() {
        let req_headers = vec![
            ("Origin".to_string(), "http://app.local:3000".to_string()),
            ("Access-Control-Request-Method".to_string(), "POST".to_string()),
            (
                "Access-Control-Request-Headers".to_string(),
                "authorization, x-custom".to_string(),
            ),
        ];
        let mut resp_headers = Vec::new();
        apply_cors_fulfill_headers(
            "OPTIONS",
            &req_headers,
            "http://api.local:4000",
            &mut resp_headers,
        );
        assert_eq!(
            get_header(&resp_headers, "access-control-allow-origin"),
            Some("http://app.local:3000")
        );
        assert_eq!(
            get_header(&resp_headers, "access-control-allow-credentials"),
            Some("true")
        );
        assert_eq!(
            get_header(&resp_headers, "access-control-allow-methods"),
            Some("POST")
        );
        assert_eq!(
            get_header(&resp_headers, "access-control-allow-headers"),
            Some("authorization, x-custom")
        );
    }

    #[tokio::test]
    async fn multi_page_attribution_picks_matching_page_over_first() {
        let proxy = ContextProxy::start(BTreeMap::new(), None, None)
            .await
            .expect("start proxy");

        let (tx1, mut rx1) = broadcast::channel(16);
        let sink1 = Arc::new(Mutex::new(PageRouteSink::new()));
        sink1.lock().await.committed_url = Some(("http://127.0.0.1:3000/page-a".to_string(), 1));
        proxy.register_page("page-1", tx1, Arc::clone(&sink1)).await;
        proxy
            .set_page_patterns("page-1", vec!["**/api/**".to_string()])
            .await;

        let (tx2, mut rx2) = broadcast::channel(16);
        let sink2 = Arc::new(Mutex::new(PageRouteSink::new()));
        sink2.lock().await.committed_url = Some(("http://127.0.0.1:3000/page-b".to_string(), 2));
        proxy.register_page("page-2", tx2, Arc::clone(&sink2)).await;
        proxy
            .set_page_patterns("page-2", vec!["**/api/**".to_string()])
            .await;

        // Route selection with Referer matching page-2 must pick page-2, not page-1.
        let picked = select_attributed_page(
            &proxy.state,
            Some("http://127.0.0.1:4000/api/items"),
            TelemetryAttribution {
                preferred_page_id: None,
                referer: Some("http://127.0.0.1:3000/page-b"),
                origin: Some("http://127.0.0.1:3000"),
                url: Some("http://127.0.0.1:4000/api/items"),
            },
        )
        .await
        .expect("attributed page");
        assert_eq!(picked.0, "page-2");

        // Telemetry emission with Referer matching page-2 must deliver to page-2 only.
        emit_telemetry_attributed(
            &proxy.state,
            TelemetryAttribution {
                preferred_page_id: None,
                referer: Some("http://127.0.0.1:3000/page-b"),
                origin: Some("http://127.0.0.1:3000"),
                url: Some("http://127.0.0.1:4000/api/items"),
            },
            TelemetryEventKind::HttpRequest {
                method: "GET".to_string(),
                url: "http://127.0.0.1:4000/api/items".to_string(),
                status: 200,
                request_id: Some("req-1".to_string()),
                detail: NetworkDetail::default(),
            },
        )
        .await;

        assert!(rx2.try_recv().is_ok(), "page-2 should receive telemetry");
        assert!(rx1.try_recv().is_err(), "page-1 must not receive page-2 telemetry");

        proxy.shutdown().await;
    }

    #[tokio::test]
    async fn upstream_keep_alive_pool_reuses_socket_and_retries_stale() {
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let srv = tokio::spawn(async move {
            // Accept 1st connection: serve 2 keep-alive requests, then close.
            let (mut s1, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut r1 = BufReader::new(&mut s1);
            for i in 0..2 {
                let _ = read_request_head(&mut r1).await.unwrap().unwrap();
                let body = format!("ok-{i}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                    body.len(),
                    body
                );
                r1.get_mut().write_all(resp.as_bytes()).await.unwrap();
                r1.get_mut().flush().await.unwrap();
            }
            drop(s1);

            // Accept 2nd connection (after pooled socket closed stale): serve 1 request.
            let (mut s2, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut r2 = BufReader::new(&mut s2);
            let _ = read_request_head(&mut r2).await.unwrap().unwrap();
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nok-2";
            r2.get_mut().write_all(resp.as_bytes()).await.unwrap();
            r2.get_mut().flush().await.unwrap();
        });

        let pool = Arc::new(Mutex::new(UpstreamPool::default()));
        let parsed = parse_http_url(&format!("http://127.0.0.1:{port}/test")).unwrap();
        let hdrs = vec![("Host".to_string(), parsed.host_header.clone())];

        let r0 = forward_to_upstream(&pool, &parsed, "GET", &hdrs, &[], false)
            .await
            .unwrap();
        assert!(matches!(r0, UpstreamReply::Complete { body, .. } if body == b"ok-0"));
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        // 2nd request must reuse the pooled socket (accepts still 1!).
        let r1 = forward_to_upstream(&pool, &parsed, "GET", &hdrs, &[], false)
            .await
            .unwrap();
        assert!(matches!(r1, UpstreamReply::Complete { body, .. } if body == b"ok-1"));
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        // Server closed s1 after 2 responses; 3rd request must transparently retry on fresh socket.
        tokio::time::sleep(Duration::from_millis(15)).await;
        let r2 = forward_to_upstream(&pool, &parsed, "GET", &hdrs, &[], false)
            .await
            .unwrap();
        assert!(matches!(r2, UpstreamReply::Complete { body, .. } if body == b"ok-2"));
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        let _ = srv.await;
    }

    #[tokio::test]
    async fn post_on_broken_pooled_socket_is_never_replayed() {
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let srv = tokio::spawn(async move {
            // Connection 1: serve GET (pooled), then read POST and drop without replying.
            let (mut s1, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut r1 = BufReader::new(&mut s1);
            let _ = read_request_head(&mut r1).await.unwrap().unwrap();
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
            r1.get_mut().write_all(resp.as_bytes()).await.unwrap();
            r1.get_mut().flush().await.unwrap();

            // Wait for POST on the same pooled connection, read its head + body, then close!
            let post_head = read_request_head(&mut r1).await.unwrap().unwrap();
            assert_eq!(post_head.method, "POST");
            let _ = read_body(&mut r1, &post_head.headers, 1024, false).await;
            drop(s1);

            // Wait briefly to detect any forbidden second connection replay.
            if let Ok(Ok(_)) =
                tokio::time::timeout(Duration::from_millis(80), listener.accept()).await
            {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let pool = Arc::new(Mutex::new(UpstreamPool::default()));
        let parsed = parse_http_url(&format!("http://127.0.0.1:{port}/charge")).unwrap();
        let hdrs = vec![("Host".to_string(), parsed.host_header.clone())];

        // Prime the pool with an idle keep-alive socket.
        let r0 = forward_to_upstream(&pool, &parsed, "GET", &hdrs, &[], false)
            .await
            .unwrap();
        assert!(matches!(r0, UpstreamReply::Complete { body, .. } if body == b"ok"));
        assert_eq!(pool.lock().await.total, 1);

        // Send POST: pooled socket is open during take(), server reads POST and closes.
        // forward_to_upstream MUST return Err and MUST NOT reconnect/replay POST!
        let post_res = forward_to_upstream(&pool, &parsed, "POST", &hdrs, b"amount=99", false).await;
        assert!(post_res.is_err(), "broken pooled POST must return error");
        let _ = srv.await;
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "POST on broken pooled socket must never open a second connection to replay"
        );
    }

    #[tokio::test]
    async fn premature_chunked_eof_and_bad_crlf_and_truncated_head_return_err_and_never_pool() {
        // 1. Mid-header EOF returns UnexpectedEof.
        let truncated_head = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n";
        let mut r = BufReader::new(&truncated_head[..]);
        let err = read_response_head(&mut r).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);

        // 2. Chunk with bad CRLF delimiter returns InvalidData.
        let bad_crlf = b"4\r\ntestXX0\r\n\r\n";
        let mut r2 = BufReader::new(&bad_crlf[..]);
        let err2 = read_chunked_body(&mut r2, 1024).await.unwrap_err();
        assert_eq!(err2.kind(), std::io::ErrorKind::InvalidData);

        // 3. Premature chunked EOF over TCP returns Err and leaves pool empty.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut r = BufReader::new(&mut s);
            let _ = read_request_head(&mut r).await;
            let partial =
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ntest\r\n";
            let _ = r.get_mut().write_all(partial).await;
            let _ = r.get_mut().flush().await;
            // Drop without sending `0\r\n\r\n` terminator!
        });

        let pool = Arc::new(Mutex::new(UpstreamPool::default()));
        let parsed = parse_http_url(&format!("http://127.0.0.1:{port}/chunked")).unwrap();
        let hdrs = vec![("Host".to_string(), parsed.host_header.clone())];
        let res = forward_to_upstream(&pool, &parsed, "GET", &hdrs, &[], false).await;
        assert!(res.is_err(), "premature chunked EOF must fail");
        assert_eq!(pool.lock().await.total, 0, "failed chunked response must not be pooled");
        let _ = srv.await;
    }

    #[tokio::test]
    async fn upstream_pool_take_rejects_socket_with_unread_trailing_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            s.write_all(b"SMUGGLED").await.unwrap();
            s.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut pool = UpstreamPool::default();
        pool.put("127.0.0.1".to_string(), addr.port(), BufReader::new(client));
        assert_eq!(pool.total, 1);

        // Give the server a moment to deliver the unsolicited bytes into the kernel recv buffer.
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(
            pool.take("127.0.0.1", addr.port()).is_none(),
            "socket with unread trailing bytes must be rejected by UpstreamPool::take()"
        );
        assert_eq!(pool.total, 0);
        let _ = srv.await;
    }

    #[tokio::test]
    async fn ambiguous_framing_and_second_connection_close_prevent_pooling() {
        let cases: &[(&str, &str)] = &[
            (
                "te_and_cl",
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n2\r\nok\r\n0\r\n\r\n",
            ),
            (
                "duplicate_cl",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nok",
            ),
            (
                "non_chunked_te",
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
            ),
            (
                "second_connection_close",
                "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
            ),
        ];

        for &(label, raw_resp) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let resp_owned = raw_resp.as_bytes().to_vec();
            let srv = tokio::spawn(async move {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut r = BufReader::new(&mut s);
                let _ = read_request_head(&mut r).await;
                let _ = r.get_mut().write_all(&resp_owned).await;
                let _ = r.get_mut().flush().await;
                // Keep socket open briefly so pooling refusal is caused by headers, not EOF.
                tokio::time::sleep(Duration::from_millis(40)).await;
            });

            let pool = Arc::new(Mutex::new(UpstreamPool::default()));
            let parsed = parse_http_url(&format!("http://127.0.0.1:{port}/{label}")).unwrap();
            let hdrs = vec![("Host".to_string(), parsed.host_header.clone())];
            let res = forward_to_upstream(&pool, &parsed, "GET", &hdrs, &[], false)
                .await
                .unwrap_or_else(|e| panic!("case {label} failed unexpectedly: {e}"));
            assert!(matches!(res, UpstreamReply::Complete { .. }));
            assert_eq!(
                pool.lock().await.total,
                0,
                "case {label} must NOT be pooled into UpstreamPool"
            );
            let _ = srv.await;
        }
    }

    #[test]
    fn route_continue_preserves_same_origin_cookie_without_resurrecting_deleted_headers() {
        let incoming = vec![
            ("Host".to_string(), "127.0.0.1:8080".to_string()),
            ("Cookie".to_string(), "sess=secret123".to_string()),
            ("X-Removed".to_string(), "gone".to_string()),
            ("X-Keep".to_string(), "stay".to_string()),
        ];

        // 1. Same-origin continue omitting `cookie` and `x-removed`, adding `X-Added`:
        // preserves Cookie, keeps X-Added & X-Keep, does NOT resurrect X-Removed.
        let mut override_hdrs = BTreeMap::new();
        override_hdrs.insert("X-Keep".to_string(), "stay".to_string());
        override_hdrs.insert("X-Added".to_string(), "1".to_string());
        let out = build_continued_headers(&incoming, override_hdrs, "127.0.0.1:8080", "127.0.0.1:8080");
        assert_eq!(get_header(&out, "cookie"), Some("sess=secret123"));
        assert_eq!(get_header(&out, "x-added"), Some("1"));
        assert_eq!(get_header(&out, "x-keep"), Some("stay"));
        assert_eq!(get_header(&out, "x-removed"), None);
        assert_eq!(get_header(&out, "host"), Some("127.0.0.1:8080"));

        // 2. Explicit `cookie` override replaces incoming Cookie cleanly.
        let mut explicit_cookie = BTreeMap::new();
        explicit_cookie.insert("Cookie".to_string(), "custom=override".to_string());
        let out2 = build_continued_headers(&incoming, explicit_cookie, "127.0.0.1:8080", "127.0.0.1:8080");
        assert_eq!(get_header(&out2, "cookie"), Some("custom=override"));
        assert_eq!(
            out2.iter().filter(|(k, _)| k.eq_ignore_ascii_case("cookie")).count(),
            1
        );

        // 3. Cross-origin URL rewrite must NOT leak original host's Cookie header.
        let mut cross_hdrs = BTreeMap::new();
        cross_hdrs.insert("X-Added".to_string(), "1".to_string());
        let out3 = build_continued_headers(&incoming, cross_hdrs, "127.0.0.1:8080", "127.0.0.1:9090");
        assert_eq!(get_header(&out3, "cookie"), None);
        assert_eq!(get_header(&out3, "host"), Some("127.0.0.1:9090"));
    }

    #[tokio::test]
    async fn pending_nav_referer_is_one_shot_and_clearable() {
        let proxy = ContextProxy::start(BTreeMap::new(), None, None).await.unwrap();
        let id = proxy
            .register_nav_referer(
                Some("page-1"),
                "HTTP://App.Localhost:8080/page#frag",
                "https://ref.example/origin",
            )
            .await;
        {
            let st = proxy.state.lock().await;
            assert_eq!(st.pending_nav_referers.len(), 1);
            assert_eq!(st.pending_nav_referers[0].url, "http://app.localhost:8080/page");
            assert_eq!(st.pending_nav_referers[0].page_id.as_deref(), Some("page-1"));
            assert_eq!(
                st.pending_nav_referers[0].referer,
                "https://ref.example/origin"
            );
        }
        proxy.clear_nav_referer(id).await;
        {
            let st = proxy.state.lock().await;
            assert!(st.pending_nav_referers.is_empty());
        }
        proxy.shutdown().await;
    }

    #[test]
    fn resolve_redirect_target_url_handles_relative_dot_segments_query_mixed_case_and_rejects_bad() {
        let base = parse_http_url("HTTP://PlayRight.Localhost:8080/dir/sub/page?a=1").unwrap();
        assert_eq!(base.scheme, "http");
        assert_eq!(base.host, "playright.localhost");
        assert_eq!(base.origin, "http://playright.localhost:8080");

        assert_eq!(
            resolve_redirect_target_url(&base, "/api?ok=1#sec").as_deref(),
            Some("http://playright.localhost:8080/api?ok=1")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "next.html").as_deref(),
            Some("http://playright.localhost:8080/dir/sub/next.html")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "./next.html").as_deref(),
            Some("http://playright.localhost:8080/dir/sub/next.html")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "../other.html?k=v").as_deref(),
            Some("http://playright.localhost:8080/dir/other.html?k=v")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "/a/b/c/./../../g").as_deref(),
            Some("http://playright.localhost:8080/a/g")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "?step=2").as_deref(),
            Some("http://playright.localhost:8080/dir/sub/page?step=2")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "//Other.Localhost:9000/x/../y").as_deref(),
            Some("http://other.localhost:9000/y")
        );
        assert_eq!(
            resolve_redirect_target_url(&base, "HTTPS://Example.COM/abs/../ok#frag").as_deref(),
            Some("https://example.com/ok")
        );
        assert_eq!(resolve_redirect_target_url(&base, "javascript:alert(1)"), None);
        assert_eq!(resolve_redirect_target_url(&base, "/bad\r\nHeader: 1"), None);
    }

    #[test]
    fn route_continue_without_headers_strips_cookie_and_authorization_on_cross_origin_rewrite() {
        let mut headers = vec![
            ("Host".to_string(), "127.0.0.1:9090".to_string()),
            ("Cookie".to_string(), "sess=secret123".to_string()),
            ("Authorization".to_string(), "Bearer tok".to_string()),
            ("X-Custom".to_string(), "keep".to_string()),
        ];
        // Cross-origin rewrite without explicit `headers`: strip Cookie and Authorization.
        apply_route_continue_headers(
            &mut headers,
            None,
            "http://127.0.0.1:8080",
            "http://127.0.0.1:9090",
            "127.0.0.1:8080",
            "127.0.0.1:9090",
        );
        assert_eq!(get_header(&headers, "cookie"), None);
        assert_eq!(get_header(&headers, "authorization"), None);
        assert_eq!(get_header(&headers, "x-custom"), Some("keep"));

        // Same-origin rewrite without explicit `headers`: keep Cookie and Authorization.
        let mut same_origin = vec![
            ("Host".to_string(), "127.0.0.1:8080".to_string()),
            ("Cookie".to_string(), "sess=secret123".to_string()),
            ("Authorization".to_string(), "Bearer tok".to_string()),
        ];
        apply_route_continue_headers(
            &mut same_origin,
            None,
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8080",
            "127.0.0.1:8080",
            "127.0.0.1:8080",
        );
        assert_eq!(get_header(&same_origin, "cookie"), Some("sess=secret123"));
        assert_eq!(get_header(&same_origin, "authorization"), Some("Bearer tok"));
    }

    #[tokio::test]
    async fn set_http_credentials_clears_upstream_keep_alive_pool() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (_s, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
        });

        let proxy = ContextProxy::start(BTreeMap::new(), None, None).await.unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        proxy
            .upstream_pool
            .lock()
            .await
            .put("127.0.0.1".to_string(), addr.port(), BufReader::new(client));
        assert_eq!(proxy.upstream_pool.lock().await.total, 1);

        proxy.set_http_credentials(None).await;
        assert_eq!(
            proxy.upstream_pool.lock().await.total,
            0,
            "set_http_credentials must clear keep-alive upstream pool"
        );
        proxy.shutdown().await;
        let _ = srv.await;
    }

    #[tokio::test]
    async fn per_page_extra_headers_merge_and_isolate_across_sibling_pages() {
        let mut ctx_hdrs = BTreeMap::new();
        ctx_hdrs.insert("X-Ctx".to_string(), "ctx-1".to_string());
        ctx_hdrs.insert("X-Shared".to_string(), "from-ctx".to_string());

        let mut page_hdrs = BTreeMap::new();
        page_hdrs.insert("x-shared".to_string(), "from-page1".to_string());
        page_hdrs.insert("X-Page".to_string(), "p1".to_string());

        let merged = merge_extra_header_maps(&ctx_hdrs, &page_hdrs);
        assert_eq!(merged.get("X-Ctx").map(String::as_str), Some("ctx-1"));
        assert_eq!(merged.get("x-shared").map(String::as_str), Some("from-page1"));
        assert!(!merged.contains_key("X-Shared"));
        assert_eq!(merged.get("X-Page").map(String::as_str), Some("p1"));

        // Verify live proxy isolates page-1 headers from page-2 and re-merges on context updates.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut r = BufReader::new(&mut s);
                let head = read_request_head(&mut r).await.unwrap().unwrap();
                let hdrs = headers_to_telemetry_map(&head.headers);
                let body = serde_json::to_string(&hdrs).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                r.get_mut().write_all(resp.as_bytes()).await.unwrap();
                r.get_mut().flush().await.unwrap();
            }
        });

        let proxy = ContextProxy::start(ctx_hdrs, None, None).await.unwrap();
        let (tx1, _rx1) = broadcast::channel(16);
        let sink1 = Arc::new(Mutex::new(PageRouteSink::new()));
        sink1.lock().await.committed_url = Some((format!("http://127.0.0.1:{port}/p1"), 1));
        proxy.register_page("page-1", tx1, sink1).await;

        let (tx2, _rx2) = broadcast::channel(16);
        let sink2 = Arc::new(Mutex::new(PageRouteSink::new()));
        sink2.lock().await.committed_url = Some((format!("http://127.0.0.1:{port}/p2"), 2));
        proxy.register_page("page-2", tx2, sink2).await;

        proxy.set_page_extra_headers("page-1", page_hdrs).await;

        let auth_hdr = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", proxy.username(), proxy.password()))
        );
        let send_from = |referer_path: &str| {
            let auth = auth_hdr.clone();
            let proxy_port = proxy.port();
            let target = format!("http://127.0.0.1:{port}/echo");
            let referer = format!("http://127.0.0.1:{port}{referer_path}");
            async move {
                let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
                let req = format!(
                    "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nProxy-Authorization: {auth}\r\nReferer: {referer}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut resp = Vec::new();
                stream.read_to_end(&mut resp).await.unwrap();
                let text = String::from_utf8_lossy(&resp);
                let body = text.split("\r\n\r\n").nth(1).unwrap_or("{}");
                serde_json::from_str::<BTreeMap<String, String>>(body).unwrap()
            }
        };

        // 1. page-1 receives merged context + page-1 headers.
        let p1 = send_from("/p1").await;
        assert_eq!(p1.get("x-ctx").map(String::as_str), Some("ctx-1"));
        assert_eq!(p1.get("x-shared").map(String::as_str), Some("from-page1"));
        assert_eq!(p1.get("x-page").map(String::as_str), Some("p1"));

        // 2. page-2 receives only context headers (zero leak from page-1).
        let p2 = send_from("/p2").await;
        assert_eq!(p2.get("x-ctx").map(String::as_str), Some("ctx-1"));
        assert_eq!(p2.get("x-shared").map(String::as_str), Some("from-ctx"));
        assert_eq!(p2.get("x-page"), None);

        // 3. Updating context headers re-merges page-1's own overrides on top.
        let mut next_ctx = BTreeMap::new();
        next_ctx.insert("X-Ctx".to_string(), "ctx-2".to_string());
        next_ctx.insert("X-Shared".to_string(), "from-ctx-2".to_string());
        proxy.set_extra_headers(next_ctx).await;

        let p1_after = send_from("/p1").await;
        assert_eq!(p1_after.get("x-ctx").map(String::as_str), Some("ctx-2"));
        assert_eq!(p1_after.get("x-shared").map(String::as_str), Some("from-page1"));
        assert_eq!(p1_after.get("x-page").map(String::as_str), Some("p1"));

        let _ = srv.await;
        proxy.shutdown().await;
    }

    #[tokio::test]
    async fn pending_nav_referer_not_stolen_by_subresource_and_cross_origin_redirect_attributed() {
        let proxy = ContextProxy::start(BTreeMap::new(), None, None).await.unwrap();
        let (tx1, _rx1) = broadcast::channel(16);
        let sink1 = Arc::new(Mutex::new(PageRouteSink::new()));
        sink1.lock().await.committed_url = Some(("http://site-a.localhost/home".to_string(), 1));
        proxy.register_page("page-1", tx1, sink1).await;

        let (tx2, _rx2) = broadcast::channel(16);
        let sink2 = Arc::new(Mutex::new(PageRouteSink::new()));
        sink2.lock().await.committed_url = Some(("http://site-b.localhost/start".to_string(), 2));
        proxy.register_page("page-2", tx2, sink2).await;

        // M-6: cross-origin redirect from page-2 to http://site-c.localhost/land must attribute to page-2.
        {
            let mut st = proxy.state.lock().await;
            record_pending_redirect(
                &mut st.pending_redirects,
                "page-2".to_string(),
                "http://site-c.localhost/land".to_string(),
                "wk-p-99".to_string(),
                Instant::now(),
            );
        }
        let picked = select_attributed_page(
            &proxy.state,
            None,
            TelemetryAttribution {
                preferred_page_id: None,
                referer: None,
                origin: None,
                url: Some("http://site-c.localhost/land"),
            },
        )
        .await
        .expect("attributed page");
        assert_eq!(picked.0, "page-2");

        // M-4: unregister_page prunes pending_redirects for that page.
        proxy.unregister_page("page-2").await;
        assert!(proxy.state.lock().await.pending_redirects.is_empty());

        proxy.shutdown().await;
    }

    #[test]
    fn pending_redirects_are_per_page_single_use_capped_and_ttl_bounded() {
        let mut q = VecDeque::new();
        let t0 = Instant::now();
        record_pending_redirect(
            &mut q,
            "page-1".to_string(),
            "http://example.localhost/api".to_string(),
            "wk-p-1".to_string(),
            t0,
        );
        // Different page must not pop page-1's redirect.
        assert_eq!(
            take_pending_redirect(&mut q, "page-2", "http://example.localhost/api", t0),
            None
        );
        // Single-use pop on matching page + URL.
        assert_eq!(
            take_pending_redirect(&mut q, "page-1", "http://example.localhost/api", t0).as_deref(),
            Some("wk-p-1")
        );
        assert_eq!(
            take_pending_redirect(&mut q, "page-1", "http://example.localhost/api", t0),
            None
        );

        // TTL expiry (> 10s).
        record_pending_redirect(
            &mut q,
            "page-1".to_string(),
            "http://example.localhost/old".to_string(),
            "wk-p-old".to_string(),
            t0,
        );
        assert_eq!(
            take_pending_redirect(
                &mut q,
                "page-1",
                "http://example.localhost/old",
                t0 + PENDING_REDIRECT_TTL + Duration::from_millis(1)
            ),
            None
        );

        // Cap at 128 entries evicts oldest.
        for i in 0..(MAX_PENDING_REDIRECTS + 10) {
            record_pending_redirect(
                &mut q,
                "page-1".to_string(),
                format!("http://example.localhost/item/{i}"),
                format!("wk-p-{i}"),
                t0,
            );
        }
        assert_eq!(q.len(), MAX_PENDING_REDIRECTS);
        assert_eq!(
            take_pending_redirect(&mut q, "page-1", "http://example.localhost/item/0", t0),
            None
        );
        assert_eq!(
            take_pending_redirect(
                &mut q,
                "page-1",
                &format!("http://example.localhost/item/{}", MAX_PENDING_REDIRECTS + 9),
                t0
            )
            .as_deref(),
            Some(format!("wk-p-{}", MAX_PENDING_REDIRECTS + 9).as_str())
        );
    }

    #[tokio::test]
    async fn proxy_tracks_302_redirect_chain_and_forwards_custom_user_agent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut r = BufReader::new(&mut s);
                let head = read_request_head(&mut r).await.unwrap().unwrap();
                let ua = get_header(&head.headers, "user-agent").unwrap_or("").to_string();
                let resp = if head.target == "/redir-ok" {
                    "HTTP/1.1 302 Found\r\nLocation: /api\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if head.target == "/redir-fail" {
                    "HTTP/1.1 302 Found\r\nLocation: /boom\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if head.target == "/boom" {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ua}",
                        ua.len()
                    )
                };
                r.get_mut().write_all(resp.as_bytes()).await.unwrap();
                r.get_mut().flush().await.unwrap();
            }
        });

        let proxy = ContextProxy::start(BTreeMap::new(), None, Some("CustomKitUA/1.0".to_string()))
            .await
            .unwrap();
        let (tx, mut rx) = broadcast::channel(64);
        let sink = Arc::new(Mutex::new(PageRouteSink::new()));
        proxy.register_page("page-1", tx, sink).await;

        let auth_hdr = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", proxy.username(), proxy.password()))
        );

        let send_via_proxy = |path: &str| {
            let auth = auth_hdr.clone();
            let proxy_port = proxy.port();
            let target = format!("http://127.0.0.1:{port}{path}");
            async move {
                let mut stream = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
                let req = format!(
                    "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nProxy-Authorization: {auth}\r\nUser-Agent: DefaultUA\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut resp = Vec::new();
                stream.read_to_end(&mut resp).await.unwrap();
                String::from_utf8_lossy(&resp).into_owned()
            }
        };

        let r1 = send_via_proxy("/redir-ok").await;
        assert!(r1.starts_with("HTTP/1.1 302"));
        let r2 = send_via_proxy("/api").await;
        assert!(r2.ends_with("CustomKitUA/1.0"), "expected custom UA echoed, got: {r2}");
        let r3 = send_via_proxy("/redir-fail").await;
        assert!(r3.starts_with("HTTP/1.1 302"));
        let r4 = send_via_proxy("/boom").await;
        assert!(r4.starts_with("HTTP/1.1 500"));
        let _ = srv.await;

        let mut events = Vec::new();
        while let Ok(EngineRawEvent::Telemetry(k)) = rx.try_recv() {
            events.push(k);
        }
        let redir_ok_id = events
            .iter()
            .find_map(|k| match k {
                TelemetryEventKind::HttpRequest { url, request_id, .. } if url.ends_with("/redir-ok") => {
                    request_id.clone()
                }
                _ => None,
            })
            .expect("missing /redir-ok HttpRequest");
        let api_started_from = events
            .iter()
            .find_map(|k| match k {
                TelemetryEventKind::RequestStarted { url, detail, .. } if url.ends_with("/api") => {
                    detail
                        .extra
                        .as_ref()
                        .and_then(|e| e.redirected_from_request_id.clone())
                }
                _ => None,
            });
        let api_done_from = events
            .iter()
            .find_map(|k| match k {
                TelemetryEventKind::HttpRequest { url, detail, .. } if url.ends_with("/api") => {
                    detail
                        .extra
                        .as_ref()
                        .and_then(|e| e.redirected_from_request_id.clone())
                }
                _ => None,
            });
        assert_eq!(api_started_from.as_deref(), Some(redir_ok_id.as_str()));
        assert_eq!(api_done_from.as_deref(), Some(redir_ok_id.as_str()));

        let redir_fail_id = events
            .iter()
            .find_map(|k| match k {
                TelemetryEventKind::HttpRequest { url, request_id, .. } if url.ends_with("/redir-fail") => {
                    request_id.clone()
                }
                _ => None,
            })
            .expect("missing /redir-fail HttpRequest");
        let boom_fail_from = events.iter().find_map(|k| match k {
            TelemetryEventKind::HttpFailure { url, detail, .. } if url.ends_with("/boom") => detail
                .extra
                .as_ref()
                .and_then(|e| e.redirected_from_request_id.clone()),
            _ => None,
        });
        assert_eq!(boom_fail_from.as_deref(), Some(redir_fail_id.as_str()));

        proxy.shutdown().await;
    }
}
