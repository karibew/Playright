//! Pure-Rust Linux WebKit engine communicating with Playwright's patched WebKit
//! (`pw_run.sh --inspector-pipe`) over FD 3 / FD 4 NUL-delimited JSON-RPC.

mod context;
mod engine;
mod input;
mod network;
mod page;
mod transport;
mod workers;

pub use engine::WebKitEngine;
