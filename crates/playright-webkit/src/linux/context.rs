//! Per-context state and `EngineContext` implementation for Playwright's Linux WebKit
//! (`Playwright.createContext`, `deleteContext`, `createPage`, `getAllCookies`, `setCookies`,
//! `deleteAllCookies`, `setDownloadBehavior`, `setIgnoreCertificateErrors`, `setLanguages`,
//! `setGeolocationOverride`, `Emulation.grantPermissions` / `resetPermissions`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use playright_engine::{
    ContextOptions, CookieRecord, EngineContext, EngineError, EnginePage, ServiceWorkersPolicy,
};
use playright_protocol::{
    validate_extra_headers, validate_proxy_spec, CookieDeleteSpec, ErrorCode, GeolocationSpec,
    HttpCredentialsSpec, ViewportConfig,
};
use serde_json::json;
use tokio::sync::{Mutex, Notify};

use crate::linux_pins::PINNED_WEBKIT_BROWSER_VERSION;

use super::engine::{PageSinkMap, PopupMap};
use super::page::{LinuxWebKitPage, PageSharedState};
use super::transport::WkConnection;

/// Default Safari-compatible user agent matching Playwright's `wkBrowser.js`.
pub(crate) fn default_webkit_user_agent() -> String {
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{PINNED_WEBKIT_BROWSER_VERSION} Safari/605.1.15"
    )
}

/// Builds the `Emulation.setAuthCredentials` payload for Playwright WebKit 27.2 (`rev 2420`).
/// Passes `proxyCredentials` separately so WebKit only answers proxy authentication challenges
/// at the proxy hop and never leaks proxy credentials to HTTPS origins or `proxy.bypass` hosts.
pub(crate) fn build_auth_credentials_params(
    creds: Option<&HttpCredentialsSpec>,
    proxy_creds: Option<&(String, String)>,
) -> serde_json::Value {
    let list: Vec<serde_json::Value> = match creds {
        Some(c) => {
            let mut entry = json!({
                "username": &c.username,
                "password": &c.password,
            });
            if let Some(ref origin) = c.origin {
                if !origin.trim().is_empty() {
                    entry["origin"] = json!(origin);
                }
            }
            vec![entry]
        }
        None => Vec::new(),
    };
    let mut params = json!({ "credentials": list });
    if let Some((username, password)) = proxy_creds {
        params["proxyCredentials"] = json!({
            "username": username,
            "password": password,
        });
    }
    params
}

/// Returns `true` when `http_credentials` requires per-request interception to attach
/// preemptive `Authorization: Basic ...` only for requests matching `origin`.
pub(crate) fn http_credentials_needs_origin_interception(
    creds: Option<&HttpCredentialsSpec>,
) -> bool {
    creds.is_some_and(|c| {
        c.send.as_deref() == Some("always")
            && c.origin.as_deref().is_some_and(|o| !o.trim().is_empty())
    })
}

/// If `creds` is origin-scoped with `send == "always"` and matches `url`'s origin,
/// returns the `Basic <base64>` `Authorization` header value.
pub(crate) fn origin_scoped_always_auth_header_for(
    creds: Option<&HttpCredentialsSpec>,
    url: &str,
) -> Option<String> {
    let c = creds?;
    if c.send.as_deref() != Some("always") {
        return None;
    }
    let origin = c.origin.as_deref()?.trim();
    if origin.is_empty() || !origins_match(origin, url) {
        return None;
    }
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{}", c.username, c.password));
    Some(format!("Basic {encoded}"))
}

#[derive(Clone)]
pub(crate) struct ContextStaticConfig {
    pub(crate) no_viewport: bool,
    pub(crate) is_mobile: bool,
    pub(crate) has_touch: bool,
    pub(crate) user_agent: String,
    pub(crate) javascript_enabled: bool,
    pub(crate) bypass_csp: bool,
    pub(crate) block_service_workers: bool,
    pub(crate) proxy_credentials: Option<(String, String)>,
}

/// State shared across every page (`primary_page`, `new_page_context`, `claim_popup_context`)
/// belonging to one Linux WebKit browser context.
pub(crate) struct ContextShared {
    pub(crate) browser_context_id: String,
    pub(crate) conn: Arc<WkConnection>,
    pub(crate) page_sinks: PageSinkMap,
    pub(crate) popups_by_opener: PopupMap,
    pub(crate) popup_notify: Arc<Notify>,
    pub(crate) config: ContextStaticConfig,
    pub(crate) default_viewport: Mutex<ViewportConfig>,
    pub(crate) extra_headers: Mutex<BTreeMap<String, String>>,
    pub(crate) locale: Mutex<Option<String>>,
    pub(crate) timezone_id: Mutex<Option<String>>,
    pub(crate) offline: AtomicBool,
    pub(crate) http_credentials: Mutex<Option<HttpCredentialsSpec>>,
    pub(crate) permissions: Mutex<BTreeMap<String, Vec<String>>>,
    pub(crate) init_scripts: Mutex<Vec<String>>,
    pub(crate) origin_seeds: Mutex<BTreeMap<String, String>>,
    pub(crate) pages: Mutex<Vec<Arc<PageSharedState>>>,
    pub(crate) download_dir: PathBuf,
    pub(crate) active_downloads: Mutex<Vec<String>>,
}

impl ContextShared {
    pub(crate) async fn register_page(&self, page: Arc<PageSharedState>) {
        self.page_sinks
            .write()
            .await
            .insert(page.page_proxy_id.clone(), Arc::clone(&page));
        self.pages.lock().await.push(page);
    }

    pub(crate) async fn unregister_page(&self, page_proxy_id: &str) {
        self.page_sinks.write().await.remove(page_proxy_id);
        self.pages
            .lock()
            .await
            .retain(|p| p.page_proxy_id != page_proxy_id);
        self.conn.remove_page_proxy(page_proxy_id);
    }

    pub(crate) async fn live_pages(&self) -> Vec<Arc<PageSharedState>> {
        self.pages.lock().await.clone()
    }

    pub(crate) async fn needs_origin_scoped_auth_interception(&self) -> bool {
        let creds = self.http_credentials.lock().await;
        http_credentials_needs_origin_interception(creds.as_ref())
    }

    /// Computes merged context-level + optional page-level extra HTTP headers, including
    /// `Accept-Language` (when `locale` is configured) and unscoped preemptive `Authorization`
    /// (when `httpCredentials.send == "always"` without an `origin` restriction).
    pub(crate) async fn compute_merged_headers(
        &self,
        page_headers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let mut merged = self.extra_headers.lock().await.clone();
        if let Some(creds) = self.http_credentials.lock().await.clone() {
            if creds.send.as_deref() == Some("always")
                && creds.origin.as_deref().is_none_or(|o| o.trim().is_empty())
            {
                let has_auth = merged
                    .keys()
                    .chain(page_headers.keys())
                    .any(|k| k.eq_ignore_ascii_case("authorization"));
                if !has_auth {
                    let encoded = base64::engine::general_purpose::STANDARD
                        .encode(format!("{}:{}", creds.username, creds.password));
                    merged.insert("Authorization".to_string(), format!("Basic {encoded}"));
                }
            }
        }
        if let Some(loc) = self.locale.lock().await.clone() {
            let has_accept_lang = merged
                .keys()
                .chain(page_headers.keys())
                .any(|k| k.eq_ignore_ascii_case("accept-language"));
            if !has_accept_lang {
                merged.insert("Accept-Language".to_string(), loc);
            }
        }
        for (k, v) in page_headers {
            merged.retain(|ek, _| !ek.eq_ignore_ascii_case(k));
            merged.insert(k.clone(), v.clone());
        }
        merged
    }
}

pub(crate) struct LinuxWebKitContext {
    shared: Arc<ContextShared>,
    page: Arc<PageSharedState>,
    is_root: bool,
    disposed: AtomicBool,
}

fn validate_user_agent(ua: &str) -> Result<(), EngineError> {
    if ua.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid userAgent: must not contain CR, LF, or NUL characters",
            false,
        ));
    }
    Ok(())
}

fn extract_url_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let scheme_lc = scheme.to_ascii_lowercase();
    let norm_authority = if let Some(rest_v6) = host_port.strip_prefix('[') {
        if let Some((host, tail)) = rest_v6.split_once(']') {
            let port_part = tail.strip_prefix(':').unwrap_or("");
            if (scheme_lc == "http" && port_part == "80")
                || (scheme_lc == "https" && port_part == "443")
                || port_part.is_empty()
            {
                format!("[{}]", host.to_ascii_lowercase())
            } else {
                format!("[{}]:{port_part}", host.to_ascii_lowercase())
            }
        } else {
            host_port.to_ascii_lowercase()
        }
    } else if let Some((host, port)) = host_port.rsplit_once(':') {
        if (scheme_lc == "http" && port == "80")
            || (scheme_lc == "https" && port == "443")
            || port.is_empty()
        {
            host.to_ascii_lowercase()
        } else {
            format!("{}:{port}", host.to_ascii_lowercase())
        }
    } else {
        host_port.to_ascii_lowercase()
    };
    Some(format!("{scheme_lc}://{norm_authority}"))
}

pub(crate) fn origins_match(expected: &str, actual: &str) -> bool {
    match (extract_url_origin(expected), extract_url_origin(actual)) {
        (Some(a), Some(b)) => a == b,
        _ => expected
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(actual.trim().trim_end_matches('/')),
    }
}

fn parse_cookie_url_domain_path(url: &str) -> Option<(String, String, bool)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let secure = scheme.eq_ignore_ascii_case("https");
    let (authority, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .find(']')
            .map(|end| &host_port[..=end])
            .unwrap_or(host_port)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        return None;
    }
    let path_clean = path_raw.split(['?', '#']).next().unwrap_or("/");
    let dir_path = if path_clean.is_empty() || !path_clean.starts_with('/') || path_clean == "/" {
        "/".to_string()
    } else {
        match path_clean.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(idx) => path_clean[..idx].to_string(),
        }
    };
    Some((host.to_string(), dir_path, secure))
}

fn wk_permission_name(name: &str) -> Option<&'static str> {
    match name {
        "geolocation" => Some("geolocation"),
        "notifications" => Some("notifications"),
        "clipboard-read" => Some("clipboard-read"),
        _ => None,
    }
}

impl LinuxWebKitContext {
    pub(crate) async fn create(
        conn: Arc<WkConnection>,
        page_sinks: PageSinkMap,
        popups_by_opener: PopupMap,
        popup_notify: Arc<Notify>,
        download_dir: PathBuf,
        opts: ContextOptions,
    ) -> Result<Self, EngineError> {
        validate_extra_headers(&opts.extra_headers)
            .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        if let Some(ref ua) = opts.user_agent {
            validate_user_agent(ua)?;
        }

        let mut proxy_credentials = None;
        let create_params = if let Some(ref proxy) = opts.proxy {
            validate_proxy_spec(proxy)
                .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
            if proxy.username.is_some() || proxy.password.is_some() {
                if proxy.server.to_ascii_lowercase().starts_with("socks5://") {
                    return Err(EngineError::coded(
                        ErrorCode::UnsupportedByEngine,
                        "WebKit does not support authenticated SOCKS5 proxies",
                        false,
                    ));
                }
                proxy_credentials = Some((
                    proxy.username.clone().unwrap_or_default(),
                    proxy.password.clone().unwrap_or_default(),
                ));
            }
            let mut obj = json!({ "proxyServer": proxy.server });
            if let Some(ref bypass) = proxy.bypass {
                if !bypass.is_empty() {
                    obj["proxyBypassList"] = json!(bypass);
                }
            }
            Some(obj)
        } else {
            None
        };

        let created = conn
            .call_browser("Playwright.createContext", create_params)
            .await?;
        let browser_context_id = created["browserContextId"]
            .as_str()
            .ok_or_else(|| {
                EngineError::Internal("Playwright.createContext returned no browserContextId".into())
            })?
            .to_string();

        // Configure per-context download directory so stored files are isolated and cleaned up
        // when this context disposes (`wkBrowser.js`).
        let safe_ctx_dir: String = browser_context_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let ctx_download_dir = download_dir.join(if safe_ctx_dir.is_empty() {
            "default".to_string()
        } else {
            safe_ctx_dir
        });
        if let Err(err) = super::engine::create_private_dir(&ctx_download_dir) {
            let _ = conn
                .call_browser(
                    "Playwright.deleteContext",
                    Some(json!({ "browserContextId": &browser_context_id })),
                )
                .await;
            return Err(err);
        }

        let download_behavior = if opts.accept_downloads { "allow" } else { "deny" };
        if let Err(err) = conn
            .call_browser(
                "Playwright.setDownloadBehavior",
                Some(json!({
                    "behavior": download_behavior,
                    "downloadPath": ctx_download_dir.to_string_lossy(),
                    "browserContextId": &browser_context_id,
                })),
            )
            .await
        {
            let _ = conn
                .call_browser(
                    "Playwright.deleteContext",
                    Some(json!({ "browserContextId": &browser_context_id })),
                )
                .await;
            let _ = std::fs::remove_dir_all(&ctx_download_dir);
            return Err(err);
        }

        if opts.ignore_https_errors {
            if let Err(err) = conn
                .call_browser(
                    "Playwright.setIgnoreCertificateErrors",
                    Some(json!({
                        "browserContextId": &browser_context_id,
                        "ignore": true,
                    })),
                )
                .await
            {
                let _ = conn
                    .call_browser(
                        "Playwright.deleteContext",
                        Some(json!({ "browserContextId": &browser_context_id })),
                    )
                    .await;
                let _ = std::fs::remove_dir_all(&ctx_download_dir);
                return Err(err);
            }
        }

        let user_agent = opts
            .user_agent
            .clone()
            .unwrap_or_else(default_webkit_user_agent);

        let shared = Arc::new(ContextShared {
            browser_context_id: browser_context_id.clone(),
            conn: Arc::clone(&conn),
            page_sinks,
            popups_by_opener,
            popup_notify,
            config: ContextStaticConfig {
                no_viewport: opts.no_viewport,
                is_mobile: opts.is_mobile,
                has_touch: opts.has_touch,
                user_agent,
                javascript_enabled: opts.javascript_enabled,
                bypass_csp: opts.bypass_csp,
                block_service_workers: opts.service_workers == ServiceWorkersPolicy::Block,
                proxy_credentials,
            },
            default_viewport: Mutex::new(opts.viewport),
            extra_headers: Mutex::new(opts.extra_headers),
            locale: Mutex::new(None),
            timezone_id: Mutex::new(None),
            offline: AtomicBool::new(opts.offline),
            http_credentials: Mutex::new(opts.http_credentials),
            permissions: Mutex::new(BTreeMap::new()),
            init_scripts: Mutex::new(Vec::new()),
            origin_seeds: Mutex::new(BTreeMap::new()),
            pages: Mutex::new(Vec::new()),
            download_dir: ctx_download_dir,
            active_downloads: Mutex::new(Vec::new()),
        });

        let page = match Self::create_and_attach_page(&shared).await {
            Ok(p) => p,
            Err(err) => {
                let _ = conn
                    .call_browser(
                        "Playwright.deleteContext",
                        Some(json!({ "browserContextId": &browser_context_id })),
                    )
                    .await;
                let _ = std::fs::remove_dir_all(&shared.download_dir);
                return Err(err);
            }
        };

        Ok(Self {
            shared,
            page,
            is_root: true,
            disposed: AtomicBool::new(false),
        })
    }

    async fn create_and_attach_page(
        shared: &Arc<ContextShared>,
    ) -> Result<Arc<PageSharedState>, EngineError> {
        let res = shared
            .conn
            .call_browser(
                "Playwright.createPage",
                Some(json!({ "browserContextId": &shared.browser_context_id })),
            )
            .await?;
        let page_proxy_id = res["pageProxyId"]
            .as_str()
            .ok_or_else(|| {
                EngineError::Internal("Playwright.createPage returned no pageProxyId".into())
            })?
            .to_string();
        Self::attach_page_proxy(shared, page_proxy_id).await
    }

    async fn attach_page_proxy(
        shared: &Arc<ContextShared>,
        page_proxy_id: String,
    ) -> Result<Arc<PageSharedState>, EngineError> {
        shared.conn.pre_register_page_proxy(&page_proxy_id);
        let rx = shared.conn.subscribe_page_proxy(&page_proxy_id);
        let vp = shared.default_viewport.lock().await.clone();
        let page = PageSharedState::spawn(Arc::clone(shared), page_proxy_id, vp, rx);
        shared.register_page(Arc::clone(&page)).await;
        if let Err(err) = page.wait_initialized(Duration::from_secs(15)).await {
            shared.unregister_page(&page.page_proxy_id).await;
            return Err(err);
        }
        Ok(page)
    }
}

#[async_trait]
impl EngineContext for LinuxWebKitContext {
    fn context_id(&self) -> &str {
        &self.shared.browser_context_id
    }

    async fn primary_page(&self) -> Result<Box<dyn EnginePage>, EngineError> {
        Ok(Box::new(LinuxWebKitPage::new(Arc::clone(&self.page))))
    }

    async fn set_cookies(&self, cookies: Vec<CookieRecord>) -> Result<(), EngineError> {
        if cookies.is_empty() {
            return Ok(());
        }
        let mut wk_cookies = Vec::with_capacity(cookies.len());
        for c in cookies {
            let (domain, path, url_secure) = if let Some(ref u) = c.url {
                if let Some((d, p, sec)) = parse_cookie_url_domain_path(u) {
                    let dom = if c.domain.is_empty() { d } else { c.domain };
                    let pth = if c.path.is_empty() { p } else { c.path };
                    (dom, pth, sec)
                } else {
                    (
                        c.domain,
                        if c.path.is_empty() { "/".to_string() } else { c.path },
                        false,
                    )
                }
            } else {
                (
                    c.domain,
                    if c.path.is_empty() { "/".to_string() } else { c.path },
                    false,
                )
            };

            let is_session = c.expires.is_none() || c.expires.is_some_and(|e| e < 0.0);
            let mut obj = json!({
                "name": c.name,
                "value": c.value,
                "domain": domain,
                "path": path,
                "httpOnly": c.http_only,
                "secure": c.secure || url_secure,
                "session": is_session,
            });
            if let Some(exp_secs) = c.expires {
                if exp_secs >= 0.0 {
                    obj["expires"] = json!(exp_secs * 1000.0);
                } else {
                    obj["expires"] = json!(-1);
                }
            }
            if let Some(ref ss) = c.same_site {
                let normalized = match ss.to_ascii_lowercase().as_str() {
                    "strict" => Some("Strict"),
                    "lax" => Some("Lax"),
                    "none" => Some("None"),
                    _ => None,
                };
                if let Some(s) = normalized {
                    obj["sameSite"] = json!(s);
                }
            }
            wk_cookies.push(obj);
        }

        self.shared
            .conn
            .call_browser(
                "Playwright.setCookies",
                Some(json!({
                    "cookies": wk_cookies,
                    "browserContextId": &self.shared.browser_context_id,
                })),
            )
            .await?;
        Ok(())
    }

    async fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError> {
        let res = self
            .shared
            .conn
            .call_browser(
                "Playwright.getAllCookies",
                Some(json!({ "browserContextId": &self.shared.browser_context_id })),
            )
            .await?;
        let Some(arr) = res["cookies"].as_array() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(arr.len());
        for c in arr {
            let expires = c["expires"].as_f64().and_then(|ms| {
                if ms <= 0.0 || (ms + 1.0).abs() < f64::EPSILON {
                    None
                } else {
                    Some(ms / 1000.0)
                }
            });
            out.push(CookieRecord {
                name: c["name"].as_str().unwrap_or_default().to_string(),
                value: c["value"].as_str().unwrap_or_default().to_string(),
                url: None,
                domain: c["domain"].as_str().unwrap_or_default().to_string(),
                path: c["path"].as_str().unwrap_or("/").to_string(),
                expires,
                http_only: c["httpOnly"].as_bool().unwrap_or(false),
                secure: c["secure"].as_bool().unwrap_or(false),
                same_site: c["sameSite"].as_str().map(ToString::to_string),
            });
        }
        Ok(out)
    }

    async fn add_init_script(&self, script: &str) -> Result<(), EngineError> {
        self.shared
            .init_scripts
            .lock()
            .await
            .push(script.to_string());
        for page in self.shared.live_pages().await {
            page.update_bootstrap_script().await;
        }
        Ok(())
    }

    async fn seed_storage_origins(
        &self,
        origins: Vec<(String, Vec<(String, String)>)>,
    ) -> Result<(), EngineError> {
        let mut changed = false;
        for (raw_origin, entries) in origins {
            if entries.is_empty() {
                continue;
            }
            let norm_origin =
                extract_url_origin(&raw_origin).unwrap_or_else(|| raw_origin.trim().to_string());
            let entries_json = serde_json::to_string(
                &entries
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| EngineError::Internal(e.to_string()))?;
            let origin_json = serde_json::to_string(&norm_origin)
                .map_err(|e| EngineError::Internal(e.to_string()))?;
            let js = format!(
                "(() => {{ try {{ if (window.location.origin === {origin_json}) {{ for (const item of {entries_json}) {{ window.localStorage.setItem(item.name, item.value); }} }} }} catch (_) {{}} }})();"
            );
            self.shared.origin_seeds.lock().await.insert(norm_origin, js);
            changed = true;
        }
        if changed {
            for page in self.shared.live_pages().await {
                page.update_bootstrap_script().await;
            }
        }
        Ok(())
    }

    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError> {
        validate_extra_headers(&headers)
            .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        *self.shared.extra_headers.lock().await = headers;
        for page in self.shared.live_pages().await {
            page.update_extra_headers().await;
        }
        Ok(())
    }

    async fn clear_cookies(&self) -> Result<(), EngineError> {
        self.shared
            .conn
            .call_browser(
                "Playwright.deleteAllCookies",
                Some(json!({ "browserContextId": &self.shared.browser_context_id })),
            )
            .await?;
        Ok(())
    }

    async fn delete_cookies(&self, cookies: Vec<CookieDeleteSpec>) -> Result<(), EngineError> {
        if cookies.is_empty() {
            return Ok(());
        }
        let existing = self.get_cookies().await?;
        let remaining: Vec<CookieRecord> = existing
            .into_iter()
            .filter(|c| {
                !cookies.iter().any(|del| {
                    c.name == del.name && c.domain == del.domain && c.path == del.path
                })
            })
            .collect();
        self.clear_cookies().await?;
        if !remaining.is_empty() {
            self.set_cookies(remaining).await?;
        }
        Ok(())
    }

    async fn grant_permissions(
        &self,
        permissions: &[String],
        origin: Option<&str>,
    ) -> Result<(), EngineError> {
        let mut protocol_perms = Vec::with_capacity(permissions.len());
        for perm in permissions {
            let mapped = wk_permission_name(perm).ok_or_else(|| {
                EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("Unknown permission: {perm}"),
                    false,
                )
            })?;
            if !protocol_perms.iter().any(|p| p == mapped) {
                protocol_perms.push(mapped.to_string());
            }
        }
        let resolved_origin = match origin {
            Some(o) if !o.trim().is_empty() => {
                extract_url_origin(o).unwrap_or_else(|| o.trim().to_string())
            }
            _ => "*".to_string(),
        };
        let list = {
            let mut map = self.shared.permissions.lock().await;
            let entry = map.entry(resolved_origin.clone()).or_default();
            for p in protocol_perms {
                if !entry.contains(&p) {
                    entry.push(p);
                }
            }
            entry.clone()
        };
        for page in self.shared.live_pages().await {
            let _ = self
                .shared
                .conn
                .call_page_proxy(
                    &page.page_proxy_id,
                    "Emulation.grantPermissions",
                    Some(json!({
                        "origin": &resolved_origin,
                        "permissions": &list,
                    })),
                )
                .await;
        }
        Ok(())
    }

    async fn clear_permissions(&self) -> Result<(), EngineError> {
        self.shared.permissions.lock().await.clear();
        for page in self.shared.live_pages().await {
            let _ = self
                .shared
                .conn
                .call_page_proxy(&page.page_proxy_id, "Emulation.resetPermissions", Some(json!({})))
                .await;
        }
        Ok(())
    }

    async fn set_offline(&self, offline: bool) -> Result<(), EngineError> {
        self.shared.offline.store(offline, Ordering::Release);
        for page in self.shared.live_pages().await {
            page.update_offline(offline).await;
        }
        Ok(())
    }

    async fn set_geolocation(
        &self,
        geolocation: Option<GeolocationSpec>,
    ) -> Result<(), EngineError> {
        if let Some(ref g) = geolocation {
            if !g.latitude.is_finite() || !(-90.0..=90.0).contains(&g.latitude) {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!(
                        "geolocation.latitude: expected a number between -90 and 90, got {}",
                        g.latitude
                    ),
                    false,
                ));
            }
            if !g.longitude.is_finite() || !(-180.0..=180.0).contains(&g.longitude) {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!(
                        "geolocation.longitude: expected a number between -180 and 180, got {}",
                        g.longitude
                    ),
                    false,
                ));
            }
            if let Some(acc) = g.accuracy {
                if !acc.is_finite() || acc < 0.0 {
                    return Err(EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!(
                            "geolocation.accuracy: expected a non-negative number, got {acc}"
                        ),
                        false,
                    ));
                }
            }
        }
        let payload = geolocation.map(|g| {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as f64)
                .unwrap_or(0.0);
            // WebKit rejects `Playwright.setGeolocationOverride` when `accuracy` is omitted.
            json!({
                "latitude": g.latitude,
                "longitude": g.longitude,
                "accuracy": g.accuracy.unwrap_or(0.0),
                "timestamp": now_ms,
            })
        });
        let mut params = json!({ "browserContextId": &self.shared.browser_context_id });
        if let Some(geo) = payload {
            params["geolocation"] = geo;
        }
        self.shared
            .conn
            .call_browser("Playwright.setGeolocationOverride", Some(params))
            .await?;
        Ok(())
    }

    async fn set_http_credentials(
        &self,
        http_credentials: Option<HttpCredentialsSpec>,
    ) -> Result<(), EngineError> {
        *self.shared.http_credentials.lock().await = http_credentials.clone();
        let params = build_auth_credentials_params(
            http_credentials.as_ref(),
            self.shared.config.proxy_credentials.as_ref(),
        );
        for page in self.shared.live_pages().await {
            let _ = self
                .shared
                .conn
                .call_page_proxy(
                    &page.page_proxy_id,
                    "Emulation.setAuthCredentials",
                    Some(params.clone()),
                )
                .await;
            page.update_extra_headers().await;
            page.sync_interception_state().await;
        }
        Ok(())
    }

    async fn new_page_context(&self) -> Result<Box<dyn EngineContext>, EngineError> {
        let page = Self::create_and_attach_page(&self.shared).await?;
        Ok(Box::new(LinuxWebKitContext {
            shared: Arc::clone(&self.shared),
            page,
            is_root: false,
            disposed: AtomicBool::new(false),
        }))
    }

    async fn claim_popup_context(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<Box<dyn EngineContext>>, EngineError> {
        let opener_id = self.page.page_proxy_id.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

        let announced = loop {
            let notified = self.shared.popup_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(item) = {
                let mut map = self.shared.popups_by_opener.lock().await;
                let popped = map.get_mut(&opener_id).and_then(std::collections::VecDeque::pop_front);
                if map.get(&opener_id).is_some_and(|q| q.is_empty()) {
                    map.remove(&opener_id);
                }
                popped
            } {
                break item;
            }

            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(None);
            }
        };

        if !announced.browser_context_id.is_empty()
            && announced.browser_context_id != self.shared.browser_context_id
        {
            return Ok(None);
        }
        let page = Self::attach_page_proxy(&self.shared, announced.page_proxy_id).await?;
        // Wait briefly for the popup's initial non-blank navigation if one is already underway.
        let nav_deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
        page.wait_popup_initial_load(nav_deadline).await;

        Ok(Some(Box::new(LinuxWebKitContext {
            shared: Arc::clone(&self.shared),
            page,
            is_root: false,
            disposed: AtomicBool::new(false),
        })))
    }

    async fn dispose(&self) -> Result<(), EngineError> {
        if self.disposed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.is_root {
            let active_dls: Vec<String> = {
                let mut dls = self.shared.active_downloads.lock().await;
                std::mem::take(&mut *dls)
            };
            for uuid in active_dls {
                let _ = self
                    .shared
                    .conn
                    .call_browser("Playwright.cancelDownload", Some(json!({ "uuid": uuid })))
                    .await;
            }
            let pages = self.shared.live_pages().await;
            for p in pages {
                p.mark_closed().await;
                self.shared.unregister_page(&p.page_proxy_id).await;
            }
            let _ = self
                .shared
                .conn
                .call_browser(
                    "Playwright.deleteContext",
                    Some(json!({ "browserContextId": &self.shared.browser_context_id })),
                )
                .await;
            let _ = std::fs::remove_dir_all(&self.shared.download_dir);
        } else {
            let target_id = self.page.active_target_id().await;
            if let Some(tid) = target_id {
                let _ = self
                    .shared
                    .conn
                    .call_page_proxy(
                        &self.page.page_proxy_id,
                        "Target.close",
                        Some(json!({ "targetId": tid, "runBeforeUnload": false })),
                    )
                    .await;
            }
            self.page.mark_closed().await;
            self.shared.unregister_page(&self.page.page_proxy_id).await;
        }
        Ok(())
    }
}

impl Drop for LinuxWebKitContext {
    fn drop(&mut self) {
        if self.is_root && !self.disposed.swap(true, Ordering::AcqRel) {
            let _ = std::fs::remove_dir_all(&self.shared.download_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_auth_credentials_params_includes_proxy_credentials_without_http_creds() {
        let proxy = ("svc".to_string(), "secret".to_string());
        let params = build_auth_credentials_params(None, Some(&proxy));
        assert_eq!(params["credentials"], json!([]));
        assert_eq!(
            params["proxyCredentials"],
            json!({ "username": "svc", "password": "secret" })
        );

        let http = HttpCredentialsSpec {
            username: "alice".to_string(),
            password: "pw".to_string(),
            origin: Some("https://api.example.com".to_string()),
            send: Some("always".to_string()),
        };
        let both = build_auth_credentials_params(Some(&http), Some(&proxy));
        assert_eq!(both["credentials"][0]["username"], "alice");
        assert_eq!(both["credentials"][0]["origin"], "https://api.example.com");
        assert_eq!(both["proxyCredentials"]["username"], "svc");

        let neither = build_auth_credentials_params(None, None);
        assert!(neither.get("proxyCredentials").is_none());
    }

    #[test]
    fn origin_scoped_always_auth_matches_only_configured_origin() {
        let creds = HttpCredentialsSpec {
            username: "alice".to_string(),
            password: "secret".to_string(),
            origin: Some("https://API.Example.com:443".to_string()),
            send: Some("always".to_string()),
        };
        assert!(http_credentials_needs_origin_interception(Some(&creds)));
        let hdr = origin_scoped_always_auth_header_for(
            Some(&creds),
            "https://api.example.com/v1/data",
        );
        assert_eq!(hdr.as_deref(), Some("Basic YWxpY2U6c2VjcmV0"));
        assert!(
            origin_scoped_always_auth_header_for(Some(&creds), "https://evil.example.com/v1")
                .is_none()
        );
        assert!(
            origin_scoped_always_auth_header_for(Some(&creds), "http://api.example.com/v1")
                .is_none()
        );

        let challenge_only = HttpCredentialsSpec {
            send: Some("unauthorized".to_string()),
            ..creds
        };
        assert!(!http_credentials_needs_origin_interception(Some(
            &challenge_only
        )));
        assert!(
            origin_scoped_always_auth_header_for(
                Some(&challenge_only),
                "https://api.example.com/v1"
            )
            .is_none()
        );
    }
}
