//! Monitoring never creates a session, wakes a tab, or resets the daemon idle timer.
//! Omit URLs, titles, environment, paths and command lines at the source.
use crate::{config::RuntimePaths, session::DaemonState};
use playright_protocol::{
    framing::{read_frame, write_frame, WireFormat::MsgPack},
    EngineKind, TabLifecycleState,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

pub const SOCKET: &str = "top.sock";

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Setup,
    Waiting,
    Running,
    Teardown,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Run {
    pub phase: Phase,
    pub slots: usize,
    pub worker_pids: std::collections::BTreeSet<u32>,
    pub reaper_pid: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub engine: EngineKind,
    pub state: TabLifecycleState,
    pub state_secs: u64,
    pub idle_secs: u64,
    pub worker_pid: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct Server {
    pub pid: u32,
    pub port: u16,
    pub leases: usize,
    pub idle_secs: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub daemon_pid: u32,
    pub daemon_reaper_pid: Option<u32>,
    pub chromium_pid: Option<u32>,
    pub webkit_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_safari_pid: Option<u32>,
    pub renderer_pids: Vec<u32>,
    pub max_workers: usize,
    pub max_web_servers: usize,
    pub sessions: Vec<Session>,
    pub runs: BTreeMap<u32, Run>,
    pub servers: Vec<Server>,
}

async fn snapshot(state: &DaemonState) -> Snapshot {
    let chromium = state.chromium_engine.read().await.clone();
    let mut sessions: Vec<_> = state
        .fast_sessions
        .read()
        .await
        .values()
        .filter_map(|s| {
            let m = s.meta.read().ok()?;
            Some(Session {
                id: m.session_id.clone(),
                engine: m.engine,
                state: m.state,
                state_secs: m.state_since.elapsed().as_secs(),
                idle_secs: m.last_used.elapsed().as_secs(),
                worker_pid: m.worker_pid,
            })
        })
        .collect();
    sessions.sort_by(|a, b| a.id.cmp(&b.id));
    let renderer_pids = match &chromium {
        Some(engine) => engine.renderer_pids().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let wk_pid = state
        .webkit_engine
        .read()
        .await
        .as_ref()
        .and_then(|e| e.helper_pid());
    let ios_safari_pid = state
        .ios_safari_engine
        .read()
        .await
        .as_ref()
        .and_then(|e| e.helper_pid());
    let webkit_pid = wk_pid.or(ios_safari_pid);
    let runs = state
        .runs
        .lock()
        .await
        .iter()
        .map(|(&pid, run)| (pid, run.clone()))
        .collect();
    let servers = state.web_servers.lock().await.snapshot();
    Snapshot {
        daemon_pid: std::process::id(),
        daemon_reaper_pid: crate::reaper::pid(),
        chromium_pid: chromium.and_then(|e| e.browser_pid()),
        webkit_pid,
        ios_safari_pid,
        renderer_pids,
        max_workers: state.config.daemon.max_workers,
        max_web_servers: state.config.daemon.max_web_servers,
        sessions,
        runs,
        servers,
    }
}

// Zero requests one snapshot. A positive PID registers a runner until EOF.
pub(crate) async fn serve(mut stream: UnixStream, state: Arc<DaemonState>) {
    let Ok(peer) = stream.peer_cred() else { return };
    if peer.uid() != unsafe { libc::geteuid() } {
        return;
    }
    let Ok(Ok(pid)) = timeout(Duration::from_secs(3), stream.read_u32()).await else {
        return;
    };
    if pid == 0 {
        let snap = snapshot(&state).await;
        let _ = timeout(Duration::from_secs(3), write_frame(&mut stream, MsgPack, &snap)).await;
        return;
    }
    if peer.pid().is_some_and(|p| p as u32 != pid) {
        return;
    }
    {
        let mut runs = state.runs.lock().await;
        if runs.contains_key(&pid) {
            return;
        }
        runs.insert(
            pid,
            Run {
                phase: Phase::Setup,
                slots: 0,
                worker_pids: Default::default(),
                reaper_pid: None,
            },
        );
    }
    while let Ok(Some(update)) = read_frame::<_, Run>(&mut stream, MsgPack).await {
        state.runs.lock().await.insert(pid, update);
    }
    state.runs.lock().await.remove(&pid);
}

async fn connect(paths: &RuntimePaths, pid: u32) -> anyhow::Result<UnixStream> {
    let mut stream = UnixStream::connect(paths.runtime_dir.join(SOCKET)).await?;
    anyhow::ensure!(
        stream.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "unexpected monitor owner"
    );
    stream.write_u32(pid).await?;
    Ok(stream)
}

pub async fn read(paths: &RuntimePaths) -> anyhow::Result<Snapshot> {
    let mut stream = connect(paths, 0).await?;
    read_frame(&mut stream, MsgPack)
        .await?
        .ok_or_else(|| anyhow::anyhow!("monitor disconnected"))
}

/// Report the latest state off the worker path. A stalled monitor cannot block
/// worker startup, build an unbounded event queue, or delay teardown.
#[derive(Clone)]
pub struct Reporter(tokio::sync::watch::Sender<Run>);

const REPORT_TIMEOUT: Duration = Duration::from_millis(100);

impl Reporter {
    pub fn start(paths: &RuntimePaths) -> Self {
        let paths = paths.clone();
        Self::start_with(async move { connect(&paths, std::process::id()).await })
    }

    pub fn noop() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(Run {
            phase: Phase::Setup,
            slots: 0,
            worker_pids: Default::default(),
            reaper_pid: None,
        });
        Self(tx)
    }

    fn start_with(
        connection: impl std::future::Future<Output = anyhow::Result<UnixStream>> + Send + 'static,
    ) -> Self {
        let (tx, mut rx) = tokio::sync::watch::channel(Run {
            phase: Phase::Setup,
            slots: 0,
            worker_pids: Default::default(),
            reaper_pid: crate::reaper::pid(),
        });
        tokio::spawn(async move {
            let Ok(Ok(mut stream)) = timeout(REPORT_TIMEOUT, connection).await else {
                return;
            };
            loop {
                let run = rx.borrow_and_update().clone();
                if !matches!(
                    timeout(REPORT_TIMEOUT, write_frame(&mut stream, MsgPack, &run)).await,
                    Ok(Ok(()))
                ) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        });
        Self(tx)
    }

    pub fn update(&self, phase: Phase, slots: usize) {
        self.0.send_modify(|run| {
            run.phase = phase;
            run.slots = slots;
        });
    }

    pub fn worker(&self, pid: u32) -> Worker {
        self.0.send_modify(|run| {
            run.worker_pids.insert(pid);
        });
        Worker(self.clone(), pid)
    }
}

pub struct Worker(Reporter, u32);
impl Drop for Worker {
    fn drop(&mut self) {
        let Self(reporter, pid) = self;
        reporter.0.send_modify(|run| {
            run.worker_pids.remove(pid);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stalled_monitor_is_abandoned_while_workers_continue() {
        let monitor = Reporter::start_with(std::future::pending());
        monitor.update(Phase::Running, 1);
        let worker = monitor.worker(123);
        assert!(monitor.0.borrow().worker_pids.contains(&123));
        timeout(Duration::from_secs(2), monitor.0.closed())
            .await
            .expect("connection deadline");
        drop(worker);
        assert!(monitor.0.borrow().worker_pids.is_empty());
        monitor.update(Phase::Teardown, 0);
    }
}
