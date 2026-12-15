//! `page.routeWebSocket()` and `context.routeWebSocket()` (issue #54): dual-engine E2E tests
//! covering Chromium and (on macOS) WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
const PROJECTS: &[&str] = &["chromium"];

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn write_ws_frame(socket: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(10 + payload.len());
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len < 65536 {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    socket.write_all(&frame)?;
    socket.flush()
}

fn read_ws_frame(socket: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 2];
    socket.read_exact(&mut hdr)?;
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let mut len = (hdr[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        socket.read_exact(&mut ext)?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        socket.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0u8; 4];
    if masked {
        socket.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; len];
    socket.read_exact(&mut payload)?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Ok((opcode, payload))
}

fn handle_ws_connection(mut socket: TcpStream, key: &str, protocol: Option<&str>) {
    let mut accept_input = String::from(key);
    accept_input.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = base64_encode(&sha1(accept_input.as_bytes()));

    let mut resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n"
    );
    if let Some(proto) = protocol {
        if let Some(first) = proto.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
            resp.push_str(&format!("Sec-WebSocket-Protocol: {first}\r\n"));
        }
    }
    resp.push_str("\r\n");
    if socket.write_all(resp.as_bytes()).is_err() {
        return;
    }
    let _ = socket.flush();

    loop {
        let Ok((opcode, payload)) = read_ws_frame(&mut socket) else {
            return;
        };
        match opcode {
            0x1 => {
                let text = String::from_utf8_lossy(&payload);
                let reply = format!("server:{text}");
                if write_ws_frame(&mut socket, 0x1, reply.as_bytes()).is_err() {
                    return;
                }
            }
            0x2 => {
                let mut reply = Vec::with_capacity(payload.len() + 1);
                reply.push(0xAA);
                reply.extend_from_slice(&payload);
                if write_ws_frame(&mut socket, 0x2, &reply).is_err() {
                    return;
                }
            }
            0x8 => {
                let _ = write_ws_frame(&mut socket, 0x8, &payload);
                return;
            }
            0x9 => {
                if write_ws_frame(&mut socket, 0xA, &payload).is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn start_http_and_ws_server() -> (String, String) {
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
                let head = String::from_utf8_lossy(&data).to_string();
                let mut ws_key: Option<String> = None;
                let mut ws_proto: Option<String> = None;
                let mut is_upgrade = false;
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        let k_lower = k.trim().to_ascii_lowercase();
                        let v_trim = v.trim();
                        if k_lower == "upgrade" && v_trim.eq_ignore_ascii_case("websocket") {
                            is_upgrade = true;
                        } else if k_lower == "sec-websocket-key" {
                            ws_key = Some(v_trim.to_string());
                        } else if k_lower == "sec-websocket-protocol" {
                            ws_proto = Some(v_trim.to_string());
                        }
                    }
                }

                if is_upgrade {
                    if let Some(key) = ws_key {
                        handle_ws_connection(socket, &key, ws_proto.as_deref());
                        return;
                    }
                }

                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();

                let (status, ctype, body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/page1" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>WS 1</title></head><body><h1>WS 1</h1></body></html>".to_vec(),
                    ),
                    "/page2" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>WS 2</title></head><body><h1>WS 2</h1></body></html>".to_vec(),
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", Vec::new()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes());
                let _ = socket.write_all(&body);
            });
        }
    });
    (format!("http://{addr}"), format!("ws://{addr}"))
}

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("pr-ws-route-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n",
                projects = PROJECTS
                    .iter()
                    .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
                    .collect::<String>()
            ),
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "6")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!(
                "no JSON report for {args:?}:\n{}{}",
                stdout,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.command(&["daemon", "stop"]).output();
        if let Some(root) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

fn assert_all_passed(report: &Value, expected_min: usize) {
    let passed = report["stats"]["passed"].as_u64().unwrap_or(0) as usize;
    let failed = report["stats"]["failed"].as_u64().unwrap_or(0);
    assert_eq!(failed, 0, "expected 0 failures, report:\n{report:#}");
    assert!(
        passed >= expected_min,
        "expected >= {expected_min} passed, got {passed}, report:\n{report:#}"
    );
}

#[test]
fn route_websocket_dual_engine_e2e() {
    let (http_base, ws_base) = start_http_and_ws_server();
    let env = RunnerEnv::new("e2e", &http_base);

    let spec = format!(
        r#"
import {{ test, expect }} from '@crewkit/playright';

const WS_BASE = '{ws_base}';

test('page.routeWebSocket: pure mock without server and LIFO priority', async ({{ page }}) => {{
  let matchedUrl = '';
  await page.routeWebSocket('**/mock-chat', (ws) => {{
    ws.onMessage(() => ws.send('older-route'));
  }});
  await page.routeWebSocket('**/mock-chat', (ws) => {{
    matchedUrl = ws.url();
    ws.send('welcome');
    ws.onMessage((msg) => {{
      if (msg === 'ping') ws.send('pong');
      else ws.send('mock:' + String(msg));
    }});
  }});

  await page.goto('/page1');

  const received = await page.evaluate((url) => new Promise<string[]>((resolve, reject) => {{
    const out: string[] = [];
    const ws = new WebSocket(url);
    ws.addEventListener('error', () => reject(new Error('unexpected ws error')));
    ws.addEventListener('open', () => {{
      ws.send('ping');
      ws.send('hello');
    }});
    ws.addEventListener('message', (ev) => {{
      out.push(String(ev.data));
      if (out.length === 3) {{
        ws.close(1000, 'done');
        resolve(out);
      }}
    }});
  }}), WS_BASE + '/mock-chat');

  expect(matchedUrl).toBe(WS_BASE + '/mock-chat');
  expect(received).toEqual(['welcome', 'pong', 'mock:hello']);
}});

test('page.routeWebSocket: connectToServer bidirectional modification and auto-forwarding', async ({{ page }}) => {{
  await page.routeWebSocket(/\/modified$/, (ws) => {{
    const server = ws.connectToServer();
    ws.onMessage((msg) => {{
      server.send('c2s:' + String(msg));
    }});
    server.onMessage((msg) => {{
      ws.send('s2c:' + String(msg));
    }});
  }});

  await page.routeWebSocket(/\/autoforward$/, (ws) => {{
    ws.connectToServer();
  }});

  await page.goto('/page1');

  const modResult = await page.evaluate((url) => new Promise<{{ protocol: string; reply: string }}>((resolve, reject) => {{
    const ws = new WebSocket(url, ['chat-v1']);
    ws.onerror = () => reject(new Error('ws error'));
    ws.onopen = () => ws.send('hi');
    ws.onmessage = (e) => {{
      const reply = String(e.data);
      const protocol = ws.protocol;
      ws.close();
      resolve({{ protocol, reply }});
    }};
  }}), WS_BASE + '/modified');

  expect(modResult.protocol).toBe('chat-v1');
  expect(modResult.reply).toBe('s2c:server:c2s:hi');

  const autoReply = await page.evaluate((url) => new Promise<string>((resolve, reject) => {{
    const ws = new WebSocket(url);
    ws.onerror = () => reject(new Error('ws error'));
    ws.onopen = () => ws.send('plain');
    ws.onmessage = (e) => {{
      ws.close();
      resolve(String(e.data));
    }};
  }}), WS_BASE + '/autoforward');

  expect(autoReply).toBe('server:plain');
}});

test('page.routeWebSocket: binary Buffer and ArrayBuffer frames (mock and connectToServer)', async ({{ page }}) => {{
  await page.routeWebSocket('**/bin-mock', (ws) => {{
    ws.onMessage((msg) => {{
      if (typeof msg !== 'string') {{
        const out = Buffer.from(msg.map((b) => b + 1));
        ws.send(out);
      }}
    }});
  }});

  await page.routeWebSocket('**/bin-server', (ws) => {{
    const server = ws.connectToServer();
    server.onMessage((msg) => {{
      if (typeof msg !== 'string') {{
        ws.send(Buffer.concat([msg, Buffer.from([0xFF])]));
      }}
    }});
  }});

  await page.goto('/page1');

  const mockBytes = await page.evaluate((url) => new Promise<number[]>((resolve, reject) => {{
    const ws = new WebSocket(url);
    ws.binaryType = 'arraybuffer';
    ws.onerror = () => reject(new Error('ws error'));
    ws.onopen = () => ws.send(new Uint8Array([1, 2, 3, 4]));
    ws.onmessage = (e) => {{
      const arr = Array.from(new Uint8Array(e.data as ArrayBuffer));
      ws.close();
      resolve(arr);
    }};
  }}), WS_BASE + '/bin-mock');

  expect(mockBytes).toEqual([2, 3, 4, 5]);

  const serverBytes = await page.evaluate((url) => new Promise<number[]>((resolve, reject) => {{
    const ws = new WebSocket(url);
    ws.binaryType = 'arraybuffer';
    ws.onerror = () => reject(new Error('ws error'));
    ws.onopen = () => ws.send(new Uint8Array([10, 20]));
    ws.onmessage = (e) => {{
      const arr = Array.from(new Uint8Array(e.data as ArrayBuffer));
      ws.close();
      resolve(arr);
    }};
  }}), WS_BASE + '/bin-server');

  // Rust server prepends 0xAA, route appends 0xFF.
  expect(serverBytes).toEqual([0xAA, 10, 20, 0xFF]);
}});

test('page.routeWebSocket: close(code, reason) in both directions', async ({{ page }}) => {{
  await page.routeWebSocket('**/server-close', (ws) => {{
    ws.onMessage(() => {{
      ws.close({{ code: 4001, reason: 'server-bye' }});
    }});
  }});

  let closedByPage: {{ code?: number; reason?: string }} = {{}};
  await page.routeWebSocket('**/client-close', (ws) => {{
    ws.onClose((code, reason) => {{
      closedByPage = {{ code, reason }};
    }});
  }});

  await page.goto('/page1');

  const serverCloseEv = await page.evaluate((url) => new Promise<{{ code: number; reason: string }}>((resolve) => {{
    const ws = new WebSocket(url);
    ws.onopen = () => ws.send('trigger');
    ws.onclose = (e) => resolve({{ code: e.code, reason: e.reason }});
  }}), WS_BASE + '/server-close');

  expect(serverCloseEv).toEqual({{ code: 4001, reason: 'server-bye' }});

  const clientCloseEv = await page.evaluate((url) => new Promise<{{ code: number; reason: string }}>((resolve) => {{
    const ws = new WebSocket(url);
    ws.onopen = () => ws.close(4002, 'client-bye');
    ws.onclose = (e) => resolve({{ code: e.code, reason: e.reason }});
  }}), WS_BASE + '/client-close');

  expect(clientCloseEv).toEqual({{ code: 4002, reason: 'client-bye' }});
  expect(closedByPage).toEqual({{ code: 4002, reason: 'client-bye' }});
}});

test('context.routeWebSocket, page precedence, and unmatched passthrough', async ({{ page, context }}) => {{
  await context.routeWebSocket((u) => u.pathname === '/shared', (ws) => {{
    ws.onMessage((msg) => ws.send('ctx:' + String(msg)));
  }});

  await page.routeWebSocket('**/shared', (ws) => {{
    ws.onMessage((msg) => ws.send('page:' + String(msg)));
  }});

  await page.goto('/page1');

  // Page route overrides context route on `page`.
  const pageReply = await page.evaluate((url) => new Promise<string>((resolve) => {{
    const ws = new WebSocket(url);
    ws.onopen = () => ws.send('one');
    ws.onmessage = (e) => {{ ws.close(); resolve(String(e.data)); }};
  }}), WS_BASE + '/shared');
  expect(pageReply).toBe('page:one');

  // Unmatched URL passes straight through to the real in-process WS server.
  const passthroughReply = await page.evaluate((url) => new Promise<string>((resolve, reject) => {{
    const ws = new WebSocket(url);
    ws.onerror = () => reject(new Error('passthrough ws error'));
    ws.onopen = () => ws.send('direct');
    ws.onmessage = (e) => {{ ws.close(); resolve(String(e.data)); }};
  }}), WS_BASE + '/unmatched-echo');
  expect(passthroughReply).toBe('server:direct');

  // New page in the same context inherits context.routeWebSocket.
  const page2 = await context.newPage();
  await page2.goto('/page2');
  const ctxReply = await page2.evaluate((url) => new Promise<string>((resolve) => {{
    const ws = new WebSocket(url);
    ws.onopen = () => ws.send('two');
    ws.onmessage = (e) => {{ ws.close(); resolve(String(e.data)); }};
  }}), WS_BASE + '/shared');
  expect(ctxReply).toBe('ctx:two');
  await page2.close();
}});
"#
    );

    env.write("tests/route_websocket.spec.ts", &spec);
    let report = env.test_json(&[]);
    assert_all_passed(&report, 5 * PROJECTS.len());
}
