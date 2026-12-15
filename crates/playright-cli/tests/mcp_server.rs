use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct McpTestEnv {
    runtime_dir: PathBuf,
}

impl McpTestEnv {
    fn new(name: &str) -> Self {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "playright-mcp-test-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { runtime_dir: dir }
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_playright")
    }

    fn spawn_mcp(&self, extra_args: &[&str]) -> McpClient {
        let mut cmd = StdCommand::new(Self::bin());
        cmd.arg("mcp")
            .args(extra_args)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("failed to spawn `playright mcp`");
        let stdin = child.stdin.take().expect("mcp stdin piped");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout piped"));
        McpClient {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        }
    }

    fn run_cli_json(&self, args: &[&str]) -> Value {
        let mut full = args.to_vec();
        full.push("--json");
        let out = StdCommand::new(Self::bin())
            .args(&full)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .output()
            .expect("failed to execute playright");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "playright {full:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!("invalid JSON from {full:?}: {e}\nstdout:\n{stdout}")
        })
    }
}

impl Drop for McpTestEnv {
    fn drop(&mut self) {
        let _ = StdCommand::new(Self::bin())
            .args(["daemon", "stop"])
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .output();
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
    }
}

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn send_notification(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        writeln!(stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        writeln!(stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        stdin.flush().unwrap();

        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "MCP server closed stdout unexpectedly while awaiting {method}");
        let resp: Value = serde_json::from_str(line.trim()).unwrap_or_else(|e| {
            panic!("invalid JSON-RPC response line for {method}: {e}\nline: {line}")
        });
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], id);
        resp
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error for tool {name}: {resp}"
        );
        let result = &resp["result"];
        assert_ne!(
            result.get("isError").and_then(Value::as_bool),
            Some(true),
            "tool {name} returned isError=true: {result}"
        );
        result.clone()
    }

    fn call_tool_json(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.call_tool(name, arguments);
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("expected text content from {name}: {result}"));
        serde_json::from_str(text).unwrap_or_else(|e| {
            panic!("expected JSON text from {name}: {e}\ntext:\n{text}")
        })
    }

    fn close_and_wait(mut self) -> std::process::ExitStatus {
        self.stdin.take();
        self.child.wait().expect("failed to wait for mcp child")
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_fixture_http_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let Ok(n) = socket.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&data).to_string();
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let cookie_hdr = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string())
                    .unwrap_or_default();

                let (status, extra_hdr, body) = if let Some(val) = target.strip_prefix("/set-cookie?v=") {
                    (
                        "200 OK",
                        format!("Set-Cookie: who={val}; Path=/\r\n"),
                        format!(
                            "<!doctype html><html><head><title>Set {val}</title></head>\
                             <body><h1>Set {val}</h1><button id=\"ok\">Continue</button></body></html>"
                        ),
                    )
                } else if target == "/echo-cookie" {
                    (
                        "200 OK",
                        String::new(),
                        format!(
                            "<!doctype html><html><head><title>Echo</title></head>\
                             <body><div id=\"cookie\">{cookie_hdr}</div>\
                             <button id=\"ping-btn\">Ping</button></body></html>"
                        ),
                    )
                } else {
                    (
                        "200 OK",
                        String::new(),
                        "<!doctype html><html><head><title>Home</title></head>\
                         <body><h1>PlayRight MCP</h1><button id=\"start\">Start</button></body></html>"
                            .to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                     {extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn mcp_stdio_initialize_tools_list_and_multi_session_tabs() {
    let base_url = start_fixture_http_server();
    let env = McpTestEnv::new("multi-session");
    let mut client = env.spawn_mcp(&["--engine", "chromium"]);

    // 1. Handshake: initialize + notifications/initialized + ping
    let init = client.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "integration-test", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "playright");

    client.send_notification("notifications/initialized", json!({}));

    let ping = client.request("ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    // 2. tools/list exposes session, tab, and automation tools
    let listed = client.request("tools/list", json!({}));
    let tools = listed["result"]["tools"]
        .as_array()
        .expect("tools/list must return an array");
    let tool_names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for required in [
        "browser_session_create",
        "browser_session_list",
        "browser_session_close",
        "browser_tab_new",
        "browser_tab_list",
        "browser_tab_select",
        "browser_tab_close",
        "browser_navigate",
        "browser_snapshot",
        "browser_click",
        "browser_fill",
        "browser_type",
        "browser_press",
        "browser_evaluate",
        "browser_screenshot",
        "browser_console",
        "browser_network",
    ] {
        assert!(
            tool_names.contains(&required),
            "missing MCP tool {required} in {tool_names:?}"
        );
    }

    // 3. Create two isolated sessions sharing one playrightd daemon
    let s1 = client.call_tool_json("browser_session_create", json!({ "name": "s1" }));
    assert_eq!(s1["session"], "s1");
    assert_eq!(s1["tab_id"], "tab-1");

    let s2 = client.call_tool_json("browser_session_create", json!({ "name": "s2" }));
    assert_eq!(s2["session"], "s2");

    let sessions_list = client.call_tool_json("browser_session_list", json!({}));
    assert_eq!(sessions_list["count"], 2);

    // 4. Navigate s1 tab-1 to set a cookie, open tab-2 in s1 -> shares cookie!
    client.call_tool(
        "browser_navigate",
        json!({
            "session": "s1",
            "url": format!("{base_url}/set-cookie?v=alpha")
        }),
    );

    let tab2 = client.call_tool_json(
        "browser_tab_new",
        json!({
            "session": "s1",
            "url": format!("{base_url}/echo-cookie")
        }),
    );
    assert_eq!(tab2["tab_id"], "tab-2");
    assert_eq!(tab2["active"], true);

    let tabs_s1 = client.call_tool_json("browser_tab_list", json!({ "session": "s1" }));
    assert_eq!(tabs_s1["count"], 2);

    let s1_tab2_cookie = client.call_tool(
        "browser_evaluate",
        json!({
            "session": "s1",
            "expression": "document.getElementById('cookie').textContent"
        }),
    );
    let s1_cookie_text = s1_tab2_cookie["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        s1_cookie_text.contains("who=alpha"),
        "sibling tab in same session must share cookies, got: {s1_cookie_text}"
    );

    // 5. Navigate isolated session s2 to /echo-cookie -> must NOT see s1's cookie!
    client.call_tool(
        "browser_navigate",
        json!({
            "session": "s2",
            "url": format!("{base_url}/echo-cookie")
        }),
    );
    let s2_cookie = client.call_tool(
        "browser_evaluate",
        json!({
            "session": "s2",
            "expression": "document.getElementById('cookie').textContent"
        }),
    );
    let s2_cookie_text = s2_cookie["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        !s2_cookie_text.contains("who=alpha"),
        "isolated session s2 must not leak s1 cookies, got: {s2_cookie_text}"
    );

    // 6. Switch active tab back to tab-1, snapshot, and capture screenshot as MCP image content
    let selected = client.call_tool_json(
        "browser_tab_select",
        json!({ "session": "s1", "tab_id": "tab-1" }),
    );
    assert_eq!(selected["tab_id"], "tab-1");

    let snap = client.call_tool("browser_snapshot", json!({ "session": "s1" }));
    let snap_text = snap["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        snap_text.contains("@1"),
        "expected PlayRight @N refs in browser_snapshot, got: {snap_text}"
    );

    let shot = client.call_tool("browser_screenshot", json!({ "session": "s1" }));
    assert_eq!(shot["content"][0]["type"], "image");
    assert!(
        shot["content"][0]["data"]
            .as_str()
            .is_some_and(|b64| !b64.is_empty()),
        "browser_screenshot must return non-empty base64 image data"
    );
    assert!(
        shot["content"][0]["mimeType"]
            .as_str()
            .is_some_and(|m| m.starts_with("image/")),
        "browser_screenshot must set image/* mimeType"
    );

    // 7. Close tab-2 explicitly, leave s1 & s2 open to verify EOF cleanup closes all remaining sessions
    let closed_tab = client.call_tool_json(
        "browser_tab_close",
        json!({ "session": "s1", "tab_id": "tab-2" }),
    );
    assert_eq!(closed_tab["closed"], true);
    assert_eq!(closed_tab["session_closed"], false);

    let status = client.close_and_wait();
    assert!(status.success(), "playright mcp should exit 0 on stdio EOF");

    // 8. Verify zero orphan MCP sessions remain in playrightd after stdio EOF
    let remaining = env.run_cli_json(&["sessions", "list"]);
    let empty_vec = Vec::new();
    let payload = remaining["data"]["payload"]
        .as_array()
        .unwrap_or(&empty_vec);
    assert!(
        payload.is_empty(),
        "expected zero orphan sessions after MCP stdio EOF, found: {remaining}"
    );
}
