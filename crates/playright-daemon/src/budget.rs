//! A runner holds one private connection per project. It requests a worker count
//! (u32), gets an optional zero while queued, then a positive grant. EOF cancels
//! either the queue entry or the lease, including when the runner is killed.
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::{config::RuntimePaths, session::DaemonState};

pub const SOCKET: &str = "workers.sock";
const QUEUED: u32 = 0;

#[cfg(target_os = "macos")]
fn physical_memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = std::mem::size_of_val(&bytes);
    // SAFETY: hw.memsize returns one u64. The kernel receives its writable size.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            std::ptr::addr_of_mut!(bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of_val(&bytes)).then_some(bytes)
}

#[cfg(target_os = "linux")]
fn physical_memory() -> Option<u64> {
    // Both sysconf calls return -1 when the value is unavailable.
    let pages = u64::try_from(unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) }).ok()?;
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    pages.checked_mul(page_size)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn physical_memory() -> Option<u64> {
    None
}

fn worker_limit(cpus: usize, bytes: u64) -> usize {
    // Leave headroom for browsers, app servers, and other work on this machine.
    (cpus / 2).min((bytes / (4 << 30)) as usize).clamp(1, 8)
}

pub fn default_workers() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    worker_limit(cpus, physical_memory().unwrap_or_default())
}

pub async fn serve(mut stream: UnixStream, state: Arc<DaemonState>) {
    if !stream
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() })
    {
        return;
    }
    let Ok(Ok(requested)) = timeout(Duration::from_secs(10), stream.read_u32()).await else {
        return;
    };
    if requested == 0 {
        return;
    }
    state.touch_activity().await;
    let count = (requested as usize).min(state.config.daemon.max_workers) as u32;
    hold(stream, &state.worker_budget, count).await;
    state.touch_activity().await;
}

async fn hold(mut stream: UnixStream, budget: &Semaphore, count: u32) {
    // Poll acquire_many once before sending QUEUED so even a large request
    // already owns its FIFO position. Keep that same future until grant or EOF.
    let acquire = budget.acquire_many(count);
    tokio::pin!(acquire);
    let grant = tokio::select! {
        biased;
        grant = &mut acquire => grant,
        _ = std::future::ready(()) => {
            if stream.write_u32(QUEUED).await.is_err() {
                return;
            }
            tokio::select! {
                grant = acquire => grant,
                _ = stream.read_u8() => return,
            }
        }
    };
    let Ok(_lease) = grant else { return };
    if stream.write_u32(count).await.is_ok() {
        let _ = stream.read_u8().await;
    }
}

/// Keep the returned stream alive until all workers in this project have exited.
pub async fn reserve(
    paths: &RuntimePaths,
    requested: usize,
) -> anyhow::Result<(UnixStream, usize)> {
    anyhow::ensure!(requested > 0, "expected a positive worker count");
    let mut stream = UnixStream::connect(paths.runtime_dir.join(SOCKET))
        .await
        .context("cannot connect to the worker budget. Run `playright daemon stop` and retry")?;
    anyhow::ensure!(
        stream.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "unexpected worker budget socket owner"
    );
    stream
        .write_u32(u32::try_from(requested).unwrap_or(u32::MAX))
        .await?;
    let mut count = stream
        .read_u32()
        .await
        .context("worker budget disconnected")?;
    if count == QUEUED {
        eprintln!("[playright] waiting for worker slots (daemon.max_workers)");
        count = stream
            .read_u32()
            .await
            .context("worker budget disconnected while queued")?;
    }
    let count = count as usize;
    anyhow::ensure!((1..=requested).contains(&count), "invalid worker grant");
    Ok((stream, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_respect_both_cores_and_memory() {
        assert_eq!(worker_limit(0, 0), 1);
        assert_eq!(worker_limit(4, 64 << 30), 2);
        assert_eq!(worker_limit(16, 12 << 30), 3);
        assert_eq!(worker_limit(64, 128 << 30), 8);
    }

    fn request(budget: &Arc<Semaphore>, count: u32) -> UnixStream {
        let (client, server) = UnixStream::pair().unwrap();
        let budget = Arc::clone(budget);
        tokio::spawn(async move { hold(server, &budget, count).await });
        client
    }

    #[tokio::test]
    async fn a_smaller_project_cannot_jump_the_queue() {
        timeout(Duration::from_secs(3), async {
            let budget = Arc::new(Semaphore::new(2));
            let mut first = request(&budget, 1);
            assert_eq!(first.read_u32().await.unwrap(), 1);
            let mut large = request(&budget, 2);
            assert_eq!(large.read_u32().await.unwrap(), QUEUED);
            let mut small = request(&budget, 1);
            assert_eq!(small.read_u32().await.unwrap(), QUEUED);
            drop(first);
            assert_eq!(large.read_u32().await.unwrap(), 2);
            assert_eq!(budget.available_permits(), 0);
            drop(large);
            assert_eq!(small.read_u32().await.unwrap(), 1);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn queued_eof_returns_partial_reservations_immediately() {
        timeout(Duration::from_secs(3), async {
            let budget = Arc::new(Semaphore::new(2));
            let mut first = request(&budget, 1);
            assert_eq!(first.read_u32().await.unwrap(), 1);
            let mut cancelled = request(&budget, 2);
            assert_eq!(cancelled.read_u32().await.unwrap(), QUEUED);
            let mut next = request(&budget, 1);
            assert_eq!(next.read_u32().await.unwrap(), QUEUED);
            drop(cancelled);
            assert_eq!(next.read_u32().await.unwrap(), 1);
            drop(first);
            drop(next);
            let _both = budget.acquire_many(2).await.unwrap();
        })
        .await
        .unwrap();
    }
}
