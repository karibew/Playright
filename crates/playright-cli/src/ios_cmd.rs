use std::path::Path;

use clap::Subcommand;
use playright_webkit::ios_simulator::{validate_screenshot_path, validate_simulator_url};
use playright_webkit::{
    boot_simulator, list_ios_simulators, open_url_in_simulator, screenshot_simulator,
    select_simulator, shutdown_simulator,
};

#[derive(Subcommand)]
pub enum IosSubcommand {
    /// List available iOS Simulator devices (booted first)
    List,
    /// Boot an iOS Simulator by UDID or device name (e.g. "iPhone 15") and wait until ready
    Boot {
        /// Simulator UDID or device name
        target: String,
    },
    /// Shut down a running iOS Simulator by UDID or device name
    Shutdown {
        /// Simulator UDID or device name
        target: String,
    },
    /// Open an http:// or https:// URL in Mobile Safari on an iOS Simulator
    Open {
        /// URL to open (http:// or https://)
        url: String,
        /// Target simulator UDID or device name (defaults to PLAYRIGHT_IOS_UDID or first booted simulator)
        #[arg(long)]
        udid: Option<String>,
    },
    /// Capture a PNG screenshot of an iOS Simulator screen
    Screenshot {
        /// Output PNG file path
        output: String,
        /// Target simulator UDID or device name (defaults to PLAYRIGHT_IOS_UDID or first booted simulator)
        #[arg(long)]
        udid: Option<String>,
    },
}

async fn resolve_target_udid(explicit: Option<&str>) -> anyhow::Result<String> {
    let preferred = explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("PLAYRIGHT_IOS_UDID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    let devices = list_ios_simulators()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let selected = select_simulator(&devices, preferred.as_deref())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(selected.udid.clone())
}

pub async fn run_ios_command(
    action: IosSubcommand,
    json: bool,
    quiet: bool,
) -> anyhow::Result<()> {
    match action {
        IosSubcommand::List => {
            let devices = list_ios_simulators()
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "simulators": devices,
                    }))?
                );
            } else if !quiet {
                if devices.is_empty() {
                    println!("No available iOS Simulator devices found.");
                } else {
                    for dev in &devices {
                        println!(
                            "{}  {:<28}  {:<10}  {}",
                            dev.udid, dev.name, dev.runtime, dev.state
                        );
                    }
                }
            }
            Ok(())
        }
        IosSubcommand::Boot { target } => {
            let device = boot_simulator(&target)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": "booted",
                        "simulator": device,
                    }))?
                );
            } else if !quiet {
                println!(
                    "Booted {} ({}) [{}]",
                    device.name, device.runtime, device.udid
                );
            }
            Ok(())
        }
        IosSubcommand::Shutdown { target } => {
            let device = shutdown_simulator(&target)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": "shutdown",
                        "simulator": device,
                    }))?
                );
            } else if !quiet {
                println!(
                    "Shut down {} ({}) [{}]",
                    device.name, device.runtime, device.udid
                );
            }
            Ok(())
        }
        IosSubcommand::Open { url, udid } => {
            validate_simulator_url(&url).map_err(|e| anyhow::anyhow!("{e}"))?;
            let target_udid = resolve_target_udid(udid.as_deref()).await?;
            open_url_in_simulator(&target_udid, &url)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": "opened",
                        "udid": target_udid,
                        "url": url,
                    }))?
                );
            } else if !quiet {
                println!("Opened {url} in iOS Simulator {target_udid}");
            }
            Ok(())
        }
        IosSubcommand::Screenshot { output, udid } => {
            let out_path = Path::new(&output);
            validate_screenshot_path(out_path).map_err(|e| anyhow::anyhow!("{e}"))?;
            let target_udid = resolve_target_udid(udid.as_deref()).await?;
            let saved = screenshot_simulator(&target_udid, out_path)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": "captured",
                        "udid": target_udid,
                        "path": saved.to_string_lossy(),
                    }))?
                );
            } else if !quiet {
                println!("Saved iOS Simulator screenshot to {}", saved.display());
            }
            Ok(())
        }
    }
}
