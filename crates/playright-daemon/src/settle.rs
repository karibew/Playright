use std::time::Duration;

use playright_engine::{EngineError, EnginePage};
use playright_protocol::ErrorCode;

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
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

    // Ensure at least 2 animation frames commit after action/navigation.
    let _ = tokio::time::timeout(Duration::from_millis(timeout_ms.min(500)), page.wait_for_raf(2)).await;

    loop {
        let probe = page.settle_probe(ignore_patterns).await?;
        let dom_quiet_ms = (probe.now_ms - probe.last_dom_mutation_ms).max(0.0);

        if probe.tracked_in_flight == 0 && dom_quiet_ms >= quiet_window_ms as f64 {
            return Ok(SettleOutcome {
                settled: true,
                warning: None,
            });
        }

        if tokio::time::Instant::now() >= deadline {
            let reason = if !probe.pending_descriptions.is_empty() {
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

        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}
