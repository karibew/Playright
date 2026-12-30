//! Top-level Linux `WebKitEngine` implementing `BrowserEngine` over Playwright's
//! patched WebKit (`pw_run.sh --inspector-pipe`).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use playright_engine::process_mem::process_tree_rss_bytes_async;
use playright_engine::{
    BrowserEngine, ContextOptions, EngineCapabilities, EngineContext, EngineError, EngineHealth,
    EngineRawEvent, DOWNLOAD_ROOT,
};
use playright_protocol::{EngineKind, ErrorCode, TelemetryEventKind};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::linux_pins::{
    discover_linux_webkit_binary, MANAGED_WEBKIT_BIN, PINNED_WEBKIT_BROWSER_VERSION,
};

use super::context::LinuxWebKitContext;
use super::page::PageSharedState;
use super::transport::{WkConnection, WkEvent};

const MAX_DOWNLOAD_UUID_BYTES: usize = 128;
const MAX_TRACKED_DOWNLOADS: usize = 2048;
const MAX_QUEUED_POPUPS: usize = 2048;

pub(crate) fn create_private_dir(path: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| {
            EngineError::Internal(format!(
                "failed to create private download directory {}: {e}",
                path.display()
            ))
        })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        EngineError::Internal(format!(
            "failed to set 0700 permissions on download directory {}: {e}",
            path.display()
        ))
    })?;
    Ok(())
}

fn validate_download_uuid(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid.len() <= MAX_DOWNLOAD_UUID_BYTES
        && uuid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn resolve_safe_download_path(base_dir: &Path, uuid: &str) -> Option<PathBuf> {
    if !validate_download_uuid(uuid) {
        return None;
    }
    let path = base_dir.join(uuid);
    if path.parent() != Some(base_dir) {
        return None;
    }
    Some(path)
}

fn prune_destroyed_popup(map: &mut HashMap<String, VecDeque<PopupAnnouncement>>, ppid: &str) {
    map.remove(ppid);
    map.retain(|_, queue| {
        queue.retain(|item| item.page_proxy_id != ppid);
        !queue.is_empty()
    });
}

#[derive(Debug, Clone)]
pub(crate) struct PopupAnnouncement {
    pub(crate) page_proxy_id: String,
    pub(crate) browser_context_id: String,
}

#[derive(Debug, Clone)]
struct DownloadTracker {
    page_proxy_id: String,
    url: String,
    suggested_filename: String,
    download_path: PathBuf,
    started_emitted: bool,
}

pub(crate) type PageSinkMap = Arc<RwLock<HashMap<String, Arc<PageSharedState>>>>;
pub(crate) type PopupMap = Arc<Mutex<HashMap<String, VecDeque<PopupAnnouncement>>>>;

pub struct WebKitEngine {
    conn: Arc<WkConnection>,
    shutting_down: Arc<AtomicBool>,
    browser_router: Mutex<Option<JoinHandle<()>>>,
    page_sinks: PageSinkMap,
    popups_by_opener: PopupMap,
    popup_notify: Arc<Notify>,
    download_dir: PathBuf,
}

impl WebKitEngine {
    pub fn helper_pid(&self) -> Option<u32> {
        self.conn.is_alive().then(|| self.conn.pid())
    }

    pub async fn launch(runtime_dir: &Path) -> Result<Arc<Self>, EngineError> {
        let binary = resolve_launch_binary(runtime_dir)?;
        let headless = !env_is_truthy("PLAYRIGHT_HEADED");

        let download_dir = DOWNLOAD_ROOT
            .get()
            .cloned()
            .unwrap_or_else(|| runtime_dir.join("downloads"))
            .join("webkit");
        create_private_dir(&download_dir)?;

        let conn = WkConnection::spawn(&binary, headless)?;
        let browser_rx = conn.subscribe_browser();

        if let Err(err) = conn.call_browser("Playwright.enable", None).await {
            let _ = conn.shutdown().await;
            return Err(err);
        }

        let shutting_down = Arc::new(AtomicBool::new(false));
        let page_sinks: PageSinkMap = Arc::new(RwLock::new(HashMap::new()));
        let popups_by_opener: PopupMap = Arc::new(Mutex::new(HashMap::new()));
        let popup_notify = Arc::new(Notify::new());

        let router_handle = tokio::spawn(run_browser_event_loop(
            browser_rx,
            Arc::clone(&conn),
            Arc::clone(&page_sinks),
            Arc::clone(&popups_by_opener),
            Arc::clone(&popup_notify),
            download_dir.clone(),
        ));

        Ok(Arc::new(Self {
            conn,
            shutting_down,
            browser_router: Mutex::new(Some(router_handle)),
            page_sinks,
            popups_by_opener,
            popup_notify,
            download_dir,
        }))
    }
}

fn env_is_truthy(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            let lc = v.trim().to_ascii_lowercase();
            matches!(lc.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

fn resolve_launch_binary(runtime_dir: &Path) -> Result<PathBuf, EngineError> {
    if let Ok(env_bin) = std::env::var("PLAYRIGHT_WEBKIT_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(p);
            }
            let nested = p.join(MANAGED_WEBKIT_BIN);
            if nested.is_file() {
                return Ok(nested);
            }
            return Err(EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("PLAYRIGHT_WEBKIT_BIN does not exist: {trimmed}"),
                false,
            ));
        }
    }

    discover_linux_webkit_binary(runtime_dir).ok_or_else(|| {
        EngineError::coded(
            ErrorCode::EngineUnavailable,
            "Linux WebKit browser not installed; run `playright install webkit` or set PLAYRIGHT_WEBKIT_BIN",
            false,
        )
    })
}

async fn run_browser_event_loop(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<WkEvent>,
    conn: Arc<WkConnection>,
    page_sinks: PageSinkMap,
    popups_by_opener: PopupMap,
    popup_notify: Arc<Notify>,
    download_dir: PathBuf,
) {
    let mut downloads: HashMap<String, DownloadTracker> = HashMap::new();

    while let Some(ev) = rx.recv().await {
        match ev.method.as_str() {
            "Playwright.pageProxyCreated" => {
                let page_proxy_id = ev.params["pageProxyId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let browser_context_id = ev.params["browserContextId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let opener_id = ev.params["openerId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if !page_proxy_id.is_empty() && !opener_id.is_empty() {
                    let mut map = popups_by_opener.lock().await;
                    let total_queued: usize = map.values().map(VecDeque::len).sum();
                    if total_queued < MAX_QUEUED_POPUPS {
                        map.entry(opener_id)
                            .or_default()
                            .push_back(PopupAnnouncement {
                                page_proxy_id,
                                browser_context_id,
                            });
                        drop(map);
                        popup_notify.notify_waiters();
                    } else {
                        warn!(
                            count = total_queued,
                            "dropping Playwright.pageProxyCreated popup: queue limit reached"
                        );
                    }
                }
            }
            "Playwright.pageProxyDestroyed" => {
                if let Some(ppid) = ev.params["pageProxyId"].as_str() {
                    if let Some(page) = page_sinks.write().await.remove(ppid) {
                        page.mark_closed().await;
                    }
                    {
                        let mut map = popups_by_opener.lock().await;
                        prune_destroyed_popup(&mut map, ppid);
                    }
                    conn.remove_page_proxy(ppid);
                }
            }
            "Playwright.provisionalLoadFailed" => {
                if let Some(ppid) = ev.params["pageProxyId"].as_str() {
                    let err_text = ev.params["error"]
                        .as_str()
                        .unwrap_or("Provisional load failed")
                        .to_string();
                    let loader_id = ev.params["loaderId"].as_str().map(ToString::to_string);
                    let page_opt = page_sinks.read().await.get(ppid).cloned();
                    if let Some(page) = page_opt {
                        page.handle_provisional_load_failed(loader_id, err_text)
                            .await;
                    }
                }
            }
            "Playwright.windowOpen" => {
                debug!("WebKit Playwright.windowOpen: {:?}", ev.params);
            }
            "Playwright.downloadCreated" => {
                let uuid = ev.params["uuid"].as_str().unwrap_or_default().to_string();
                let ppid = ev.params["pageProxyId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let url = ev.params["url"].as_str().unwrap_or_default().to_string();
                let page_opt = page_sinks.read().await.get(&ppid).cloned();
                let base_dir = page_opt
                    .as_ref()
                    .map(|p| p.ctx.download_dir.as_path())
                    .unwrap_or(download_dir.as_path());
                let Some(path) = resolve_safe_download_path(base_dir, &uuid) else {
                    warn!(uuid = %uuid, "rejecting invalid WebKit download uuid");
                    continue;
                };
                if downloads.len() >= MAX_TRACKED_DOWNLOADS {
                    warn!(
                        count = downloads.len(),
                        "dropping WebKit downloadCreated: tracked downloads limit reached"
                    );
                    continue;
                }
                if let Some(ref page) = page_opt {
                    let mut active = page.ctx.active_downloads.lock().await;
                    if active.len() < MAX_TRACKED_DOWNLOADS {
                        active.push(uuid.clone());
                    }
                }
                downloads.insert(
                    uuid,
                    DownloadTracker {
                        page_proxy_id: ppid.clone(),
                        url,
                        suggested_filename: String::new(),
                        download_path: path,
                        started_emitted: false,
                    },
                );
                // Hold TelemetryEventKind::Download { state: "started" } until
                // `Playwright.downloadFilenameSuggested` (or `downloadFinished` fallback) so
                // `waitForEvent('download')` receives the real suggested filename.
                if let Some(page) = page_opt {
                    let _ = page.events_tx.send(EngineRawEvent::MainFrameNavigationEnded);
                }
            }
            "Playwright.downloadFilenameSuggested" => {
                let uuid = ev.params["uuid"].as_str().unwrap_or_default();
                let suggested = ev.params["suggestedFilename"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                if let Some(dl) = downloads.get_mut(uuid) {
                    dl.suggested_filename = suggested.clone();
                    if !dl.started_emitted {
                        dl.started_emitted = true;
                        let page_opt = page_sinks.read().await.get(&dl.page_proxy_id).cloned();
                        if let Some(page) = page_opt {
                            let _ = page.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::Download {
                                    download_id: uuid.to_string(),
                                    url: dl.url.clone(),
                                    suggested_filename: suggested,
                                    state: "started".to_string(),
                                    path: None,
                                    error: None,
                                },
                            ));
                        }
                    }
                }
            }
            "Playwright.downloadFinished" => {
                let uuid = ev.params["uuid"].as_str().unwrap_or_default();
                let error = ev.params["error"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if let Some(dl) = downloads.remove(uuid) {
                    let state = match error.as_deref() {
                        None => "completed",
                        Some(msg) if msg.to_ascii_lowercase().contains("cancel") => "canceled",
                        Some(_) => "failed",
                    };
                    let path = if error.is_none() {
                        Some(dl.download_path.to_string_lossy().to_string())
                    } else {
                        None
                    };
                    let suggested_filename = if dl.suggested_filename.is_empty() {
                        "download".to_string()
                    } else {
                        dl.suggested_filename
                    };
                    let page_opt = page_sinks.read().await.get(&dl.page_proxy_id).cloned();
                    if let Some(page) = page_opt {
                        page.ctx
                            .active_downloads
                            .lock()
                            .await
                            .retain(|id| id != uuid);
                        if !dl.started_emitted {
                            let _ = page.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::Download {
                                    download_id: uuid.to_string(),
                                    url: dl.url.clone(),
                                    suggested_filename: suggested_filename.clone(),
                                    state: "started".to_string(),
                                    path: None,
                                    error: None,
                                },
                            ));
                        }
                        let _ = page.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::Download {
                                download_id: uuid.to_string(),
                                url: dl.url,
                                suggested_filename,
                                state: state.to_string(),
                                path,
                                error,
                            },
                        ));
                    }
                }
            }
            _ => {}
        }
    }
}

#[async_trait]
impl BrowserEngine for WebKitEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::WebKit
    }

    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            supports_backend_node_id: false,
            supports_freeze_lifecycle: false,
            supports_network_body: true,
            supports_network_interception: true,
        }
    }

    fn browser_version(&self) -> Option<String> {
        Some(PINNED_WEBKIT_BROWSER_VERSION.to_string())
    }

    fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    async fn health_check(&self) -> Result<EngineHealth, EngineError> {
        let alive = self.conn.health_check();
        let pid = self.conn.pid();
        let tree_rss_bytes = if alive && pid > 0 {
            process_tree_rss_bytes_async(pid).await
        } else {
            0
        };
        Ok(EngineHealth {
            alive,
            pid: (pid > 0).then_some(pid),
            tree_rss_bytes,
            prewarmed_count: 0,
        })
    }

    async fn claim_context(
        &self,
        opts: ContextOptions,
    ) -> Result<Box<dyn EngineContext>, EngineError> {
        let ctx = LinuxWebKitContext::create(
            Arc::clone(&self.conn),
            Arc::clone(&self.page_sinks),
            Arc::clone(&self.popups_by_opener),
            Arc::clone(&self.popup_notify),
            self.download_dir.clone(),
            opts,
        )
        .await?;
        Ok(Box::new(ctx))
    }

    async fn shutdown(&self) -> Result<(), EngineError> {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(handle) = self.browser_router.lock().await.take() {
            handle.abort();
        }
        self.conn.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_uuid_rejects_hostile_and_accepts_safe_values() {
        let base = Path::new("/tmp/playright-downloads/ctx-1");

        let max_len = "a".repeat(MAX_DOWNLOAD_UUID_BYTES);
        for valid in [
            "550e8400-e29b-41d4-a716-446655440000",
            "abc_123-XYZ",
            max_len.as_str(),
        ] {
            let resolved = resolve_safe_download_path(base, valid);
            assert_eq!(resolved, Some(base.join(valid)), "expected valid: {valid}");
        }

        let too_long = "a".repeat(MAX_DOWNLOAD_UUID_BYTES + 1);
        for hostile in [
            "",
            "../etc/passwd",
            "../../secret",
            "/etc/passwd",
            "a/b",
            "a\\b",
            ".",
            "..",
            "file.txt",
            "abc\0def",
            "café",
            too_long.as_str(),
        ] {
            assert!(
                resolve_safe_download_path(base, hostile).is_none(),
                "expected hostile uuid to be rejected: {hostile:?}"
            );
        }
    }

    #[test]
    fn prune_destroyed_popup_removes_unclaimed_popups_and_empty_openers() {
        let mut map: HashMap<String, VecDeque<PopupAnnouncement>> = HashMap::new();
        map.entry("opener-1".to_string())
            .or_default()
            .push_back(PopupAnnouncement {
                page_proxy_id: "popup-1".to_string(),
                browser_context_id: "ctx-1".to_string(),
            });
        map.entry("opener-1".to_string())
            .or_default()
            .push_back(PopupAnnouncement {
                page_proxy_id: "popup-2".to_string(),
                browser_context_id: "ctx-1".to_string(),
            });
        map.entry("opener-2".to_string())
            .or_default()
            .push_back(PopupAnnouncement {
                page_proxy_id: "popup-3".to_string(),
                browser_context_id: "ctx-1".to_string(),
            });

        prune_destroyed_popup(&mut map, "popup-1");
        assert_eq!(map["opener-1"].len(), 1);
        assert_eq!(map["opener-1"][0].page_proxy_id, "popup-2");

        prune_destroyed_popup(&mut map, "popup-2");
        assert!(!map.contains_key("opener-1"));
        assert!(map.contains_key("opener-2"));

        prune_destroyed_popup(&mut map, "opener-2");
        assert!(map.is_empty());
    }
}
