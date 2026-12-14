use std::path::Path;

use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, ClickOpts, Command, DiffEnginesOpts, EngineKind, EvalOpts, FillOpts,
    MouseButton, OpenOpts, ResponseStatus, SnapOpts, ViewportConfig,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::client::send_command;
use crate::format::format_response_human;
use crate::session_id::resolve_session_id;

pub async fn run_mcp_stdio(paths: RuntimePaths) -> anyhow::Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let id = req.get("id").cloned();
        let method = req["method"].as_str().unwrap_or("");

        // Notifications have no id
        if id.is_none() || method == "notifications/initialized" {
            continue;
        }

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "playright",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let tool_name = req["params"]["name"].as_str().unwrap_or("");
                let args = &req["params"]["arguments"];
                let call_res = handle_tool_call(&paths, tool_name, args).await;
                match call_res {
                    Ok(txt) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": txt }]
                        }
                    }),
                    Err(e) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": e.to_string() }]
                        }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        let serialized = format!("{}\n", serde_json::to_string(&response)?);
        stdout.write_all(serialized.as_bytes()).await?;
        stdout.flush().await?;
    }
    Ok(())
}

fn resolve_mcp_path(raw: Option<&str>) -> anyhow::Result<Option<String>> {
    match raw {
        None => Ok(None),
        Some(s) => {
            let p = Path::new(s);
            if p.is_absolute() {
                Ok(Some(s.to_string()))
            } else {
                Ok(Some(
                    std::env::current_dir()?
                        .join(p)
                        .to_string_lossy()
                        .to_string(),
                ))
            }
        }
    }
}

fn parse_mcp_viewport(v: &Value) -> Option<ViewportConfig> {
    if let Some(s) = v.as_str() {
        let (w, h) = s.split_once('x')?;
        return Some(ViewportConfig {
            width: w.trim().parse().ok()?,
            height: h.trim().parse().ok()?,
            device_scale_factor: 1.0,
        });
    }
    None
}

async fn handle_tool_call(
    paths: &RuntimePaths,
    name: &str,
    args: &Value,
) -> anyhow::Result<String> {
    let session = resolve_session_id(args["session"].as_str())?;
    let engine = match args["engine"].as_str() {
        Some("webkit") => Some(EngineKind::WebKit),
        Some("chromium") => Some(EngineKind::Chromium),
        _ => None,
    };

    let cmd = match name {
        "playright_open" => Command::Open(OpenOpts {
            wait_until: None,
            url: args["url"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'url'"))?
                .to_string(),
            engine,
            as_profile: args["as"].as_str().map(ToString::to_string),
            viewport: parse_mcp_viewport(&args["viewport"]),
            snap: args["snap"].as_bool().unwrap_or(true),
            strict_settle: args["strict_settle"].as_bool().unwrap_or(false),
            timeout_ms: None,
        }),
        "playright_snap" => {
            if let Some(eng) = engine {
                let r = send_command(paths, &session, Command::SetEngine { engine: eng }, true).await?;
                if r.status == ResponseStatus::Error {
                    anyhow::bail!("{}", format_response_human(&r, false));
                }
            }
            Command::Snap(SnapOpts {
                full_page: args["full"].as_bool().unwrap_or(false),
                raw_only: args["raw"].as_bool().unwrap_or(false),
                cached: args["cached"].as_bool().unwrap_or(false),
                out_path: resolve_mcp_path(args["out"].as_str())?,
            })
        }
        "playright_click" => Command::Click(ClickOpts {
            target: args["target"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'target'"))?
                .to_string(),
            button: MouseButton::Left,
            click_count: 1,
            force: args["force"].as_bool().unwrap_or(false),
            snap: args["snap"].as_bool().unwrap_or(true),
            strict_settle: args["strict_settle"].as_bool().unwrap_or(false),
            timeout_ms: None,
        }),
        "playright_fill" => Command::Fill(FillOpts {
            target: args["target"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'target'"))?
                .to_string(),
            value: args["value"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'value'"))?
                .to_string(),
            clear: true,
            snap: args["snap"].as_bool().unwrap_or(false),
            strict_settle: args["strict_settle"].as_bool().unwrap_or(false),
            timeout_ms: None,
        }),
        "playright_do" => {
            let arr = args["steps"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("missing 'steps' array"))?;
            let mut steps = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("each step must be a string"))?;
                let mut step = parse_batch_step(s).map_err(|e| anyhow::anyhow!(e))?;
                if let (
                    playright_protocol::BatchStep::Open(ref mut o),
                    Some(eng),
                ) = (&mut step, engine)
                {
                    if o.engine.is_none() {
                        o.engine = Some(eng);
                    }
                }
                steps.push(step);
            }
            Command::BatchDo {
                steps,
                snap: args["snap"].as_bool().unwrap_or(true),
                strict_settle: args["strict_settle"].as_bool().unwrap_or(false),
                timeout_ms: None,
            }
        }
        "playright_eval" => Command::Eval(EvalOpts {
            timeout_ms: args["timeout_ms"].as_u64(),
            expression: args["expression"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'expression'"))?
                .to_string(),
        }),
        "playright_auth" => match args["action"].as_str().unwrap_or("list") {
            "save" => Command::AuthSave {
                name: args["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing 'name'"))?
                    .to_string(),
            },
            "use" => Command::AuthUse {
                name: args["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing 'name'"))?
                    .to_string(),
            },
            _ => Command::AuthList,
        },
        "playright_sessions" => Command::ListSessions,
        "playright_console" => Command::GetConsole {
            errors_only: args["errors"].as_bool().unwrap_or(false),
            clear: args["clear"].as_bool().unwrap_or(false),
            limit: args["limit"].as_u64().unwrap_or(50) as usize,
        },
        "playright_network" => Command::GetNetwork {
            errors_only: args["errors"].as_bool().unwrap_or(false),
            clear: args["clear"].as_bool().unwrap_or(false),
            limit: args["limit"].as_u64().unwrap_or(50) as usize,
            since_seq: 0,
            include_started: false,
        },
        "playright_export_test" => Command::ExportTest {
            output_path: resolve_mcp_path(args["output"].as_str())?,
            test_name: args["name"].as_str().map(ToString::to_string),
            include_assertions: !args["no_assertions"].as_bool().unwrap_or(false),
        },
        "playright_diff_engines" => Command::DiffEngines(DiffEnginesOpts {
            url: args["url"].as_str().map(ToString::to_string),
            as_profile: args["as"].as_str().map(ToString::to_string),
            viewport: parse_mcp_viewport(&args["viewport"]),
            threshold: args["threshold"].as_f64().unwrap_or(0.15),
            out_dir: resolve_mcp_path(args["out_dir"].as_str())?,
            timeout_ms: None,
        }),
        other => anyhow::bail!("unknown tool '{other}'"),
    };

    let resp = send_command(paths, &session, cmd, true).await?;
    // Sensitive URL parameters are redacted unless the server was started with
    // PLAYRIGHT_MCP_SHOW_SECRETS=1 (the MCP counterpart of the CLI's --show-secrets).
    let show_secrets = std::env::var("PLAYRIGHT_MCP_SHOW_SECRETS").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let rendered = format_response_human(&resp, show_secrets);
    if resp.status == ResponseStatus::Error {
        anyhow::bail!("{rendered}");
    }
    Ok(rendered)
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "playright_open",
            "description": "Navigate to a URL in an isolated browser session and return a Set-of-Mark Context Capsule + telemetry delta.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "engine": { "type": "string", "enum": ["chromium", "webkit"] },
                    "viewport": { "type": "string", "description": "e.g. 1280x800" },
                    "as": { "type": "string", "description": "Optional saved auth profile name" },
                    "session": { "type": "string" },
                    "snap": { "type": "boolean" },
                    "strict_settle": { "type": "boolean" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "playright_snap",
            "description": "Capture an annotated WebP screenshot and refresh interactive @refs and telemetry delta.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "engine": { "type": "string", "enum": ["chromium", "webkit"] },
                    "full": { "type": "boolean" },
                    "raw": { "type": "boolean" },
                    "cached": { "type": "boolean" },
                    "out": { "type": "string" }
                }
            }
        },
        {
            "name": "playright_do",
            "description": "Execute a sequence of browser actions inside playrightd in one round-trip (e.g., ['fill @1 \"a@b.com\"', 'click @2']).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "steps": { "type": "array", "items": { "type": "string" } },
                    "engine": { "type": "string", "enum": ["chromium", "webkit"] },
                    "snap": { "type": "boolean" },
                    "strict_settle": { "type": "boolean" },
                    "session": { "type": "string" }
                },
                "required": ["steps"]
            }
        },
        {
            "name": "playright_click",
            "description": "Click an interactive element by @ref, text=..., role=..., or CSS selector.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "force": { "type": "boolean" },
                    "snap": { "type": "boolean" },
                    "strict_settle": { "type": "boolean" },
                    "session": { "type": "string" }
                },
                "required": ["target"]
            }
        },
        {
            "name": "playright_fill",
            "description": "Fill an input or textarea cleanly (React/Vue controlled-input safe).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "value": { "type": "string" },
                    "snap": { "type": "boolean" },
                    "strict_settle": { "type": "boolean" },
                    "session": { "type": "string" }
                },
                "required": ["target", "value"]
            }
        },
        {
            "name": "playright_eval",
            "description": "Evaluate JavaScript inside the active page and return JSON.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "expression": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "Stop waiting for the expression after this many milliseconds." },
                    "session": { "type": "string" }
                },
                "required": ["expression"]
            }
        },
        {
            "name": "playright_auth",
            "description": "Save, apply, or list local authentication profiles.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["save", "use", "list"] },
                    "name": { "type": "string" },
                    "session": { "type": "string" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "playright_sessions",
            "description": "List active, frozen, and hibernated browser sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "playright_console",
            "description": "Retrieve browser console logs and uncaught errors for a session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "errors": { "type": "boolean" },
                    "clear": { "type": "boolean" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "playright_network",
            "description": "Retrieve HTTP request and failure telemetry for a session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "errors": { "type": "boolean" },
                    "clear": { "type": "boolean" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "playright_export_test",
            "description": "Export recorded session actions as a @crewkit/playright TypeScript spec file.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "output": { "type": "string" },
                    "name": { "type": "string" },
                    "no_assertions": { "type": "boolean" }
                }
            }
        },
        {
            "name": "playright_diff_engines",
            "description": "Visually compare Chromium vs native macOS WKWebView on a URL or open session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "url": { "type": "string" },
                    "as": { "type": "string" },
                    "viewport": { "type": "string" },
                    "threshold": { "type": "number" },
                    "out_dir": { "type": "string" }
                }
            }
        }
    ])
}
