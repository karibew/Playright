use std::io::{BufRead, Write};

use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, ClickOpts, Command, EvalOpts, FillOpts, MouseButton, OpenOpts, SnapOpts,
};
use serde_json::{json, Value};

use crate::client::send_command;
use crate::format::format_response_human;
use crate::session_id::resolve_session_id;

pub async fn run_mcp_stdio(paths: RuntimePaths) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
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

        writeln!(stdout, "{}", serde_json::to_string(&response)?)?;
        stdout.flush()?;
    }
    Ok(())
}

async fn handle_tool_call(
    paths: &RuntimePaths,
    name: &str,
    args: &Value,
) -> anyhow::Result<String> {
    let session = resolve_session_id(args["session"].as_str())?;
    let cmd = match name {
        "playright_open" => Command::Open(OpenOpts {
            url: args["url"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'url'"))?
                .to_string(),
            engine: match args["engine"].as_str() {
                Some("webkit") => Some(playright_protocol::EngineKind::WebKit),
                Some("chromium") => Some(playright_protocol::EngineKind::Chromium),
                _ => None,
            },
            as_profile: args["as"].as_str().map(ToString::to_string),
            viewport: None,
            snap: args["snap"].as_bool().unwrap_or(true),
            strict_settle: false,
            timeout_ms: None,
        }),
        "playright_snap" => Command::Snap(SnapOpts {
            full_page: args["full"].as_bool().unwrap_or(false),
            raw_only: args["raw"].as_bool().unwrap_or(false),
            cached: args["cached"].as_bool().unwrap_or(false),
            out_path: None,
        }),
        "playright_click" => Command::Click(ClickOpts {
            target: args["target"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing 'target'"))?
                .to_string(),
            button: MouseButton::Left,
            click_count: 1,
            force: args["force"].as_bool().unwrap_or(false),
            snap: args["snap"].as_bool().unwrap_or(true),
            strict_settle: false,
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
            strict_settle: false,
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
                steps.push(parse_batch_step(s).map_err(|e| anyhow::anyhow!(e))?);
            }
            Command::BatchDo {
                steps,
                snap: args["snap"].as_bool().unwrap_or(true),
                strict_settle: false,
                timeout_ms: None,
            }
        }
        "playright_eval" => Command::Eval(EvalOpts {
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
        other => anyhow::bail!("unknown tool '{other}'"),
    };

    let resp = send_command(paths, &session, cmd, true).await?;
    Ok(format_response_human(&resp))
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
                    "as": { "type": "string", "description": "Optional saved auth profile name" },
                    "session": { "type": "string" },
                    "snap": { "type": "boolean" }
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
                    "full": { "type": "boolean" },
                    "cached": { "type": "boolean" }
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
                    "snap": { "type": "boolean" },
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
                    "snap": { "type": "boolean" },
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
        }
    ])
}
