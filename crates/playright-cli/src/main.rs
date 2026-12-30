mod blob_report;
mod ci_summary_cmd;
mod client;
mod compare_cmd;
mod explore_cmd;
mod fix_cmd;
mod flake_diagnosis;
mod flakes_cmd;
mod format;
mod generate_cmd;
mod headful;
mod html_reporter;
mod impact;
mod init_cmd;
mod ios_cmd;
mod local_http;
mod mcp_server;
mod migrate_report;
mod mock_cmd;
use playright_daemon::reaper;
mod results_common;
mod session_id;
mod setup_cmd;
mod test_runner;
mod top;
mod trace_viewer;
mod ui_mode;
mod util;
mod visual_review;
mod watch;
mod watch_test;

use clap::{Args, Parser, Subcommand, ValueEnum};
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

    #[arg(
        long,
        global = true,
        env = "PLAYRIGHT_REMOTE",
        value_name = "URL",
        help = "Connect to a remote playrightd over TCP (e.g. tcp://127.0.0.1:9444)"
    )]
    remote: Option<String>,

    #[arg(
        long,
        global = true,
        env = "PLAYRIGHT_REMOTE_TOKEN_FILE",
        value_name = "PATH",
        help = "Path to file containing bearer token for --remote daemon"
    )]
    remote_token_file: Option<std::path::PathBuf>,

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

#[derive(Args)]
struct TestArgs {
    targets: Vec<String>,
    #[arg(short = 'c', long)]
    config: Option<String>,
    #[arg(long)]
    workers: Option<usize>,
    #[arg(short = 'g', long)]
    grep: Option<String>,
    /// Alias for --engine (Playwright compatibility: chromium, webkit, ios-safari)
    #[arg(long = "browser", value_enum)]
    browser: Option<EngineArg>,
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
    /// Run built-in quality gates after each passing test (comma-separated: a11y,perf,security or all)
    #[arg(long, value_name = "GATES")]
    audit: Option<String>,
    /// Downgrade failures of tests in `.playright/quarantine.json` to warnings (exit 0)
    #[arg(long)]
    quarantine: bool,
    /// Watch files and re-run changed specs automatically on save
    #[arg(long)]
    watch: bool,
    /// Select only specs impacted by git changes (direct, transitive imports, and route impact-map)
    #[arg(long)]
    impacted: bool,
    /// Base git ref for `--impacted` diff (default: working tree vs HEAD, or default branch)
    #[arg(long, value_name = "REF")]
    base: Option<String>,
    /// Override path for the persisted impact map (default: .playright/impact-map.json)
    #[arg(long, value_name = "PATH")]
    impact_map: Option<std::path::PathBuf>,
    /// Deterministic network mock vault mode: record, replay, auto, or off
    #[arg(long, value_name = "MODE")]
    mock: Option<String>,
    /// Override directory storing `.mock.json` vault files (default: .playright/mocks)
    #[arg(long, value_name = "DIR")]
    mock_dir: Option<std::path::PathBuf>,
    /// Run tests across a viewport × theme × engine matrix (default: desktop,mobile x light,dark x chromium,webkit)
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "default", value_name = "SPEC")]
    matrix: Option<String>,
}

#[derive(Args)]
struct CompareArgs {
    /// Base run directory (e.g. test-results-base) or results.json file
    base: std::path::PathBuf,
    /// Head run directory (e.g. test-results-head) or results.json file
    head: std::path::PathBuf,
    /// Output PR-ready Markdown report
    #[arg(long)]
    markdown: bool,
    /// Write report output atomically (0600, symlink-safe) to this path
    #[arg(long, value_name = "PATH")]
    out: Option<std::path::PathBuf>,
    /// Exit with code 1 when any regression is detected
    #[arg(long)]
    fail_on_regression: bool,
    /// Percentage threshold for CWV performance regressions (default: 15.0)
    #[arg(long, default_value_t = 15.0, value_name = "PCT")]
    perf_threshold_pct: f64,
    /// Percentage threshold for test duration regressions (default: 25.0)
    #[arg(long, default_value_t = 25.0, value_name = "PCT")]
    duration_threshold_pct: f64,
    /// Minimum duration increase in ms to report a duration regression (default: 100)
    #[arg(long, default_value_t = 100, value_name = "MS")]
    min_duration_delta_ms: u64,
    /// Exclude flaky tests from regression counts
    #[arg(long)]
    ignore_flaky: bool,
}

#[derive(Args)]
struct CiSummaryArgs {
    /// Test results directory (or results.json file; default: test-results)
    #[arg(default_value = "test-results")]
    results_dir: std::path::PathBuf,
    /// Optional baseline run directory or results.json for regression comparison
    #[arg(long, value_name = "BASE_DIR")]
    base: Option<std::path::PathBuf>,
    /// Custom heading for the PR / Step Summary report
    #[arg(long, value_name = "TITLE")]
    title: Option<String>,
    /// Output PR-ready Markdown report
    #[arg(long)]
    markdown: bool,
    /// Write report output atomically (0600, symlink-safe) to this path
    #[arg(long, value_name = "PATH")]
    out: Option<std::path::PathBuf>,
    /// Append Markdown summary to $GITHUB_STEP_SUMMARY when set (symlink-safe)
    #[arg(long)]
    step_summary: bool,
    /// Exit with code 1 when failed tests or regressions are detected
    #[arg(long)]
    fail_on_regression: bool,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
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
    Test(Box<TestArgs>),
    /// Inspect, verify, and clean deterministic network mock vaults
    Mock {
        #[command(subcommand)]
        action: mock_cmd::MockSubcommand,
    },
    /// Compare two PlayRight test runs across status, duration, a11y, perf, security, and visual diffs
    Compare(Box<CompareArgs>),
    /// Generate a redacted PR & GitHub Step Summary from test, audit, visual, and heal artifacts
    CiSummary(Box<CiSummaryArgs>),
    /// Inspect flake history, flake scores, first-flaky commits, and manage test quarantine
    Flakes {
        /// Maximum number of flaky tests to display (when no subcommand is given)
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Show all tracked tests, including 0-score stable tests (when no subcommand is given)
        #[arg(long)]
        all: bool,
        #[command(subcommand)]
        action: Option<flakes_cmd::FlakesSubcommand>,
    },
    /// Autonomously crawl a site on the warm daemon to catch console/network/layout/a11y bugs
    Explore {
        /// Starting http:// or https:// URL
        url: String,
        /// Auth Vault profile to load before crawling
        #[arg(long = "as", value_name = "PROFILE")]
        as_profile: Option<String>,
        /// Maximum number of pages to visit (1..=200)
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=200))]
        max_pages: u64,
        /// Maximum BFS link depth (0..=10)
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(0..=10))]
        max_depth: u64,
        /// Only crawl URLs matching this glob (repeatable)
        #[arg(long, value_name = "GLOB")]
        include: Vec<String>,
        /// Skip URLs matching this glob (repeatable)
        #[arg(long, value_name = "GLOB")]
        exclude: Vec<String>,
        /// Allow visiting destructive-looking URLs (logout, delete, remove, purchase)
        #[arg(long)]
        allow_destructive: bool,
        /// Exit with code 1 when any bug is discovered
        #[arg(long)]
        fail_on_bugs: bool,
        /// Emit a deterministic @crewkit/playright smoke .spec.ts covering discovered routes
        #[arg(long, value_name = "SPEC_PATH")]
        emit_tests: Option<std::path::PathBuf>,
        /// Write JSON + self-contained HTML report to this directory
        #[arg(long, value_name = "DIR")]
        out_dir: Option<std::path::PathBuf>,
        /// Run passive quality audits on each explored page (comma-separated: a11y,perf,security or all)
        #[arg(long, value_name = "GATES")]
        audit: Option<String>,
        /// Comma-separated engines to crawl & compare for YIQ visual drift (e.g. chromium,webkit or both)
        #[arg(long, value_name = "ENGINES")]
        engines: Option<String>,
        /// Capture redacted WebP screenshots for pages with bugs under <out-dir>/bugs/
        #[arg(long)]
        capture_bugs: bool,
    },
    /// Compile a natural-language user journey into a deterministic @crewkit/playright .spec.ts
    Generate {
        /// Natural-language test description (e.g. `fill "Email" with "a@b.com", click "Sign in", verify "Dashboard"`)
        prompt: String,
        /// Starting http:// or https:// URL
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// Auth Vault profile to inject
        #[arg(long = "as", value_name = "PROFILE")]
        as_profile: Option<String>,
        /// Write generated spec to this file (prints to stdout when omitted)
        #[arg(short = 'o', long, value_name = "FILE")]
        output: Option<std::path::PathBuf>,
        /// Custom test title (defaults to truncated prompt)
        #[arg(long, value_name = "TITLE")]
        name: Option<String>,
        /// Parse and render the spec without executing steps against a live browser
        #[arg(long)]
        plan_only: bool,
        /// Run `playright test <output>` after generating to prove deterministic execution
        #[arg(long)]
        verify: bool,
        /// Opt-in LLM-assisted step planning (uses ANTHROPIC_API_KEY, OPENAI_API_KEY, or PLAYRIGHT_LLM_BASE_URL)
        #[arg(long)]
        llm: bool,
        /// Override LLM model name when using --llm (or PLAYRIGHT_LLM_MODEL)
        #[arg(long, value_name = "MODEL")]
        llm_model: Option<String>,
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
    /// Open interactive Visual Review UI to inspect, accept, reject, and undo screenshot diffs
    Review {
        /// Path to a visual diff manifest (.playright-visual.json) or results.json (default: test-results/.playright-visual.json)
        path: Option<std::path::PathBuf>,
        /// Host to bind the local HTTP server to
        #[arg(long, env = "PLAYWRIGHT_HTML_HOST", default_value = visual_review::DEFAULT_REVIEW_HOST)]
        host: String,
        /// Port to bind the local HTTP server to (falls back to an ephemeral port if in use)
        #[arg(long, env = "PLAYWRIGHT_HTML_PORT", default_value_t = visual_review::DEFAULT_REVIEW_PORT)]
        port: u16,
        /// Do not automatically open the Visual Review UI in the default browser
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
    /// Preview, apply, or live-verify self-healing locator fixes from the last test run
    Fix {
        /// Path to a heal report JSON file, test-results directory, or spec file to filter (default: test-results/.playright-heal.json)
        path: Option<String>,
        /// Apply proposed locator replacements directly to spec files
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Preview proposed locator replacements without keeping file edits on disk
        #[arg(long)]
        dry_run: bool,
        /// Verify candidate healed locators live against playrightd and roll back unverified candidates atomically
        #[arg(long)]
        verify: bool,
        /// Per-test verification timeout in milliseconds when running with --verify
        #[arg(long, value_name = "MS")]
        timeout_ms: Option<u64>,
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
    /// Audit a Playwright repository for drop-in compatibility with PlayRight (read-only)
    Compat {
        /// Target directory to scan (defaults to current working directory)
        path: Option<String>,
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
    /// Download managed Chromium headless shell or Linux WebKit under ~/.playright/browsers/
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
        /// On Linux, also install OS runtime libraries via apt-get (requires sudo/root)
        #[arg(long)]
        with_deps: bool,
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
    Start {
        /// Also listen on an authenticated TCP address (e.g. 127.0.0.1:9444)
        #[arg(long, env = "PLAYRIGHT_DAEMON_LISTEN", value_name = "HOST:PORT")]
        listen: Option<String>,
        /// Explicitly allow binding --listen to a non-loopback address (e.g. 0.0.0.0:9444)
        #[arg(long, env = "PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND")]
        allow_remote_bind: bool,
    },
    Run {
        /// Set by the CLI when it starts the daemon in its own session (#92).
        #[arg(long, hide = true)]
        detached: bool,
        /// Also listen on an authenticated TCP address (e.g. 127.0.0.1:9444)
        #[arg(long, env = "PLAYRIGHT_DAEMON_LISTEN", value_name = "HOST:PORT")]
        listen: Option<String>,
        /// Explicitly allow binding --listen to a non-loopback address (e.g. 0.0.0.0:9444)
        #[arg(long, env = "PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND")]
        allow_remote_bind: bool,
    },
    /// Open a local SSH port-forward to a remote playrightd without opening firewall ports
    Connect {
        /// SSH destination (e.g. ssh://user@host or ssh://user@host:2222)
        target: String,
        /// TCP port where remote playrightd is listening on 127.0.0.1
        #[arg(long, default_value_t = crate::client::DEFAULT_REMOTE_PORT)]
        remote_port: u16,
        /// Local loopback port to bind (0 picks an available ephemeral port)
        #[arg(long, default_value_t = 0)]
        local_port: u16,
    },
    Stop,
    Restart,
    Status,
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
pub(crate) fn is_daemon_instance_locked(paths: &RuntimePaths) -> bool {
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
pub(crate) fn is_daemon_instance_locked(paths: &RuntimePaths) -> bool {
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
    if !paths.socket_path.exists()
        && !paths.pid_path.exists()
        && !paths.daemon_version_path.exists()
    {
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

    stop_daemon_under_lock(paths).await
}

/// Polls `predicate` until it returns `true` or `timeout` elapses, stepping the sleep interval
/// `5ms -> 10ms -> 25ms` so fast daemon exits complete promptly while preserving exact deadlines.
async fn wait_until_with_backoff<F, Fut>(timeout: std::time::Duration, mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    const STEPS_MS: [u64; 3] = [5, 10, 25];
    let mut step_idx = 0usize;
    loop {
        if predicate().await {
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let delay = std::time::Duration::from_millis(STEPS_MS[step_idx]).min(deadline - now);
        if step_idx + 1 < STEPS_MS.len() {
            step_idx += 1;
        }
        tokio::time::sleep(delay).await;
    }
}

/// Stops the local daemon while the caller ALREADY holds `paths.lock_path` (`flock(LOCK_EX)`).
/// Never acquires `paths.lock_path` itself (preventing double-flock deadlocks during serialized
/// version-mismatch auto-restart).
pub(crate) async fn stop_daemon_under_lock(paths: &RuntimePaths) -> bool {
    if !paths.socket_path.exists()
        && !paths.pid_path.exists()
        && !paths.daemon_version_path.exists()
    {
        return false;
    }

    let mut graceful = false;
    if paths.socket_path.exists() {
        if let Ok(Ok(resp)) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::client::send_local_uds_command_direct(paths, "default", Command::Shutdown),
        )
        .await
        {
            graceful = resp.status == ResponseStatus::Ok;
            wait_until_with_backoff(std::time::Duration::from_secs(3), || async {
                !is_daemon_instance_locked(paths)
                    && (!paths.socket_path.exists()
                        || tokio::net::UnixStream::connect(&paths.socket_path)
                            .await
                            .is_err())
            })
            .await;
        }
    }

    #[cfg(unix)]
    if is_daemon_instance_locked(paths) && paths.pid_path.exists() {
        if let Ok(raw_pid) = std::fs::read_to_string(&paths.pid_path) {
            if let Ok(pid) = raw_pid.trim().parse::<libc::pid_t>() {
                if is_playright_pid(pid) && unsafe { libc::kill(pid, 0) } == 0 {
                    let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
                    wait_until_with_backoff(std::time::Duration::from_secs(2), || async {
                        !is_daemon_instance_locked(paths) || unsafe { libc::kill(pid, 0) } != 0
                    })
                    .await;
                    if is_daemon_instance_locked(paths) && unsafe { libc::kill(pid, 0) } == 0 {
                        let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
                        wait_until_with_backoff(std::time::Duration::from_secs(1), || async {
                            !is_daemon_instance_locked(paths) || unsafe { libc::kill(pid, 0) } != 0
                        })
                        .await;
                    }
                }
            }
        }
    }

    if !is_daemon_instance_locked(paths) {
        let _ = std::fs::remove_file(&paths.socket_path);
        let _ = std::fs::remove_file(&paths.pid_path);
        let _ = std::fs::remove_file(&paths.daemon_version_path);
    }
    graceful
}

fn main() {
    // Before parsing or async runtime: a reaper is a single thread.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|a| a == reaper::SUBCOMMAND) {
        reaper::main(&args[2..]);
    }
    if let Err(e) = dispatch_cli() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn needs_multi_thread_runtime(cmd: &Subcommands) -> bool {
    matches!(
        cmd,
        Subcommands::Daemon {
            action: DaemonSubcommand::Run { .. }
        } | Subcommands::Test(_)
            | Subcommands::Mcp { action: None, .. }
            | Subcommands::Watch { .. }
            | Subcommands::ShowReport { .. }
            | Subcommands::ShowTrace { .. }
            | Subcommands::Review { .. }
            | Subcommands::Explore { .. }
            | Subcommands::Generate { .. }
            | Subcommands::Top { .. }
            | Subcommands::Record { .. }
            | Subcommands::Codegen { .. }
            | Subcommands::Auth {
                action: AuthSubcommand::Login { .. }
            }
    )
}

fn dispatch_cli() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(ref remote_url) = cli.remote {
        let trimmed = remote_url.trim();
        if !trimmed.is_empty() {
            crate::client::parse_remote_endpoint(trimmed)?;
            std::env::set_var("PLAYRIGHT_REMOTE", trimmed);
        }
    }
    if let Some(ref token_file) = cli.remote_token_file {
        let abs_token_file = if token_file.is_absolute() {
            token_file.clone()
        } else {
            std::env::current_dir()?.join(token_file)
        };
        let resolved_token_file = std::fs::canonicalize(&abs_token_file).unwrap_or(abs_token_file);
        // Validate token file is readable and non-empty without copying the secret into env vars.
        let _ = crate::client::read_token_file(&resolved_token_file)?;
        std::env::set_var("PLAYRIGHT_REMOTE_TOKEN_FILE", &resolved_token_file);
    }
    setup_cmd::SETUP_QUIET.store(cli.quiet || cli.json, std::sync::atomic::Ordering::Relaxed);
    let is_debug_test = matches!(
        &cli.command,
        Subcommands::Test(t) if t.debug && !t.list && !t.ui
    );
    let effective_headed = cli.headed || is_debug_test;
    if effective_headed {
        std::env::set_var("PLAYRIGHT_HEADED", "1");
    }
    let paths = RuntimePaths::resolve()?;

    // Pure synchronous commands execute with ZERO Tokio worker threads.
    match cli.command {
        Subcommands::Gc { dry_run } => {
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
            Ok(())
        }
        Subcommands::Init { yes, dir } => {
            init_cmd::run_init(&paths, yes, dir.as_deref(), cli.json)
        }
        Subcommands::Codemod {
            transform,
            path,
            dir,
            dry_run,
            keep_playwright,
        } => init_cmd::run_codemod(
            &paths,
            transform.as_deref(),
            path.as_deref(),
            dir.as_deref(),
            dry_run,
            keep_playwright,
            cli.json,
        ),
        Subcommands::Compat { path } => {
            migrate_report::run_migrate_report(path.as_deref(), cli.json, cli.quiet)
        }
        Subcommands::Migrate {
            path,
            dir,
            report,
            dry_run,
            keep_playwright,
        } => {
            let target = dir.as_deref().or(path.as_deref());
            if report {
                migrate_report::run_migrate_report(target, cli.json, cli.quiet)
            } else {
                init_cmd::run_migrate(&paths, target, dry_run, keep_playwright, cli.json)
            }
        }
        Subcommands::Install {
            browser,
            force,
            dry_run,
            latest,
            with_deps,
        } => {
            let channel = if latest {
                setup_cmd::ChromiumChannel::LatestStable
            } else {
                setup_cmd::ChromiumChannel::Pinned
            };
            setup_cmd::run_install_browsers(
                &paths,
                &browser,
                channel,
                force,
                dry_run,
                with_deps,
                cli.json,
                cli.quiet,
            )
        }
        Subcommands::Fix {
            path,
            apply,
            dry_run,
            verify: false,
            timeout_ms,
            min_confidence,
        } => fix_cmd::run_fix_command(fix_cmd::FixCmdOpts {
            path,
            filter_spec: None,
            apply,
            dry_run,
            verify: false,
            timeout_ms: timeout_ms.or(cli.timeout),
            min_confidence,
            json: cli.json,
        }),
        Subcommands::Flakes { limit, all, action } => {
            let code = flakes_cmd::run_flakes_command(action, limit, all, cli.json)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Subcommands::Compare(compare_args) => {
            let CompareArgs {
                base,
                head,
                markdown,
                out,
                fail_on_regression,
                perf_threshold_pct,
                duration_threshold_pct,
                min_duration_delta_ms,
                ignore_flaky,
            } = *compare_args;
            let code = compare_cmd::run_compare_command(compare_cmd::CompareOpts {
                base,
                head,
                json: cli.json,
                markdown,
                out,
                fail_on_regression,
                perf_threshold_pct,
                duration_threshold_pct,
                min_duration_delta_ms,
                ignore_flaky,
            })?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Subcommands::CiSummary(ci_args) => {
            let CiSummaryArgs {
                results_dir,
                base,
                title,
                markdown,
                out,
                step_summary,
                fail_on_regression,
            } = *ci_args;
            let code = ci_summary_cmd::run_ci_summary_command(ci_summary_cmd::CiSummaryOpts {
                results_dir,
                base,
                title,
                json: cli.json,
                markdown,
                out,
                step_summary,
                fail_on_regression,
            })?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Subcommands::Mock { action } => {
            let code = mock_cmd::run_mock_command(action, cli.json)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Subcommands::Mcp {
            stdio,
            action:
                Some(McpSubcommand::Install {
                    target,
                    config_path,
                    print,
                }),
        } => {
            if stdio {
                anyhow::bail!("cannot combine --stdio with mcp subcommands");
            }
            setup_cmd::run_mcp_install(&target, config_path.as_deref(), print, cli.json, cli.quiet)
        }
        other_cmd => {
            let multi_thread = needs_multi_thread_runtime(&other_cmd);
            let runtime = if multi_thread {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
            } else {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
            }
            .map_err(|e| anyhow::anyhow!("could not start the async runtime: {e}"))?;
            let cli = Cli {
                command: other_cmd,
                ..cli
            };
            runtime.block_on(real_main(cli, paths, effective_headed))
        }
    }
}

async fn real_main(cli: Cli, paths: RuntimePaths, effective_headed: bool) -> anyhow::Result<()> {
    if let Subcommands::Top { once, watch } = cli.command {
        return top::run(&paths, cli.json, once, watch).await;
    }

    let uses_daemon = !matches!(
        cli.command,
        Subcommands::Init { .. }
            | Subcommands::Fix { verify: false, .. }
            | Subcommands::Codemod { .. }
            | Subcommands::Compat { .. }
            | Subcommands::Migrate { .. }
            | Subcommands::Install { .. }
            | Subcommands::Upgrade { .. }
            | Subcommands::Doctor
            | Subcommands::Ios { .. }
            | Subcommands::MergeReports { .. }
            | Subcommands::ShowReport { .. }
            | Subcommands::ShowTrace { .. }
            | Subcommands::Review { .. }
            | Subcommands::Compare(_)
            | Subcommands::CiSummary(_)
            | Subcommands::Flakes { .. }
            | Subcommands::Mock { .. }
            | Subcommands::Generate {
                plan_only: true,
                verify: false,
                ..
            }
            | Subcommands::Mcp {
                action: Some(_),
                ..
            }
            | Subcommands::Record { .. }
            | Subcommands::Codegen { .. }
            | Subcommands::Auth {
                action: AuthSubcommand::Login { .. }
            }
            | Subcommands::Daemon {
                action:
                    DaemonSubcommand::Status
                    | DaemonSubcommand::Stop
                    | DaemonSubcommand::Logs
                    | DaemonSubcommand::Run { .. }
                    | DaemonSubcommand::Connect { .. }
            }
    ) && !matches!(&cli.command, Subcommands::Test(t) if t.list || t.ui);
    if effective_headed && uses_daemon && !crate::client::is_remote_configured() {
        ensure_daemon_headed_mode(&paths, cli.quiet || cli.json).await?;
    }

    if let Subcommands::Daemon { action } = cli.command {
        return handle_daemon_cmd(&paths, action, cli.json).await;
    }

    if let Subcommands::Ios { action } = cli.command {
        if crate::client::is_remote_configured() {
            anyhow::bail!(
                "`playright ios` manages local macOS Xcode Simulators via `xcrun simctl` and cannot be combined with `--remote` \
                 (to drive Mobile Safari on a remote macOS daemon, use `playright --remote <url> --engine ios-safari <open|test|...>`)"
            );
        }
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

    if let Subcommands::Fix {
        path,
        apply,
        dry_run,
        verify,
        timeout_ms,
        min_confidence,
    } = cli.command
    {
        return fix_cmd::run_fix_command(fix_cmd::FixCmdOpts {
            path,
            filter_spec: None,
            apply,
            dry_run,
            verify,
            timeout_ms: timeout_ms.or(cli.timeout),
            min_confidence,
            json: cli.json,
        });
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

    if let Subcommands::Test(test_args) = cli.command {
        let TestArgs {
            targets,
            config,
            workers,
            grep,
            browser,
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
            audit,
            quarantine,
            watch,
            impacted,
            base,
            impact_map,
            mock,
            mock_dir,
            matrix,
        } = *test_args;
        if let Some(ref raw_audit) = audit {
            test_runner::validate_audit_flag(raw_audit)?;
        }
        let validated_mock = match mock.as_deref() {
            Some(raw_mock) => Some(mock_cmd::validate_mock_flag(raw_mock)?),
            None => None,
        };
        if impacted && only_changed.is_some() {
            anyhow::bail!("--impacted cannot be combined with --only-changed");
        }
        if base.is_some() && !impacted {
            anyhow::bail!("--base requires --impacted");
        }
        if let Some(ref raw_base) = base {
            impact::validate_git_base_ref(raw_base)?;
        }
        let engine_override = match browser.or(cli.engine) {
            Some(EngineArg::Chromium) => Some(EngineKind::Chromium),
            Some(EngineArg::Webkit) => Some(EngineKind::WebKit),
            Some(EngineArg::IosSafari) => Some(EngineKind::IosSafari),
            Some(EngineArg::Both) => {
                anyhow::bail!(
                    "`playright test` does not accept `--engine both`; use `--matrix=\"desktop x light x chromium,webkit\"` or configure multiple `projects` in `playright.config.ts`"
                );
            }
            None => None,
        };
        if let Some(ref raw_matrix) = matrix {
            test_runner::validate_matrix_flag(raw_matrix, engine_override)?;
        }
        if ui {
            if watch {
                anyhow::bail!("--watch cannot be combined with --ui");
            }
            if audit.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                anyhow::bail!("--audit cannot be combined with --ui; configure `use.audit` in playright.config.ts or run `playright test --audit=...`");
            }
            if impacted {
                anyhow::bail!("--impacted cannot be combined with --ui");
            }
            if validated_mock.is_some() {
                anyhow::bail!("--mock cannot be combined with --ui; configure `use.mock` in playright.config.ts or run `playright test --mock=...`");
            }
            if matrix.is_some() {
                anyhow::bail!("--matrix cannot be combined with --ui");
            }
            if quarantine {
                anyhow::bail!("--quarantine cannot be combined with --ui");
            }
            if last_failed {
                anyhow::bail!("--last-failed cannot be combined with --ui");
            }
            if only_changed.is_some() {
                anyhow::bail!("--only-changed cannot be combined with --ui");
            }
            if shard.is_some() {
                anyhow::bail!("--shard cannot be combined with --ui");
            }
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
        if watch && list {
            anyhow::bail!("--watch cannot be combined with --list");
        }
        if watch && shard.is_some() {
            anyhow::bail!("--watch cannot be combined with --shard");
        }
        let max_failures = if fail_fast { Some(1) } else { max_failures };
        let test_opts = test_runner::TestCmdOpts {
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
            audit,
            quarantine,
            suppress_html_open: false,
            impacted,
            impact_base: base,
            impact_map,
            mock_mode: validated_mock,
            mock_dir,
            matrix,
        };
        let code = if watch {
            watch_test::run_watch_test_loop(&paths, test_opts).await?
        } else {
            test_runner::run_test_command(&paths, test_opts).await?
        };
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

    if let Subcommands::Review {
        path,
        host,
        port,
        no_open,
    } = cli.command
    {
        return visual_review::run_review_command(visual_review::ReviewCmdOpts {
            path,
            host,
            port,
            no_open,
            json: cli.json,
        })
        .await;
    }

    if let Subcommands::Explore {
        url,
        as_profile,
        max_pages,
        max_depth,
        include,
        exclude,
        allow_destructive,
        fail_on_bugs,
        emit_tests,
        out_dir,
        audit,
        engines,
        capture_bugs,
    } = cli.command
    {
        let (engine, effective_engines) = match cli.engine {
            Some(EngineArg::Chromium) => (Some(EngineKind::Chromium), engines),
            Some(EngineArg::Webkit) => (Some(EngineKind::WebKit), engines),
            Some(EngineArg::IosSafari) => (Some(EngineKind::IosSafari), engines),
            Some(EngineArg::Both) => {
                if engines.is_some() {
                    anyhow::bail!("cannot combine `--engine both` with `--engines`; pass `--engines chromium,webkit`");
                }
                (None, Some("chromium,webkit".to_string()))
            }
            None => (None, engines),
        };
        if let Some(ref raw_audit) = audit {
            explore_cmd::parse_explore_audit_gates(raw_audit)?;
        }
        explore_cmd::parse_explore_engines(
            effective_engines.as_deref(),
            engine,
            cfg!(any(target_os = "macos", target_os = "linux")),
            cfg!(target_os = "macos"),
        )?;
        let code = explore_cmd::run_explore_command(
            &paths,
            explore_cmd::ExploreOpts {
                url,
                as_profile,
                engine,
                max_pages: max_pages as usize,
                max_depth: max_depth as usize,
                include,
                exclude,
                allow_destructive,
                fail_on_bugs,
                emit_tests,
                out_dir,
                audit,
                engines: effective_engines,
                capture_bugs,
                timeout_ms: cli.timeout,
                json: cli.json,
            },
        )
        .await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if let Subcommands::Generate {
        prompt,
        url,
        as_profile,
        output,
        name,
        plan_only,
        verify,
        llm,
        llm_model,
    } = cli.command
    {
        let engine = match cli.engine {
            Some(EngineArg::Chromium) => Some(EngineKind::Chromium),
            Some(EngineArg::Webkit) => Some(EngineKind::WebKit),
            Some(EngineArg::IosSafari) => Some(EngineKind::IosSafari),
            Some(EngineArg::Both) => {
                anyhow::bail!("`playright generate` supports a single engine (`chromium`, `webkit`, or `ios-safari`), not `--engine both`");
            }
            None => None,
        };
        let code = generate_cmd::run_generate_command(
            &paths,
            generate_cmd::GenerateOpts {
                prompt,
                url,
                as_profile,
                engine,
                output,
                name,
                plan_only,
                verify,
                llm,
                llm_model,
                timeout_ms: cli.timeout,
                json: cli.json,
            },
        )
        .await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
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
                    referer: None,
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
                    referer: None,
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
        | Subcommands::Test(_)
        | Subcommands::MergeReports { .. }
        | Subcommands::ShowReport { .. }
        | Subcommands::ShowTrace { .. }
        | Subcommands::Review { .. }
        | Subcommands::Compare(_)
        | Subcommands::CiSummary(_)
        | Subcommands::Flakes { .. }
        | Subcommands::Mock { .. }
        | Subcommands::Explore { .. }
        | Subcommands::Generate { .. }
        | Subcommands::Watch { .. }
        | Subcommands::Record { .. }
        | Subcommands::Codegen { .. }
        | Subcommands::Init { .. }
        | Subcommands::Fix { .. }
        | Subcommands::Codemod { .. }
        | Subcommands::Compat { .. }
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
        DaemonSubcommand::Run {
            detached,
            listen,
            allow_remote_bind,
        } => {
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
            let result = playright_daemon::run_daemon_with_options(
                playright_daemon::DaemonRunOptions {
                    listen,
                    allow_remote_bind,
                    detached,
                },
            )
            .await;
            // A clean exit has stopped its engines itself.
            if own_group {
                reaper::untrack(reaper::Target::Group(pid));
            }
            result
        }
        DaemonSubcommand::Start {
            listen,
            allow_remote_bind,
        } => {
            if crate::client::is_remote_configured() {
                anyhow::bail!(
                    "cannot start a remote daemon locally; run `playright daemon start --listen <host:port>` on the remote host"
                );
            }
            let has_listen = listen.is_some();
            let had_env_token = std::env::var("PLAYRIGHT_DAEMON_TOKEN")
                .ok()
                .is_some_and(|v| !v.trim().is_empty())
                || std::env::var("PLAYRIGHT_DAEMON_TOKEN_FILE")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty());
            if let Some(ref listen_addr) = listen {
                playright_daemon::remote::validate_tcp_bind_addr(listen_addr, allow_remote_bind)?;
            }
            let _ = crate::client::connect_for_daemon_start(
                paths,
                listen.as_deref(),
                allow_remote_bind,
            )
            .await?;
            if has_listen {
                let addr_file = paths
                    .runtime_dir
                    .join(playright_daemon::remote::REMOTE_ADDR_FILE);
                let mut bound_addr = None;
                for _ in 0..40 {
                    if let Ok(raw) = std::fs::read_to_string(&addr_file) {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            bound_addr = Some(trimmed.to_string());
                            break;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                if let Some(addr) = bound_addr {
                    eprintln!("[playrightd] remote TCP listening on tcp://{addr}");
                }
                if !had_env_token {
                    let token_file = paths
                        .runtime_dir
                        .join(playright_daemon::remote::REMOTE_TOKEN_FILE);
                    if let Ok(token) = crate::client::read_token_file(&token_file) {
                        eprintln!(
                            "[playrightd] remote bearer token (0600 saved to {}): {token}",
                            token_file.display()
                        );
                    }
                }
            }
            let resp = send_command(paths, "default", Command::Status, false).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", format_response_human(&resp, false));
            }
            Ok(())
        }
        DaemonSubcommand::Connect {
            target,
            remote_port,
            local_port,
        } => handle_daemon_connect(&target, remote_port, local_port, json).await,
        DaemonSubcommand::Stop => {
            if crate::client::is_remote_configured() {
                let resp =
                    send_command_no_retry(paths, "default", Command::Shutdown, false).await?;
                if resp.status == ResponseStatus::Error {
                    let msg = resp
                        .error
                        .map(|e| e.message)
                        .unwrap_or_else(|| "remote daemon refused shutdown".to_string());
                    anyhow::bail!("{msg}");
                }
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
                return Ok(());
            }
            if !paths.socket_path.exists()
                && !paths.pid_path.exists()
                && !paths.daemon_version_path.exists()
            {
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
            if crate::client::is_remote_configured() {
                anyhow::bail!(
                    "cannot restart a remote daemon locally; stop it with `playright --remote <url> daemon stop` and restart it on the remote host"
                );
            }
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
        DaemonSubcommand::Status => {
            let resp = send_command(paths, "default", Command::Status, false).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", format_response_human(&resp, false));
            }
            Ok(())
        }
        DaemonSubcommand::Logs => {
            if crate::client::is_remote_configured() {
                anyhow::bail!(
                    "`playright daemon logs` reads the local daemon log file and is not supported with `--remote`; \
                     inspect logs on the remote host instead"
                );
            }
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

async fn handle_daemon_connect(
    target: &str,
    remote_port: u16,
    local_port: u16,
    json: bool,
) -> anyhow::Result<()> {
    if remote_port == 0 {
        anyhow::bail!("--remote-port must be 1..=65535");
    }
    let ssh_target = crate::client::parse_ssh_destination(target)?;
    let effective_local_port = if local_port == 0 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
        probe.local_addr()?.port()
    } else {
        local_port
    };

    let forward_spec = format!("127.0.0.1:{effective_local_port}:127.0.0.1:{remote_port}");
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.arg("-N")
        .arg("-o")
        .arg("ExitOnForwardFailure=yes")
        .arg("-L")
        .arg(&forward_spec);
    if let Some(ssh_port) = ssh_target.port {
        cmd.arg("-p").arg(ssh_port.to_string());
    }
    cmd.arg("--").arg(&ssh_target.destination);
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit());

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to launch ssh for port-forward: {e}"))?;

    // Briefly verify ssh did not fail immediately (e.g. bad host/port or local bind conflict)
    // before printing the export line.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    if let Some(status) = child.try_wait()? {
        anyhow::bail!("ssh port-forward exited with status {status}");
    }

    let remote_url = format!("tcp://127.0.0.1:{effective_local_port}");
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "remote": remote_url,
                "export": format!("export PLAYRIGHT_REMOTE={remote_url}"),
                "local_port": effective_local_port,
                "remote_port": remote_port,
                "destination": ssh_target.destination,
            }))?
        );
    } else {
        println!("export PLAYRIGHT_REMOTE={remote_url}");
        eprintln!(
            "[playright] SSH tunnel forwarding 127.0.0.1:{effective_local_port} -> {}:127.0.0.1:{remote_port} (Ctrl-C to close)",
            ssh_target.destination
        );
    }

    let status = tokio::select! {
        res = child.wait() => res?,
        _ = tokio::signal::ctrl_c() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Ok(());
        }
    };

    if !status.success() {
        anyhow::bail!("ssh port-forward exited with status {status}");
    }
    Ok(())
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
            "--audit",
            "a11y,perf,security",
            "--quarantine",
            "--watch",
        ])
        .expect("parse test --debug --ui --audit --quarantine --watch");
        match parsed.command {
            Subcommands::Test(t) => {
                assert!(t.debug);
                assert!(t.ui);
                assert_eq!(t.ui_host, "127.0.0.1");
                assert_eq!(t.ui_port, 9444);
                assert_eq!(t.audit.as_deref(), Some("a11y,perf,security"));
                assert!(t.quarantine);
                assert!(t.watch);
            }
            _ => panic!("expected Subcommands::Test"),
        }
    }

    #[test]
    fn cli_parses_test_matrix_flag_default_and_custom() {
        let parsed_default = Cli::try_parse_from(["playright", "test", "--matrix", "tests/a.spec.ts"])
            .expect("parse test --matrix with positional target");
        match parsed_default.command {
            Subcommands::Test(t) => {
                assert_eq!(t.matrix.as_deref(), Some("default"));
                assert_eq!(t.targets, vec!["tests/a.spec.ts".to_string()]);
            }
            _ => panic!("expected Subcommands::Test"),
        }

        let parsed_custom = Cli::try_parse_from([
            "playright",
            "test",
            "--matrix=desktop,mobile x light,dark x chromium",
            "tests/home.spec.ts",
        ])
        .expect("parse test --matrix=<spec>");
        match parsed_custom.command {
            Subcommands::Test(t) => {
                assert_eq!(
                    t.matrix.as_deref(),
                    Some("desktop,mobile x light,dark x chromium")
                );
                assert_eq!(t.targets, vec!["tests/home.spec.ts".to_string()]);
            }
            _ => panic!("expected Subcommands::Test"),
        }
    }

    #[test]
    fn cli_parses_explore_aqa_and_generate_llm_flags() {
        let parsed_explore = Cli::try_parse_from([
            "playright",
            "explore",
            "http://127.0.0.1:3000",
            "--audit",
            "a11y,perf,security",
            "--engines",
            "chromium,webkit",
            "--capture-bugs",
        ])
        .expect("parse explore AQA flags");
        match parsed_explore.command {
            Subcommands::Explore {
                url,
                audit,
                engines,
                capture_bugs,
                ..
            } => {
                assert_eq!(url, "http://127.0.0.1:3000");
                assert_eq!(audit.as_deref(), Some("a11y,perf,security"));
                assert_eq!(engines.as_deref(), Some("chromium,webkit"));
                assert!(capture_bugs);
            }
            _ => panic!("expected Subcommands::Explore"),
        }

        let parsed_gen = Cli::try_parse_from([
            "playright",
            "generate",
            "sign in and check dashboard",
            "--url",
            "http://127.0.0.1:3000",
            "--llm",
            "--llm-model",
            "claude-3-5-sonnet-latest",
        ])
        .expect("parse generate --llm flags");
        match parsed_gen.command {
            Subcommands::Generate {
                prompt,
                llm,
                llm_model,
                ..
            } => {
                assert_eq!(prompt, "sign in and check dashboard");
                assert!(llm);
                assert_eq!(llm_model.as_deref(), Some("claude-3-5-sonnet-latest"));
            }
            _ => panic!("expected Subcommands::Generate"),
        }
    }

    #[test]
    fn cli_parses_compare_flags() {
        let parsed = Cli::try_parse_from([
            "playright",
            "compare",
            "base-dir",
            "head-dir",
            "--markdown",
            "--out",
            "diff.md",
            "--fail-on-regression",
            "--perf-threshold-pct",
            "10.5",
            "--duration-threshold-pct",
            "30",
            "--min-duration-delta-ms",
            "200",
            "--ignore-flaky",
        ])
        .expect("parse compare flags");
        match parsed.command {
            Subcommands::Compare(c) => {
                assert_eq!(c.base, std::path::PathBuf::from("base-dir"));
                assert_eq!(c.head, std::path::PathBuf::from("head-dir"));
                assert!(c.markdown);
                assert_eq!(c.out, Some(std::path::PathBuf::from("diff.md")));
                assert!(c.fail_on_regression);
                assert!((c.perf_threshold_pct - 10.5).abs() < 1e-9);
                assert!((c.duration_threshold_pct - 30.0).abs() < 1e-9);
                assert_eq!(c.min_duration_delta_ms, 200);
                assert!(c.ignore_flaky);
            }
            _ => panic!("expected Subcommands::Compare"),
        }
    }

    #[test]
    fn cli_parses_ci_summary_flags_and_defaults() {
        let defaults = Cli::try_parse_from(["playright", "ci-summary"])
            .expect("parse ci-summary defaults");
        match defaults.command {
            Subcommands::CiSummary(c) => {
                assert_eq!(c.results_dir, std::path::PathBuf::from("test-results"));
                assert!(c.base.is_none());
                assert!(c.title.is_none());
                assert!(!c.markdown);
                assert!(c.out.is_none());
                assert!(!c.step_summary);
                assert!(!c.fail_on_regression);
            }
            _ => panic!("expected Subcommands::CiSummary"),
        }

        let parsed = Cli::try_parse_from([
            "playright",
            "ci-summary",
            "head-results",
            "--base",
            "base-results",
            "--title",
            "Nightly Suite",
            "--json",
            "--markdown",
            "--out",
            "summary.md",
            "--step-summary",
            "--fail-on-regression",
        ])
        .expect("parse ci-summary flags");
        assert!(parsed.json);
        match parsed.command {
            Subcommands::CiSummary(c) => {
                assert_eq!(c.results_dir, std::path::PathBuf::from("head-results"));
                assert_eq!(c.base, Some(std::path::PathBuf::from("base-results")));
                assert_eq!(c.title.as_deref(), Some("Nightly Suite"));
                assert!(c.markdown);
                assert_eq!(c.out, Some(std::path::PathBuf::from("summary.md")));
                assert!(c.step_summary);
                assert!(c.fail_on_regression);
            }
            _ => panic!("expected Subcommands::CiSummary"),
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
    fn cli_parses_compat_positional_and_json() {
        let parsed = Cli::try_parse_from(["playright", "compat", "./e2e", "--json"])
            .expect("parse compat ./e2e --json");
        assert!(parsed.json);
        match parsed.command {
            Subcommands::Compat { path } => {
                assert_eq!(path.as_deref(), Some("./e2e"));
            }
            _ => panic!("expected Subcommands::Compat"),
        }

        let defaults = Cli::try_parse_from(["playright", "compat"]).expect("parse compat defaults");
        assert!(!defaults.json);
        match defaults.command {
            Subcommands::Compat { path } => {
                assert!(path.is_none());
            }
            _ => panic!("expected Subcommands::Compat"),
        }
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
            "--verify",
            "--timeout-ms",
            "15000",
            "--min-confidence",
            "0.85",
            "--json",
        ])
        .expect("parse fix --apply --verify --timeout-ms 15000 --min-confidence 0.85 --json");
        assert!(parsed.json);
        match parsed.command {
            Subcommands::Fix {
                path,
                apply,
                dry_run,
                verify,
                timeout_ms,
                min_confidence,
            } => {
                assert_eq!(path.as_deref(), Some("test-results/.playright-heal.json"));
                assert!(apply);
                assert!(!dry_run);
                assert!(verify);
                assert_eq!(timeout_ms, Some(15_000));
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
                verify,
                timeout_ms,
                min_confidence,
            } => {
                assert!(path.is_none());
                assert!(!apply);
                assert!(!dry_run);
                assert!(!verify);
                assert!(timeout_ms.is_none());
                assert!((min_confidence - fix_cmd::DEFAULT_MIN_CONFIDENCE).abs() < f64::EPSILON);
            }
            _ => panic!("expected Subcommands::Fix"),
        }
    }

    #[test]
    fn cli_parses_remote_and_daemon_tcp_flags() {
        let parsed = Cli::try_parse_from([
            "playright",
            "--remote",
            "tcp://127.0.0.1:9444",
            "--remote-token-file",
            "/tmp/remote.token",
            "status",
        ])
        .expect("parse --remote status");
        assert_eq!(parsed.remote.as_deref(), Some("tcp://127.0.0.1:9444"));
        assert_eq!(
            parsed.remote_token_file.as_deref(),
            Some(std::path::Path::new("/tmp/remote.token"))
        );
        assert!(matches!(parsed.command, Subcommands::Status));

        let start = Cli::try_parse_from([
            "playright",
            "daemon",
            "start",
            "--listen",
            "0.0.0.0:9444",
            "--allow-remote-bind",
        ])
        .expect("parse daemon start --listen");
        match start.command {
            Subcommands::Daemon {
                action:
                    DaemonSubcommand::Start {
                        listen,
                        allow_remote_bind,
                    },
            } => {
                assert_eq!(listen.as_deref(), Some("0.0.0.0:9444"));
                assert!(allow_remote_bind);
            }
            _ => panic!("expected DaemonSubcommand::Start"),
        }

        let conn = Cli::try_parse_from([
            "playright",
            "daemon",
            "connect",
            "ssh://ci@build.example.com:2222",
            "--remote-port",
            "9444",
            "--local-port",
            "19444",
        ])
        .expect("parse daemon connect");
        match conn.command {
            Subcommands::Daemon {
                action:
                    DaemonSubcommand::Connect {
                        target,
                        remote_port,
                        local_port,
                    },
            } => {
                assert_eq!(target, "ssh://ci@build.example.com:2222");
                assert_eq!(remote_port, 9444);
                assert_eq!(local_port, 19444);
            }
            _ => panic!("expected DaemonSubcommand::Connect"),
        }
    }

    #[test]
    fn cli_parses_review_flags() {
        let parsed = Cli::try_parse_from([
            "playright",
            "review",
            "test-results/.playright-visual.json",
            "--host",
            "127.0.0.1",
            "--port",
            "9400",
            "--no-open",
            "--json",
        ])
        .expect("parse review flags");
        assert!(parsed.json);
        match parsed.command {
            Subcommands::Review {
                path,
                host,
                port,
                no_open,
            } => {
                assert_eq!(
                    path.as_deref(),
                    Some(std::path::Path::new("test-results/.playright-visual.json"))
                );
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 9400);
                assert!(no_open);
            }
            _ => panic!("expected Subcommands::Review"),
        }

        let expected_default_host = std::env::var("PLAYWRIGHT_HTML_HOST")
            .unwrap_or_else(|_| visual_review::DEFAULT_REVIEW_HOST.to_string());
        let expected_default_port = std::env::var("PLAYWRIGHT_HTML_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(visual_review::DEFAULT_REVIEW_PORT);
        let defaults = Cli::try_parse_from(["playright", "review"]).expect("parse review defaults");
        assert!(!defaults.json);
        match defaults.command {
            Subcommands::Review {
                path,
                host,
                port,
                no_open,
            } => {
                assert!(path.is_none());
                assert_eq!(host, expected_default_host);
                assert_eq!(port, expected_default_port);
                assert!(!no_open);
            }
            _ => panic!("expected Subcommands::Review"),
        }
    }

    #[tokio::test]
    async fn wait_until_with_backoff_exits_fast_and_respects_deadline() {
        let mut attempts = 0usize;
        let started = tokio::time::Instant::now();
        wait_until_with_backoff(std::time::Duration::from_secs(1), || {
            attempts += 1;
            let done = attempts >= 2;
            async move { done }
        })
        .await;
        assert_eq!(attempts, 2);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "expected fast 5ms first retry, took {:?}",
            started.elapsed()
        );

        let deadline_start = tokio::time::Instant::now();
        wait_until_with_backoff(std::time::Duration::from_millis(30), || async { false }).await;
        let elapsed = deadline_start.elapsed();
        assert!(elapsed >= std::time::Duration::from_millis(25));
        assert!(elapsed < std::time::Duration::from_millis(200));
    }
}
