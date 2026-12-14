use std::path::{Path, PathBuf};

use playright_protocol::ViewportConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub pid_path: PathBuf,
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
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub max_hot_tabs: usize,
    pub prewarmed_contexts: usize,
    pub freeze_after_secs: u64,
    pub hibernate_after_secs: u64,
    pub respect_macos_memory_pressure: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            max_hot_tabs: 4,
            prewarmed_contexts: 1,
            freeze_after_secs: 30,
            hibernate_after_secs: 600,
            respect_macos_memory_pressure: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EnginesConfig {
    pub chromium: ChromiumEngineConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChromiumEngineConfig {
    pub binary_path: String,
    pub headless: bool,
    pub renderer_process_limit: u32,
    pub js_max_old_space_mb: u32,
    pub gpu_mem_available_mb: u32,
    /// Headless Chrome renders with the GPU (`PLAYRIGHT_CHROME_GPU=1`). Off by default: software
    /// rendering saves the ~250 MB the GPU process holds. A headed browser always uses it.
    pub gpu: bool,
    pub default_viewport: ViewportConfig,
}

impl Default for ChromiumEngineConfig {
    fn default() -> Self {
        Self {
            binary_path: "auto".to_string(),
            headless: true,
            renderer_process_limit: 6,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 256,
            gpu: false,
            default_viewport: ViewportConfig::default(),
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
        if std::env::var("PLAYRIGHT_NO_HIBERNATE").as_deref() == Ok("1") {
            cfg.memory.hibernate_after_secs = 0;
        }
        if matches!(
            std::env::var("PLAYRIGHT_HEADED").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        ) {
            cfg.engines.chromium.headless = false;
        }
        if matches!(
            std::env::var("PLAYRIGHT_CHROME_GPU").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        ) {
            cfg.engines.chromium.gpu = true;
        }
        cfg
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
}
