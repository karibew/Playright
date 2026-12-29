//! Grouped daemon lifecycle, isolation, hibernation, tracing, MCP, and resource integration tests.

mod common;

#[path = "lifecycle_suite/browser_launch_apis.rs"]
mod browser_launch_apis;
#[path = "lifecycle_suite/daemon_version_and_diff_redaction.rs"]
mod daemon_version_and_diff_redaction;
#[path = "lifecycle_suite/hibernation_refs_81.rs"]
mod hibernation_refs_81;
#[path = "lifecycle_suite/managed_web_servers.rs"]
mod managed_web_servers;
#[path = "lifecycle_suite/mcp_server.rs"]
mod mcp_server;
#[path = "lifecycle_suite/orphan_processes.rs"]
mod orphan_processes;
#[path = "lifecycle_suite/remote_daemon.rs"]
mod remote_daemon;
#[path = "lifecycle_suite/tracing.rs"]
mod tracing;
#[path = "lifecycle_suite/ui_debug_pause.rs"]
mod ui_debug_pause;
#[path = "lifecycle_suite/v033_field_regressions.rs"]
mod v033_field_regressions;
#[path = "lifecycle_suite/watch_mission_control.rs"]
mod watch_mission_control;
#[path = "lifecycle_suite/worker_budget.rs"]
mod worker_budget;
