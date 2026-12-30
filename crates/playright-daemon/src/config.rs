use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use playright_cdp::IgnoreDefaultArgs;
use playright_protocol::{EngineKind, ViewportConfig};
use serde::{Deserialize, Serialize};

/// Wrapper around custom CDP upgrade headers that never prints secret header values in `Debug`.
#[derive(Clone, Default)]
pub struct RedactedHeaders(pub BTreeMap<String, String>);

impl std::fmt::Debug for RedactedHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{} redacted header(s)>", self.0.len())
    }
}

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub pid_path: PathBuf,
    pub daemon_version_path: PathBuf,
    pub lock_path: PathBuf,
    pub log_path: PathBuf,
    pub config_path: PathBuf,
    pub profiles_dir: PathBuf,
    pub hibernated_dir: PathBuf,
    pub frames_dir: PathBuf,
    pub chrome_profile_dir: PathBuf,
}

impl RuntimePaths {
    pub fn resolve() -> anyhow::Result<Self> {
        let runtime_dir = if let Ok(env_dir) = std::env::var("PLAYRIGHT_RUNTIME_DIR") {
            PathBuf::from(env_dir)
        } else {
            let home = std::env::var("HOME")
                .map_err(|_| anyhow::anyhow!("HOME environment variable not set"))?;
            PathBuf::from(home).join(".playright")
        };

        Ok(Self::from_root(runtime_dir))
    }

    pub fn from_root(runtime_dir: PathBuf) -> Self {
        Self {
            socket_path: runtime_dir.join("playrightd.sock"),
            pid_path: runtime_dir.join("playrightd.pid"),
            daemon_version_path: runtime_dir.join("daemon.version"),
            lock_path: runtime_dir.join("playrightd.lock"),
            log_path: runtime_dir.join("playrightd.log"),
            config_path: runtime_dir.join("config.toml"),
            profiles_dir: runtime_dir.join("profiles"),
            hibernated_dir: runtime_dir.join("hibernated"),
            frames_dir: runtime_dir.join("cache").join("frames"),
            chrome_profile_dir: runtime_dir.join("chrome-profile"),
            runtime_dir,
        }
    }

    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        for dir in [
            &self.runtime_dir,
            &self.profiles_dir,
            &self.hibernated_dir,
            &self.frames_dir,
            &self.chrome_profile_dir,
        ] {
            std::fs::create_dir_all(dir)?;
            set_dir_mode_0700(dir);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn set_dir_mode_0700(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PlayRightConfig {
    pub daemon: DaemonConfig,
    #[serde(skip)]
    pub invalid_retention: bool,
    pub retention: std::collections::BTreeMap<crate::retention::Kind, crate::retention::Limits>,
    pub memory: MemoryConfig,
    pub engines: EnginesConfig,
    pub settle: SettleConfig,
    pub vision: VisionConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub idle_timeout_secs: u64,
    pub max_sessions: usize,
    pub max_workers: usize,
    pub max_web_servers: usize,
    pub web_server_idle_secs: u64,
    pub frame_cache_max_mb: usize,
    /// Optional millisecond override for the quiet-period threshold before full retention GC
    /// (`PLAYRIGHT_RETENTION_IDLE_MS`). Defaults to 2000ms when `None`.
    #[serde(skip)]
    pub retention_idle_ms: Option<u64>,
    /// When set (`PLAYRIGHT_TCP_READONLY_LIFECYCLE=1`), remote TCP connections cannot invoke
    /// `Command::Shutdown` (only the private 0600 UDS socket or `SIGTERM` can shut down).
    #[serde(skip)]
    pub tcp_readonly_lifecycle: bool,
    /// Engine served by a `browserType.launchServer()` daemon (`PLAYRIGHT_SERVER_ENGINE`).
    #[serde(skip)]
    pub server_engine: Option<EngineKind>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 1800,
            max_sessions: 64,
            max_workers: crate::budget::default_workers(),
            max_web_servers: 2,
            web_server_idle_secs: 30,
            frame_cache_max_mb: 256,
            retention_idle_ms: None,
            tcp_readonly_lifecycle: false,
            server_engine: None,
        }
    }
}

impl DaemonConfig {
    pub fn retention_idle(&self) -> Duration {
        Duration::from_millis(self.retention_idle_ms.unwrap_or(2_000))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub max_hot_tabs: usize,
    pub prewarmed_contexts: usize,
    pub freeze_after_secs: u64,
    pub hibernate_after_secs: u64,
    /// Optional millisecond override for `freeze_after_secs` (`PLAYRIGHT_FREEZE_MS`).
    /// When `None`, `freeze_after()` uses `Duration::from_secs(freeze_after_secs)`.
    #[serde(skip)]
    pub freeze_after_ms: Option<u64>,
    /// Optional millisecond override for `hibernate_after_secs` (`PLAYRIGHT_HIBERNATE_MS`).
    /// When `None`, `hibernate_after()` uses `Duration::from_secs(hibernate_after_secs)`.
    #[serde(skip)]
    pub hibernate_after_ms: Option<u64>,
    pub respect_macos_memory_pressure: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            max_hot_tabs: 4,
            prewarmed_contexts: 1,
            freeze_after_secs: 30,
            hibernate_after_secs: 600,
            freeze_after_ms: None,
            hibernate_after_ms: None,
            respect_macos_memory_pressure: true,
        }
    }
}

impl MemoryConfig {
    pub fn freeze_after(&self) -> Duration {
        match self.freeze_after_ms {
            Some(ms) => Duration::from_millis(ms),
            None => Duration::from_secs(self.freeze_after_secs),
        }
    }

    pub fn hibernate_after(&self) -> Duration {
        match self.hibernate_after_ms {
            Some(ms) => Duration::from_millis(ms),
            None => Duration::from_secs(self.hibernate_after_secs),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EnginesConfig {
    pub chromium: ChromiumEngineConfig,
    pub webkit: WebKitEngineConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebKitEngineConfig {
    /// `"auto"` to use the bundled `playright-webkit` helper binary, or an explicit path.
    pub helper_path: String,
    pub headless: bool,
    pub default_viewport: ViewportConfig,
    pub launch_timeout_ms: Option<u64>,
    pub proxy_server: Option<String>,
    pub proxy_bypass: Option<String>,
    pub env: BTreeMap<String, String>,
}

impl Default for WebKitEngineConfig {
    fn default() -> Self {
        Self {
            helper_path: "auto".to_string(),
            headless: true,
            default_viewport: ViewportConfig::default(),
            launch_timeout_ms: None,
            proxy_server: None,
            proxy_bypass: None,
            env: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChromiumEngineConfig {
    pub binary_path: String,
    pub channel: Option<String>,
    pub headless: bool,
    pub renderer_process_limit: u32,
    pub js_max_old_space_mb: u32,
    pub gpu_mem_available_mb: u32,
    /// Headless Chrome renders with the GPU (`PLAYRIGHT_CHROME_GPU=1`). Off by default: software
    /// rendering saves the ~250 MB the GPU process holds. A headed browser always uses it.
    pub gpu: bool,
    pub default_viewport: ViewportConfig,
    pub extra_args: Vec<String>,
    pub devtools: bool,
    pub env: BTreeMap<String, String>,
    pub ignore_default_args: IgnoreDefaultArgs,
    pub proxy_server: Option<String>,
    pub proxy_bypass: Option<String>,
    pub launch_timeout_ms: Option<u64>,
    /// Caller-managed persistent profile directory (`PLAYRIGHT_PERSISTENT_USER_DATA_DIR`).
    /// Daemon shutdown never deletes this directory.
    #[serde(skip)]
    pub persistent_user_data_dir: Option<PathBuf>,
    /// External CDP WebSocket URL (`PLAYRIGHT_CDP_ENDPOINT`, e.g. `ws://127.0.0.1:9222/devtools/browser/...`).
    #[serde(skip)]
    pub cdp_endpoint: Option<String>,
    /// Custom WebSocket upgrade headers (`PLAYRIGHT_CDP_HEADERS_JSON`). Never logged or exposed in status.
    #[serde(skip)]
    pub cdp_headers: RedactedHeaders,
    /// Validation error captured when `PLAYRIGHT_CDP_HEADERS_JSON` is malformed (without secret values).
    #[serde(skip)]
    pub cdp_headers_error: Option<String>,
}

impl Default for ChromiumEngineConfig {
    fn default() -> Self {
        Self {
            binary_path: "auto".to_string(),
            channel: None,
            headless: true,
            renderer_process_limit: 6,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 256,
            gpu: false,
            default_viewport: ViewportConfig::default(),
            extra_args: Vec::new(),
            devtools: false,
            env: BTreeMap::new(),
            ignore_default_args: IgnoreDefaultArgs::None,
            proxy_server: None,
            proxy_bypass: None,
            launch_timeout_ms: None,
            persistent_user_data_dir: None,
            cdp_endpoint: None,
            cdp_headers: RedactedHeaders::default(),
            cdp_headers_error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SettleConfig {
    pub quiet_window_ms: u64,
    pub default_timeout_ms: u64,
    pub ignore_url_patterns: Vec<String>,
}

impl Default for SettleConfig {
    fn default() -> Self {
        Self {
            quiet_window_ms: 50,
            default_timeout_ms: 5000,
            ignore_url_patterns: vec![
                "*/_next/webpack-hmr*".to_string(),
                "*/__nextjs_original-stack-frame*".to_string(),
                "*/@vite/client*".to_string(),
                "*/__vite_ping*".to_string(),
                "*/sockjs-node*".to_string(),
                "*://*.posthog.com/*".to_string(),
                "*://*.sentry.io/*".to_string(),
                "*://www.google-analytics.com/*".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    pub max_som_badges: usize,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            max_som_badges: 120,
        }
    }
}

impl PlayRightConfig {
    pub fn load(paths: &RuntimePaths) -> Self {
        let invalid = || Self { invalid_retention: true, ..Self::default() };
        let mut cfg = match std::fs::read_to_string(&paths.config_path) {
            Ok(txt) => toml::from_str::<Self>(&txt).unwrap_or_else(|_| invalid()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(_) => invalid(),
        };

        cfg.daemon.max_workers = std::env::var("PLAYRIGHT_MAX_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(cfg.daemon.max_workers)
            .clamp(1, tokio::sync::Semaphore::MAX_PERMITS.min(u32::MAX as usize));
        cfg.daemon.max_web_servers = cfg.daemon.max_web_servers.max(1);
        if let Ok(v) = std::env::var("PLAYRIGHT_MAX_HOT_TABS") {
            if let Ok(n) = v.parse::<usize>() {
                cfg.memory.max_hot_tabs = n.max(1);
            }
        }
        if let Ok(v) = std::env::var("PLAYRIGHT_FREEZE_SECS") {
            if let Ok(n) = v.parse::<u64>() {
                cfg.memory.freeze_after_secs = n;
            }
        }
        if let Ok(v) = std::env::var("PLAYRIGHT_HIBERNATE_SECS") {
            if let Ok(n) = v.parse::<u64>() {
                cfg.memory.hibernate_after_secs = n;
            }
        }
        if let Ok(v) = std::env::var("PLAYRIGHT_DAEMON_IDLE_SECS") {
            if let Ok(n) = v.parse::<u64>() {
                cfg.daemon.idle_timeout_secs = n;
            }
        }
        apply_ms_idle_overrides(
            &mut cfg,
            std::env::var("PLAYRIGHT_FREEZE_MS").ok().as_deref(),
            std::env::var("PLAYRIGHT_HIBERNATE_MS").ok().as_deref(),
            std::env::var("PLAYRIGHT_RETENTION_IDLE_MS").ok().as_deref(),
            std::env::var("PLAYRIGHT_NO_HIBERNATE").as_deref() == Ok("1"),
        );
        if let Ok(raw) = std::env::var("PLAYRIGHT_LAUNCH_OPTIONS_JSON") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(exe) = v.get("executablePath").and_then(|x| x.as_str()) {
                    if !exe.is_empty() {
                        cfg.engines.chromium.binary_path = exe.to_string();
                    }
                }
                if let Some(ch) = v.get("channel").and_then(|x| x.as_str()) {
                    if !ch.is_empty() {
                        cfg.engines.chromium.channel = Some(ch.to_string());
                    }
                }
                let explicit_headless = v.get("headless").and_then(|x| x.as_bool());
                if let Some(h) = explicit_headless {
                    cfg.engines.chromium.headless = h;
                }
                if let Some(dt) = v.get("devtools").and_then(|x| x.as_bool()) {
                    cfg.engines.chromium.devtools = dt;
                    if dt && explicit_headless.is_none() {
                        cfg.engines.chromium.headless = false;
                    }
                }
                if let Some(args) = v.get("args").and_then(|x| x.as_array()) {
                    cfg.engines.chromium.extra_args = args
                        .iter()
                        .filter_map(|item| item.as_str().map(ToString::to_string))
                        .collect();
                }
                if let Some(env_obj) = v.get("env").and_then(|x| x.as_object()) {
                    for (k, val) in env_obj {
                        let s = match val {
                            serde_json::Value::String(s) => s.clone(),
                            serde_json::Value::Number(n) => n.to_string(),
                            serde_json::Value::Bool(b) => b.to_string(),
                            _ => continue,
                        };
                        cfg.engines.chromium.env.insert(k.clone(), s);
                    }
                }
                if let Some(timeout) = v.get("timeout").and_then(|x| x.as_u64()) {
                    cfg.engines.chromium.launch_timeout_ms = Some(timeout);
                }
                if let Some(ida) = v.get("ignoreDefaultArgs") {
                    match ida {
                        serde_json::Value::Bool(true) => {
                            cfg.engines.chromium.ignore_default_args = IgnoreDefaultArgs::All;
                        }
                        serde_json::Value::Bool(false) => {
                            cfg.engines.chromium.ignore_default_args = IgnoreDefaultArgs::None;
                        }
                        serde_json::Value::Array(arr) => {
                            let list: Vec<String> = arr
                                .iter()
                                .filter_map(|item| item.as_str().map(ToString::to_string))
                                .collect();
                            cfg.engines.chromium.ignore_default_args =
                                IgnoreDefaultArgs::Filter(list);
                        }
                        _ => {}
                    }
                }
                if let Some(proxy) = v.get("proxy").and_then(|x| x.as_object()) {
                    if let Some(server) = proxy.get("server").and_then(|x| x.as_str()) {
                        if !server.is_empty() {
                            cfg.engines.chromium.proxy_server = Some(server.to_string());
                        }
                    }
                    if let Some(bypass) = proxy.get("bypass").and_then(|x| x.as_str()) {
                        if !bypass.is_empty() {
                            cfg.engines.chromium.proxy_bypass = Some(bypass.to_string());
                        }
                    }
                }
            }
        }
        if let Ok(ch) = std::env::var("PLAYRIGHT_CHROME_CHANNEL") {
            let trimmed = ch.trim();
            if !trimmed.is_empty() {
                cfg.engines.chromium.channel = Some(trimmed.to_string());
            }
        }
        if let Ok(p) = std::env::var("PLAYRIGHT_CHROME_PATH") {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                cfg.engines.chromium.binary_path = trimmed.to_string();
            }
        }
        if let Ok(p) = std::env::var("PLAYRIGHT_WEBKIT_HELPER_PATH") {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                cfg.engines.webkit.helper_path = trimmed.to_string();
            }
        }
        if matches!(
            std::env::var("PLAYRIGHT_HEADED").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        ) {
            cfg.engines.chromium.headless = false;
            cfg.engines.webkit.headless = false;
        }
        if matches!(
            std::env::var("PLAYRIGHT_CHROME_GPU").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        ) {
            cfg.engines.chromium.gpu = true;
        }
        if let Ok(dir) = std::env::var("PLAYRIGHT_PERSISTENT_USER_DATA_DIR") {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                cfg.engines.chromium.persistent_user_data_dir = Some(PathBuf::from(trimmed));
                cfg.memory.prewarmed_contexts = 0;
            }
        }
        if let Ok(ep) = std::env::var("PLAYRIGHT_CDP_ENDPOINT") {
            let trimmed = ep.trim();
            if !trimmed.is_empty() {
                cfg.engines.chromium.cdp_endpoint = Some(trimmed.to_string());
                cfg.memory.prewarmed_contexts = 0;
            }
        }
        if let Ok(raw_headers) = std::env::var("PLAYRIGHT_CDP_HEADERS_JSON") {
            let trimmed = raw_headers.trim();
            if !trimmed.is_empty() {
                match serde_json::from_str::<BTreeMap<String, String>>(trimmed) {
                    Ok(map) => match playright_cdp::ws_client::validate_ws_headers(&map) {
                        Ok(()) => cfg.engines.chromium.cdp_headers = RedactedHeaders(map),
                        Err(msg) => cfg.engines.chromium.cdp_headers_error = Some(msg),
                    },
                    Err(_) => {
                        cfg.engines.chromium.cdp_headers_error = Some(
                            "PLAYRIGHT_CDP_HEADERS_JSON must be a JSON object mapping string header names to string values"
                                .to_string(),
                        );
                    }
                }
            }
        }
        if matches!(
            std::env::var("PLAYRIGHT_TCP_READONLY_LIFECYCLE").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        ) {
            cfg.daemon.tcp_readonly_lifecycle = true;
        }
        if let Ok(eng) = std::env::var("PLAYRIGHT_SERVER_ENGINE") {
            match eng.trim().to_ascii_lowercase().as_str() {
                "chromium" => cfg.daemon.server_engine = Some(EngineKind::Chromium),
                "webkit" => cfg.daemon.server_engine = Some(EngineKind::WebKit),
                "ios-safari" | "ios" => cfg.daemon.server_engine = Some(EngineKind::IosSafari),
                _ => {}
            }
        }
        cfg
    }
}

const MIN_IDLE_OVERRIDE_MS: u64 = 20;

fn parse_optional_ms_override(raw: Option<&str>) -> Option<u64> {
    let n = raw?.trim().parse::<u64>().ok()?;
    Some(if n == 0 { 0 } else { n.max(MIN_IDLE_OVERRIDE_MS) })
}

fn apply_ms_idle_overrides(
    cfg: &mut PlayRightConfig,
    freeze_ms: Option<&str>,
    hibernate_ms: Option<&str>,
    retention_idle_ms: Option<&str>,
    no_hibernate: bool,
) {
    if let Some(ms) = parse_optional_ms_override(freeze_ms) {
        cfg.memory.freeze_after_ms = Some(ms);
    }
    if let Some(ms) = parse_optional_ms_override(hibernate_ms) {
        cfg.memory.hibernate_after_ms = Some(ms);
    }
    if let Some(raw) = retention_idle_ms {
        if let Ok(n) = raw.trim().parse::<u64>() {
            cfg.daemon.retention_idle_ms = Some(n.max(MIN_IDLE_OVERRIDE_MS));
        }
    }
    if let Some(f_ms) = cfg.memory.freeze_after_ms.filter(|&ms| ms > 0) {
        let hib_ms = u64::try_from(cfg.memory.hibernate_after().as_millis()).unwrap_or(u64::MAX);
        if hib_ms > 0 && hib_ms < f_ms {
            cfg.memory.hibernate_after_ms = Some(f_ms);
        }
    }
    if no_hibernate {
        cfg.memory.hibernate_after_secs = 0;
        cfg.memory.hibernate_after_ms = Some(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page left alone for a few seconds while the agent thinks must still be awake.
    #[test]
    fn idle_defaults_leave_time_to_think() {
        let cfg = MemoryConfig::default();
        assert_eq!(cfg.freeze_after_secs, 30);
        assert_eq!(cfg.hibernate_after_secs, 600);
        assert_eq!(cfg.freeze_after(), Duration::from_secs(30));
        assert_eq!(cfg.hibernate_after(), Duration::from_secs(600));
        assert_eq!(DaemonConfig::default().retention_idle(), Duration::from_secs(2));
    }

    #[test]
    fn idle_ms_overrides_clamp_and_preserve_ordering_and_backcompat() {
        // Direct mutation of *_secs remains honored when *_ms overrides are absent.
        let mut cfg = PlayRightConfig::default();
        cfg.memory.freeze_after_secs = 1;
        cfg.memory.hibernate_after_secs = 5;
        assert_eq!(cfg.memory.freeze_after(), Duration::from_secs(1));
        assert_eq!(cfg.memory.hibernate_after(), Duration::from_secs(5));
        assert_eq!(cfg.daemon.retention_idle(), Duration::from_millis(2_000));

        // Fast test overrides down to 20ms; sub-20ms non-zero values clamp up to 20ms.
        let mut fast = PlayRightConfig::default();
        apply_ms_idle_overrides(&mut fast, Some("5"), Some("200"), Some("10"), false);
        assert_eq!(fast.memory.freeze_after(), Duration::from_millis(20));
        assert_eq!(fast.memory.hibernate_after(), Duration::from_millis(200));
        assert_eq!(fast.daemon.retention_idle(), Duration::from_millis(20));

        // When freeze_ms is set, non-zero hibernate_after is clamped >= freeze_after.
        let mut ordered = PlayRightConfig::default();
        apply_ms_idle_overrides(&mut ordered, Some("500"), Some("200"), Some("100"), false);
        assert_eq!(ordered.memory.freeze_after(), Duration::from_millis(500));
        assert_eq!(ordered.memory.hibernate_after(), Duration::from_millis(500));
        assert_eq!(ordered.daemon.retention_idle(), Duration::from_millis(100));

        // Zero disables freeze/hibernate, and PLAYRIGHT_NO_HIBERNATE overrides hibernate_ms.
        let mut disabled = PlayRightConfig::default();
        apply_ms_idle_overrides(&mut disabled, Some("0"), Some("200"), None, true);
        assert_eq!(disabled.memory.freeze_after(), Duration::ZERO);
        assert_eq!(disabled.memory.hibernate_after(), Duration::ZERO);
        assert_eq!(disabled.daemon.retention_idle(), Duration::from_millis(2_000));

        // Invalid values are ignored without changing production defaults.
        let mut invalid = PlayRightConfig::default();
        apply_ms_idle_overrides(&mut invalid, Some("abc"), Some("-5"), Some("nope"), false);
        assert_eq!(invalid.memory.freeze_after(), Duration::from_secs(30));
        assert_eq!(invalid.memory.hibernate_after(), Duration::from_secs(600));
        assert_eq!(invalid.daemon.retention_idle(), Duration::from_millis(2_000));

        // Extreme hibernate_after_secs does not truncate/wrap when freeze_ms is set.
        let mut extreme = PlayRightConfig::default();
        extreme.memory.hibernate_after_secs = u64::MAX;
        apply_ms_idle_overrides(&mut extreme, Some("500"), None, None, false);
        assert_eq!(extreme.memory.freeze_after(), Duration::from_millis(500));
        assert_eq!(extreme.memory.hibernate_after(), Duration::from_secs(u64::MAX));
    }

    #[test]
    fn max_web_servers_is_clamped_to_at_least_one() {
        let dir = std::env::temp_dir().join(format!(
            "pr-cfg-mws-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths::from_root(dir.clone());
        std::fs::write(&paths.config_path, "[daemon]\nmax_web_servers = 0\n").unwrap();
        let cfg = PlayRightConfig::load(&paths);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(cfg.daemon.max_web_servers, 1);
    }

    #[test]
    fn webkit_engine_config_defaults_and_backwards_compatible_toml() {
        let legacy_toml = r#"
[engines.chromium]
headless = true
"#;
        let parsed: PlayRightConfig = toml::from_str(legacy_toml).expect("parse legacy config");
        assert_eq!(parsed.engines.webkit.helper_path, "auto");
        assert!(parsed.engines.webkit.headless);
        assert_eq!(parsed.engines.webkit.default_viewport, ViewportConfig::default());
        assert_eq!(parsed.engines.webkit.launch_timeout_ms, None);
        assert_eq!(parsed.engines.webkit.proxy_server, None);
        assert_eq!(parsed.engines.webkit.proxy_bypass, None);
        assert!(parsed.engines.webkit.env.is_empty());
    }

    #[test]
    fn webkit_engine_config_parses_custom_fields() {
        let custom_toml = r#"
[engines.webkit]
helper_path = "/opt/playright/playright-webkit"
headless = false
default_viewport = { width = 1440, height = 900, device_scale_factor = 2.0 }
launch_timeout_ms = 12000
proxy_server = "http://127.0.0.1:8888"
proxy_bypass = "localhost,127.0.0.1"

[engines.webkit.env]
PLAYRIGHT_WK_DEBUG = "1"
"#;
        let parsed: PlayRightConfig = toml::from_str(custom_toml).expect("parse webkit config");
        assert_eq!(
            parsed.engines.webkit.helper_path,
            "/opt/playright/playright-webkit"
        );
        assert!(!parsed.engines.webkit.headless);
        assert_eq!(parsed.engines.webkit.default_viewport.width, 1440);
        assert_eq!(parsed.engines.webkit.default_viewport.height, 900);
        assert_eq!(
            parsed.engines.webkit.default_viewport.device_scale_factor,
            2.0
        );
        assert_eq!(parsed.engines.webkit.launch_timeout_ms, Some(12000));
        assert_eq!(
            parsed.engines.webkit.proxy_server.as_deref(),
            Some("http://127.0.0.1:8888")
        );
        assert_eq!(
            parsed.engines.webkit.proxy_bypass.as_deref(),
            Some("localhost,127.0.0.1")
        );
        assert_eq!(
            parsed.engines.webkit.env.get("PLAYRIGHT_WK_DEBUG").map(String::as_str),
            Some("1")
        );
    }
}
