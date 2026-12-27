//! Grouped offline CLI integration tests (no browser launch required).

mod common;

#[path = "cli_offline/ci_summary.rs"]
mod ci_summary;
#[path = "cli_offline/compare_runs.rs"]
mod compare_runs;
#[path = "cli_offline/disk_retention.rs"]
mod disk_retention;
#[path = "cli_offline/ios_simulator.rs"]
mod ios_simulator;
#[path = "cli_offline/migrate_report.rs"]
mod migrate_report;
#[path = "cli_offline/self_healing_fix.rs"]
mod self_healing_fix;
#[path = "cli_offline/visual_review.rs"]
mod visual_review;
