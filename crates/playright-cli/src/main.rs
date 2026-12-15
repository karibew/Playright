mod blob_report;
mod client;
mod fix_cmd;
mod flake_diagnosis;
mod format;
mod headful;
mod html_reporter;
mod init_cmd;
mod ios_cmd;
mod mcp_server;
mod migrate_report;
use playright_daemon::reaper;
mod session_id;
mod setup_cmd;
mod test_runner;
mod top;
mod trace_viewer;
mod ui_mode;
mod watch;

use clap::{Parser, Subcommand, ValueEnum};
use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, CheckOpts, ClickOpts, Command, DiffEnginesOpts, EngineKind, EvalOpts,
    FillOpts, HistoryDirection, HoverOpts, MouseButton, OpenOpts, PressOpts, ResponsePayload,
    ResponseStatus, ScrollDirection, ScrollOpts, SnapOpts, SelectOpts, TypeOpts, UploadOpts,
    ViewportConfig, WaitOpts,
};

use crate::client::{connect, send_command, send_command_no_retry};
use crate::format::format_response_human;
use crate::session_id::resolve_session_id;

#[derive(Parser)]
#[command(
    name = "playright",
    version,
    about = "PlayRight — Ultra-lightweight, agent-native browser automation runtime"
)]
struct Cli {
    #[arg(long, global = true, help = "Explicit session ID")]
    session: Option<String>,

    #[arg(long, global = true, help = "Output machine-readable JSON")]
    json: bool,

    #[arg(long, global = true, help = "Suppress standard output on success")]
    quiet: bool,

    #[arg(long, global = true, help = "Override command/settle timeout in ms")]
    timeout: Option<u64>,

    #[arg(long, global = true, help = "Fail on settle timeout instead of returning partial capsule")]
    strict_settle: bool,

    #[arg(long, global = true, value_enum, help = "Browser engine: chromium, webkit, ios-safari, or both (open only)")]
    engine: Option<EngineArg>,

    #[arg(long, global = true, help = "Run browser windows visibly (sets PLAYRIGHT_HEADED=1 when starting daemon)")]
    headed: bool,

    #[arg(long, global = true, help = "Do not redact sensitive query parameters in URLs")]
    show_secrets: bool,

    #[command(subcommand)]
    command: Subcommands,
}

fn parse_wait_duration_arg(raw: &str) -> Result<u64, String> {
    playright_protocol::batch::parse_wait_duration_ms(raw)
        .ok_or_else(|| format!("invalid duration '{raw}', expected milliseconds like 600 or 600ms"))
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum EngineArg {
    Chromium,
    Webkit,
    #[value(name = "ios-safari", alias = "ios")]
    IosSafari,
    Both,
}

#[derive(Clone, Copy, ValueEnum)]
enum ButtonArg {
    Left,
    Right,
    Middle,
}

impl From<ButtonArg> for MouseButton {
    fn from(b: ButtonArg) -> Self {
        match b {
            ButtonArg::Left => MouseButton::Left,
            ButtonArg::Right => MouseButton::Right,
            ButtonArg::Middle => MouseButton::Middle,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ScrollDirArg {
    Down,
    Up,
    Left,
    Right,
}

impl From<ScrollDirArg> for ScrollDirection {
    fn from(d: ScrollDirArg) -> Self {
        match d {
            ScrollDirArg::Down => ScrollDirection::Down,
            ScrollDirArg::Up => ScrollDirection::Up,
            ScrollDirArg::Left => ScrollDirection::Left,
            ScrollDirArg::Right => ScrollDirection::Right,
        }
    }
}

#[derive(Subcommand)]
enum Subcommands {
    /// Open URL in isolated session and capture initial Context Capsule
    Open {
        url: String,
        #[arg(long = "as")]
        as_profile: Option<String>,
        #[arg(long)]
        viewport: Option<String>,
        #[arg(long)]
        no_snap: bool,
    },
    /// Capture annotated WebP screenshot, interactive @refs, and telemetry delta
    Snap {
        #[arg(long)]
        full: bool,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        cached: bool,
        #[arg(long)]
        no_som: bool,
        #[arg(long)]
        out: Option<String>,
    },
    /// Click @ref, text=..., role=..., or CSS selector
    Click {
        target: String,
        #[arg(long, value_enum, default_value = "left")]
        button: ButtonArg,
        #[arg(long)]
        dbl: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        snap: bool,
    },
    /// Fill input/textarea cleanly
    Fill {
        target: String,
        value: String,
        #[arg(
            long,
            default_value_t = true,
            num_args = 0..=1,
            default_missing_value = "true",
            action = clap::ArgAction::Set
        )]
        clear: bool,
        #[arg(long, conflicts_with = "clear")]
        no_clear: bool,
        #[arg(long)]
        snap: bool,
    },
    /// Type text character-by-character with optional delay
    Type {
        target: String,
        text: String,
        #[arg(long, default_value_t = 0)]
        delay: u64,
        #[arg(long)]
        snap: bool,
    },
    /// Press a key or shortcut (e.g. Enter, Escape, Meta+k)
    Press {
        key: String,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        snap: bool,
    },
    /// Select option in native <select>
    Select {
        target: String,
        value: String,
        #[arg(long)]
        snap: bool,
    },
    /// Check checkbox/switch
    Check {
        target: String,
        #[arg(long)]
        snap: bool,
    },
    /// Uncheck checkbox/switch
    Uncheck {
        target: String,
        #[arg(long)]
        snap: bool,
    },
    /// Hover over element
    Hover {
        target: String,
        #[arg(long)]
        snap: bool,
    },
    /// Scroll viewport or scroll element into view
    Scroll {
        #[arg(long, value_enum, default_value = "down")]
        dir: ScrollDirArg,
        #[arg(long, default_value_t = 480)]
        px: i32,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        snap: bool,
    },
    /// Attach files to <input type="file">
    Upload {
        target: String,
        #[arg(required = true)]
        files: Vec<String>,
        #[arg(long)]
        snap: bool,
    },
    /// Wait for text, URL glob, element, or duration
    Wait {
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        selector: Option<String>,
        #[arg(long)]
        ms: Option<u64>,
        /// Shorthand for --ms: `wait 600` or `wait 600ms`
        #[arg(value_name = "DURATION", conflicts_with = "ms", value_parser = parse_wait_duration_arg)]
        duration: Option<u64>,
    },
    /// Evaluate JavaScript in the active page
    Eval { expression: String },
    /// Navigate back in browser history
    Back {
        #[arg(long)]
        snap: bool,
    },
    /// Navigate forward in browser history
    Forward {
        #[arg(long)]
        snap: bool,
    },
    /// Reload the active page
    Reload {
        #[arg(long)]
        snap: bool,
    },
    /// Execute multiple actions in a single daemon round-trip
    Do {
        #[arg(required = true)]
        steps: Vec<String>,
        #[arg(long)]
        snap: bool,
    },
    /// Manage saved authentication profiles
    Auth {
        #[command(subcommand)]
        action: AuthSubcommand,
    },
    /// Inspect session console logs
    Console {
        #[arg(long)]
        errors: bool,
        #[arg(long)]
        clear: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect session network logs
    Network {
        #[arg(long)]
        errors: bool,
        #[arg(long)]
        clear: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// List, pin, unpin, or close sessions
    Sessions {
        #[command(subcommand)]
        action: SessionsSubcommand,
    },
    /// Show playrightd status, RAM RSS, and tab pool metrics
    Status,
    /// Show live resource usage. JSON and redirected output default to one snapshot.
    Top {
        /// Print a single snapshot even in a terminal
        #[arg(long, conflicts_with = "watch")]
        once: bool,
        /// Refresh every two seconds even when redirected (JSON Lines with --json)
        #[arg(long)]
        watch: bool,
    },
    /// Run @crewkit/playright E2E suite against warm playrightd
    Test {
        targets: Vec<String>,
        #[arg(long)]
        config: Option<String>,
        #[arg(long)]
        workers: Option<usize>,
        #[arg(long)]
        grep: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        reporter: Option<String>,
        #[arg(short = 'u', long)]
        update_snapshots: bool,
        #[arg(long)]
        retries: Option<usize>,
        /// Run each test N times (default: 1)
        #[arg(long, value_name = "N")]
        repeat_each: Option<usize>,
        #[arg(long)]
        forbid_only: bool,
        /// Folder for output artifacts (overrides `outputDir` in config)
        #[arg(long, value_name = "DIR")]
        output: Option<String>,
        /// Stop after the first N failures (0 disables)
        #[arg(long, value_name = "N")]
        max_failures: Option<usize>,
        /// Stop after the first failure (shorthand for --max-failures=1)
        #[arg(short = 'x')]
        fail_fast: bool,
        /// Maximum time in milliseconds for the whole test run (0 disables)
        #[arg(long, value_name = "MS")]
        global_timeout: Option<u64>,
        /// Only run tests not matching this regular expression
        #[arg(long, value_name = "PATTERN")]
        grep_invert: Option<String>,
        /// Collect all tests and print them without running
        #[arg(long)]
        list: bool,
        /// Exit with code 0 when no tests are found
        #[arg(long)]
        pass_with_no_tests: bool,
        /// Exit with code 1 if any test is flaky (passed on retry)
        #[arg(long)]
        fail_on_flaky_tests: bool,
        /// Only re-run the tests that failed in the last run
        #[arg(long)]
        last_failed: bool,
        /// Only run test files changed since the given git ref (defaults to HEAD)
        #[arg(long, num_args = 0..=1, default_missing_value = "HEAD", value_name = "REF")]
        only_changed: Option<String>,
        /// Shard tests and execute only the selected shard (1-based "index/total", e.g. 1/3)
        #[arg(long, value_name = "CURRENT/TOTAL")]
        shard: Option<String>,
        /// Run tests in interactive debug mode (1 worker, headed browser, no timeouts, PWDEBUG=1)
        #[arg(long)]
        debug: bool,
        /// Open interactive UI Mode web dashboard to browse and run tests
        #[arg(long)]
        ui: bool,
        /// Host to bind the UI Mode server to
        #[arg(long, default_value = "127.0.0.1", value_name = "HOST")]
        ui_host: String,
        /// Port to bind the UI Mode server to (0 picks an available port)
        #[arg(long, default_value_t = 0, value_name = "PORT")]
        ui_port: u16,
    },
    /// Merge blob reports from sharded test runs into a single report
    MergeReports {
        /// Directory containing blob report archives
        blob_dir: std::path::PathBuf,
        /// Configuration file for output reporters (only loaded when specified)
        #[arg(short = 'c', long)]
        config: Option<String>,
        /// Reporter(s) to use, comma-separated (e.g. list, html, json, junit, github, terminal)
        #[arg(long)]
        reporter: Option<String>,
        /// Folder for output artifacts (overrides `outputDir` in config)
        #[arg(long, value_name = "DIR")]
        output: Option<String>,
    },
    /// Serve and open an HTML test report in the default browser
    ShowReport {
        /// Path to the HTML report directory (default: playwright-report or PLAYWRIGHT_HTML_REPORT)
        report_dir: Option<std::path::PathBuf>,
        /// Host to bind the local HTTP server to
        #[arg(long, env = "PLAYWRIGHT_HTML_HOST", default_value = "127.0.0.1")]
        host: String,
        /// Port to bind the local HTTP server to (falls back to an ephemeral port if in use)
        #[arg(long, env = "PLAYWRIGHT_HTML_PORT", default_value_t = 9323)]
        port: u16,
        /// Do not automatically open the report in the default browser
        #[arg(long)]
        no_open: bool,
    },
    /// Open a Playwright/PlayRight trace.zip archive in a local Trace Viewer
    ShowTrace {
        /// Path to the trace.zip archive
        trace_path: std::path::PathBuf,
        /// Host to bind the local HTTP server to
        #[arg(long, default_value = trace_viewer::DEFAULT_SHOW_TRACE_HOST)]
        host: String,
        /// Port to bind the local HTTP server to (falls back to an ephemeral port if in use)
        #[arg(long, default_value_t = trace_viewer::DEFAULT_SHOW_TRACE_PORT)]
        port: u16,
        /// Do not automatically open the trace viewer in the default browser
        #[arg(long)]
        no_open: bool,
    },
    /// Export recorded interactive session actions as a @crewkit/playright spec file
    ExportTest {
        output: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        no_assertions: bool,
    },
    /// Compare Chromium vs native macOS WKWebView rendering & layout visually
    DiffEngines {
        #[arg(long)]
        url: Option<String>,
        #[arg(long = "as")]
        as_profile: Option<String>,
        #[arg(long)]
        viewport: Option<String>,
        #[arg(long, default_value_t = 0.15)]
        threshold: f64,
        #[arg(long)]
        out_dir: Option<String>,
    },
    /// Open Live Mission Control web dashboard for all active sessions
    Watch {
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long)]
        no_open: bool,
    },
    /// Interactively record actions in a browser window into a @crewkit/playright spec
    Record {
        url: String,
        #[arg(short = 'o', long)]
        output: Option<String>,
        #[arg(long = "as")]
        as_profile: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, hide = true)]
        headless_test: bool,
    },
    /// Open a browser and record actions into a @crewkit/playright spec (Playwright-compatible alias for `record`)
    Codegen {
        /// Optional starting URL (defaults to about:blank)
        url: Option<String>,
        /// Output file path for the generated spec (prints to stdout if omitted)
        #[arg(short = 'o', long, value_name = "FILE")]
        output: Option<String>,
        /// Browser to use for recording (`chromium` or `webkit`)
        #[arg(short = 'b', long, value_name = "BROWSER")]
        browser: Option<String>,
        /// Viewport size, e.g. `1280,720` or `1280x720`
        #[arg(long, value_name = "WxH")]
        viewport_size: Option<String>,
        /// Target language/runner (default: `playwright-test` / `typescript`)
        #[arg(long, value_name = "LANG")]
        target: Option<String>,
        /// Load a saved auth profile before recording
        #[arg(long = "as")]
        as_profile: Option<String>,
        /// Name for the generated test
        #[arg(long)]
        name: Option<String>,
        #[arg(long, hide = true)]
        headless_test: bool,
    },
    /// Initialize playright.config.ts, tests/example.spec.ts, and @crewkit/playright link
    Init {
        #[arg(long, short = 'y')]
        yes: bool,
        #[arg(long)]
        dir: Option<String>,
    },
    /// Preview or apply self-healing locator fixes from the last test run
    Fix {
        /// Path to a heal report JSON file, test-results directory, or spec file to filter (default: test-results/.playright-heal.json)
        path: Option<String>,
        /// Apply proposed locator replacements directly to spec files
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Preview proposed locator replacements without modifying files (default)
        #[arg(long)]
        dry_run: bool,
        /// Minimum confidence score (0.0..=1.0) required to include a suggestion
        #[arg(long, default_value_t = fix_cmd::DEFAULT_MIN_CONFIDENCE, value_name = "SCORE")]
        min_confidence: f64,
    },
    /// Run automated Playwright -> @crewkit/playright codemods (e.g. `npx @crewkit/playright codemod .`)
    Codemod {
        /// Transform (`playwright-to-playright`, `imports`, `config`, `package-json`, `ci`) or target directory
        transform: Option<String>,
        /// Target directory when a transform name is explicitly given
        path: Option<String>,
        #[arg(long)]
        dir: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        keep_playwright: bool,
    },
    /// Migrate an existing Playwright repository to @crewkit/playright, or audit compatibility with `--report`
    Migrate {
        /// Optional target directory (positional shorthand for `--dir`)
        path: Option<String>,
        #[arg(long)]
        dir: Option<String>,
        /// Run a read-only static compatibility audit without modifying any files
        #[arg(long)]
        report: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        keep_playwright: bool,
    },
    /// Download managed Chromium headless shell under ~/.playright/browsers/
    Install {
        #[arg(default_value = "chromium")]
        browser: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        dry_run: bool,
        /// Install Chrome for Testing's current Stable instead of the build pinned by this release
        #[arg(long)]
        latest: bool,
    },
    /// Upgrade playright binary, playright-webkit helper, @crewkit/playright SDK, and agent skill
    Upgrade {
        #[arg(long, default_value = "latest")]
        version: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        check: bool,
    },
    /// Verify Chromium, WebKit, @crewkit/playright SDK, JS runtime, and runtime health
    Doctor,
    /// Reclaim expired, over-budget and orphaned PlayRight data
    Gc {
        /// Show what would be reclaimed without changing files
        #[arg(long)]
        dry_run: bool,
    },
    /// Manage background playrightd daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonSubcommand,
    },
    /// Manage macOS Xcode iOS Simulator devices and Mobile Safari
    Ios {
        #[command(subcommand)]
        action: ios_cmd::IosSubcommand,
    },
    /// Run built-in MCP server over stdio or install MCP configuration into IDE/agent clients
    Mcp {
        #[arg(long)]
        stdio: bool,
        #[command(subcommand)]
        action: Option<McpSubcommand>,
    },
}

#[derive(Subcommand)]
enum McpSubcommand {
    /// Install PlayRight MCP server entry into Claude Code / Cursor / Windsurf config
    Install {
        #[arg(long, default_value = "all")]
        target: String,
        #[arg(long)]
        config_path: Option<String>,
        #[arg(long)]
        print: bool,
    },
}

#[derive(Subcommand)]
enum AuthSubcommand {
    Save { name: String },
    Use { name: String },
    Login {
        name: String,
        url: String,
        #[arg(long)]
        wait_url: Option<String>,
        #[arg(long, hide = true)]
        headless_test: bool,
    },
    List,
    Rm { name: String },
}

#[derive(Subcommand)]
enum SessionsSubcommand {
    List,
    Pin,
    Unpin,
    Close {
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum DaemonSubcommand {
    Start,
    Run {
        /// Set by the CLI when it starts the daemon in its own session (#92).
        #[arg(long, hide = true)]
        detached: bool,
    },
    Stop,
    Restart,
    Logs,
}

fn resolve_caller_path(raw: &str) -> anyhow::Result<String> {
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        Ok(raw.to_string())
    } else {
        Ok(std::env::current_dir()?.join(p).to_string_lossy().to_string())
    }
}

async fn ensure_daemon_headed_mode(paths: &RuntimePaths, suppress_log: bool) -> anyhow::Result<()> {
    if !paths.socket_path.exists() {
        return Ok(());
    }
    let Ok(resp) = send_command_no_retry(paths, "default", Command::Status, false).await else {
        return Ok(());
    };
    if let Some(ResponsePayload::Status(st)) = resp.data {
        if !st.headed {
            let _ = stop_daemon_cleanly(paths).await;
            let _ = connect(paths, true).await?;
            if !suppress_log {
                eprintln!("[playright] switched playrightd to --headed mode (existing sessions preserved)");
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_daemon_instance_locked(paths: &RuntimePaths) -> bool {
    use std::os::unix::io::AsRawFd;
    let instance_lock_path = paths.runtime_dir.join("daemon-instance.lock");
    if !instance_lock_path.exists() {
        return false;
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&instance_lock_path)
    else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        return false;
    }
    let err = std::io::Error::last_os_error();
    err.kind() == std::io::ErrorKind::WouldBlock || err.raw_os_error() == Some(libc::EWOULDBLOCK)
}

#[cfg(not(unix))]
fn is_daemon_instance_locked(paths: &RuntimePaths) -> bool {
    paths.socket_path.exists()
}

#[cfg(target_os = "macos")]
fn is_playright_pid(pid: libc::pid_t) -> bool {
    if pid <= 1 || pid == std::process::id() as libc::pid_t {
        return false;
    }
    extern "C" {
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut libc::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }
    let mut buf = vec![0u8; 4096];
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return false;
    }
    let path_str = String::from_utf8_lossy(&buf[..len as usize]);
    std::path::Path::new(path_str.as_ref())
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.starts_with("playright"))
}

#[cfg(target_os = "linux")]
fn is_playright_pid(pid: libc::pid_t) -> bool {
    if pid <= 1 || pid == std::process::id() as libc::pid_t {
        return false;
    }
    let exe_matches = std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| {
        exe.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|name| name.starts_with("playright"))
    });
    if exe_matches {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .is_ok_and(|comm| comm.trim().starts_with("playright"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn is_playright_pid(_pid: libc::pid_t) -> bool {
    false
}

pub(crate) async fn stop_daemon_cleanly(paths: &RuntimePaths) -> bool {
    if !paths.socket_path.exists() && !paths.pid_path.exists() {
        return false;
    }

    #[cfg(unix)]
    let _op_lock = {
        use std::os::unix::io::AsRawFd;
        let _ = paths.ensure_dirs();
        if let Ok(lock_file) = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&paths.lock_path)
        {
            let lock_arc = std::sync::Arc::new(lock_file);
            let lock_clone = std::sync::Arc::clone(&lock_arc);
            let _ = tokio::task::spawn_blocking(move || unsafe {
                let _ = libc::flock(lock_clone.as_raw_fd(), libc::LOCK_EX);
            })
            .await;
            Some(lock_arc)
        } else {
            None
        }
    };

    if !is_daemon_instance_locked(paths) {
        let _ = std::fs::remove_file(&paths.socket_path);
        let _ = std::fs::remove_file(&paths.pid_path);
        return false;
    }

    let mut graceful = false;
    if paths.socket_path.exists() {
        if let Ok(Ok(resp)) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            send_command_no_retry(paths, "default", Command::Shutdown, false),
        )
        .await
        {
            graceful = resp.status == ResponseStatus::Ok;
            for _ in 0..120 {
                if !is_daemon_instance_locked(paths) && !paths.socket_path.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }
    }

    #[cfg(unix)]
    if is_daemon_instance_locked(paths) && paths.pid_path.exists() {
        if let Ok(raw_pid) = std::fs::read_to_string(&paths.pid_path) {
            if let Ok(pid) = raw_pid.trim().parse::<libc::pid_t>() {
                if is_playright_pid(pid) && unsafe { libc::kill(pid, 0) } == 0 {
                    let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
                    for _ in 0..80 {
                        if !is_daemon_instance_locked(paths) || unsafe { libc::kill(pid, 0) } != 0
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    if is_daemon_instance_locked(paths) && unsafe { libc::kill(pid, 0) } == 0 {
                        let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
                        for _ in 0..40 {
                            if !is_daemon_instance_locked(paths)
                                || unsafe { libc::kill(pid, 0) } != 0
                            {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                    }
                }
            }
        }
    }

    if !is_daemon_instance_locked(paths) {
        let _ = std::fs::remove_file(&paths.socket_path);
        let _ = std::fs::remove_file(&paths.pid_path);
    }
    graceful
}

fn main() {
    // Before the async runtime: a reaper is a single thread.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == reaper::SUBCOMMAND) {
        reaper::main(&args[2..]);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("could not start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = runtime.block_on(real_main()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn real_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    setup_cmd::SETUP_QUIET.store(cli.quiet || cli.json, std::sync::atomic::Ordering::Relaxed);
    let is_debug_test = matches!(
        cli.command,
        Subcommands::Test {
            debug: true,
            list: false,
            ui: false,
            ..
        }
    );
    let effective_headed = cli.headed || is_debug_test;
    if effective_headed {
        std::env::set_var("PLAYRIGHT_HEADED", "1");
    }
    let paths = RuntimePaths::resolve()?;

    if let Subcommands::Top { once, watch } = cli.command {
        return top::run(&paths, cli.json, once, watch).await;
    }

    if let Subcommands::Gc { dry_run } = cli.command {
        let cfg = playright_daemon::config::PlayRightConfig::load(&paths);
        let disk = playright_daemon::retention::collect(&paths, &cfg, dry_run)?;
        if cli.json {
            println!("{}", serde_json::to_string_pretty(&disk)?);
        } else if !cli.quiet {
            disk.display(dry_run);
        }
        if disk.errors != 0 {
            anyhow::bail!("could not process {} retention entries", disk.errors);
        }
        return Ok(());
    }

    let uses_daemon = !matches!(
        cli.command,
        Subcommands::Init { .. }
            | Subcommands::Fix { .. }
            | Subcommands::Codemod { .. }
            | Subcommands::Migrate { .. }
            | Subcommands::Install { .. }
            | Subcommands::Upgrade { .. }
            | Subcommands::Doctor
            | Subcommands::Ios { .. }
            | Subcommands::MergeReports { .. }
            | Subcommands::ShowReport { .. }
            | Subcommands::ShowTrace { .. }
            | Subcommands::Mcp {
                action: Some(_),
                ..
            }
            | Subcommands::Record { .. }
            | Subcommands::Codegen { .. }
            | Subcommands::Test { list: true, .. }
            | Subcommands::Test { ui: true, .. }
            | Subcommands::Auth {
                action: AuthSubcommand::Login { .. }
            }
            | Subcommands::Daemon {
                action: DaemonSubcommand::Stop | DaemonSubcommand::Logs | DaemonSubcommand::Run { .. }
            }
    );
    if effective_headed && uses_daemon {
        ensure_daemon_headed_mode(&paths, cli.quiet || cli.json).await?;
    }

    if let Subcommands::Daemon { action } = cli.command {
        return handle_daemon_cmd(&paths, action, cli.json).await;
    }

    if let Subcommands::Ios { action } = cli.command {
        return ios_cmd::run_ios_command(action, cli.json, cli.quiet).await;
    }

    if let Subcommands::Mcp { stdio, action } = cli.command {
        if stdio && action.is_some() {
            anyhow::bail!("cannot combine --stdio with mcp subcommands");
        }
        return match action {
            Some(McpSubcommand::Install {
                target,
                config_path,
                print,
            }) => setup_cmd::run_mcp_install(
                &target,
                config_path.as_deref(),
                print,
                cli.json,
                cli.quiet,
            ),
            None => {
                let default_engine = match cli.engine {
                    Some(EngineArg::Chromium) => Some(EngineKind::Chromium),
                    Some(EngineArg::Webkit) => Some(EngineKind::WebKit),
                    Some(EngineArg::IosSafari) => Some(EngineKind::IosSafari),
                    Some(EngineArg::Both) => {
                        anyhow::bail!(
                            "--engine both is not supported for `playright mcp`; use chromium, webkit, or ios-safari"
                        );
                    }
                    None => None,
                };
                mcp_server::run_mcp_stdio(
                    paths,
                    mcp_server::McpServerConfig {
                        default_engine,
                        headed: effective_headed,
                    },
                )
                .await
            }
        };
    }

    if let Subcommands::Install {
        browser,
        force,
        dry_run,
        latest,
    } = cli.command
    {
        let channel = if latest {
            setup_cmd::ChromiumChannel::LatestStable
        } else {
            setup_cmd::ChromiumChannel::Pinned
        };
        return setup_cmd::run_install_browsers(
            &paths,
            &browser,
            channel,
            force,
            dry_run,
            cli.json,
            cli.quiet,
        );
    }

    if let Subcommands::Doctor = cli.command {
        let code = setup_cmd::run_doctor(&paths, cli.headed, cli.json, cli.quiet).await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if let Subcommands::Upgrade {
        version,
        force,
        check,
    } = cli.command
    {
        return setup_cmd::run_upgrade(&paths, &version, force, check, cli.json, cli.quiet).await;
    }

    if let Subcommands::Watch { port, no_open } = cli.command {
        return watch::run_watch(paths, port, no_open).await;
    }

    if let Subcommands::Init { yes, dir } = cli.command {
        return init_cmd::run_init(&paths, yes, dir.as_deref(), cli.json);
    }

    if let Subcommands::Fix {
        path,
        apply,
        dry_run,
        min_confidence,
    } = cli.command
    {
        return fix_cmd::run_fix_command(fix_cmd::FixCmdOpts {
            path,
            apply,
            dry_run,
            min_confidence,
            json: cli.json,
        });
    }

    if let Subcommands::Codemod {
        transform,
        path,
        dir,
        dry_run,
        keep_playwright,
    } = cli.command
    {
        return init_cmd::run_codemod(
            &paths,
            transform.as_deref(),
            path.as_deref(),
            dir.as_deref(),
            dry_run,
            keep_playwright,
            cli.json,
        );
    }

    if let Subcommands::Migrate {
        path,
        dir,
        report,
        dry_run,
        keep_playwright,
    } = cli.command
    {
        let target = dir.as_deref().or(path.as_deref());
        if report {
            return migrate_report::run_migrate_report(target, cli.json, cli.quiet);
        }
        return init_cmd::run_migrate(&paths, target, dry_run, keep_playwright, cli.json);
    }

    if let Subcommands::Auth {
        action:
            AuthSubcommand::Login {
                name,
                url,
                wait_url,
                headless_test,
            },
    } = cli.command
    {
        return headful::run_auth_login(
            &paths,
            &name,
            &url,
            wait_url.as_deref(),
            headless_test,
            cli.json,
        )
        .await;
    }

    if let Subcommands::Record {
        url,
        output,
        as_profile,
        name,
        headless_test,
    } = cli.command
    {
        let resolved_out = output.as_deref().map(resolve_caller_path).transpose()?;
        return headful::run_record(
            &paths,
            headful::RecordOpts {
                url: &url,
                output: resolved_out.as_deref(),
                as_profile: as_profile.as_deref(),
                test_name: name.as_deref(),
                viewport: None,
                headless_test,
            },
        )
        .await;
    }

    if let Subcommands::Codegen {
        url,
        output,
        browser,
        viewport_size,
        target,
        as_profile,
        name,
        headless_test,
    } = cli.command
    {
        validate_codegen_browser(browser.as_deref())?;
        validate_codegen_target(target.as_deref())?;
        let viewport = viewport_size
            .as_deref()
            .map(parse_viewport_size)
            .transpose()?;
        let start_url = url.unwrap_or_else(|| "about:blank".to_string());
        let resolved_out = output.as_deref().map(resolve_caller_path).transpose()?;
        return headful::run_record(
            &paths,
            headful::RecordOpts {
                url: &start_url,
                output: resolved_out.as_deref(),
                as_profile: as_profile.as_deref(),
                test_name: name.as_deref(),
                viewport,
                headless_test,
            },
        )
        .await;
    }

    if let Subcommands::Test {
        targets,
        config,
        workers,
        grep,
        project,
        reporter,
        update_snapshots,
        retries,
        repeat_each,
        forbid_only,
        output,
        max_failures,
        fail_fast,
        global_timeout,
        grep_invert,
        list,
        pass_with_no_tests,
        fail_on_flaky_tests,
        last_failed,
        only_changed,
        shard,
        debug,
        ui,
        ui_host,
        ui_port,
    } = cli.command
    {
        let engine_override = match cli.engine {
            Some(EngineArg::Chromium) => Some(EngineKind::Chromium),
            Some(EngineArg::Webkit) => Some(EngineKind::WebKit),
            Some(EngineArg::IosSafari) => Some(EngineKind::IosSafari),
            _ => None,
        };
        if ui {
            let code = ui_mode::run_ui_mode(
                &paths,
                ui_mode::UiModeOpts {
                    host: ui_host,
                    port: ui_port,
                    targets,
                    config,
                    grep,
                    grep_invert,
                    project,
                    engine_override,
                    headed: cli.headed,
                    update_snapshots,
                },
            )
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
        let max_failures = if fail_fast { Some(1) } else { max_failures };
        let code = test_runner::run_test_command(
            &paths,
            test_runner::TestCmdOpts {
                targets,
                config,
                workers,
                grep,
                project,
                reporter,
                json: cli.json,
                update_snapshots,
                retries,
                repeat_each,
                forbid_only,
                engine_override,
                timeout_ms: cli.timeout,
                output_dir: output,
                max_failures,
                global_timeout,
                grep_invert,
                list,
                pass_with_no_tests,
                fail_on_flaky_tests,
                last_failed,
                only_changed,
                shard,
                debug,
            },
        )
        .await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if let Subcommands::MergeReports {
        blob_dir,
        config,
        reporter,
        output,
    } = cli.command
    {
        let code = test_runner::run_merge_reports_command(
            &paths,
            test_runner::MergeReportsOpts {
                blob_dir,
                config,
                reporter,
                json: cli.json,
                output_dir: output,
            },
        )
        .await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if let Subcommands::ShowReport {
        report_dir,
        host,
        port,
        no_open,
    } = cli.command
    {
        return html_reporter::run_show_report(html_reporter::ShowReportOpts {
            report_dir,
            host,
            port,
            no_open,
        })
        .await;
    }

    if let Subcommands::ShowTrace {
        trace_path,
        host,
        port,
        no_open,
    } = cli.command
    {
        return trace_viewer::run_show_trace(trace_viewer::ShowTraceOpts {
            trace_path,
            host,
            port,
            no_open,
        })
        .await;
    }

    let session_id = resolve_session_id(cli.session.as_deref())?;
    let timeout = cli.timeout;
    let strict_settle = cli.strict_settle;
    let selected_engine = cli.engine;
    let mut pre_cmds: Vec<Command> = Vec::new();
    let explicit_single_engine = match selected_engine {
        Some(EngineArg::Chromium) => Some(EngineKind::Chromium),
        Some(EngineArg::Webkit) => Some(EngineKind::WebKit),
        Some(EngineArg::IosSafari) => Some(EngineKind::IosSafari),
        _ => None,
    };

    let mut is_session_scoped_action = true;
    let cmd = match cli.command {
        Subcommands::Open {
            url,
            as_profile,
            viewport,
            no_snap,
        } => {
            is_session_scoped_action = false;
            let vp = viewport.as_deref().map(parse_viewport).transpose()?;
            if selected_engine == Some(EngineArg::Both) {
                pre_cmds.push(Command::Open(OpenOpts {
                    wait_until: None,
                    url: url.clone(),
                    engine: Some(EngineKind::Chromium),
                    as_profile: as_profile.clone(),
                    viewport: vp.clone(),
                    snap: !no_snap,
                    strict_settle,
                    timeout_ms: timeout,
                }));
                Command::DiffEngines(DiffEnginesOpts {
                    url: Some(url),
                    as_profile,
                    viewport: vp,
                    threshold: 0.15,
                    out_dir: None,
                    timeout_ms: timeout,
                })
            } else {
                Command::Open(OpenOpts {
                    wait_until: None,
                    url,
                    engine: explicit_single_engine,
                    as_profile,
                    viewport: vp,
                    snap: !no_snap,
                    strict_settle,
                    timeout_ms: timeout,
                })
            }
        }
        Subcommands::Snap {
            full,
            raw,
            cached,
            no_som,
            out,
        } => Command::Snap(SnapOpts {
            full_page: full,
            raw_only: raw || no_som,
            cached,
            out_path: out.as_deref().map(resolve_caller_path).transpose()?,
        }),
        Subcommands::Click {
            target,
            button,
            dbl,
            force,
            snap,
        } => Command::Click(ClickOpts {
            target,
            button: button.into(),
            click_count: if dbl { 2 } else { 1 },
            force,
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Fill {
            target,
            value,
            clear,
            no_clear,
            snap,
        } => Command::Fill(FillOpts {
            target,
            value,
            clear: if no_clear { false } else { clear },
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Type {
            target,
            text,
            delay,
            snap,
        } => Command::Type(TypeOpts {
            target,
            text,
            delay_ms: delay,
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Press { key, target, snap } => Command::Press(PressOpts {
            key,
            target,
            snap,
            strict_settle,
            timeout_ms: timeout,
            settle_mode: None,
        }),
        Subcommands::Select {
            target,
            value,
            snap,
        } => Command::Select(SelectOpts {
            target,
            value,
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Check { target, snap } => Command::Check(CheckOpts {
            target,
            checked: true,
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Uncheck { target, snap } => Command::Check(CheckOpts {
            target,
            checked: false,
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Hover { target, snap } => Command::Hover(HoverOpts {
            target,
            snap,
            strict_settle,
            timeout_ms: timeout,
        }),
        Subcommands::Scroll { dir, px, to, snap } => Command::Scroll(ScrollOpts {
            direction: dir.into(),
            pixels: px,
            to_target: to,
            snap,
            timeout_ms: timeout,
        }),
        Subcommands::Upload {
            target,
            files,
            snap,
        } => {
            let resolved_files = files
                .iter()
                .map(|f| resolve_caller_path(f))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Command::Upload(UploadOpts {
                target,
                files: resolved_files,
                snap,
                timeout_ms: timeout,
            })
        }
        Subcommands::Wait {
            text,
            url,
            selector,
            ms,
            duration,
        } => Command::Wait(WaitOpts {
            text,
            url,
            selector,
            ms: ms.or(duration),
            timeout_ms: timeout,
        }),
        Subcommands::Eval { expression } => Command::Eval(EvalOpts { timeout_ms: timeout, expression }),
        Subcommands::Back { snap } => Command::NavigateHistory {
            direction: HistoryDirection::Back,
            snap,
            strict_settle,
            timeout_ms: timeout,
            wait_until: None,
        },
        Subcommands::Forward { snap } => Command::NavigateHistory {
            direction: HistoryDirection::Forward,
            snap,
            strict_settle,
            timeout_ms: timeout,
            wait_until: None,
        },
        Subcommands::Reload { snap } => Command::NavigateHistory {
            direction: HistoryDirection::Reload,
            snap,
            strict_settle,
            timeout_ms: timeout,
            wait_until: None,
        },
        Subcommands::Do { steps, snap } => {
            let mut parsed = Vec::with_capacity(steps.len());
            for s in steps {
                let mut step = parse_batch_step(&s).map_err(|e| anyhow::anyhow!(e))?;
                if let (
                    playright_protocol::BatchStep::Open(ref mut o),
                    Some(eng),
                ) = (&mut step, explicit_single_engine)
                {
                    if o.engine.is_none() {
                        o.engine = Some(eng);
                    }
                }
                parsed.push(step);
            }
            Command::BatchDo {
                steps: parsed,
                snap,
                strict_settle,
                timeout_ms: timeout,
            }
        }
        Subcommands::Auth { action } => {
            is_session_scoped_action = false;
            match action {
                AuthSubcommand::Save { name } => {
                    is_session_scoped_action = true;
                    Command::AuthSave { name }
                }
                AuthSubcommand::Use { name } => {
                    is_session_scoped_action = true;
                    Command::AuthUse { name }
                }
                AuthSubcommand::List => Command::AuthList,
                AuthSubcommand::Rm { name } => Command::AuthRemove { name },
                AuthSubcommand::Login { .. } => unreachable!(),
            }
        }
        Subcommands::Console {
            errors,
            clear,
            limit,
        } => {
            is_session_scoped_action = false;
            Command::GetConsole {
                errors_only: errors,
                clear,
                limit,
            }
        }
        Subcommands::Network {
            errors,
            clear,
            limit,
        } => {
            is_session_scoped_action = false;
            Command::GetNetwork {
                errors_only: errors,
                clear,
                limit,
                since_seq: 0,
                include_started: false,
            }
        }
        Subcommands::Sessions { action } => {
            is_session_scoped_action = false;
            match action {
                SessionsSubcommand::List => Command::ListSessions,
                SessionsSubcommand::Pin => Command::SetPinned { pinned: true },
                SessionsSubcommand::Unpin => Command::SetPinned { pinned: false },
                SessionsSubcommand::Close { id, all } => {
                    if let Some(ref target) = id {
                        playright_protocol::validate_session_id(target)
                            .map_err(anyhow::Error::msg)?;
                    }
                    Command::CloseSession {
                        target_session: id,
                        all,
                    }
                }
            }
        }
        Subcommands::Status => {
            is_session_scoped_action = false;
            Command::Status
        }
        Subcommands::ExportTest {
            output,
            name,
            no_assertions,
        } => {
            is_session_scoped_action = false;
            Command::ExportTest {
                output_path: output.as_deref().map(resolve_caller_path).transpose()?,
                test_name: name,
                include_assertions: !no_assertions,
            }
        }
        Subcommands::DiffEngines {
            url,
            as_profile,
            viewport,
            threshold,
            out_dir,
        } => {
            is_session_scoped_action = false;
            let vp = viewport.as_deref().map(parse_viewport).transpose()?;
            Command::DiffEngines(DiffEnginesOpts {
                url,
                as_profile,
                viewport: vp,
                threshold,
                out_dir: out_dir.as_deref().map(resolve_caller_path).transpose()?,
                timeout_ms: timeout,
            })
        }
        Subcommands::Daemon { .. }
        | Subcommands::Ios { .. }
        | Subcommands::Mcp { .. }
        | Subcommands::Install { .. }
        | Subcommands::Upgrade { .. }
        | Subcommands::Doctor
        | Subcommands::Top { .. }
        | Subcommands::Gc { .. }
        | Subcommands::Test { .. }
        | Subcommands::MergeReports { .. }
        | Subcommands::ShowReport { .. }
        | Subcommands::ShowTrace { .. }
        | Subcommands::Watch { .. }
        | Subcommands::Record { .. }
        | Subcommands::Codegen { .. }
        | Subcommands::Init { .. }
        | Subcommands::Fix { .. }
        | Subcommands::Codemod { .. }
        | Subcommands::Migrate { .. } => {
            unreachable!()
        }
    };

    if is_session_scoped_action {
        if let Some(eng) = explicit_single_engine {
            pre_cmds.insert(0, Command::SetEngine { engine: eng });
        }
    }

    for pre in pre_cmds {
        let pre_resp = send_command(&paths, &session_id, pre, true).await?;
        if pre_resp.status == ResponseStatus::Error {
            let rendered = format_response_human(&pre_resp, cli.show_secrets);
            eprintln!("{rendered}");
            std::process::exit(1);
        }
    }

    let resp = send_command(&paths, &session_id, cmd, true).await?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
    } else if !cli.quiet || resp.status == ResponseStatus::Error {
        let rendered = format_response_human(&resp, cli.show_secrets);
        if resp.status == ResponseStatus::Error {
            eprintln!("{rendered}");
        } else {
            println!("{rendered}");
        }
    }

    if resp.status == ResponseStatus::Error {
        std::process::exit(1);
    }
    Ok(())
}

async fn handle_daemon_cmd(
    paths: &RuntimePaths,
    action: DaemonSubcommand,
    json: bool,
) -> anyhow::Result<()> {
    match action {
        DaemonSubcommand::Run { detached } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .with_ansi(false)
                .init();
            // A daemon the CLI started (`--detached`) leads its own session, so its process
            // group holds exactly what it started: Chromium, the WebKit helper. If it is
            // killed, its reaper kills that group (#92). A daemon started any other way
            // leaves its group alone: it may share it with processes it did not start.
            let pid = std::process::id() as i32;
            let own_group = detached && unsafe { libc::getsid(0) } == pid;
            // Foreground daemons also supervise dedicated webServer groups.
            reaper::start();
            if own_group {
                reaper::track(reaper::Target::Group(pid));
            }
            let result = playright_daemon::run_daemon().await;
            // A clean exit has stopped its engines itself.
            if own_group {
                reaper::untrack(reaper::Target::Group(pid));
            }
            result
        }
        DaemonSubcommand::Start => {
            let _ = connect(paths, true).await?;
            let resp = send_command(paths, "default", Command::Status, false).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", format_response_human(&resp, false));
            }
            Ok(())
        }
        DaemonSubcommand::Stop => {
            if !paths.socket_path.exists() && !paths.pid_path.exists() {
                if !json {
                    println!("playrightd is not running.");
                }
                return Ok(());
            }
            let _ = stop_daemon_cleanly(paths).await;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": "ok",
                        "message": "daemon stopped"
                    }))?
                );
            } else {
                println!("daemon stopped");
            }
            Ok(())
        }
        DaemonSubcommand::Restart => {
            let _ = stop_daemon_cleanly(paths).await;
            let _ = connect(paths, true).await?;
            let resp = send_command(paths, "default", Command::Status, false).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", format_response_human(&resp, false));
            }
            Ok(())
        }
        DaemonSubcommand::Logs => {
            let log = playright_daemon::retention::log_path(paths);
            let log = if log.exists() { log } else { paths.log_path.clone() };
            if !log.exists() {
                println!("No daemon log file yet at {}", paths.log_path.display());
            } else {
                let txt = std::fs::read_to_string(log)?;
                let lines: Vec<&str> = txt.lines().collect();
                let start = lines.len().saturating_sub(100);
                println!("{}", lines[start..].join("\n"));
            }
            Ok(())
        }
    }
}

fn parse_viewport(s: &str) -> anyhow::Result<ViewportConfig> {
    let (dims, dpr_str) = match s.split_once('@') {
        Some((d, scale)) => (d, Some(scale)),
        None => (s, None),
    };
    let (w_str, h_str) = dims
        .split_once('x')
        .or_else(|| dims.split_once('X'))
        .ok_or_else(|| anyhow::anyhow!("invalid viewport '{s}', expected WxH or WxH@DPR (e.g. 1280x800@2)"))?;
    let width: u32 = w_str.parse()?;
    let height: u32 = h_str.parse()?;
    let dpr = match dpr_str {
        Some(v) => v.parse::<f64>()?,
        None => 1.0,
    };
    Ok(ViewportConfig {
        width,
        height,
        device_scale_factor: dpr,
    })
}

fn parse_viewport_size(s: &str) -> anyhow::Result<ViewportConfig> {
    let vp = if let Some((w_str, h_str)) = s.split_once(',') {
        let width: u32 = w_str
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid --viewport-size '{s}', expected WxH or W,H (e.g. 1280x720 or 1280,720)"))?;
        let height: u32 = h_str
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid --viewport-size '{s}', expected WxH or W,H (e.g. 1280x720 or 1280,720)"))?;
        ViewportConfig {
            width,
            height,
            device_scale_factor: 1.0,
        }
    } else {
        parse_viewport(s)?
    };
    if vp.width == 0 || vp.height == 0 {
        anyhow::bail!("invalid --viewport-size '{s}': width and height must be > 0");
    }
    Ok(vp)
}

fn validate_codegen_browser(browser: Option<&str>) -> anyhow::Result<()> {
    let Some(raw) = browser else {
        return Ok(());
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "chromium" | "chrome" => Ok(()),
        "webkit" => anyhow::bail!(
            "playright codegen currently supports `--browser chromium` for interactive recording (webkit recording is not yet supported)"
        ),
        other => anyhow::bail!(
            "unsupported --browser '{other}' for codegen (expected 'chromium' or 'webkit')"
        ),
    }
}

fn validate_codegen_target(target: Option<&str>) -> anyhow::Result<()> {
    let Some(raw) = target else {
        return Ok(());
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "playwright-test" | "playright-test" | "typescript" | "ts" | "javascript" | "js" => Ok(()),
        other => anyhow::bail!(
            "unsupported --target '{other}': playright codegen emits @crewkit/playright TypeScript specs (use 'playwright-test' or 'typescript')"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_test_debug_and_ui_flags() {
        let parsed = Cli::try_parse_from([
            "playright",
            "test",
            "--debug",
            "--ui",
            "--ui-host",
            "127.0.0.1",
            "--ui-port",
            "9444",
        ])
        .expect("parse test --debug --ui");
        match parsed.command {
            Subcommands::Test {
                debug,
                ui,
                ui_host,
                ui_port,
                ..
            } => {
                assert!(debug);
                assert!(ui);
                assert_eq!(ui_host, "127.0.0.1");
                assert_eq!(ui_port, 9444);
            }
            _ => panic!("expected Subcommands::Test"),
        }
    }

    #[test]
    fn cli_parses_codegen_flags_and_viewport_sizes() {
        let parsed = Cli::try_parse_from([
            "playright",
            "codegen",
            "https://example.com",
            "-o",
            "tests/recorded.spec.ts",
            "--browser",
            "chromium",
            "--viewport-size",
            "1280,720",
            "--target",
            "playwright-test",
        ])
        .expect("parse codegen");
        match parsed.command {
            Subcommands::Codegen {
                url,
                output,
                browser,
                viewport_size,
                target,
                ..
            } => {
                assert_eq!(url.as_deref(), Some("https://example.com"));
                assert_eq!(output.as_deref(), Some("tests/recorded.spec.ts"));
                assert_eq!(browser.as_deref(), Some("chromium"));
                assert_eq!(viewport_size.as_deref(), Some("1280,720"));
                assert_eq!(target.as_deref(), Some("playwright-test"));
            }
            _ => panic!("expected Subcommands::Codegen"),
        }

        let vp_comma = parse_viewport_size("1280,720").expect("comma viewport");
        assert_eq!(vp_comma.width, 1280);
        assert_eq!(vp_comma.height, 720);
        let vp_x = parse_viewport_size("1440x900").expect("WxH viewport");
        assert_eq!(vp_x.width, 1440);
        assert_eq!(vp_x.height, 900);
        assert!(parse_viewport_size("0x720").is_err());

        assert!(validate_codegen_browser(Some("chromium")).is_ok());
        assert!(validate_codegen_browser(Some("webkit")).is_err());
        assert!(validate_codegen_target(Some("playwright-test")).is_ok());
        assert!(validate_codegen_target(Some("python")).is_err());
    }

    #[test]
    fn cli_parses_migrate_report_positional_and_json() {
        let parsed = Cli::try_parse_from([
            "playright",
            "migrate",
            "--report",
            "./e2e",
            "--json",
        ])
        .expect("parse migrate --report ./e2e --json");
        assert!(parsed.json);
        match parsed.command {
            Subcommands::Migrate {
                path,
                dir,
                report,
                dry_run,
                keep_playwright,
            } => {
                assert_eq!(path.as_deref(), Some("./e2e"));
                assert!(dir.is_none());
                assert!(report);
                assert!(!dry_run);
                assert!(!keep_playwright);
            }
            _ => panic!("expected Subcommands::Migrate"),
        }

        let legacy = Cli::try_parse_from([
            "playright",
            "migrate",
            "--dir",
            "./suite",
            "--dry-run",
            "--keep-playwright",
        ])
        .expect("parse legacy migrate flags");
        assert!(!legacy.json);
        match legacy.command {
            Subcommands::Migrate {
                path,
                dir,
                report,
                dry_run,
                keep_playwright,
            } => {
                assert!(path.is_none());
                assert_eq!(dir.as_deref(), Some("./suite"));
                assert!(!report);
                assert!(dry_run);
                assert!(keep_playwright);
            }
            _ => panic!("expected Subcommands::Migrate"),
        }
    }

    #[test]
    fn cli_parses_fix_flags() {
        let parsed = Cli::try_parse_from([
            "playright",
            "fix",
            "test-results/.playright-heal.json",
            "--apply",
            "--min-confidence",
            "0.85",
            "--json",
        ])
        .expect("parse fix --apply --min-confidence 0.85 --json");
        assert!(parsed.json);
        match parsed.command {
            Subcommands::Fix {
                path,
                apply,
                dry_run,
                min_confidence,
            } => {
                assert_eq!(path.as_deref(), Some("test-results/.playright-heal.json"));
                assert!(apply);
                assert!(!dry_run);
                assert!((min_confidence - 0.85).abs() < f64::EPSILON);
            }
            _ => panic!("expected Subcommands::Fix"),
        }

        let defaults = Cli::try_parse_from(["playright", "fix"]).expect("parse fix defaults");
        match defaults.command {
            Subcommands::Fix {
                path,
                apply,
                dry_run,
                min_confidence,
            } => {
                assert!(path.is_none());
                assert!(!apply);
                assert!(!dry_run);
                assert!((min_confidence - fix_cmd::DEFAULT_MIN_CONFIDENCE).abs() < f64::EPSILON);
            }
            _ => panic!("expected Subcommands::Fix"),
        }
    }
}
