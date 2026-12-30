//! Dedicated WebWorker lifecycle and evaluation support (`Worker.enable`, `Worker.workerCreated`,
//! `Worker.initialized`, `Worker.sendMessageToWorker`, `Worker.workerTerminated`) matching
//! Playwright's `wkWorkers.js`.

use std::collections::HashMap;
use std::time::Duration;

use playright_engine::EngineError;
use playright_protocol::{ErrorCode, WorkerTargetInfo};
use serde_json::{json, Value};

use super::transport::WkConnection;

#[derive(Debug, Clone)]
pub(crate) struct TrackedWorker {
    pub(crate) worker_id: String,
    pub(crate) target_id: String,
    pub(crate) url: String,
}

#[derive(Default)]
pub(crate) struct WkWorkersState {
    workers: HashMap<String, TrackedWorker>,
}

impl WkWorkersState {
    pub(crate) fn on_worker_created(&mut self, target_id: &str, worker_id: &str, url: &str) {
        self.workers.insert(
            worker_id.to_string(),
            TrackedWorker {
                worker_id: worker_id.to_string(),
                target_id: target_id.to_string(),
                url: url.to_string(),
            },
        );
    }

    pub(crate) fn on_worker_terminated(&mut self, worker_id: &str) {
        self.workers.remove(worker_id);
    }

    pub(crate) fn clear(&mut self) {
        self.workers.clear();
    }

    pub(crate) fn list(&self) -> Vec<WorkerTargetInfo> {
        self.workers
            .values()
            .map(|w| WorkerTargetInfo {
                worker_id: w.worker_id.clone(),
                url: w.url.clone(),
            })
            .collect()
    }

    pub(crate) fn get(&self, worker_id: &str) -> Option<TrackedWorker> {
        self.workers.get(worker_id).cloned()
    }
}

/// Initializes a newly created WebKit dedicated worker (`wkWorkers.js`: `Runtime.enable`,
/// `Console.enable`, `Worker.initialized`).
pub(crate) fn initialize_worker_async(
    conn: &WkConnection,
    page_proxy_id: &str,
    target_id: &str,
    worker_id: &str,
) {
    conn.send_worker_fire_and_forget(page_proxy_id, target_id, worker_id, "Runtime.enable", None);
    conn.send_worker_fire_and_forget(page_proxy_id, target_id, worker_id, "Console.enable", None);
    conn.send_target_fire_and_forget(
        page_proxy_id,
        target_id,
        "Worker.initialized",
        Some(json!({ "workerId": worker_id })),
    );
}

/// Evaluates `expression` inside a WebKit dedicated worker using WebKit's `Runtime.evaluate`
/// (and `Runtime.callFunctionOn` with `awaitPromise: true` when `await_promise` is requested).
pub(crate) async fn eval_in_wk_worker(
    conn: &WkConnection,
    page_proxy_id: &str,
    worker: &TrackedWorker,
    expression: &str,
    await_promise: bool,
) -> Result<Value, EngineError> {
    let timeout = Duration::from_secs(30);
    if !await_promise {
        let res = conn
            .call_worker_with_timeout(
                page_proxy_id,
                &worker.target_id,
                &worker.worker_id,
                "Runtime.evaluate",
                Some(json!({
                    "expression": expression,
                    "returnByValue": true,
                })),
                timeout,
            )
            .await?;
        if res["wasThrown"].as_bool().unwrap_or(false) {
            let msg = res["result"]["description"]
                .as_str()
                .or_else(|| res["result"]["value"].as_str())
                .unwrap_or("Worker JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }
        return Ok(res["result"]["value"].clone());
    }

    let eval_res = conn
        .call_worker_with_timeout(
            page_proxy_id,
            &worker.target_id,
            &worker.worker_id,
            "Runtime.evaluate",
            Some(json!({
                "expression": expression,
                "returnByValue": false,
            })),
            timeout,
        )
        .await?;
    if eval_res["wasThrown"].as_bool().unwrap_or(false) {
        let msg = eval_res["result"]["description"]
            .as_str()
            .or_else(|| eval_res["result"]["value"].as_str())
            .unwrap_or("Worker JS evaluation error");
        return Err(EngineError::coded(
            ErrorCode::ScriptEvaluationError,
            msg.to_string(),
            false,
        ));
    }

    let Some(oid) = eval_res["result"]["objectId"].as_str() else {
        return Ok(eval_res["result"]["value"].clone());
    };

    let call_res = conn
        .call_worker_with_timeout(
            page_proxy_id,
            &worker.target_id,
            &worker.worker_id,
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": oid,
                "functionDeclaration": "function() { return this; }",
                "returnByValue": true,
                "awaitPromise": true,
            })),
            timeout,
        )
        .await;
    conn.send_worker_fire_and_forget(
        page_proxy_id,
        &worker.target_id,
        &worker.worker_id,
        "Runtime.releaseObject",
        Some(json!({ "objectId": oid })),
    );
    let call_val = call_res?;
    if call_val["wasThrown"].as_bool().unwrap_or(false) {
        let msg = call_val["result"]["description"]
            .as_str()
            .or_else(|| call_val["result"]["value"].as_str())
            .unwrap_or("Worker JS evaluation error");
        return Err(EngineError::coded(
            ErrorCode::ScriptEvaluationError,
            msg.to_string(),
            false,
        ));
    }
    Ok(call_val["result"]["value"].clone())
}
