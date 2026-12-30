#[cfg(target_os = "macos")]
mod engine;
pub mod ios_driver;
pub mod ios_simulator;
#[cfg(target_os = "linux")]
mod linux;
pub mod linux_pins;
#[cfg(target_os = "macos")]
mod proxy;
#[cfg(target_os = "macos")]
mod shm;
#[cfg(target_os = "macos")]
mod transport;

use std::path::PathBuf;

use playright_engine::EngineError;
use playright_protocol::ErrorCode;

#[cfg(target_os = "macos")]
pub use engine::WebKitEngine;
#[cfg(target_os = "linux")]
pub use linux::WebKitEngine;
pub use ios_driver::IosSafariDriver;
pub use ios_simulator::{
    boot_simulator, list_ios_simulators, open_url_in_simulator, parse_simctl_devices_json,
    screenshot_simulator, select_simulator, shutdown_simulator, IosSimulatorDevice,
};

pub fn resolve_webkit_helper_binary() -> Result<PathBuf, EngineError> {
    if let Ok(env_bin) = std::env::var("PLAYRIGHT_WEBKIT_BIN") {
        let p = PathBuf::from(&env_bin);
        if p.exists() {
            return Ok(p);
        }
        return Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!("PLAYRIGHT_WEBKIT_BIN does not exist: {env_bin}"),
            false,
        ));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("playright-webkit");
            if sibling.exists() {
                return Ok(sibling);
            }
            if let Some(grand) = dir.parent() {
                let up_sibling = grand.join("playright-webkit");
                if up_sibling.exists() {
                    return Ok(up_sibling);
                }
            }
        }
    }

    if let Some(built) = option_env!("PLAYRIGHT_WEBKIT_BUILT_BIN") {
        let p = PathBuf::from(built);
        if p.exists() {
            return Ok(p);
        }
    }

    Err(EngineError::coded(
        ErrorCode::EngineUnavailable,
        "playright-webkit helper binary not found on macOS",
        false,
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod stub {
    use async_trait::async_trait;
    use playright_engine::{
        BrowserEngine, ContextOptions, EngineCapabilities, EngineContext, EngineError, EngineHealth,
    };
    use playright_protocol::{EngineKind, ErrorCode};
    use std::path::Path;
    use std::sync::Arc;

    pub struct WebKitEngine;

    impl WebKitEngine {
        pub fn helper_pid(&self) -> Option<u32> {
            None
        }

        pub async fn launch(_runtime_dir: &Path) -> Result<Arc<Self>, EngineError> {
            Err(EngineError::coded(
                ErrorCode::UnsupportedByEngine,
                "native WKWebView engine requires macOS",
                false,
            ))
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
                supports_network_body: false,
                supports_network_interception: false,
            }
        }

        async fn health_check(&self) -> Result<EngineHealth, EngineError> {
            Ok(EngineHealth {
                alive: false,
                pid: None,
                tree_rss_bytes: 0,
                prewarmed_count: 0,
            })
        }

        async fn claim_context(
            &self,
            _opts: ContextOptions,
        ) -> Result<Box<dyn EngineContext>, EngineError> {
            Err(EngineError::coded(
                ErrorCode::UnsupportedByEngine,
                "native WKWebView engine requires macOS",
                false,
            ))
        }

        async fn shutdown(&self) -> Result<(), EngineError> {
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use stub::WebKitEngine;
