//! Chromium `"playright"` isolated world management and console `RemoteObject` lifecycle.
//!
//! Keeps PlayRight's internal DOM/locator/actionability/settle scripts and `globalThis.__prLocatorRuntime`
//! isolated from the page's main world (`page.evaluate`, `addInitScript`, `exposeBinding`),
//! mirroring WebKit's `"playright"` `WKContentWorld`, while ensuring temporary console/exception
//! `RemoteObject` handles never leak V8 heap memory.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use playright_engine::dom_js::{
    dom_helpers_install_js, focused_field_probe_for_cdp_js, MAIN_WORLD_SECRET_TRACK_JS,
    PLAYRIGHT_WORLD_BOOTSTRAP_JS,
};
use playright_engine::locator_js::{LOCATOR_RUNTIME_INSTALL_JS, LOCATOR_RUNTIME_SENTINEL};
use playright_engine::{EngineError, InteractiveElementRaw};
use playright_protocol::{ConsoleArg, ErrorCode};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::transport::CdpConnection;

/// Name of the dedicated Chromium isolated world used for internal PlayRight scripts.
pub const PLAYRIGHT_WORLD_NAME: &str = "playright";

const MAX_CONSOLE_ARGS: usize = 64;
const MAX_CONSOLE_ARG_JSON_BYTES: usize = 65_536;
const MAX_CONSOLE_PREVIEW_CHARS: usize = 1024;

/// Combined `"playright"`-world bootstrap + pre-installed locator runtime evaluated on every
/// new document (`Page.addScriptToEvaluateOnNewDocument({ worldName: "playright" })`) and on
/// lazily created isolated worlds.
pub fn playright_world_new_document_js() -> &'static str {
    static JS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "{PLAYRIGHT_WORLD_BOOTSTRAP_JS}\n;\n{}\n;\n{LOCATOR_RUNTIME_INSTALL_JS}",
            dom_helpers_install_js()
        )
    });
    JS.as_str()
}

/// Registers both the zero-global main-world password/closed-shadow event relay and the
/// `"playright"` isolated-world bootstrap + locator runtime on a target CDP session.
pub async fn register_target_bootstraps(
    conn: &CdpConnection,
    cdp_session_id: &str,
) -> Result<(), EngineError> {
    Box::pin(async move {
        let sid = Some(cdp_session_id);
        let (main_res, isolated_res) = tokio::join!(
            conn.call(
                sid,
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": MAIN_WORLD_SECRET_TRACK_JS })),
            ),
            conn.call(
                sid,
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({
                    "source": playright_world_new_document_js(),
                    "worldName": PLAYRIGHT_WORLD_NAME,
                })),
            ),
        );
        main_res?;
        isolated_res?;
        Ok(())
    })
    .await
}

/// Per-page tracking table mapping `frame_id -> (cdp_session_id, execution_context_id)` for
/// each frame's `"playright"` isolated world.
#[derive(Debug, Default)]
pub(crate) struct IsolatedWorldState {
    contexts_by_frame: HashMap<String, (String, i64)>,
    create_lock: Arc<Mutex<()>>,
}

impl IsolatedWorldState {
    pub(crate) fn create_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.create_lock)
    }

    pub(crate) fn get_context(&self, cdp_session_id: &str, frame_id: &str) -> Option<i64> {
        self.contexts_by_frame
            .get(frame_id)
            .and_then(|(sid, cid)| (sid == cdp_session_id).then_some(*cid))
    }

    pub(crate) fn set_context(&mut self, cdp_session_id: &str, frame_id: &str, ctx_id: i64) {
        self.contexts_by_frame
            .insert(frame_id.to_string(), (cdp_session_id.to_string(), ctx_id));
    }

    /// Records a `"playright"` isolated world execution context announced by CDP
    /// `Runtime.executionContextCreated`.
    pub(crate) fn on_context_created(&mut self, cdp_session_id: &str, ctx: &Value) {
        if ctx["name"].as_str() != Some(PLAYRIGHT_WORLD_NAME) {
            return;
        }
        let is_default = ctx["auxData"]["isDefault"].as_bool().unwrap_or(false);
        if is_default {
            return;
        }
        if let (Some(ctx_id), Some(frame_id)) =
            (ctx["id"].as_i64(), ctx["auxData"]["frameId"].as_str())
        {
            self.set_context(cdp_session_id, frame_id, ctx_id);
        }
    }

    pub(crate) fn on_context_destroyed(&mut self, cdp_session_id: &str, ctx_id: i64) {
        self.contexts_by_frame
            .retain(|_, (sid, cid)| !(sid == cdp_session_id && *cid == ctx_id));
    }

    pub(crate) fn on_contexts_cleared(&mut self, cdp_session_id: &str) {
        self.contexts_by_frame
            .retain(|_, (sid, _)| sid != cdp_session_id);
    }

    pub(crate) fn on_frame_navigated(&mut self, cdp_session_id: &str, frame_id: &str) {
        if self
            .contexts_by_frame
            .get(frame_id)
            .is_some_and(|(sid, _)| sid == cdp_session_id)
        {
            self.contexts_by_frame.remove(frame_id);
        }
    }

    pub(crate) fn on_frames_removed(&mut self, removed_frame_ids: &[String]) {
        for fid in removed_frame_ids {
            self.contexts_by_frame.remove(fid);
        }
    }

    pub(crate) fn on_session_detached(&mut self, cdp_session_id: &str) {
        self.contexts_by_frame
            .retain(|_, (sid, _)| sid != cdp_session_id);
    }

    /// Compare-and-invalidate: removes `frame_id`'s cached context ID *only* if it still equals
    /// `stale_ctx_id`, avoiding clobbering a newer context ID already delivered by the event router.
    pub(crate) fn invalidate_if_eq(
        &mut self,
        cdp_session_id: &str,
        frame_id: &str,
        stale_ctx_id: i64,
    ) {
        if self.get_context(cdp_session_id, frame_id) == Some(stale_ctx_id) {
            self.contexts_by_frame.remove(frame_id);
        }
    }
}

pub(crate) fn is_stale_context_error(err: &EngineError) -> bool {
    let msg = err.to_string();
    msg.contains("Cannot find context")
        || msg.contains("Execution context was destroyed")
        || msg.contains("Cannot find Execution Context")
        || msg.contains("Inspected target navigated or closed")
}

/// Trait projection allowing `isolated_world` helpers to access `IsolatedWorldState` inside
/// `PageTelemetryState` without exposing `PageTelemetryState` internals publicly.
pub(crate) trait HasIsolatedWorldState {
    fn isolated_worlds(&self) -> &IsolatedWorldState;
    fn isolated_worlds_mut(&mut self) -> &mut IsolatedWorldState;
}

/// Ensures a live `"playright"` isolated world exists for `(cdp_session_id, frame_id)` and
/// returns its `executionContextId`. Serialized per page so concurrent callers never create
/// duplicate isolated worlds on the same frame.
pub(crate) async fn ensure_playright_context<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    rpc_timeout: Duration,
) -> Result<i64, EngineError> {
    let create_lock = {
        let guard = state.lock().await;
        if let Some(cid) = guard.isolated_worlds().get_context(cdp_session_id, frame_id) {
            return Ok(cid);
        }
        guard.isolated_worlds().create_lock()
    };

    let _create_guard = create_lock.lock().await;
    {
        let guard = state.lock().await;
        if let Some(cid) = guard.isolated_worlds().get_context(cdp_session_id, frame_id) {
            return Ok(cid);
        }
    }

    let create_timeout = rpc_timeout.clamp(Duration::from_millis(250), Duration::from_secs(5));
    let world_res = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "Page.createIsolatedWorld",
            Some(json!({
                "frameId": frame_id,
                "worldName": PLAYRIGHT_WORLD_NAME,
                "grantUniveralAccess": true,
            })),
            create_timeout,
        )
        .await?;

    let ctx_id = world_res["executionContextId"].as_i64().ok_or_else(|| {
        EngineError::Internal("Page.createIsolatedWorld returned no executionContextId".into())
    })?;

    {
        let mut guard = state.lock().await;
        guard
            .isolated_worlds_mut()
            .set_context(cdp_session_id, frame_id, ctx_id);
    }

    // Bootstrap the freshly created isolated world (`__pr_native`, MutationObserver, and
    // `__prLocatorRuntime`). Idempotent if `NewDocument` already ran.
    let _ = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": playright_world_new_document_js(),
                "contextId": ctx_id,
                "awaitPromise": false,
                "returnByValue": true,
            })),
            create_timeout,
        )
        .await;

    Ok(ctx_id)
}

/// Evaluates `script` inside the frame's `"playright"` isolated world (`returnByValue: true`),
/// automatically recreating the isolated world if a navigation invalidated the cached
/// `executionContextId` mid-flight, and self-installing [`LOCATOR_RUNTIME_INSTALL_JS`] if the
/// script returns [`LOCATOR_RUNTIME_SENTINEL`] (e.g. after `document.open()` or when page
/// scripts are disabled).
pub(crate) async fn eval_in_playright_world<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    script: &str,
    await_promise: bool,
    timeout_ms: u64,
) -> Result<Value, EngineError> {
    Box::pin(eval_in_playright_world_inner(
        conn,
        state,
        cdp_session_id,
        frame_id,
        script,
        await_promise,
        timeout_ms,
    ))
    .await
}

async fn eval_in_playright_world_inner<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    script: &str,
    await_promise: bool,
    timeout_ms: u64,
) -> Result<Value, EngineError> {
    let rpc_timeout = Duration::from_millis(timeout_ms)
        .saturating_add(Duration::from_secs(5))
        .max(Duration::from_secs(30));

    for attempt in 0..2 {
        let ctx_id = match ensure_playright_context(
            conn,
            state,
            cdp_session_id,
            frame_id,
            rpc_timeout,
        )
        .await
        {
            Ok(id) => id,
            Err(err) if attempt == 0 && is_stale_context_error(&err) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            Err(err) => return Err(err),
        };

        let eval_res = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": script,
                    "contextId": ctx_id,
                    "awaitPromise": await_promise,
                    "returnByValue": true,
                })),
                rpc_timeout,
            )
            .await;

        let res = match eval_res {
            Ok(r) => r,
            Err(err) if is_stale_context_error(&err) => {
                state
                    .lock()
                    .await
                    .isolated_worlds_mut()
                    .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        let val = res["result"]["value"].clone();
        if val.as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
            let install_res = conn
                .call_with_timeout(
                    Some(cdp_session_id),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": playright_world_new_document_js(),
                        "contextId": ctx_id,
                        "awaitPromise": false,
                        "returnByValue": true,
                    })),
                    Duration::from_secs(5),
                )
                .await;
            if let Err(err) = install_res {
                if is_stale_context_error(&err) {
                    state
                        .lock()
                        .await
                        .isolated_worlds_mut()
                        .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                }
                return Err(err);
            }

            let retry_res = conn
                .call_with_timeout(
                    Some(cdp_session_id),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": script,
                        "contextId": ctx_id,
                        "awaitPromise": await_promise,
                        "returnByValue": true,
                    })),
                    rpc_timeout,
                )
                .await;
            match retry_res {
                Ok(r2) => {
                    if let Some(exc) = r2.get("exceptionDetails") {
                        let msg = exc["exception"]["description"]
                            .as_str()
                            .or_else(|| exc["text"].as_str())
                            .unwrap_or("JS evaluation error");
                        return Err(EngineError::coded(
                            ErrorCode::ScriptEvaluationError,
                            msg.to_string(),
                            false,
                        ));
                    }
                    return Ok(r2["result"]["value"].clone());
                }
                Err(err) if is_stale_context_error(&err) => {
                    state
                        .lock()
                        .await
                        .isolated_worlds_mut()
                        .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }

        return Ok(val);
    }

    Err(EngineError::Internal(
        "isolated world evaluation exhausted context recovery retries".into(),
    ))
}

/// Resolves a DOM element into an `objectId` inside the `"playright"` isolated world (either via
/// `DOM.resolveNode({ backendNodeId, executionContextId })` or by evaluating `fallback_expr` in
/// the isolated world), returning `(object_id, backend_node_id)`.
pub(crate) async fn resolve_node_in_playright_world<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    backend_node_id: Option<i64>,
    fallback_expr: Option<&str>,
    budget_fn: impl Fn() -> Duration,
) -> Result<Option<(String, Option<i64>)>, EngineError> {
    Box::pin(resolve_node_in_playright_world_inner(
        conn,
        state,
        cdp_session_id,
        frame_id,
        backend_node_id,
        fallback_expr,
        budget_fn,
    ))
    .await
}

async fn resolve_node_in_playright_world_inner<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    backend_node_id: Option<i64>,
    fallback_expr: Option<&str>,
    budget_fn: impl Fn() -> Duration,
) -> Result<Option<(String, Option<i64>)>, EngineError> {
    let mut ctx_id = ensure_playright_context(
        conn,
        state,
        cdp_session_id,
        frame_id,
        budget_fn(),
    )
    .await?;

    if let Some(bnid) = backend_node_id {
        let mut res = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "DOM.resolveNode",
                Some(json!({
                    "backendNodeId": bnid,
                    "executionContextId": ctx_id,
                })),
                budget_fn(),
            )
            .await;
        if let Err(ref err) = res {
            if is_stale_context_error(err) {
                state
                    .lock()
                    .await
                    .isolated_worlds_mut()
                    .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
                ctx_id = ensure_playright_context(
                    conn,
                    state,
                    cdp_session_id,
                    frame_id,
                    budget_fn(),
                )
                .await?;
                res = conn
                    .call_with_timeout(
                        Some(cdp_session_id),
                        "DOM.resolveNode",
                        Some(json!({
                            "backendNodeId": bnid,
                            "executionContextId": ctx_id,
                        })),
                        budget_fn(),
                    )
                    .await;
            }
        }
        if let Ok(res) = res {
            if let Some(obj_id) = res["object"]["objectId"].as_str() {
                let connected = conn
                    .call_with_timeout(
                        Some(cdp_session_id),
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": obj_id,
                            "functionDeclaration": "function() { return !!this.isConnected; }",
                            "returnByValue": true,
                        })),
                        budget_fn(),
                    )
                    .await;
                if connected
                    .ok()
                    .and_then(|v| v["result"]["value"].as_bool())
                    .unwrap_or(false)
                {
                    return Ok(Some((obj_id.to_string(), Some(bnid))));
                }
                release_object_quiet(conn, cdp_session_id, obj_id).await;
            }
        }
    }

    let Some(expr) = fallback_expr else {
        return Ok(None);
    };

    let mut eval_res = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": expr,
                "contextId": ctx_id,
                "returnByValue": false,
            })),
            budget_fn(),
        )
        .await;
    if let Err(ref err) = eval_res {
        if is_stale_context_error(err) {
            state
                .lock()
                .await
                .isolated_worlds_mut()
                .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
            ctx_id = ensure_playright_context(
                conn,
                state,
                cdp_session_id,
                frame_id,
                budget_fn(),
            )
            .await?;
            eval_res = conn
                .call_with_timeout(
                    Some(cdp_session_id),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": expr,
                        "contextId": ctx_id,
                        "returnByValue": false,
                    })),
                    budget_fn(),
                )
                .await;
        }
    }
    let mut eval_res = eval_res?;

    if eval_res["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
        let _ = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": playright_world_new_document_js(),
                    "contextId": ctx_id,
                    "awaitPromise": false,
                    "returnByValue": true,
                })),
                budget_fn(),
            )
            .await?;
        eval_res = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": expr,
                    "contextId": ctx_id,
                    "returnByValue": false,
                })),
                budget_fn(),
            )
            .await?;
    }

    if eval_res["result"]["subtype"].as_str() == Some("null")
        || eval_res["result"]["type"].as_str() == Some("undefined")
    {
        return Ok(None);
    }

    let Some(obj_id) = eval_res["result"]["objectId"].as_str() else {
        return Ok(None);
    };

    let described_bnid = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "DOM.describeNode",
            Some(json!({ "objectId": obj_id, "depth": 0 })),
            budget_fn(),
        )
        .await
        .ok()
        .and_then(|v| v["node"]["backendNodeId"].as_i64());

    Ok(Some((obj_id.to_string(), described_bnid)))
}

/// Evaluates `expr` in the `"playright"` isolated world expecting a single DOM Node (or `null`),
/// self-healing the isolated world on [`LOCATOR_RUNTIME_SENTINEL`], and bridges the node into a
/// **main-world** `RemoteObject` via `DOM.describeNode` + `DOM.resolveNode`.
pub(crate) async fn bridge_playright_node_expr_to_main_world<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    expr: &str,
    main_world_object_group: Option<&str>,
    rpc_timeout: Duration,
) -> Result<Option<Value>, EngineError> {
    let mut ctx_id = ensure_playright_context(conn, state, cdp_session_id, frame_id, rpc_timeout).await?;
    let mut eval_res = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": expr,
                "contextId": ctx_id,
                "returnByValue": false,
            })),
            rpc_timeout,
        )
        .await;
    if let Err(ref err) = eval_res {
        if is_stale_context_error(err) {
            state
                .lock()
                .await
                .isolated_worlds_mut()
                .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
            ctx_id = ensure_playright_context(conn, state, cdp_session_id, frame_id, rpc_timeout).await?;
            eval_res = conn
                .call_with_timeout(
                    Some(cdp_session_id),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": expr,
                        "contextId": ctx_id,
                        "returnByValue": false,
                    })),
                    rpc_timeout,
                )
                .await;
        }
    }
    let mut eval_res = eval_res?;
    if eval_res["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
        let _ = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": playright_world_new_document_js(),
                    "contextId": ctx_id,
                    "awaitPromise": false,
                    "returnByValue": true,
                })),
                Duration::from_secs(5),
            )
            .await?;
        eval_res = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": expr,
                    "contextId": ctx_id,
                    "returnByValue": false,
                })),
                rpc_timeout,
            )
            .await?;
    }
    if eval_res["result"]["subtype"].as_str() == Some("null")
        || eval_res["result"]["type"].as_str() == Some("undefined")
    {
        return Ok(None);
    }
    let Some(iso_oid) = eval_res["result"]["objectId"].as_str() else {
        return Ok(None);
    };
    let bnid = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "DOM.describeNode",
            Some(json!({ "objectId": iso_oid, "depth": 0 })),
            rpc_timeout,
        )
        .await
        .ok()
        .and_then(|v| v["node"]["backendNodeId"].as_i64());
    release_object_quiet(conn, cdp_session_id, iso_oid).await;
    let Some(bnid) = bnid else {
        return Ok(None);
    };
    let mut resolve_params = json!({ "backendNodeId": bnid });
    if let Some(group) = main_world_object_group {
        resolve_params["objectGroup"] = json!(group);
    }
    let resolved = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "DOM.resolveNode",
            Some(resolve_params),
            rpc_timeout,
        )
        .await?;
    let obj = resolved.get("object").cloned().unwrap_or(Value::Null);
    if obj["objectId"].as_str().is_none() {
        return Ok(None);
    }
    Ok(Some(obj))
}

/// Evaluates `expr` in the `"playright"` isolated world expecting a JS Array of DOM Nodes,
/// self-healing on [`LOCATOR_RUNTIME_SENTINEL`], and bridges each element into a **main-world**
/// `RemoteObject` in original DOM order.
pub(crate) async fn bridge_playright_nodes_array_expr_to_main_world<S: HasIsolatedWorldState>(
    conn: &Arc<CdpConnection>,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    expr: &str,
    main_world_object_group: Option<&str>,
    rpc_timeout: Duration,
) -> Result<Vec<Value>, EngineError> {
    static BRIDGE_GROUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = BRIDGE_GROUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp_isolated_group = format!("playright-bridge-iso-{seq}");
    let mut ctx_id = ensure_playright_context(conn, state, cdp_session_id, frame_id, rpc_timeout).await?;
    let mut eval_res = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": expr,
                "contextId": ctx_id,
                "objectGroup": temp_isolated_group,
                "returnByValue": false,
            })),
            rpc_timeout,
        )
        .await;
    if let Err(ref err) = eval_res {
        if is_stale_context_error(err) {
            state
                .lock()
                .await
                .isolated_worlds_mut()
                .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
            ctx_id = ensure_playright_context(conn, state, cdp_session_id, frame_id, rpc_timeout).await?;
            eval_res = conn
                .call_with_timeout(
                    Some(cdp_session_id),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": expr,
                        "contextId": ctx_id,
                        "objectGroup": temp_isolated_group,
                        "returnByValue": false,
                    })),
                    rpc_timeout,
                )
                .await;
        }
    }
    let mut eval_res = eval_res?;
    if eval_res["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
        let _ = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": playright_world_new_document_js(),
                    "contextId": ctx_id,
                    "awaitPromise": false,
                    "returnByValue": true,
                })),
                Duration::from_secs(5),
            )
            .await?;
        eval_res = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": expr,
                    "contextId": ctx_id,
                    "objectGroup": temp_isolated_group,
                    "returnByValue": false,
                })),
                rpc_timeout,
            )
            .await?;
    }
    let Some(arr_oid) = eval_res["result"]["objectId"].as_str() else {
        return Ok(Vec::new());
    };
    let props_res = conn
        .call_with_timeout(
            Some(cdp_session_id),
            "Runtime.getProperties",
            Some(json!({
                "objectId": arr_oid,
                "ownProperties": true,
            })),
            rpc_timeout,
        )
        .await;
    let mut indexed_oids: Vec<(usize, String)> = Vec::new();
    if let Ok(props) = props_res {
        if let Some(list) = props["result"].as_array() {
            for prop in list {
                let Some(idx) = prop["name"].as_str().and_then(|s| s.parse::<usize>().ok()) else {
                    continue;
                };
                if let Some(oid) = prop["value"]["objectId"].as_str() {
                    indexed_oids.push((idx, oid.to_string()));
                }
            }
        }
    }
    let mut resolved_items: Vec<(usize, Value)> = Vec::with_capacity(indexed_oids.len());
    if !indexed_oids.is_empty() {
        let mut set = tokio::task::JoinSet::new();
        let group_owned = main_world_object_group.map(ToString::to_string);
        for (idx, iso_oid) in indexed_oids {
            let conn_c = Arc::clone(conn);
            let sid_c = cdp_session_id.to_string();
            let grp_c = group_owned.clone();
            set.spawn(async move {
                let bnid = conn_c
                    .call_with_timeout(
                        Some(&sid_c),
                        "DOM.describeNode",
                        Some(json!({ "objectId": iso_oid, "depth": 0 })),
                        rpc_timeout,
                    )
                    .await
                    .ok()
                    .and_then(|v| v["node"]["backendNodeId"].as_i64())?;
                let mut params = json!({ "backendNodeId": bnid });
                if let Some(ref g) = grp_c {
                    params["objectGroup"] = json!(g);
                }
                let res = conn_c
                    .call_with_timeout(Some(&sid_c), "DOM.resolveNode", Some(params), rpc_timeout)
                    .await
                    .ok()?;
                let obj = res.get("object")?.clone();
                obj["objectId"].as_str()?;
                Some((idx, obj))
            });
        }
        while let Some(res) = set.join_next().await {
            if let Ok(Some(pair)) = res {
                resolved_items.push(pair);
            }
        }
    }
    conn.send_fire_and_forget(
        Some(cdp_session_id),
        "Runtime.releaseObjectGroup",
        Some(json!({ "objectGroup": temp_isolated_group })),
    );
    resolved_items.sort_by_key(|(idx, _)| *idx);
    Ok(resolved_items.into_iter().map(|(_, v)| v).collect())
}

/// Resolves `window.__pr_loc_target` in the `"playright"` isolated world to its CDP `backendNodeId`
/// and immediately releases the temporary remote object handle.
pub(crate) async fn describe_loc_target_backend_node_id<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
) -> Option<i64> {
    let ctx_id = ensure_playright_context(
        conn,
        state,
        cdp_session_id,
        frame_id,
        Duration::from_secs(2),
    )
    .await
    .ok()?;
    let ev = conn
        .call(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": "window.__pr_loc_target",
                "contextId": ctx_id,
                "returnByValue": false,
            })),
        )
        .await
        .ok()?;
    let obj_id = ev["result"]["objectId"].as_str()?;
    let described = conn
        .call(
            Some(cdp_session_id),
            "DOM.describeNode",
            Some(json!({ "objectId": obj_id, "depth": 0 })),
        )
        .await
        .ok()
        .and_then(|d| d["node"]["backendNodeId"].as_i64());
    release_object_quiet(conn, cdp_session_id, obj_id).await;
    described
}

/// Populates `backend_node_id` on interactive elements extracted in the `"playright"` isolated
/// world (`window.__pr_last_nodes`), skipping any elements already resolved from the isolated
/// world's `window.__pr_cdp_bnids` `WeakMap` cache, caching newly discovered IDs back into that
/// `WeakMap`, and releasing all temporary handles in O(1) via `Runtime.releaseObjectGroup`.
pub(crate) async fn bind_last_nodes_backend_ids<S: HasIsolatedWorldState>(
    conn: &Arc<CdpConnection>,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    object_group: &str,
    elements: &mut [InteractiveElementRaw],
) {
    // Fast-path: if every extracted element already hit `window.__pr_cdp_bnids`, emit 0 CDP calls.
    if elements.iter().all(|e| e.backend_node_id.is_some()) {
        return;
    }

    let Ok(ctx_id) = ensure_playright_context(
        conn,
        state,
        cdp_session_id,
        frame_id,
        Duration::from_secs(2),
    )
    .await
    else {
        return;
    };
    let Ok(nodes_arr) = conn
        .call(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": "window.__pr_last_nodes || []",
                "contextId": ctx_id,
                "objectGroup": object_group,
                "returnByValue": false,
            })),
        )
        .await
    else {
        return;
    };
    let Some(arr_obj_id) = nodes_arr["result"]["objectId"].as_str() else {
        return;
    };
    let mut newly_bound: Vec<(usize, i64)> = Vec::new();
    if let Ok(props) = conn
        .call(
            Some(cdp_session_id),
            "Runtime.getProperties",
            Some(json!({
                "objectId": arr_obj_id,
                "ownProperties": true,
            })),
        )
        .await
    {
        if let Some(prop_list) = props["result"].as_array() {
            let mut targets: Vec<(usize, String)> = Vec::new();
            for prop in prop_list {
                let Some(idx) = prop["name"]
                    .as_str()
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&idx| idx < elements.len() && elements[idx].backend_node_id.is_none())
                else {
                    continue;
                };
                if let Some(el_obj_id) = prop["value"]["objectId"].as_str() {
                    targets.push((idx, el_obj_id.to_string()));
                }
            }
            if !targets.is_empty() {
                let mut set = tokio::task::JoinSet::new();
                for (idx, el_obj_id) in targets {
                    let conn_c = Arc::clone(conn);
                    let sid_c = cdp_session_id.to_string();
                    set.spawn(async move {
                        let bnid = conn_c
                            .call(
                                Some(&sid_c),
                                "DOM.describeNode",
                                Some(json!({ "objectId": el_obj_id, "depth": 0 })),
                            )
                            .await
                            .ok()
                            .and_then(|desc| desc["node"]["backendNodeId"].as_i64());
                        (idx, bnid)
                    });
                }
                while let Some(Ok((idx, bnid))) = set.join_next().await {
                    elements[idx].backend_node_id = bnid;
                    if let Some(id) = bnid {
                        newly_bound.push((idx, id));
                    }
                }
            }
        }
    }
    if !newly_bound.is_empty() {
        let pairs = serde_json::to_string(&newly_bound).unwrap_or_else(|_| "[]".into());
        let cache_expr = format!(
            "(() => {{ const m = (window.__pr_cdp_bnids = window.__pr_cdp_bnids || new WeakMap()); const a = window.__pr_last_nodes || []; for (const [i, id] of {pairs}) {{ if (a[i]) m.set(a[i], id); }} }})()"
        );
        conn.send_fire_and_forget(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": cache_expr,
                "contextId": ctx_id,
                "returnByValue": true,
            })),
        );
    }
    let _ = conn
        .call(
            Some(cdp_session_id),
            "Runtime.releaseObjectGroup",
            Some(json!({ "objectGroup": object_group })),
        )
        .await;
}

/// Runs `focused_field_probe_for_cdp_js` inside the `"playright"` isolated world, inspecting any
/// returned potential shadow host via `DOM.describeNode({ pierce: true })` and releasing its handle.
pub(crate) async fn probe_focused_field_is_secret<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    after_press: bool,
) -> Result<bool, EngineError> {
    Box::pin(probe_focused_field_is_secret_inner(
        conn,
        state,
        cdp_session_id,
        frame_id,
        after_press,
    ))
    .await
}

async fn probe_focused_field_is_secret_inner<S: HasIsolatedWorldState>(
    conn: &CdpConnection,
    state: &Mutex<S>,
    cdp_session_id: &str,
    frame_id: &str,
    after_press: bool,
) -> Result<bool, EngineError> {
    let expr = focused_field_probe_for_cdp_js(after_press);
    let mut ctx_id = ensure_playright_context(
        conn,
        state,
        cdp_session_id,
        frame_id,
        Duration::from_secs(2),
    )
    .await?;
    let mut ev_res = conn
        .call(
            Some(cdp_session_id),
            "Runtime.evaluate",
            Some(json!({
                "expression": expr,
                "contextId": ctx_id,
                "returnByValue": false,
            })),
        )
        .await;
    if let Err(ref err) = ev_res {
        if is_stale_context_error(err) {
            state
                .lock()
                .await
                .isolated_worlds_mut()
                .invalidate_if_eq(cdp_session_id, frame_id, ctx_id);
            ctx_id = ensure_playright_context(
                conn,
                state,
                cdp_session_id,
                frame_id,
                Duration::from_secs(2),
            )
            .await?;
            ev_res = conn
                .call(
                    Some(cdp_session_id),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": expr,
                        "contextId": ctx_id,
                        "returnByValue": false,
                    })),
                )
                .await;
        }
    }
    let ev = ev_res?;
    if ev.get("exceptionDetails").is_some() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "focused secret-field probe threw an exception".to_string(),
            false,
        ));
    }
    if ev["result"]["type"].as_str() == Some("boolean") {
        return ev["result"]["value"].as_bool().ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                "focused secret-field probe returned invalid boolean".to_string(),
                false,
            )
        });
    }
    let Some(obj_id) = ev["result"]["objectId"].as_str() else {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "focused secret-field probe returned neither boolean nor node".to_string(),
            false,
        ));
    };
    let desc = conn
        .call(
            Some(cdp_session_id),
            "DOM.describeNode",
            Some(json!({
                "objectId": obj_id,
                "depth": 0,
                "pierce": true,
            })),
        )
        .await;
    release_object_quiet(conn, cdp_session_id, obj_id).await;
    let desc = desc?;
    let has_closed_shadow = desc["node"]["shadowRoots"]
        .as_array()
        .is_some_and(|roots| {
            roots
                .iter()
                .any(|r| r["shadowRootType"].as_str() == Some("closed"))
        });
    Ok(has_closed_shadow)
}

pub(crate) async fn release_object_quiet(conn: &CdpConnection, sid: &str, object_id: &str) {
    conn.send_fire_and_forget(
        Some(sid),
        "Runtime.releaseObject",
        Some(json!({ "objectId": object_id })),
    );
}

/// Enqueues fire-and-forget `Runtime.releaseObject` commands for temporary `RemoteObject`
/// `objectId`s (e.g. uncaught exception handles or console arguments skipped past
/// `MAX_CONSOLE_ARGS` / budget expiry) so `writer_loop` coalesces them without blocking.
pub(crate) fn spawn_release_object_ids(
    conn: &Arc<CdpConnection>,
    sid: &str,
    object_ids: Vec<String>,
) {
    for oid in object_ids {
        conn.send_fire_and_forget(
            Some(sid),
            "Runtime.releaseObject",
            Some(json!({ "objectId": oid })),
        );
    }
}

/// Collects every `objectId` present in `args` starting from `start_index`.
pub(crate) fn collect_console_object_ids(args: &[Value], start_index: usize) -> Vec<String> {
    args.iter()
        .skip(start_index)
        .filter_map(|a| a["objectId"].as_str().map(ToString::to_string))
        .collect()
}

/// Whether any console argument in `args` carries a remote `objectId` (requiring async extraction
/// and/or `Runtime.releaseObject` cleanup off the event router loop).
pub(crate) fn console_args_have_object_ids(args: &[Value]) -> bool {
    args.iter().any(|a| a["objectId"].as_str().is_some())
}

fn clip_preview(s: &str) -> String {
    s.chars().take(MAX_CONSOLE_PREVIEW_CHARS).collect()
}

fn parse_cdp_property_preview(prop: &Value) -> Option<Value> {
    match prop["type"].as_str()? {
        "string" => prop["value"].as_str().map(|s| Value::String(s.to_string())),
        "boolean" => match prop["value"].as_str() {
            Some("true") => Some(Value::Bool(true)),
            Some("false") => Some(Value::Bool(false)),
            _ => None,
        },
        "number" => {
            let raw = prop["value"].as_str()?;
            if let Ok(n) = raw.parse::<i64>() {
                Some(Value::Number(n.into()))
            } else if let Ok(f) = raw.parse::<f64>() {
                serde_json::Number::from_f64(f).map(Value::Number)
            } else {
                None
            }
        }
        "object" => {
            if prop["subtype"].as_str() == Some("null") {
                Some(Value::Null)
            } else {
                prop.get("valuePreview").and_then(parse_cdp_preview_value)
            }
        }
        _ => None,
    }
}

pub(crate) fn parse_cdp_preview_value(preview: &Value) -> Option<Value> {
    if preview["overflow"].as_bool().unwrap_or(false) {
        return None;
    }
    let props = preview["properties"].as_array()?;
    match preview["subtype"].as_str() {
        Some("array") => {
            let mut items = Vec::with_capacity(props.len());
            for (idx, prop) in props.iter().enumerate() {
                if prop["name"].as_str().and_then(|n| n.parse::<usize>().ok()) != Some(idx) {
                    return None;
                }
                items.push(parse_cdp_property_preview(prop)?);
            }
            Some(Value::Array(items))
        }
        None => {
            let mut map = serde_json::Map::with_capacity(props.len());
            for prop in props {
                let name = prop["name"].as_str()?.to_string();
                let val = parse_cdp_property_preview(prop)?;
                map.insert(name, val);
            }
            Some(Value::Object(map))
        }
        Some(_) => None,
    }
}

/// Extracts a serialized [`ConsoleArg`] from a CDP `Runtime.RemoteObject` and unconditionally
/// releases any temporary `objectId` (`Runtime.releaseObject`) so chatty SPA console object/error
/// logs never leak V8 heap memory.
pub(crate) async fn extract_and_release_cdp_console_arg(
    conn: &CdpConnection,
    sid: &str,
    arg: &Value,
    call_budget: Duration,
) -> ConsoleArg {
    let object_id = arg["objectId"].as_str();
    let parsed = extract_cdp_console_arg_inner(conn, sid, arg, call_budget).await;
    if let Some(oid) = object_id {
        release_object_quiet(conn, sid, oid).await;
    }
    parsed
}

async fn extract_cdp_console_arg_inner(
    conn: &CdpConnection,
    sid: &str,
    arg: &Value,
    call_budget: Duration,
) -> ConsoleArg {
    let arg_type = arg["type"].as_str().unwrap_or("");
    let subtype = arg["subtype"].as_str();
    let preview = arg["value"]
        .as_str()
        .map(clip_preview)
        .or_else(|| arg["description"].as_str().map(clip_preview))
        .or_else(|| arg["unserializableValue"].as_str().map(clip_preview))
        .or_else(|| {
            arg.get("value")
                .filter(|v| !v.is_null() || subtype == Some("null"))
                .map(|v| clip_preview(&v.to_string()))
        })
        .or_else(|| (!arg_type.is_empty()).then(|| clip_preview(arg_type)));

    match arg_type {
        "undefined" => ConsoleArg {
            value: None,
            preview: Some("undefined".to_string()),
            unserializable: false,
        },
        "string" | "boolean" => ConsoleArg {
            value: arg.get("value").cloned(),
            preview,
            unserializable: false,
        },
        "number" => {
            if let Some(unser) = arg["unserializableValue"].as_str() {
                if unser == "-0" {
                    ConsoleArg {
                        value: Some(json!(0)),
                        preview,
                        unserializable: false,
                    }
                } else {
                    ConsoleArg {
                        value: None,
                        preview,
                        unserializable: true,
                    }
                }
            } else {
                ConsoleArg {
                    value: arg.get("value").cloned(),
                    preview,
                    unserializable: false,
                }
            }
        }
        "object" => {
            if subtype == Some("null") {
                return ConsoleArg {
                    value: Some(Value::Null),
                    preview: Some("null".to_string()),
                    unserializable: false,
                };
            }
            if matches!(
                subtype,
                Some(
                    "node"
                        | "proxy"
                        | "promise"
                        | "weakmap"
                        | "weakset"
                        | "iterator"
                        | "generator"
                        | "wasmvalue"
                        | "error"
                )
            ) {
                return ConsoleArg {
                    value: None,
                    preview,
                    unserializable: true,
                };
            }
            if let Some(val) = arg.get("preview").and_then(parse_cdp_preview_value) {
                return ConsoleArg {
                    value: Some(val),
                    preview,
                    unserializable: false,
                };
            }
            if let Some(object_id) = arg["objectId"].as_str() {
                if !call_budget.is_zero() {
                    let per_call = call_budget.min(Duration::from_millis(100));
                    if let Ok(Ok(resp)) = tokio::time::timeout(
                        per_call,
                        conn.call(
                            Some(sid),
                            "Runtime.callFunctionOn",
                            Some(json!({
                                "objectId": object_id,
                                "functionDeclaration": "function() { return this; }",
                                "returnByValue": true,
                                "silent": true
                            })),
                        ),
                    )
                    .await
                    {
                        if resp["exceptionDetails"].is_null() {
                            if let Some(val) = resp["result"].get("value") {
                                let within_limit = serde_json::to_string(val)
                                    .map(|s| s.len() <= MAX_CONSOLE_ARG_JSON_BYTES)
                                    .unwrap_or(false);
                                if within_limit {
                                    return ConsoleArg {
                                        value: Some(val.clone()),
                                        preview,
                                        unserializable: false,
                                    };
                                }
                            }
                        }
                    }
                }
            }
            ConsoleArg {
                value: None,
                preview,
                unserializable: true,
            }
        }
        _ => ConsoleArg {
            value: None,
            preview,
            unserializable: true,
        },
    }
}

/// Processes a full `Runtime.consoleAPICalled` `args` array (up to `MAX_CONSOLE_ARGS`),
/// extracting `ConsoleArg` values within a 250ms total budget and releasing **all** remote
/// `objectId`s (including overflow arguments beyond `MAX_CONSOLE_ARGS` and budget-skipped args).
pub(crate) async fn extract_and_release_console_batch(
    conn: &Arc<CdpConnection>,
    sid: &str,
    all_raw_args: &[Value],
) -> Vec<ConsoleArg> {
    let budget_deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    let capped_len = all_raw_args.len().min(MAX_CONSOLE_ARGS);
    let mut out = Vec::with_capacity(capped_len);
    let mut deferred_releases = collect_console_object_ids(all_raw_args, capped_len);

    for arg in &all_raw_args[..capped_len] {
        let rem = budget_deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() && arg["objectId"].as_str().is_some() {
            if let Some(oid) = arg["objectId"].as_str() {
                deferred_releases.push(oid.to_string());
            }
            out.push(ConsoleArg {
                value: None,
                preview: arg["description"]
                    .as_str()
                    .or_else(|| arg["type"].as_str())
                    .map(clip_preview),
                unserializable: true,
            });
        } else {
            out.push(extract_and_release_cdp_console_arg(conn, sid, arg, rem).await);
        }
    }

    for oid in deferred_releases {
        release_object_quiet(conn, sid, &oid).await;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use playright_engine::{BrowserEngine, ContextOptions, LocatorMode};
    use playright_protocol::{
        LocatorAssertionKind, LocatorChain, LocatorQueryKind, LocatorStep, StringMatcher,
        ViewportConfig,
    };

    #[test]
    fn isolated_world_state_tracks_lifecycle_and_compare_invalidates_safely() {
        let mut st = IsolatedWorldState::default();

        // Ignores main-world default contexts and unrelated isolated worlds.
        st.on_context_created(
            "sid-1",
            &json!({
                "id": 10,
                "name": "",
                "auxData": { "isDefault": true, "frameId": "frame-main" }
            }),
        );
        st.on_context_created(
            "sid-1",
            &json!({
                "id": 11,
                "name": "extension_world",
                "auxData": { "isDefault": false, "frameId": "frame-main" }
            }),
        );
        assert_eq!(st.get_context("sid-1", "frame-main"), None);

        // Records `"playright"` isolated world per `(sid, frame_id)`.
        st.on_context_created(
            "sid-1",
            &json!({
                "id": 42,
                "name": "playright",
                "auxData": { "isDefault": false, "type": "isolated", "frameId": "frame-main" }
            }),
        );
        st.on_context_created(
            "sid-1",
            &json!({
                "id": 43,
                "name": "playright",
                "auxData": { "isDefault": false, "type": "isolated", "frameId": "frame-child" }
            }),
        );
        st.on_context_created(
            "sid-oopif",
            &json!({
                "id": 99,
                "name": "playright",
                "auxData": { "isDefault": false, "type": "isolated", "frameId": "frame-oopif" }
            }),
        );
        assert_eq!(st.get_context("sid-1", "frame-main"), Some(42));
        assert_eq!(st.get_context("sid-1", "frame-child"), Some(43));
        assert_eq!(st.get_context("sid-oopif", "frame-oopif"), Some(99));

        // Compare-and-invalidate does NOT clobber a newer context ID if event router already updated it.
        st.set_context("sid-1", "frame-main", 44);
        st.invalidate_if_eq("sid-1", "frame-main", 42);
        assert_eq!(st.get_context("sid-1", "frame-main"), Some(44));
        st.invalidate_if_eq("sid-1", "frame-main", 44);
        assert_eq!(st.get_context("sid-1", "frame-main"), None);

        // Frame detach removes child frame without touching OOPIF session.
        st.on_frames_removed(&["frame-child".to_string()]);
        assert_eq!(st.get_context("sid-1", "frame-child"), None);
        assert_eq!(st.get_context("sid-oopif", "frame-oopif"), Some(99));

        // `executionContextDestroyed` and `executionContextsCleared` scope strictly by sessionId.
        st.set_context("sid-1", "frame-main", 50);
        st.on_context_destroyed("sid-other", 50);
        assert_eq!(st.get_context("sid-1", "frame-main"), Some(50));
        st.on_context_destroyed("sid-1", 50);
        assert_eq!(st.get_context("sid-1", "frame-main"), None);

        st.set_context("sid-1", "frame-main", 51);
        st.on_contexts_cleared("sid-1");
        assert_eq!(st.get_context("sid-1", "frame-main"), None);
        assert_eq!(st.get_context("sid-oopif", "frame-oopif"), Some(99));

        st.on_session_detached("sid-oopif");
        assert_eq!(st.get_context("sid-oopif", "frame-oopif"), None);
    }

    #[test]
    fn console_object_id_helpers_detect_all_remote_handles_including_errors_and_functions() {
        let args = vec![
            json!({ "type": "string", "value": "hello" }),
            json!({ "type": "object", "subtype": "null", "value": null }),
            json!({ "type": "object", "subtype": "error", "objectId": "obj-err-1", "description": "Error: boom" }),
            json!({ "type": "function", "objectId": "obj-fn-2", "description": "() => {}" }),
            json!({
                "type": "object",
                "objectId": "obj-plain-3",
                "preview": {
                    "type": "object",
                    "overflow": false,
                    "properties": [{ "name": "ok", "type": "boolean", "value": "true" }]
                }
            }),
        ];
        assert!(console_args_have_object_ids(&args));
        assert!(!console_args_have_object_ids(&args[..2]));
        assert_eq!(
            collect_console_object_ids(&args, 0),
            vec!["obj-err-1", "obj-fn-2", "obj-plain-3"]
        );
        assert_eq!(
            collect_console_object_ids(&args, 3),
            vec!["obj-fn-2", "obj-plain-3"]
        );

        let parsed = parse_cdp_preview_value(&args[4]["preview"]);
        assert_eq!(parsed, Some(json!({ "ok": true })));
    }

    #[tokio::test]
    async fn chromium_playright_isolated_world_hides_internal_globals_and_recovers_after_doc_open_and_nav() {
        let runtime_dir = std::env::var("PLAYRIGHT_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::env::var("HOME")
                    .map(|h| std::path::PathBuf::from(h).join(".playright"))
                    .unwrap_or_else(|_| std::env::temp_dir().join("playright-test"))
            });
        let Ok(binary_path) = crate::discover_chrome_binary_for_mode(&runtime_dir, "", true) else {
            return;
        };
        let user_data_dir = std::env::temp_dir().join(format!(
            "playright-isolated-world-test-{}",
            std::process::id()
        ));
        let cfg = crate::ChromiumLaunchConfig {
            binary_path,
            user_data_dir: user_data_dir.clone(),
            headless: true,
            renderer_process_limit: 2,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 128,
            gpu: false,
            extra_args: Vec::new(),
            ignore_default_args: crate::IgnoreDefaultArgs::default(),
            devtools: false,
            env: std::collections::BTreeMap::new(),
            proxy_server: None,
            proxy_bypass: None,
            launch_timeout_ms: Some(15_000),
        };
        let Ok(engine) = crate::ChromiumEngine::launch(cfg, 0).await else {
            let _ = std::fs::remove_dir_all(&user_data_dir);
            return;
        };

        let ctx = engine
            .claim_context(ContextOptions {
                viewport: ViewportConfig {
                    width: 800,
                    height: 600,
                    device_scale_factor: 1.0,
                },
                extra_headers: Default::default(),
                ignore_https_errors: true,
                is_mobile: false,
                has_touch: false,
                user_agent: None,
                http_credentials: None,
                javascript_enabled: true,
                accept_downloads: true,
                offline: false,
                proxy: None,
                bypass_csp: false,
                service_workers: playright_engine::ServiceWorkersPolicy::Allow,
                use_default_context: false,
                no_viewport: false,
            })
            .await
            .expect("claim context");
        ctx.add_init_script("window.__appInitGlobal = 'main-world-ok';")
            .await
            .expect("add_init_script");
        let page = ctx.primary_page().await.expect("primary_page");
        page.expose_binding("__testMainBinding")
            .await
            .expect("expose_binding");

        page.navigate(
            "data:text/html,<!doctype html><html><head><title>IsoTest</title></head><body><button id='cta'>Launch</button><input id='pw' type='password' value='s3cr3t'></body></html>",
            10_000,
        )
        .await
        .expect("navigate");

        let btn_chain = LocatorChain {
            steps: vec![LocatorStep::Css {
                selector: "#cta".into(),
            }],
        };

        // 1. Internal locator queries, actionability resolution, and assertions succeed in `"playright"` world.
        let txt = page
            .query_locator(Some(&btn_chain), &LocatorQueryKind::TextContent, 3_000)
            .await
            .expect("query_locator");
        assert_eq!(txt, json!("Launch"));

        let ap = page
            .resolve_strict_locator_for_action(
                &btn_chain,
                LocatorMode::Pointer { force: false },
                3_000,
                None,
            )
            .await
            .expect("resolve_strict_locator_for_action");
        assert!(matches!(ap, playright_engine::ActionPointResult::Ready { .. }));

        let assert_res = page
            .eval_locator_assertion(
                &btn_chain,
                &LocatorAssertionKind::ToHaveText {
                    expected: vec![StringMatcher::Exact {
                        value: "Launch".into(),
                    }],
                    ignore_case: false,
                    use_inner_text: false,
                    match_all: false,
                },
                false,
                3_000,
            )
            .await
            .expect("eval_locator_assertion");
        assert!(assert_res.passed);

        // 2. Main world sees `addInitScript` & `exposeBinding`, and ZERO `__pr` globals!
        let main_probe = page
            .eval_json(
                r#"(() => ({
                    hasRuntime: typeof window.__prLocatorRuntime !== 'undefined',
                    hasLocTarget: typeof window.__pr_loc_target !== 'undefined',
                    prProps: Object.getOwnPropertyNames(window).filter(k => k.startsWith('__pr')),
                    initGlobal: window.__appInitGlobal,
                    hasBinding: typeof window.__testMainBinding === 'function',
                }))()"#,
                false,
            )
            .await
            .expect("main world probe");
        assert_eq!(main_probe["hasRuntime"], json!(false));
        assert_eq!(main_probe["hasLocTarget"], json!(false));
        assert_eq!(main_probe["prProps"], json!([]));
        assert_eq!(main_probe["initGlobal"], json!("main-world-ok"));
        assert_eq!(main_probe["hasBinding"], json!(true));

        // 3. `locator.evaluate()` runs in main world (sees `window.__appInitGlobal`) without leaking `__prLocatorRuntime`.
        let loc_eval = page
            .query_locator(
                Some(&btn_chain),
                &LocatorQueryKind::Evaluate {
                    expression: "(el) => `${el.id}:${window.__appInitGlobal}:${typeof window.__prLocatorRuntime}`".into(),
                    arg: None,
                },
                3_000,
            )
            .await
            .expect("locator.evaluate");
        assert_eq!(loc_eval["__pr_val"], json!("cta:main-world-ok:undefined"));

        // 4. Synchronous main-world password toggle (`pw.type = 'text'`) still relays across worlds
        //    to `"playright"` isolated world so secret redaction remains intact!
        page.eval_json("document.getElementById('pw').type = 'text'; true", false)
            .await
            .expect("toggle password input");
        let is_secret = page
            .target_is_secret(None, Some("#pw"))
            .await
            .expect("target_is_secret");
        assert!(is_secret, "toggled password input must remain classified as secret across worlds");

        // 5. `page.setContent` (`document.open()`) & rapid reload self-heal cleanly and still leak zero `__pr` globals.
        page.set_content(
            "<!doctype html><html><body><div id='after-open'>Rebuilt</div></body></html>",
            "load",
            5_000,
        )
        .await
        .expect("set_content");
        let rebuilt_chain = LocatorChain {
            steps: vec![LocatorStep::Css {
                selector: "#after-open".into(),
            }],
        };
        let rebuilt_txt = page
            .query_locator(Some(&rebuilt_chain), &LocatorQueryKind::TextContent, 3_000)
            .await
            .expect("query after set_content");
        assert_eq!(rebuilt_txt, json!("Rebuilt"));

        let post_open_pr_props = page
            .eval_json(
                "Object.getOwnPropertyNames(window).filter(k => k.startsWith('__pr'))",
                false,
            )
            .await
            .expect("post set_content main world check");
        assert_eq!(post_open_pr_props, json!([]));

        // 6. Console object/error logs serialize accurately and release remote handles cleanly.
        let mut rx = page.subscribe_events();
        page.eval_json(
            "console.log('msg', { count: 7 }, new Error('boom')); true",
            false,
        )
        .await
        .expect("console log");

        let mut saw_console = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(playright_engine::EngineRawEvent::Telemetry(
                playright_protocol::TelemetryEventKind::ConsoleInfo { args, .. },
            ))) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await
            {
                if args.len() == 3 {
                    assert_eq!(args[0].value, Some(json!("msg")));
                    assert_eq!(args[1].value, Some(json!({ "count": 7 })));
                    assert!(args[2].unserializable);
                    assert!(args[2]
                        .preview
                        .as_deref()
                        .unwrap_or("")
                        .contains("boom"));
                    saw_console = true;
                    break;
                }
            }
        }
        assert!(saw_console, "expected ConsoleInfo telemetry with serialized args");

        let _ = ctx.dispose().await;
        let _ = engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&user_data_dir);
    }
}
