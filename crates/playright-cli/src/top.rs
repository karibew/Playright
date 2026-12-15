mod process;

use std::collections::{BTreeMap, HashMap};
use std::io::{IsTerminal, Write};
use std::time::Duration;

use anyhow::Context;
use playright_daemon::{
    config::RuntimePaths,
    top::{self, Phase, Snapshot},
};
use process::Sample;
use serde::Serialize;

#[derive(Default, Serialize)]
struct Usage {
    cpu_percent: f64,
    rss_bytes: u64,
    processes: usize,
}
impl Usage {
    fn add(&mut self, p: &Sample) {
        self.cpu_percent += p.cpu_percent;
        self.rss_bytes += p.rss_bytes;
        self.processes += 1;
    }
    fn display(&self) -> String {
        format!(
            "{:>7.1}% {:>8.1} MiB",
            self.cpu_percent,
            self.rss_bytes as f64 / 1048576.
        )
    }
}

#[derive(Clone, Serialize)]
struct Row {
    pid: u32,
    kind: &'static str,
    run_pid: Option<u32>,
    state: String,
    age_secs: u64,
    cpu_percent: f64,
    rss_bytes: u64,
}

#[derive(Serialize)]
struct Report {
    #[serde(flatten)]
    snapshot: Snapshot,
    sampled_at_unix_ms: u64,
    total: Usage,
    by_kind: BTreeMap<&'static str, Usage>,
    run_usage: BTreeMap<u32, Usage>,
    session_workers: BTreeMap<String, Option<Row>>,
    processes: Vec<Row>,
}

fn report(snapshot: Snapshot, samples: Vec<Sample>) -> Report {
    let mut roots = HashMap::from([(snapshot.daemon_pid, ("daemon", None))]);
    for pid in [
        snapshot.chromium_pid,
        snapshot.webkit_pid,
        snapshot.ios_safari_pid,
    ]
    .into_iter()
    .flatten()
    {
        roots.insert(pid, ("browser", None));
    }
    for s in &snapshot.servers {
        roots.insert(s.pid, ("web-server", None));
    }
    if let Some(pid) = snapshot.daemon_reaper_pid {
        roots.insert(pid, ("reaper", None));
    }
    for (&pid, run) in &snapshot.runs {
        roots.insert(pid, ("runner", Some(pid)));
        if let Some(reaper) = run.reaper_pid {
            roots.insert(reaper, ("reaper", Some(pid)));
        }
    }
    let parents: HashMap<_, _> = samples.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut processes = Vec::new();
    let mut total = Usage::default();
    let mut by_kind = BTreeMap::new();
    let mut run_usage = BTreeMap::new();
    for p in samples {
        if p.state.starts_with('Z') {
            continue;
        }
        // Nearest registered ancestor wins. A server under the daemon or a
        // browser under a runner is never charged twice.
        let mut pid = p.pid;
        for _ in 0..=parents.len() {
            if let Some(&(root, run_pid)) = roots.get(&pid) {
                let kind = match root {
                    "runner" if p.pid != pid => {
                        if p.ppid == pid && snapshot.runs[&pid].worker_pids.contains(&p.pid) {
                            "worker"
                        } else {
                            "runner-helper"
                        }
                    }
                    "browser"
                        if p.pid != pid
                            && (p.renderer || snapshot.renderer_pids.contains(&p.pid)) =>
                    {
                        "renderer"
                    }
                    "browser" if p.pid != pid => "browser-helper",
                    "daemon" if p.pid != pid => "daemon-helper",
                    _ => root,
                };
                total.add(&p);
                by_kind.entry(kind).or_insert_with(Usage::default).add(&p);
                if let Some(owner) = run_pid {
                    run_usage
                        .entry(owner)
                        .or_insert_with(Usage::default)
                        .add(&p);
                }
                processes.push(Row {
                    pid: p.pid,
                    kind,
                    run_pid,
                    state: p.state,
                    age_secs: p.age_secs,
                    cpu_percent: p.cpu_percent,
                    rss_bytes: p.rss_bytes,
                });
                break;
            }
            let Some(&parent) = parents.get(&pid) else {
                break;
            };
            if parent == 0 || parent == pid {
                break;
            }
            pid = parent;
        }
    }
    processes.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then(b.rss_bytes.cmp(&a.rss_bytes))
            .then(a.pid.cmp(&b.pid))
    });
    let sampled_at_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let session_workers = snapshot
        .sessions
        .iter()
        .map(|s| {
            let worker = s
                .worker_pid
                .and_then(|pid| {
                    processes
                        .iter()
                        .find(|p| p.pid == pid && p.kind == "worker")
                })
                .cloned();
            (s.id.clone(), worker)
        })
        .collect();
    Report {
        session_workers,
        snapshot,
        sampled_at_unix_ms,
        total,
        by_kind,
        run_usage,
        processes,
    }
}

fn human(r: &Report) -> String {
    use std::fmt::Write;
    let s = &r.snapshot;
    let slots: usize = s
        .runs
        .values()
        .filter(|x| matches!(x.phase, Phase::Running))
        .map(|x| x.slots)
        .sum();
    let mut out = format!(
        "PlayRight   {}   workers {slots}/{}   servers {}/{}   sessions {}\n",
        r.total.display(),
        s.max_workers,
        s.servers.len(),
        s.max_web_servers,
        s.sessions.len()
    );
    for (kind, u) in &r.by_kind {
        let _ = writeln!(out, "  {kind:<16} {:>3}  {}", u.processes, u.display());
    }
    if !s.runs.is_empty() {
        out.push_str("\nRUN PID  PHASE       SLOTS       CPU          RSS    AGE\n");
        let zero = Usage::default();
        for (pid, run) in &s.runs {
            let phase = match run.phase {
                Phase::Setup => "setup",
                Phase::Waiting => "waiting",
                Phase::Running => "running",
                Phase::Teardown => "teardown",
            };
            let u = r.run_usage.get(pid).unwrap_or(&zero);
            let age = r
                .processes
                .iter()
                .find(|p| p.pid == *pid)
                .map_or(0, |p| p.age_secs);
            let _ = writeln!(
                out,
                "{pid:>7}  {phase:<10}  {:>5}  {}  {age:>5}s",
                run.slots,
                u.display()
            );
        }
    }
    if !s.sessions.is_empty() {
        out.push_str("\nSESSION                   ENGINE     STATE     SINCE     IDLE   WORKER PID / CPU / RSS\n");
        for tab in &s.sessions {
            let owner = r.session_workers[&tab.id].as_ref();
            let cost = owner
                .map(|p| {
                    format!(
                        "{}  {:.1}%  {:.1} MiB",
                        p.pid,
                        p.cpu_percent,
                        p.rss_bytes as f64 / 1048576.
                    )
                })
                .unwrap_or_else(|| "—".into());
            let _ = writeln!(
                out,
                "{:<25} {:<10} {:<8} {:>5}s {:>7}s   {cost}",
                tab.id,
                tab.engine.to_string(),
                tab.state.to_string(),
                tab.state_secs,
                tab.idle_secs
            );
        }
        out.push_str("Browser costs are shared. Several sessions may use the same worker.\n");
    }
    out.push_str("\n    PID  PROCESS             CPU          RSS    AGE   STATE   OWNER\n");
    for p in &r.processes {
        let mut owner = p.run_pid.map(|id| format!("run {id}")).unwrap_or_default();
        if let Some(server) = s.servers.iter().find(|x| x.pid == p.pid) {
            owner = format!("port {}  {} leases", server.port, server.leases);
            if let Some(idle) = server.idle_secs {
                let _ = write!(owner, "  idle {idle}s");
            }
        }
        let _ = writeln!(
            out,
            "{:>7}  {:<15} {:>7.1}% {:>8.1} MiB {:>6}s   {:<6}  {owner}",
            p.pid,
            p.kind,
            p.cpu_percent,
            p.rss_bytes as f64 / 1048576.,
            p.age_secs,
            p.state
        );
    }
    out
}

pub async fn run(paths: &RuntimePaths, json: bool, once: bool, watch: bool) -> anyhow::Result<()> {
    if crate::client::is_remote_configured() {
        return run_remote(paths, json, once, watch).await;
    }
    let terminal = std::io::stdout().is_terminal() && !json;
    let live = watch || (terminal && !once);
    loop {
        let snapshot = tokio::time::timeout(Duration::from_secs(3), top::read(paths))
            .await
            .context("monitor timed out")?
            .context(
                "cannot read playrightd monitor. Start or restart the daemon with this version",
            )?;
        let frame = report(
            snapshot,
            tokio::task::spawn_blocking(process::sample).await??,
        );
        let output = if json {
            serde_json::to_string(&frame)?
        } else {
            human(&frame)
        };
        let prefix = if terminal && live {
            "\x1b[H\x1b[2J"
        } else {
            ""
        };
        if let Err(e) = writeln!(std::io::stdout().lock(), "{prefix}{output}") {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(e.into());
        }
        if !live {
            return Ok(());
        }
        tokio::select! {
            _=tokio::time::sleep(Duration::from_secs(2))=>{},
            _=tokio::signal::ctrl_c()=>return Ok(()),
        }
    }
}

async fn run_remote(
    paths: &RuntimePaths,
    json: bool,
    once: bool,
    watch: bool,
) -> anyhow::Result<()> {
    use std::fmt::Write as _;
    let terminal = std::io::stdout().is_terminal() && !json;
    let live = watch || (terminal && !once);
    loop {
        let st_resp = crate::client::send_command_no_retry(
            paths,
            "default",
            playright_protocol::Command::Status,
            false,
        )
        .await?;
        let status = match st_resp.data {
            Some(playright_protocol::ResponsePayload::Status(s)) => s,
            _ => anyhow::bail!("unexpected response from remote playrightd status"),
        };
        let sess_resp = crate::client::send_command_no_retry(
            paths,
            "default",
            playright_protocol::Command::ListSessions,
            false,
        )
        .await?;
        let sessions = match sess_resp.data {
            Some(playright_protocol::ResponsePayload::Sessions(list)) => list,
            _ => Vec::new(),
        };
        let output = if json {
            serde_json::to_string(&serde_json::json!({
                "remote": true,
                "status": status,
                "sessions": sessions,
            }))?
        } else {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "remote playrightd pid {}  uptime {}s  tabs {}/{} hot ({} frozen, {} cold)  RSS {:.1} MiB",
                status.daemon_pid,
                status.uptime_secs,
                status.hot_tabs,
                status.max_hot_tabs,
                status.frozen_tabs,
                status.cold_tabs,
                status.total_rss_bytes as f64 / 1_048_576.0,
            );
            if !sessions.is_empty() {
                out.push_str("\nSESSION                    ENGINE     STATE      IDLE\n");
                for s in &sessions {
                    let _ = writeln!(
                        out,
                        "{:<26} {:<10} {:<10} {}s",
                        s.session_id, s.engine, s.state, s.idle_secs
                    );
                }
            }
            out
        };
        let prefix = if terminal && live {
            "\x1b[H\x1b[2J"
        } else {
            ""
        };
        if let Err(e) = writeln!(std::io::stdout().lock(), "{prefix}{output}") {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(e.into());
        }
        if !live {
            return Ok(());
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {},
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}
