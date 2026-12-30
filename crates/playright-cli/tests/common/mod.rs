#![allow(dead_code)]

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, Output, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::Once;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
pub const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
pub const PROJECTS: &[&str] = &["chromium"];

static ACTIVE_ENGINES: OnceLock<&'static [&'static str]> = OnceLock::new();

pub fn engines() -> &'static [&'static str] {
    ACTIVE_ENGINES.get_or_init(|| {
        let raw = std::env::var("PLAYRIGHT_TEST_PROJECTS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("PLAYRIGHT_TEST_ENGINES")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let Some(raw) = raw else {
            return PROJECTS;
        };
        let tokens: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let wants_chromium = tokens.iter().any(|t| t == "chromium");
        let wants_webkit = tokens.iter().any(|t| t == "webkit");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            match (wants_chromium, wants_webkit) {
                (true, true) => &["chromium", "webkit"],
                (true, false) => &["chromium"],
                (false, true) => &["webkit"],
                (false, false) => PROJECTS,
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (wants_chromium, wants_webkit);
            PROJECTS
        }
    })
}

pub fn spec_workers() -> usize {
    let default_workers: usize = if cfg!(target_os = "macos") { 2 } else { 4 };
    std::env::var("PLAYRIGHT_TEST_SPEC_WORKERS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 8))
        .unwrap_or(default_workers)
}

struct RwGateState {
    readers: usize,
    writer: bool,
    writer_thread: Option<ThreadId>,
    writers_waiting: usize,
}

struct RwGate {
    state: Mutex<RwGateState>,
    cvar: Condvar,
}

impl RwGate {
    const fn new() -> Self {
        Self {
            state: Mutex::new(RwGateState {
                readers: 0,
                writer: false,
                writer_thread: None,
                writers_waiting: 0,
            }),
            cvar: Condvar::new(),
        }
    }
}

struct MutexGate {
    locked: Mutex<bool>,
    cvar: Condvar,
}

impl MutexGate {
    const fn new() -> Self {
        Self {
            locked: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }
}

static TEST_CONCURRENCY_GATE: RwGate = RwGate::new();
static HEADED_TEST_GATE: MutexGate = MutexGate::new();

thread_local! {
    static THREAD_READER_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Shared-mode concurrency guard. Acquired automatically by `RunnerEnv` so normal parallel
/// tests run concurrently while yielding cleanly to `exclusive_test_guard()`. Re-entrant on
/// the owning thread so nested guards never deadlock when a writer starts waiting.
pub struct SharedTestGuard {
    active: bool,
}

impl Drop for SharedTestGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let release = THREAD_READER_DEPTH.with(|depth| {
            let prev = depth.get();
            debug_assert!(prev > 0, "SharedTestGuard reader depth underflow");
            let next = prev.saturating_sub(1);
            depth.set(next);
            next == 0
        });
        if !release {
            return;
        }
        let mut st = TEST_CONCURRENCY_GATE
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.readers = st.readers.saturating_sub(1);
        if st.readers == 0 {
            TEST_CONCURRENCY_GATE.cvar.notify_all();
        }
    }
}

/// Exclusive-mode concurrency guard for soak or tight wall-clock timing tests so they never
/// starve or flake under `--test-threads > 1`. Re-entrant on the owning thread.
pub struct ExclusiveTestGuard {
    active: bool,
}

impl Drop for ExclusiveTestGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut st = TEST_CONCURRENCY_GATE
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.writer = false;
        st.writer_thread = None;
        TEST_CONCURRENCY_GATE.cvar.notify_all();
    }
}

/// Serializes headed/Xvfb tests (e.g. `--debug`, `p4_2`, `p4_4`) across test threads.
pub struct HeadedTestGuard {
    active: bool,
}

impl Drop for HeadedTestGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut locked = HEADED_TEST_GATE
            .locked
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *locked = false;
        HEADED_TEST_GATE.cvar.notify_one();
    }
}

pub fn shared_test_guard() -> SharedTestGuard {
    let already_reader = THREAD_READER_DEPTH.with(|depth| {
        let cur = depth.get();
        if cur > 0 {
            depth.set(cur + 1);
            true
        } else {
            false
        }
    });
    if already_reader {
        return SharedTestGuard { active: true };
    }

    let tid = std::thread::current().id();
    let mut st = TEST_CONCURRENCY_GATE
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if st.writer && st.writer_thread == Some(tid) {
        return SharedTestGuard { active: false };
    }
    while st.writer || st.writers_waiting > 0 {
        st = TEST_CONCURRENCY_GATE
            .cvar
            .wait(st)
            .unwrap_or_else(|e| e.into_inner());
    }
    st.readers += 1;
    drop(st);
    THREAD_READER_DEPTH.with(|depth| depth.set(1));
    SharedTestGuard { active: true }
}

pub fn exclusive_test_guard() -> ExclusiveTestGuard {
    let reader_depth = THREAD_READER_DEPTH.with(Cell::get);
    assert_eq!(
        reader_depth, 0,
        "exclusive_test_guard() cannot be acquired while holding shared_test_guard() on the same thread"
    );
    let tid = std::thread::current().id();
    let mut st = TEST_CONCURRENCY_GATE
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if st.writer && st.writer_thread == Some(tid) {
        return ExclusiveTestGuard { active: false };
    }
    st.writers_waiting += 1;
    while st.writer || st.readers > 0 {
        st = TEST_CONCURRENCY_GATE
            .cvar
            .wait(st)
            .unwrap_or_else(|e| e.into_inner());
    }
    st.writers_waiting -= 1;
    st.writer = true;
    st.writer_thread = Some(tid);
    ExclusiveTestGuard { active: true }
}

pub fn headed_test_guard() -> HeadedTestGuard {
    let mut locked = HEADED_TEST_GATE
        .locked
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    while *locked {
        locked = HEADED_TEST_GATE
            .cvar
            .wait(locked)
            .unwrap_or_else(|e| e.into_inner());
    }
    *locked = true;
    HeadedTestGuard { active: true }
}

pub fn playright_bin() -> &'static str {
    env!("CARGO_BIN_EXE_playright")
}

pub fn test_pkg_dir() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test")
}

pub fn unique_temp_dir(prefix: &str, name: &str) -> PathBuf {
    let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Keep `<dir>/rt/playrightd.sock` well under macOS's 104-byte `sockaddr_un.sun_path` limit
    // regardless of prefix/name/PID length.
    let short_prefix: String = prefix.chars().take(6).collect();
    let short_name: String = name.chars().take(6).collect();
    let dir = std::env::temp_dir().join(format!(
        "{short_prefix}-{short_name}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Kills and reaps a spawned child process on drop so no test leaks background daemons or servers.
pub struct ChildGuard(pub Child);

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self(child)
    }
}

impl Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Parsed HTTP/1.1 request head received by a local test server.
pub struct HttpRequest {
    pub method: String,
    pub raw_path: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub raw: String,
}

/// Reads an HTTP/1.1 request head (up to `\r\n\r\n`, plus any already-buffered body bytes).
pub fn read_http_request(socket: &mut TcpStream) -> Option<HttpRequest> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = socket.read(&mut buf).ok()?;
        if n == 0 {
            if data.is_empty() {
                return None;
            }
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if data.len() > 256 * 1024 {
            break;
        }
    }
    let raw = String::from_utf8_lossy(&data).to_string();
    let head = raw.split("\r\n\r\n").next().unwrap_or("");
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();
    let path = raw_path.split('?').next().unwrap_or("/").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(HttpRequest {
        method,
        raw_path,
        path,
        headers,
        raw,
    })
}

pub fn respond(socket: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    respond_extra(socket, status, content_type, "", body);
}

pub fn respond_extra(
    socket: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &str,
) {
    respond_bytes(socket, status, content_type, extra_headers, body.as_bytes());
}

pub fn respond_bytes(
    socket: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = socket.write_all(body);
    }
}

pub fn start_raw_server<F>(handler: F) -> String
where
    F: Fn(TcpStream) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(socket) = stream else { continue };
            let h = Arc::clone(&handler);
            std::thread::spawn(move || h(socket));
        }
    });
    format!("http://{addr}")
}

pub fn start_http_server<F>(handler: F) -> String
where
    F: Fn(&mut TcpStream, HttpRequest) + Send + Sync + 'static,
{
    start_raw_server(move |mut socket| {
        if let Some(req) = read_http_request(&mut socket) {
            handler(&mut socket, req);
        }
    })
}

pub fn start_http_server_on_host<F>(host: &str, handler: F) -> String
where
    F: Fn(&mut TcpStream, HttpRequest) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let h = Arc::clone(&handler);
            std::thread::spawn(move || {
                if let Some(req) = read_http_request(&mut socket) {
                    h(&mut socket, req);
                }
            });
        }
    });
    format!("http://{host}:{}", addr.port())
}

#[cfg(unix)]
static SHARED_RUNTIME_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
#[cfg(unix)]
static SHARED_ATEXIT_REGISTERED: Once = Once::new();
#[cfg(unix)]
static SHARED_DAEMON_POOL: OnceLock<SharedDaemonPool> = OnceLock::new();
#[cfg(unix)]
static NEXT_DAEMON_SLOT: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
thread_local! {
    static THREAD_DAEMON_SLOT: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Process-scoped pool of warm default-config `playrightd` slots reused across compatible
/// integration tests inside a single test binary.
///
/// Pool size is controlled by `PLAYRIGHT_TEST_DAEMON_SLOTS` (default `1`, clamped `1..=6`).
/// Each test worker thread sticks to a deterministic round-robin slot, initialized lazily on
/// first use, with its own `PLAYRIGHT_RUNTIME_DIR` and `playright-webkit` helper process.
/// All initialized slots are cleanly stopped and removed in a single `libc::atexit` handler.
#[cfg(unix)]
struct SharedDaemonSlot {
    runtime_dir: PathBuf,
    warmed_engines: Mutex<BTreeSet<&'static str>>,
}

#[cfg(unix)]
struct SharedDaemonPool {
    slots: Vec<OnceLock<SharedDaemonSlot>>,
}

#[cfg(unix)]
extern "C" fn stop_shared_daemons_atexit() {
    let _ = std::panic::catch_unwind(|| {
        let dirs: Vec<PathBuf> = SHARED_RUNTIME_DIRS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for runtime_dir in dirs {
            if runtime_dir.join("playrightd.sock").exists()
                || runtime_dir.join("playrightd.pid").exists()
            {
                let _ = StdCommand::new(playright_bin())
                    .args(["daemon", "stop"])
                    .env("PLAYRIGHT_RUNTIME_DIR", &runtime_dir)
                    .env_remove("PLAYRIGHT_SESSION")
                    .env_remove("AGENT_SESSION_ID")
                    .env_remove("CLAUDE_SESSION_ID")
                    .env_remove("CODEX_THREAD_ID")
                    .env_remove("PLAYRIGHT_HEADED")
                    .env_remove("PLAYRIGHT_REMOTE")
                    .env_remove("PLAYRIGHT_REMOTE_TOKEN_FILE")
                    .output();
            }
            if let Some(parent) = runtime_dir.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
    });
}

#[cfg(unix)]
impl SharedDaemonPool {
    fn pool() -> &'static Self {
        SHARED_DAEMON_POOL.get_or_init(|| {
            let count = std::env::var("PLAYRIGHT_TEST_DAEMON_SLOTS")
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .map(|n| n.clamp(1, 6))
                .unwrap_or(1);
            let mut slots = Vec::with_capacity(count);
            for _ in 0..count {
                slots.push(OnceLock::new());
            }
            Self { slots }
        })
    }

    fn slot_index(&self) -> usize {
        let count = self.slots.len();
        if count <= 1 {
            return 0;
        }
        THREAD_DAEMON_SLOT.with(|cell| {
            if let Some(idx) = cell.get() {
                idx % count
            } else {
                let idx = NEXT_DAEMON_SLOT.fetch_add(1, Ordering::Relaxed) % count;
                cell.set(Some(idx));
                idx
            }
        })
    }

    fn acquire_slot() -> &'static SharedDaemonSlot {
        let pool = Self::pool();
        let slot_idx = pool.slot_index();
        pool.slots[slot_idx].get_or_init(|| {
            let pid = std::process::id();
            let candidate_root = PathBuf::from("/tmp").join(format!("prsd-{pid}-{slot_idx}"));
            let candidate_sock = candidate_root.join("rt").join("playrightd.sock");
            // Keep `sun_path` <= 92 bytes (well under macOS's 104-byte sockaddr_un limit).
            let root = if candidate_sock.as_os_str().len() <= 92 {
                candidate_root
            } else {
                PathBuf::from("/tmp").join(format!("p{pid}-{slot_idx}"))
            };
            let _ = std::fs::remove_dir_all(&root);
            let runtime_dir = root.join("rt");
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(&runtime_dir).unwrap();
            }

            // Register cleanup BEFORE starting the daemon so process exit always stops
            // playrightd and removes the isolated runtime dir.
            SHARED_ATEXIT_REGISTERED.call_once(|| unsafe {
                libc::atexit(stop_shared_daemons_atexit);
            });
            SHARED_RUNTIME_DIRS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(runtime_dir.clone());

            let out = StdCommand::new(playright_bin())
                .args(["daemon", "start"])
                .current_dir(&root)
                .env("PLAYRIGHT_RUNTIME_DIR", &runtime_dir)
                .env("PLAYRIGHT_MAX_WORKERS", "4")
                .env("PLAYRIGHT_MAX_HOT_TABS", "12")
                .env("PLAYRIGHT_FREEZE_SECS", "600")
                .env("PLAYRIGHT_HIBERNATE_SECS", "600")
                .env("PLAYRIGHT_TEST_PKG_DIR", test_pkg_dir())
                .env_remove("PLAYRIGHT_SESSION")
                .env_remove("AGENT_SESSION_ID")
                .env_remove("CLAUDE_SESSION_ID")
                .env_remove("CODEX_THREAD_ID")
                .env_remove("PLAYRIGHT_HEADED")
                .env_remove("PLAYRIGHT_SWEEP_INTERVAL_MS")
                .env_remove("PLAYRIGHT_FREEZE_MS")
                .env_remove("PLAYRIGHT_HIBERNATE_MS")
                .env_remove("PLAYRIGHT_RETENTION_IDLE_MS")
                .env_remove("PLAYRIGHT_LAUNCH_OPTIONS_JSON")
                .env_remove("PLAYRIGHT_CHROME_CHANNEL")
                .env_remove("PLAYRIGHT_REMOTE")
                .env_remove("PLAYRIGHT_REMOTE_TOKEN_FILE")
                .output()
                .expect("failed to execute playright daemon start for SharedDaemonPool");
            assert!(
                out.status.success(),
                "SharedDaemonPool slot {slot_idx} failed to start playrightd: {}",
                RunnerEnv::text(&out)
            );

            SharedDaemonSlot {
                runtime_dir,
                warmed_engines: Mutex::new(BTreeSet::new()),
            }
        })
    }
}

/// Acquires a warm `SharedDaemonPool` slot's `PLAYRIGHT_RUNTIME_DIR` along with a shared
/// concurrency guard. Intended for custom test harnesses (`HardeningEnv`, `Phase4..6Env`).
#[cfg(unix)]
pub fn acquire_shared_daemon_runtime_dir() -> (PathBuf, SharedTestGuard) {
    let guard = shared_test_guard();
    let slot = SharedDaemonPool::acquire_slot();
    (slot.runtime_dir.clone(), guard)
}

/// Isolated PlayRight test environment: unique temp `PLAYRIGHT_RUNTIME_DIR` + `project_dir`,
/// clean environment scrubbing, and guaranteed `daemon stop` + directory cleanup on `Drop`.
///
/// Default-config `playright test` suites can opt into `with_shared_daemon*` constructors to
/// share a pooled process-scoped warm `playrightd` (cleaned up via `libc::atexit`) while still
/// keeping an isolated per-test `project_dir`.
pub struct RunnerEnv {
    pub runtime_dir: PathBuf,
    pub project_dir: PathBuf,
    shared_daemon: bool,
    #[cfg(unix)]
    shared_slot: Option<&'static SharedDaemonSlot>,
    _shared_guard: SharedTestGuard,
    extra_env: Vec<(String, String)>,
    remove_env: Vec<String>,
    max_hot_tabs: &'static str,
    freeze_secs: &'static str,
    hibernate_secs: &'static str,
    sweep_interval_ms: Option<&'static str>,
}

impl RunnerEnv {
    pub fn new(prefix: &str, name: &str) -> Self {
        let guard = shared_test_guard();
        let root = unique_temp_dir(prefix, name);
        let runtime_dir = root.join("rt");
        let project_dir = root.join("p");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self {
            runtime_dir,
            project_dir,
            shared_daemon: false,
            #[cfg(unix)]
            shared_slot: None,
            _shared_guard: guard,
            extra_env: Vec::new(),
            remove_env: Vec::new(),
            max_hot_tabs: "6",
            freeze_secs: "600",
            hibernate_secs: "600",
            sweep_interval_ms: None,
        }
    }

    #[cfg(unix)]
    pub fn with_shared_daemon(prefix: &str, name: &str) -> Self {
        let guard = shared_test_guard();
        let slot = SharedDaemonPool::acquire_slot();
        let project_dir = unique_temp_dir(prefix, name);
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self {
            runtime_dir: slot.runtime_dir.clone(),
            project_dir,
            shared_daemon: true,
            shared_slot: Some(slot),
            _shared_guard: guard,
            extra_env: Vec::new(),
            remove_env: Vec::new(),
            max_hot_tabs: "12",
            freeze_secs: "600",
            hibernate_secs: "600",
            sweep_interval_ms: None,
        }
    }

    #[cfg(not(unix))]
    pub fn with_shared_daemon(prefix: &str, name: &str) -> Self {
        Self::new(prefix, name)
    }

    fn write_engines_config(&self, base: Option<&str>) {
        let projects: String = engines()
            .iter()
            .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
            .collect();
        let use_line = match base {
            Some(b) => format!("  use: {{ baseURL: '{b}' }},\n"),
            None => String::new(),
        };
        let workers = spec_workers();
        self.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  fullyParallel: true,\n  workers: {workers},\n\
                 {use_line}  projects: [\n{projects}  ],\n}});\n"
            ),
        );
    }

    fn write_single_engine_config(&self, engine: &str, base: Option<&str>) {
        let use_fields = match base {
            Some(b) => format!("engine: '{engine}', baseURL: '{b}'"),
            None => format!("engine: '{engine}'"),
        };
        self.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{ testDir: './tests', workers: 1, use: {{ {use_fields} }} }});\n"
            ),
        );
    }

    fn write_single_engine_parallel_config(&self, engine: &str, base: Option<&str>) {
        let use_fields = match base {
            Some(b) => format!("engine: '{engine}', baseURL: '{b}'"),
            None => format!("engine: '{engine}'"),
        };
        let workers = spec_workers();
        self.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{ testDir: './tests', fullyParallel: true, workers: {workers}, use: {{ {use_fields} }} }});\n"
            ),
        );
    }

    pub fn with_engines(prefix: &str, name: &str, base: Option<&str>) -> Self {
        let env = Self::new(prefix, name);
        env.write_engines_config(base);
        env
    }

    pub fn with_shared_engines(prefix: &str, name: &str, base: Option<&str>) -> Self {
        let env = Self::with_shared_daemon(prefix, name);
        env.write_engines_config(base);
        env
    }

    pub fn with_single_engine(prefix: &str, name: &str, engine: &str, base: Option<&str>) -> Self {
        let env = Self::new(prefix, name);
        env.write_single_engine_config(engine, base);
        env
    }

    pub fn with_shared_single_engine(
        prefix: &str,
        name: &str,
        engine: &str,
        base: Option<&str>,
    ) -> Self {
        let env = Self::with_shared_daemon(prefix, name);
        env.write_single_engine_config(engine, base);
        env
    }

    pub fn with_shared_single_engine_parallel(
        prefix: &str,
        name: &str,
        engine: &str,
        base: Option<&str>,
    ) -> Self {
        let env = Self::with_shared_daemon(prefix, name);
        env.write_single_engine_parallel_config(engine, base);
        env
    }

    pub fn with_config(prefix: &str, name: &str, config_src: &str) -> Self {
        let env = Self::new(prefix, name);
        env.write("playright.config.ts", config_src);
        env
    }

    pub fn with_shared_config(prefix: &str, name: &str, config_src: &str) -> Self {
        let env = Self::with_shared_daemon(prefix, name);
        env.write("playright.config.ts", config_src);
        env
    }

    pub fn with_env(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.extra_env.push((key.into(), val.into()));
        self
    }

    pub fn without_env(mut self, key: impl Into<String>) -> Self {
        self.remove_env.push(key.into());
        self
    }

    pub fn with_max_hot_tabs(mut self, n: &'static str) -> Self {
        assert!(
            !self.shared_daemon,
            "cannot override max_hot_tabs on a SharedDaemon RunnerEnv"
        );
        self.max_hot_tabs = n;
        self
    }

    pub fn with_idle(mut self, freeze_secs: &'static str, hibernate_secs: &'static str) -> Self {
        assert!(
            !self.shared_daemon,
            "cannot override idle timeouts on a SharedDaemon RunnerEnv"
        );
        self.freeze_secs = freeze_secs;
        self.hibernate_secs = hibernate_secs;
        self
    }

    pub fn with_idle_ms(mut self, freeze_ms: &'static str, hibernate_ms: &'static str) -> Self {
        assert!(
            !self.shared_daemon,
            "cannot override ms idle timeouts on a SharedDaemon RunnerEnv"
        );
        self.extra_env
            .push(("PLAYRIGHT_FREEZE_MS".to_string(), freeze_ms.to_string()));
        self.extra_env.push((
            "PLAYRIGHT_HIBERNATE_MS".to_string(),
            hibernate_ms.to_string(),
        ));
        self
    }

    pub fn with_fast_sweep(mut self) -> Self {
        assert!(
            !self.shared_daemon,
            "cannot override sweep interval on a SharedDaemon RunnerEnv"
        );
        self.sweep_interval_ms = Some("50");
        self
    }

    pub fn with_sweep_ms(mut self, ms: &'static str) -> Self {
        assert!(
            !self.shared_daemon,
            "cannot override sweep interval on a SharedDaemon RunnerEnv"
        );
        self.sweep_interval_ms = Some(ms);
        self
    }

    pub fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    pub fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    pub fn command_in(&self, dir: &Path, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(playright_bin());
        cmd.args(args)
            .current_dir(dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", self.max_hot_tabs)
            .env("PLAYRIGHT_FREEZE_SECS", self.freeze_secs)
            .env("PLAYRIGHT_HIBERNATE_SECS", self.hibernate_secs)
            .env("PLAYRIGHT_TEST_PKG_DIR", test_pkg_dir())
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED");
        if let Some(ms) = self.sweep_interval_ms {
            cmd.env("PLAYRIGHT_SWEEP_INTERVAL_MS", ms);
        }
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        for k in &self.remove_env {
            cmd.env_remove(k);
        }
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    pub fn command(&self, args: &[&str]) -> StdCommand {
        self.command_in(&self.project_dir, args)
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
    }

    pub fn run_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command_in(dir, args)
            .output()
            .expect("failed to execute playright")
    }

    pub fn run_with_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut cmd = self.command(args);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute playright")
    }

    pub fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    pub fn parse_json_report(args: &[&str], out: &Output) -> Value {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
            return v;
        }
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!(
                "no JSON report for {args:?} (exit {:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status.code()
            )
        });
        serde_json::from_str(&stdout[start..]).unwrap_or_else(|e| {
            panic!(
                "bad JSON report for {args:?}: {e} (exit {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status.code()
            )
        })
    }

    pub fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        Self::parse_json_report(args, &out)
    }

    pub fn test_reporter_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test", "--reporter=playright-json"];
        full.extend_from_slice(args);
        let out = self.run(&full);
        Self::parse_json_report(args, &out)
    }

    pub fn test_json_with_text(&self, args: &[&str]) -> (Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let text = Self::text(&out);
        let report = Self::parse_json_report(args, &out);
        (report, text)
    }

    pub fn test_json_status(&self, args: &[&str]) -> (bool, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let text = Self::text(&out);
        let report = Self::parse_json_report(args, &out);
        (out.status.success(), report, text)
    }

    pub fn test_json_code(&self, args: &[&str]) -> (Option<i32>, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let text = Self::text(&out);
        let report = Self::parse_json_report(args, &out);
        (out.status.code(), report, text)
    }

    pub fn test_json_env(&self, args: &[&str], extra: &[(&str, &str)]) -> (bool, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run_with_env(&full, extra);
        let text = Self::text(&out);
        let report = Self::parse_json_report(args, &out);
        (out.status.success(), report, text)
    }

    pub fn test_json_bounded(&self, args: &[&str], secs: u64) -> (Option<i32>, Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let mut cmd = self.command(&full);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = cmd.spawn().expect("failed to execute playright");
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        let out = match rx.recv_timeout(Duration::from_secs(secs)) {
            Ok(out) => out.expect("playright output"),
            Err(_) => {
                let _ = StdCommand::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
                panic!("`playright test {args:?}` did not end within {secs}s");
            }
        };
        let text = Self::text(&out);
        let report = Self::parse_json_report(args, &out);
        (out.status.code(), report, text)
    }

    pub fn warm_engine(&self) {
        #[cfg(unix)]
        if let Some(slot) = self.shared_slot {
            let warm_key = std::fs::read_to_string(self.project_dir.join("playright.config.ts"))
                .ok()
                .map(|cfg| {
                    let has_wk = cfg.contains("webkit");
                    let has_cr = cfg.contains("chromium") || !has_wk;
                    match (has_cr, has_wk) {
                        (true, true) => "chromium+webkit",
                        (false, true) => "webkit",
                        _ => "chromium",
                    }
                })
                .unwrap_or("chromium");
            let mut warmed = slot.warmed_engines.lock().unwrap_or_else(|e| e.into_inner());
            if !self.runtime_dir.join("playrightd.sock").exists() {
                warmed.clear();
            } else if warmed.contains(warm_key) || warmed.contains("chromium+webkit") {
                return;
            }
            self.write(
                "warm/warm.spec.ts",
                "import { test } from '@crewkit/playright';\ntest('warm', async ({ page }) => { await page.goto('about:blank'); });\n",
            );
            let out = self.run(&["test", "warm/warm.spec.ts"]);
            assert!(
                out.status.success(),
                "warm-up run failed: {}",
                Self::text(&out)
            );
            warmed.insert(warm_key);
            return;
        }
        self.write(
            "warm/warm.spec.ts",
            "import { test } from '@crewkit/playright';\ntest('warm', async ({ page }) => { await page.goto('about:blank'); });\n",
        );
        let out = self.run(&["test", "warm/warm.spec.ts"]);
        assert!(
            out.status.success(),
            "warm-up run failed: {}",
            Self::text(&out)
        );
    }

    pub fn cli_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "non-JSON output for {args:?}: {e}\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    pub fn cli_json_ok(&self, args: &[&str]) -> Value {
        let v = self.cli_json(args);
        assert_eq!(v["status"], "ok", "playright {args:?} failed: {v:#}");
        v
    }

    pub fn json(&self, args: &[&str]) -> Value {
        self.cli_json(args)
    }

    pub fn json_ok(&self, args: &[&str]) -> Value {
        self.cli_json_ok(args)
    }

    pub fn human(&self, args: &[&str]) -> (bool, String) {
        let out = self.run(args);
        (out.status.success(), Self::text(&out))
    }

    pub fn eval(&self, session: &str, expr: &str) -> Value {
        self.cli_json_ok(&["--session", session, "eval", expr])["data"]["payload"].clone()
    }

    pub fn session_state(&self, session: &str) -> String {
        let v = self.cli_json_ok(&["sessions", "list"]);
        v["data"]["payload"]
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|s| s["session_id"] == session)
                    .and_then(|s| s["state"].as_str().map(ToString::to_string))
            })
            .unwrap_or_default()
    }

    pub fn wait_for_state(&self, session: &str, wanted: &str, within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            let state = self.session_state(session);
            if state == wanted {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "session '{session}' never reached {wanted} (last state: {state})"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        if self.shared_daemon {
            let _ = std::fs::remove_dir_all(&self.project_dir);
        } else {
            if self.runtime_dir.join("playrightd.sock").exists()
                || self.runtime_dir.join("playrightd.pid").exists()
            {
                let _ = self.run(&["daemon", "stop"]);
            }
            if let Some(parent) = self.runtime_dir.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
        }
    }
}

pub fn find_test<'a>(report: &'a Value, title: &str) -> &'a Value {
    report["tests"]
        .as_array()
        .expect("tests array")
        .iter()
        .find(|t| t["title"] == title)
        .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"))
}

pub fn assert_test_passed(report: &Value, title: &str) {
    let r = find_test(report, title);
    assert_eq!(r["status"], "passed", "{title}: {r:#}");
}

pub fn assert_passed_on_engines(report: &Value, titles: &[&str], target_engines: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in target_engines {
            match tests.iter().find(|t| {
                t["title"] == *title
                    && (t["projectName"] == engine || t["engine"] == engine)
            }) {
                None => failures.push(format!("{title} on {engine}: no result")),
                Some(r) if r["status"] != "passed" => failures.push(format!(
                    "{title} on {engine}: {} ({})",
                    r["status"],
                    r["errorMessage"]
                        .as_str()
                        .unwrap_or("")
                        .lines()
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(" | ")
                )),
                Some(_) => {}
            }
        }
    }
    assert!(
        failures.is_empty(),
        "test failures:\n{}\nreport:\n{report:#}",
        failures.join("\n")
    );
}

pub fn assert_passed_on_all_engines(report: &Value, titles: &[&str]) {
    assert_passed_on_engines(report, titles, engines());
}

pub fn assert_passed_on_engines_exact(report: &Value, titles: &[&str], target_engines: &[&str]) {
    assert_passed_on_engines(report, titles, target_engines);
    let tests = report["tests"].as_array().expect("tests array");
    assert_eq!(
        tests.len(),
        titles.len() * target_engines.len(),
        "unexpected test count in {report:#}"
    );
}

pub fn assert_passed_on_all_engines_exact(report: &Value, titles: &[&str]) {
    assert_passed_on_engines_exact(report, titles, engines());
}

pub fn assert_all_passed_min(report: &Value, expected_min: usize) {
    let passed = report["stats"]["passed"].as_u64().unwrap_or(0) as usize;
    let failed = report["stats"]["failed"].as_u64().unwrap_or(0);
    assert_eq!(failed, 0, "expected 0 failures, report:\n{report:#}");
    assert!(
        passed >= expected_min,
        "expected >= {expected_min} passed, got {passed}, report:\n{report:#}"
    );
}

pub fn assert_all_passed_single(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        let r = tests
            .iter()
            .find(|t| t["title"] == *title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(
        tests.len(),
        titles.len(),
        "unexpected test count in {report:#}"
    );
}
