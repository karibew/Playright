//! Grouped test runner, reporter, config, sharding, and runtime integration tests.

mod common;

#[path = "runner_suite/blob_merge_reports.rs"]
mod blob_merge_reports;
#[path = "runner_suite/config_options.rs"]
mod config_options;
#[path = "runner_suite/flake_diagnosis.rs"]
mod flake_diagnosis;
#[path = "runner_suite/fully_parallel.rs"]
mod fully_parallel;
#[path = "runner_suite/klarteq_parity_batch1.rs"]
mod klarteq_parity_batch1;
#[path = "runner_suite/klarteq_parity_batch2.rs"]
mod klarteq_parity_batch2;
#[path = "runner_suite/native_esm_loader.rs"]
mod native_esm_loader;
#[path = "runner_suite/p0_dropin_unblockers.rs"]
mod p0_dropin_unblockers;
#[path = "runner_suite/reporters_list_github.rs"]
mod reporters_list_github;
#[path = "runner_suite/runner_integration_fixes.rs"]
mod runner_integration_fixes;
#[path = "runner_suite/shard.rs"]
mod shard;
#[path = "runner_suite/v033_runner_regressions.rs"]
mod v033_runner_regressions;
#[path = "runner_suite/v035_runtime.rs"]
mod v035_runtime;
#[path = "runner_suite/v038_project_dependencies.rs"]
mod v038_project_dependencies;
#[path = "runner_suite/v038_repeat_each.rs"]
mod v038_repeat_each;
#[path = "runner_suite/v180_track2.rs"]
mod v180_track2;
#[path = "runner_suite/v180_track3a1.rs"]
mod v180_track3a1;
#[path = "runner_suite/v180_track3a2.rs"]
mod v180_track3a2;
#[path = "runner_suite/v180_track3a3.rs"]
mod v180_track3a3;
#[path = "runner_suite/warm_daemon_soak.rs"]
mod warm_daemon_soak;
#[path = "runner_suite/watch_and_live_ui.rs"]
mod watch_and_live_ui;
#[path = "runner_suite/wave3_remote.rs"]
mod wave3_remote;
#[path = "runner_suite/worker_crash_regressions.rs"]
mod worker_crash_regressions;
