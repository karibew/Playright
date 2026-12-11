//! Nothing PlayRight starts outlives its owner, even an owner killed with SIGKILL (#92).
//!
//! An owner (`playright test`, the daemon) starts one reaper: a hidden `playright __reaper`
//! process in its own session that ignores job-control signals. The owner holds the write end
//! of the reaper's stdin and registers on it what it starts and unregisters what it has
//! cleaned up itself. However the owner dies, the kernel closes that pipe: the reaper reads
//! EOF, kills what is still registered, and exits. On a normal exit the owner has already
//! unregistered everything, so the reaper has nothing to do.
//!
//! The same mechanism on Linux and macOS: no `PR_SET_PDEATHSIG` (Linux only, tied to the
//! spawning thread, and it reaches the direct child only).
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

use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The hidden subcommand. `main` dispatches it before parsing the command line.
pub const SUBCOMMAND: &str = "__reaper";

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

static REAPER: OnceLock<Option<Mutex<ChildStdin>>> = OnceLock::new();

/// Starts this process's reaper, once. Without one (the executable cannot be found or
/// started) everything still works, only a SIGKILL of this process leaks what it started.
pub fn start() {
    REAPER.get_or_init(|| match spawn() {
        Ok(stdin) => Some(Mutex::new(stdin)),
        Err(err) => {
            eprintln!("[playright] warning: could not start the process reaper ({err}); processes this command starts may outlive it if it is killed");
            None
        }
    });
}

fn spawn() -> std::io::Result<ChildStdin> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg(SUBCOMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own session: a Ctrl+C, a closed terminal or a kill of the owner's process group
    // does not reach it. Only the closed pipe ends it.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // The owner's end of the pipe is close-on-exec (std creates pipes that way), so no other
    // child inherits it and keeps the reaper waiting after the owner died.
    // Not waited for (dropping a std `Child` neither kills nor waits): it outlives this
    // process by design, and init reaps it.
    Ok(child.stdin.take().expect("piped stdin"))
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

/// The reaper process: reads registrations until EOF, then kills what is left.
pub fn serve() -> ! {
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let mut processes = BTreeSet::new();
    let mut groups = BTreeSet::new();
    let mut teardowns = BTreeSet::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let mut parts = line.split_whitespace();
        let (Some(op), Some(id)) = (parts.next(), parts.next().and_then(|s| s.parse::<i32>().ok())) else {
            continue;
        };
        // Never 0, 1 or a negative id: kill(0) and kill(-1) mean "my group" and "everyone".
        if id <= 1 {
            continue;
        }
        let (add, kind) = if let Some(kind) = op.strip_prefix('+') {
            (true, kind)
        } else if let Some(kind) = op.strip_prefix('-') {
            (false, kind)
        } else {
            continue;
        };
        let set = match kind {
            "p" => &mut processes,
            "g" => &mut groups,
            "t" => &mut teardowns,
            _ => continue,
        };
        if add {
            set.insert(id);
        } else {
            set.remove(&id);
        }
    }
    reap(&processes, &groups, &teardowns);
    std::process::exit(0);
}

fn reap(processes: &BTreeSet<i32>, groups: &BTreeSet<i32>, teardowns: &BTreeSet<i32>) {
    for &pid in processes {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    let deadline = Instant::now() + TEARDOWN_WAIT;
    for &pgid in teardowns {
        // The leader's pid is the group id; it is not our child, so no zombie to mistake
        // for a live process: init reaps it.
        while unsafe { libc::kill(pgid, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    for &pgid in groups {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_round_trip_through_the_protocol() {
        assert_eq!(Target::Process(42).line('+'), "+p 42\n");
        assert_eq!(Target::Group(7).line('-'), "-g 7\n");
        assert_eq!(Target::TeardownGroup(9).line('+'), "+t 9\n");
    }
}
