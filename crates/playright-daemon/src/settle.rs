use std::time::Duration;

use playright_engine::{EngineError, EnginePage, NavigationSignals};
use playright_protocol::ErrorCode;

/// Non-strict settles wait at most this long for short entrance animations to finish.
const ENTRANCE_ANIMATION_BUDGET_MS: u64 = 450;
/// Non-strict settles stop waiting on a DOM that never goes quiet (60fps tickers, WebGL
/// attribute loops) after this long, instead of consuming the whole command timeout.
const CONTINUOUS_MUTATION_CAP_MS: u64 = 1_500;

/// Polls `document.readyState` until `complete` (the load event); false when `timeout_ms`
/// passed first. Fast pages answer on the first probes (`2ms -> 4ms -> 8ms -> 16ms -> 32ms`,
/// capped at `50ms`); slow ones are not hammered with tight polling.
pub async fn wait_for_load_event(page: &dyn EnginePage, timeout_ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut poll_ms = 2u64;
    loop {
        let now = tokio::time::Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        let ready = tokio::time::timeout(
            remaining.max(Duration::from_millis(50)),
            page.eval_internal_json("document.readyState", false),
        )
        .await
        .ok()
        .and_then(|r| r.ok());
        if ready.as_ref().and_then(|v| v.as_str()) == Some("complete") {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(poll_ms).min(deadline - now)).await;
        poll_ms = (poll_ms * 2).min(50);
    }
}

/// The SDK's Playwright-like wait after an input action (`settle_mode: "navigation"`).
pub fn is_navigation_mode(settle_mode: Option<&str>) -> bool {
    settle_mode == Some("navigation")
}

/// Awaits an input action's barrier, when there is one: `None` without a barrier, else the URL
/// a navigation committed meanwhile, if any. `deadline` is the action's own (Playwright counts
/// one timeout for the whole action). Taking the barrier by value ends its borrow of the page
/// on every path.
pub async fn wait_for_navigation_signals(
    signals: Option<Box<dyn NavigationSignals + '_>>,
    deadline: tokio::time::Instant,
) -> Result<Option<Option<String>>, EngineError> {
    match signals {
        None => Ok(None),
        Some(signals) => signals.wait(deadline).await.map(Some),
    }
}

#[derive(Debug, Clone)]
pub struct SettleOutcome {
    pub settled: bool,
    pub warning: Option<String>,
}

pub async fn wait_for_smart_settle(
    page: &dyn EnginePage,
    ignore_patterns: &[String],
    quiet_window_ms: u64,
    timeout_ms: u64,
    strict: bool,
) -> Result<SettleOutcome, EngineError> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);
    let animation_budget = Duration::from_millis(if strict {
        timeout_ms
    } else {
        timeout_ms.min(ENTRANCE_ANIMATION_BUDGET_MS)
    });
    let mutation_cap = Duration::from_millis(if strict {
        timeout_ms
    } else {
        timeout_ms.min(CONTINUOUS_MUTATION_CAP_MS)
    });

    // Ensure at least 2 animation frames commit after action/navigation.
    let _ = tokio::time::timeout(Duration::from_millis(timeout_ms.min(500)), page.wait_for_raf(2)).await;

    let mut last_in_flight_at: Option<tokio::time::Instant> = None;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let probe = match tokio::time::timeout(
            remaining.max(Duration::from_millis(50)),
            page.settle_probe(ignore_patterns),
        )
        .await
        {
            Ok(Ok(probe)) => probe,
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                let reason = format!(
                    "Settle timeout ({timeout_ms}ms): the page did not answer the settle probe"
                );
                if strict {
                    return Err(EngineError::coded(ErrorCode::SettleTimeout, reason, true));
                }
                return Ok(SettleOutcome {
                    settled: false,
                    warning: Some(reason),
                });
            }
        };
        if probe.tracked_in_flight > 0 {
            last_in_flight_at = Some(tokio::time::Instant::now());
        }
        let network_quiet = last_in_flight_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(quiet_window_ms));
        let dom_quiet_ms = (probe.now_ms - probe.last_dom_mutation_ms).max(0.0);
        // Compositor-only entrance animations (opacity/transform) never touch the DOM, so they
        // are tracked separately; infinite animations are not counted by the probe at all.
        let awaiting_animation =
            probe.finite_animations_running > 0 && started.elapsed() < animation_budget;

        if probe.tracked_in_flight == 0
            && network_quiet
            && dom_quiet_ms >= quiet_window_ms as f64
            && !awaiting_animation
        {
            return Ok(SettleOutcome {
                settled: true,
                warning: None,
            });
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            let reason = if probe.pending_descriptions.iter().any(|d| d.starts_with("PROBE ")) {
                format!("Settle timeout ({timeout_ms}ms): the page did not answer the settle probe")
            } else if !probe.pending_descriptions.is_empty() {
                format!(
                    "Settle timeout ({timeout_ms}ms): {} pending request(s): {}",
                    probe.pending_descriptions.len(),
                    probe
                        .pending_descriptions
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else if awaiting_animation {
                format!("Settle timeout ({timeout_ms}ms): animations still running")
            } else {
                format!("Settle timeout ({timeout_ms}ms): DOM still mutating")
            };

            if strict {
                return Err(EngineError::coded(ErrorCode::SettleTimeout, reason, true));
            }
            return Ok(SettleOutcome {
                settled: false,
                warning: Some(reason),
            });
        }

        // Nothing is pending on the network and no entrance animation is left: the only thing
        // keeping the page "busy" is a DOM that mutates continuously. Stop early.
        if !strict
            && probe.tracked_in_flight == 0
            && !awaiting_animation
            && started.elapsed() >= mutation_cap
        {
            return Ok(SettleOutcome {
                settled: false,
                warning: Some(format!(
                    "Settle capped at {}ms: DOM mutates continuously (animation loop or live ticker)",
                    mutation_cap.as_millis()
                )),
            });
        }

        // When only the quiet window is left to run out, sleep exactly that long instead of
        // overshooting by up to a full poll interval.
        let poll_ms = if probe.tracked_in_flight == 0 && !awaiting_animation {
            (quiet_window_ms as f64 - dom_quiet_ms).clamp(2.0, 15.0) as u64
        } else {
            15
        };
        let sleep_for =
            Duration::from_millis(poll_ms).min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
    }
}
