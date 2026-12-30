//! Nothing PlayRight starts outlives its owner, even an owner killed with SIGKILL (#92).
//!
//! An owner (`playright test`, a daemon the CLI started) starts one reaper: a hidden
//! `playright __reaper` process in its own session, outside the owner's process tree, that
//! ignores job-control signals. The owner holds the write end of the reaper's stdin. It
//! registers there what it starts and unregisters what it has cleaned up itself. However the
//! owner dies, the kernel closes that pipe: the reaper reads EOF, kills what is still
//! registered, and exits. When an owner exits normally it has already unregistered
//! everything, so the reaper has nothing to do.
//!
//! The same mechanism on Linux and macOS. `PR_SET_PDEATHSIG` is Linux only, is tied to the
//! spawning thread, and reaches the direct child only.
//!
//! Protocol, one line per change: `+<kind> <id>` registers, `-<kind> <id>` unregisters.
//! - `p <pid>`: a process, killed with SIGKILL;
//! - `g <pgid>`: a process group, killed with SIGKILL;
//! - `t <pgid>`: the group of a `globalSetup` process. Its leader runs the teardown when its
//!   stdin closes, which happens when the owner dies: the reaper waits for the leader to exit
//!   (at most [`TEARDOWN_WAIT`]), then kills the group.
//!
//! On EOF the reaper kills processes first (test workers), then waits for teardowns, then
//! kills groups (web servers): the order of a normal run.
//!
//! Limits: a reaper killed while its owner is alive (`pkill -9 playright`) is not replaced,
//! so its owner is no longer covered.

use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The hidden subcommand. `main` dispatches it before anything else.
pub const SUBCOMMAND: &str = "__reaper";
/// Second argument of the process that actually serves: the first one only starts it.
const SERVE: &str = "serve";

/// How long the launcher may take to start the server.
const LAUNCH_WAIT: Duration = Duration::from_secs(5);

/// How long a teardown may run after its owner died: the runner gives a normal one as long.
const TEARDOWN_WAIT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Process(i32),
    Group(i32),
    TeardownGroup(i32),
}

impl Target {
    fn line(self, op: char) -> String {
        match self {
            Target::Process(id) => format!("{op}p {id}\n"),
            Target::Group(id) => format!("{op}g {id}\n"),
            Target::TeardownGroup(id) => format!("{op}t {id}\n"),
        }
    }
}

static REAPER_PID: OnceLock<u32> = OnceLock::new();

/// The detached server reports its PID through the short-lived launcher.
pub fn pid() -> Option<u32> {
    REAPER_PID.get().copied().filter(|&pid| running(pid as i32))
}

static REAPER: OnceLock<Option<Mutex<ChildStdin>>> = OnceLock::new();

/// Starts this process's reaper, once. Call it before this process starts any other child:
/// on macOS a pipe becomes close-on-exec only after it is created. Without a reaper (the
/// executable cannot be started) everything still works, only a SIGKILL of this process
/// leaks what it started.
pub fn start() {
    REAPER.get_or_init(|| match spawn() {
        Ok(stdin) => Some(Mutex::new(stdin)),
        Err(err) => {
            eprintln!("[playright] warning: could not start the process reaper ({err}); processes this command starts may outlive it if it is killed");
            None
        }
    });
}

/// Starts `playright __reaper`, which starts `playright __reaper serve` and exits at once:
/// the server is then no longer the owner's descendant (init, or the nearest subreaper,
/// adopts it), so a tool that kills the owner's process tree by parent pid does not reach it.
fn spawn() -> std::io::Result<ChildStdin> {
    let mut cmd = Command::new(std::env::current_exe()?);
    strip_secret_env(&mut cmd);
    cmd.arg(SUBCOMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    close_inherited_fds_on_exec(&mut cmd);
    let mut child = cmd.spawn()?;
    // The owner's end is close-on-exec (std creates pipes that way), so no other child
    // inherits it and keeps the reaper waiting after the owner died.
    let stdin = child.stdin.take().expect("piped stdin");
    // The launcher exits as soon as it has started the server. Bounded: an executable that is
    // not this build (replaced since this process started) must not hang the owner.
    let deadline = Instant::now() + LAUNCH_WAIT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other(format!("`{SUBCOMMAND}` did not start within {}s", LAUNCH_WAIT.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if !status.success() {
        return Err(std::io::Error::other(format!("`{SUBCOMMAND}` exited with {status}")));
    }
    // The launcher has exited and the detached process uses null stdout.
    // Never let missing monitoring data disable the reaper.
    if let Some(mut out) = child.stdout.take() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        let mut bytes = [0; 4];
        // A mismatched launcher may have let another child inherit stdout.
        // The PID fits in one atomic pipe write. Never wait for more bytes.
        let mut fd = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut fd, 1, 0) } > 0 && out.read(&mut bytes).ok() == Some(bytes.len()) {
            let pid = u32::from_be_bytes(bytes);
            if (2..=i32::MAX as u32).contains(&pid) {
                let _ = REAPER_PID.set(pid);
            }
        }
    }
    Ok(stdin)
}

/// Removes PlayRight daemon/CDP secret environment variables from helper subprocesses.
fn strip_secret_env(cmd: &mut Command) {
    for var in [
        "PLAYRIGHT_DAEMON_TOKEN",
        "PLAYRIGHT_DAEMON_TOKEN_FILE",
        "PLAYRIGHT_REMOTE_TOKEN",
        "PLAYRIGHT_REMOTE_TOKEN_FILE",
        "PLAYRIGHT_CDP_HEADERS_JSON",
        "PLAYRIGHT_CDP_ENDPOINT",
    ] {
        cmd.env_remove(var);
    }
}

/// Fds the owner got from its own parent without close-on-exec (a jobserver, extra pipes)
/// must not be held by the reaper after the owner is gone. Swept up to fd 4096, as in the
/// other spawns.
fn close_inherited_fds_on_exec(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    let max_fd = unsafe {
        let mut rlim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) == 0 && rlim.rlim_cur > 0 {
            rlim.rlim_cur.clamp(256, 4096) as libc::c_int
        } else {
            1024
        }
    };
    unsafe {
        cmd.pre_exec(move || {
            for fd in 3..max_fd {
                let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
}

fn send(line: &str) {
    if let Some(Some(stdin)) = REAPER.get() {
        if let Ok(mut stdin) = stdin.lock() {
            let _ = stdin.write_all(line.as_bytes());
            let _ = stdin.flush();
        }
    }
}

/// Kill `target` if this process dies before calling [`untrack`].
pub fn track(target: Target) {
    send(&target.line('+'));
}

/// This process has cleaned `target` up itself.
pub fn untrack(target: Target) {
    send(&target.line('-'));
}

/// `playright __reaper [serve]`. Runs before the async runtime exists: a reaper is one
/// thread.
pub fn main(args: &[std::ffi::OsString]) -> ! {
    if args.first().is_some_and(|a| a == SERVE) {
        serve();
    }
    // Only an owner's pipe, never a terminal: a server would read the user's keystrokes from
    // another session, ignoring Ctrl+C.
    if unsafe { libc::isatty(0) } == 1 {
        eprintln!("`playright {SUBCOMMAND}` is internal: PlayRight starts it with a pipe on stdin");
        std::process::exit(2);
    }
    // The launcher: start the server in its own session, with this stdin, and exit.
    use std::os::unix::process::CommandExt;
    let Ok(exe) = std::env::current_exe() else { std::process::exit(1) };
    let mut cmd = Command::new(exe);
    strip_secret_env(&mut cmd);
    cmd.args([SUBCOMMAND, SERVE])
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    close_inherited_fds_on_exec(&mut cmd);
    unsafe {
        cmd.pre_exec(|| {
            // Its own session: a Ctrl+C, a closed terminal or a kill of the owner's process
            // group does not reach it.
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let Ok(server) = cmd.spawn() else { std::process::exit(1) };
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&server.id().to_be_bytes());
        let _ = out.flush();
    }
    std::process::exit(0);
}

fn serve() -> ! {
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let mut registry = Registry::default();
    let mut stdin = std::io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match stdin.read_until(b'\n', &mut line) {
            // EOF: the owner is gone.
            Ok(0) => break,
            Ok(_) => registry.apply(&line),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            // A broken stdin is the owner's end going away too.
            Err(_) => break,
        }
    }
    registry.reap();
    std::process::exit(0);
}

#[derive(Default, Debug, PartialEq)]
struct Registry {
    processes: BTreeSet<i32>,
    groups: BTreeSet<i32>,
    teardowns: BTreeSet<i32>,
}

impl Registry {
    /// Applies one protocol line; anything malformed is ignored, never acted on.
    fn apply(&mut self, line: &[u8]) {
        let Ok(line) = std::str::from_utf8(line) else { return };
        let mut parts = line.split_whitespace();
        let (Some(op), Some(id), None) = (parts.next(), parts.next(), parts.next()) else {
            return;
        };
        let Ok(id) = id.parse::<i32>() else { return };
        // Never 0, 1 or a negative id: kill(0) and kill(-1) mean "my group" and "everyone".
        if id <= 1 {
            return;
        }
        let (add, kind) = if let Some(kind) = op.strip_prefix('+') {
            (true, kind)
        } else if let Some(kind) = op.strip_prefix('-') {
            (false, kind)
        } else {
            return;
        };
        let set = match kind {
            "p" => &mut self.processes,
            "g" => &mut self.groups,
            "t" => &mut self.teardowns,
            _ => return,
        };
        if add {
            set.insert(id);
        } else {
            set.remove(&id);
        }
    }

    fn reap(&self) {
        for &pid in &self.processes {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        let deadline = Instant::now() + TEARDOWN_WAIT;
        for &pgid in &self.teardowns {
            // The leader's pid is the group id. It is not our child: whoever adopted it reaps
            // it, and until then it is a zombie, which has exited.
            while running(pgid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        for &pgid in &self.groups {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

/// True while `pid` exists and is not a zombie.
pub fn running(pid: i32) -> bool {
    if pid <= 0 || unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    !is_zombie(pid)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    // `/proc/<pid>/stat`: "pid (comm) S ...", where comm may hold spaces and parentheses.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.trim_start().starts_with('Z')))
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: i32) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // A stale ESRCH from an earlier kill() must not be read as this call's answer.
    unsafe {
        *libc::__error() = 0;
    }
    let n = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut libc::c_void, size)
    };
    if n <= 0 {
        // A zombie still answers kill(pid, 0) but has no BSD info left: ESRCH (checked on
        // macOS 15). Any other failure counts as running.
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    // SZOMB (sys/proc.h), in case a zombie does report its status.
    const SZOMB: u32 = 5;
    n == size && info.pbi_status == SZOMB
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_zombie(_pid: i32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_round_trip_through_the_protocol() {
        let mut r = Registry::default();
        for t in [Target::Process(42), Target::Group(7), Target::TeardownGroup(9)] {
            r.apply(t.line('+').as_bytes());
        }
        assert_eq!(r.processes, BTreeSet::from([42]));
        assert_eq!(r.groups, BTreeSet::from([7]));
        assert_eq!(r.teardowns, BTreeSet::from([9]));
        for t in [Target::Process(42), Target::Group(7), Target::TeardownGroup(9)] {
            r.apply(t.line('-').as_bytes());
        }
        assert_eq!(r, Registry::default());
    }

    #[test]
    fn malformed_or_dangerous_lines_are_ignored() {
        let mut r = Registry::default();
        for line in [
            &b"+p 0\n"[..],
            b"+g 1\n",
            b"+g -5\n",
            b"+p 99999999999\n",
            b"+x 12\n",
            b"*p 12\n",
            b"+p 12 13\n",
            b"+p\n",
            b"\xff\xfe\n",
            b"\n",
        ] {
            r.apply(line);
        }
        assert_eq!(r, Registry::default());
    }

    #[test]
    fn a_child_that_exited_is_not_running() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        // Exited but not yet reaped: a zombie, which must count as exited.
        let deadline = Instant::now() + Duration::from_secs(10);
        while running(pid) {
            assert!(Instant::now() < deadline, "a zombie still counts as running");
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait().unwrap();
        assert!(!running(pid));
        assert!(running(std::process::id() as i32));
    }
}
