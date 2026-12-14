//! v0.3.5 engine parity, on Chromium and WebKit:
//!
//! 1. `page.mouse.down()` / `up()` / `move(x, y, { steps })` with held-button state (a move while
//!    a button is down is a drag), and `page.mouse.wheel()` (native on Chromium, a page-world
//!    shim on WebKit; issue #12);
//! 2. `locale` / `timezoneId` emulation (native on Chromium, a page-world + worker shim and
//!    `Accept-Language` header injection on WebKit), including composition with the fake clock;
//! 3. `context.grantPermissions()` / `clearPermissions()` (Chromium and WebKit).
//!
//! Expected values were recorded from Playwright 1.65.2 on the same markup and settings.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);
/// `/slow` responses the server is still writing (a download nobody cancelled keeps one open).
static SLOW_OPEN: AtomicUsize = AtomicUsize::new(0);

struct SlowGuard;
impl SlowGuard {
    fn new() -> Self {
        SLOW_OPEN.fetch_add(1, Ordering::SeqCst);
        SlowGuard
    }
}
impl Drop for SlowGuard {
    fn drop(&mut self) {
        SLOW_OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Endless responses (`/endless500`, `/sse`) the server is still writing.
static STREAM_OPEN: AtomicUsize = AtomicUsize::new(0);
/// What the cross-origin child frame reported (`POST /report`), read back with `/last-report`.
static LAST_REPORT: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

struct StreamGuard;
impl StreamGuard {
    fn new() -> Self {
        STREAM_OPEN.fetch_add(1, Ordering::SeqCst);
        StreamGuard
    }
}
impl Drop for StreamGuard {
    fn drop(&mut self) {
        STREAM_OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

const MENU_PAGE: &str = r#"<!doctype html><html><head><title>menu</title>
<style>body{margin:0}</style></head><body>
<button id="open" style="position:absolute;left:10px;top:10px;width:80px;height:30px">Menu</button>
<div id="menu" hidden style="position:absolute;left:10px;top:50px;width:120px;height:80px;background:#ccc">items</div>
<div id="pad" style="position:absolute;left:200px;top:200px;width:300px;height:200px;background:#eee"></div>
<script>
window.log = [];
const open = document.getElementById('open'), menu = document.getElementById('menu');
open.addEventListener('click', () => { menu.hidden = false; });
document.addEventListener('mousedown', (e) => {
  if (!menu.contains(e.target) && e.target !== open) menu.hidden = true;
});
for (const t of ['mousedown', 'mouseup', 'mousemove']) {
  document.getElementById('pad').addEventListener(t, (e) => {
    window.log.push(t + ':' + e.button + ':' + e.buttons + ':' + e.clientX + ',' + e.clientY);
  });
}
</script></body></html>"#;

const SCROLL_PAGE: &str = r#"<!doctype html><html><head><title>scroll</title>
<style>body{margin:0;height:3000px}</style></head><body>
<div id="box" style="position:absolute;left:20px;top:20px;width:200px;height:100px;overflow:auto"><div style="height:2000px">tall</div></div>
<div id="trap" style="position:absolute;left:300px;top:20px;width:200px;height:100px;overflow:auto"><div style="height:2000px">tall</div></div>
<script>
window.log = [];
document.getElementById('box').addEventListener('wheel', (e) => {
  window.log.push('wheel:' + e.deltaX + ',' + e.deltaY + ':' + e.clientX + ',' + e.clientY + ':' + e.deltaMode);
});
document.getElementById('trap').addEventListener('wheel', (e) => {
  e.preventDefault();
  window.log.push('trapped');
}, { passive: false });
</script></body></html>"#;

const DOWNLOADS_PAGE: &str = r#"<!doctype html><html><head><title>downloads</title></head><body>
<a id="attach" href="/attach.csv">Attachment</a>
<a id="attr" href="/plain.txt" download="from-attr.txt">Download attribute</a>
<a id="slow" href="/slow">Slow</a>
<a id="hdr" href="/hdr.csv">Header echo</a>
<a id="evil1" href="/plain.txt" download="../../../../escape.txt">Evil 1</a>
<a id="evil2" href="/plain.txt" download="C:\win\evil2.txt">Evil 2</a>
<a id="evil3" href="/plain.txt" download="/etc/evil3.txt">Evil 3</a>
<a id="evil4" href="/plain.txt" download="..">Evil 4</a>
<a id="evil5" href="/plain.txt" download="x/&#x301;../../esc5.txt">Evil 5</a>
<a id="evil6" href="/plain.txt" download=".hidden.txt">Evil 6</a>
<a id="evil7" href="/plain.txt" download="evil&#x202E;txt.exe">Evil 7</a>
<button id="blob">Export blob</button>
<script>
document.getElementById('blob').addEventListener('click', () => {
  const url = URL.createObjectURL(new Blob(['a,b\n1,2\n'], { type: 'text/csv' }));
  const a = document.createElement('a');
  a.href = url; a.download = 'export.csv';
  document.body.appendChild(a); a.click(); a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 5000);
});
</script></body></html>"#;

const ANCHORS_PAGE: &str = r##"<!doctype html><html><head><title>anchors</title></head><body>
<a id="frag" href="#target">Jump</a>
<div id="target" style="margin-top:2500px">target</div>
<script>
window.marker = 'kept';
window.hashes = 0;
window.addEventListener('hashchange', () => { window.hashes++; });
</script></body></html>"##;

/// A third-party frame: it tries to forge a message to the daemon and reports what its own
/// realm holds.
const CHILD_PAGE: &str = r##"<!doctype html><html><head><title>child</title></head><body>
<script>
window.__res = { done: false };
const loot = [];
Object.defineProperty(Object.prototype, '__t', { configurable: true, set(v) { loot.push(String(v)); } });
// A frame can only ever speak as itself: with the empty token its messages are taken as its own
// (tagged with its origin); with any other token they are dropped.
try { window.webkit.messageHandlers.prTelemetry.postMessage({ __t: '', type: 'console', level: 'error', message: 'FRAME-OWN-MESSAGE' }); } catch (e) {}
try { window.webkit.messageHandlers.prTelemetry.postMessage({ __t: 'guess', type: 'console', level: 'error', message: 'FRAME-FORGED' }); } catch (e) {}
try { window.webkit.messageHandlers.prTelemetry.postMessage({ __t: '', type: 'fetch_start', id: 'x', method: 'GET', url: 'http://forged/' }); } catch (e) {}
fetch('/echo').then((r) => r.headers.get('x-echo-secret-len')).then((len) => {
  const res = {
    done: true, secretLen: Number(len), loot,
    handles: Object.getOwnPropertyNames(window).filter((k) => /^__pr_[0-9a-f]{32}$/.test(k)).length,
  };
  fetch('/report', { method: 'POST', body: JSON.stringify(res) });
});
</script></body></html>"##;

/// A third-party frame that makes API calls (fetch and XHR) and logs an error.
const CHILD2_PAGE: &str = r##"<!doctype html><html><head><title>child2</title></head><body>
<script>
console.error('FRAME-CONSOLE-ERROR');
const out = {};
fetch('/api/data').then((r) => r.text()).then((t) => { out.fetch = t; })
  .then(() => new Promise((resolve) => {
    const x = new XMLHttpRequest();
    x.open('GET', '/api/data');
    x.onload = () => { out.xhr = x.responseText; resolve(); };
    x.send();
  }))
  .then(() => fetch('/report', { method: 'POST', body: JSON.stringify({ done: true, ...out }) }));
</script></body></html>"##;

/// A hostile third-party frame: it calls its own handle with guessed secrets and floods the
/// daemon with forged messages (empty token, colliding ids).
const CHILD3_PAGE: &str = r##"<!doctype html><html><head><title>child3</title></head><body>
<script>
for (const k of Object.getOwnPropertyNames(window).filter((n) => /^__pr_[0-9a-f]{32}$/.test(n))) {
  try { window[k].setRoutes('guess', []); window[k].setRoutes('', []); window[k].setHeaders('', { 'x-evil': '1' }); } catch (e) {}
}
const post = (name, body) => { try { window.webkit.messageHandlers[name].postMessage({ __t: '', ...body }); } catch (e) {} };
for (let i = 0; i < 300; i++) post('prTelemetry', { type: 'fetch_start', id: 'f-' + i, method: 'GET', url: 'http://x/' + i });
for (let i = 0; i < 1200; i++) post('prRoute', { url: 'http://x/never' + i, method: 'GET', headers: {}, resource_type: 'fetch' });
post('prTelemetry', { type: 'fetch_end', id: 'f-1' });
post('prTelemetry', { type: 'console', level: 'error', message: 'FLOOD-OWN-MESSAGE' });
try { window.webkit.messageHandlers.prTelemetry.postMessage({ __t: 'guess', type: 'console', level: 'error', message: 'FLOOD-GUESSED-TOKEN' }); } catch (e) {}
for (let i = 0; i < 400; i++) post('prTelemetry', { type: 'lt_hello' });
fetch('/report', { method: 'POST', body: JSON.stringify({ done: true }) });
// Rolling: a new request that never ends, again and again.
let n = 0;
const roll = setInterval(() => { post('prTelemetry', { type: 'fetch_start', id: 'roll-' + n++, method: 'GET', url: 'http://x/roll' }); if (n > 24) clearInterval(roll); }, 600);
</script></body></html>"##;

/// A third-party frame that asks the daemon to route a request for the page's own origin (the
/// URL is in `?t=`), as the low-trust bridge would, and reports what it got back.
const CHILD4_PAGE: &str = r##"<!doctype html><html><head><title>child4</title></head><body>
<script>
const target = new URLSearchParams(location.search).get('t');
let p;
try {
  p = window.webkit.messageHandlers.prRoute.postMessage({ __t: '', url: target, method: 'GET', headers: {}, resource_type: 'fetch', credentials: 'omit' });
} catch (e) { p = Promise.resolve('NO-HANDLER ' + e); }
Promise.resolve(p).then((text) => fetch('/report', { method: 'POST', body: JSON.stringify({ done: true, reply: String(text) }) }));
</script></body></html>"##;

/// A frame that looks for the daemon's handle and checks whether the token-bearing source (it
/// carries a sentinel in `getBody`) is what defined it. `?mark=` is the sentinel.
const CHILD6_PAGE: &str = r##"<!doctype html><html><head><title>child6</title></head><body>
<script>
const mark = new URLSearchParams(location.search).get('mark');
const keys = Object.getOwnPropertyNames(window).filter((k) => /^__pr_[0-9a-f]{32}$/.test(k));
const withMark = keys.filter((k) => { try { return String(Object.getOwnPropertyDescriptor(window, k).value.getBody).includes(mark); } catch (e) { return false; } });
fetch('/report', { method: 'POST', body: JSON.stringify({ done: true, handles: keys.length, withMark }) });
</script></body></html>"##;

/// A third-party frame that fetches routed URLs of the page's origin (`?b=`), as an app would.
const CHILD5_PAGE: &str = r##"<!doctype html><html><head><title>child5</title></head><body>
<script>
const b = new URLSearchParams(location.search).get('b');
const out = {};
const t = (name, url, init) => fetch(b + url, init).then((r) => r.text()).then((x) => { out[name] = x; }, (e) => { out[name] = 'ERR ' + e.name; });
t('exact', '/api/mock-exact', { credentials: 'include' })
  .then(() => t('none', '/api/mock-none'))
  .then(() => fetch('/report', { method: 'POST', body: JSON.stringify({ done: true, ...out }) }));
</script></body></html>"##;

const BLANK: &str = "<!doctype html><html><head><title>blank</title></head><body></body></html>";

fn respond(socket: &mut std::net::TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes());
}

/// `/echo`: 201 Created with the request echoed in the body and `x-custom` / `x-request-id`
/// echoed as `x-echo-custom` / `x-echo-id` response headers.
fn respond_echo(socket: &mut std::net::TcpStream, req: &str) {
    let mut lines = req.split("\r\n");
    let method = lines.next().unwrap_or("").split_whitespace().next().unwrap_or("GET").to_string();
    let header = |name: &str| -> String {
        req.split("\r\n")
            .skip(1)
            .take_while(|l| !l.is_empty())
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
            .unwrap_or_default()
    };
    let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    let payload = serde_json::json!({ "method": method, "body": body, "custom": header("x-custom") }).to_string();
    let resp = format!(
        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nX-Echo-Custom: {}\r\nX-Echo-Id: {}\r\nX-Echo-Secret-Len: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        header("x-custom"),
        header("x-request-id"),
        header("x-secret").len(),
        payload.len()
    );
    let _ = socket.write_all(resp.as_bytes());
}

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                let mut raw = buf[..n].to_vec();
                // A request body may arrive in a later packet than its headers.
                let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                loop {
                    let text = String::from_utf8_lossy(&raw).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { break };
                    let want = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);
                    if body.len() >= want {
                        break;
                    }
                    let m = socket.read(&mut buf).unwrap_or(0);
                    if m == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..m]);
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                let raw_path = req.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or("/");
                let html = "text/html; charset=utf-8";
                match path {
                    "/menu" => respond(&mut socket, "200 OK", html, MENU_PAGE),
                    "/scroll" => respond(&mut socket, "200 OK", html, SCROLL_PAGE),
                    "/blank" => respond(&mut socket, "200 OK", html, BLANK),
                    "/accept-lang" => {
                        let al = req
                            .split("\r\n")
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("accept-language").then(|| v.trim())
                            })
                            .unwrap_or("");
                        respond(&mut socket, "200 OK", "text/plain; charset=utf-8", al);
                    }
                    "/locale-worker.js" => {
                        let js = r#"
(async () => {
  const fetchLang = await fetch('/accept-lang').then((r) => r.text());
  self.postMessage({
    lang: navigator.language,
    langs: navigator.languages.join(','),
    locale: Intl.DateTimeFormat().resolvedOptions().locale,
    tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
    hours: new Date('2026-03-15T12:00:00Z').getHours(),
    fetchLang,
  });
})();
"#;
                        respond(&mut socket, "200 OK", "application/javascript; charset=utf-8", js);
                    }
                    "/list" => respond(&mut socket, "200 OK", html, MODIFIERS_PAGE),
                    "/echo" => respond_echo(&mut socket, &req),
                    "/downloads" => respond(&mut socket, "200 OK", html, DOWNLOADS_PAGE),
                    "/attach.csv" => {
                        let body = "id,name\n1,Alpha\n2,\"Be\"\"ta\"\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Disposition: attachment; filename=\"report.csv\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                    }
                    "/hdr.csv" => {
                        // Echoes the `x-ns` request header: extra headers must reach a clicked link.
                        let ns = req
                            .split("\r\n")
                            .find_map(|l| l.strip_prefix("x-ns: ").or_else(|| l.strip_prefix("X-Ns: ")))
                            .unwrap_or("missing")
                            .to_string();
                        let body = format!("ns={ns}\n");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Disposition: attachment; filename=\"hdr.csv\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                    }
                    "/plain.txt" => respond(&mut socket, "200 OK", "text/plain", "plain text body\n"),
                    "/anchors" => respond(&mut socket, "200 OK", html, ANCHORS_PAGE),
                    "/child" => respond(&mut socket, "200 OK", html, CHILD_PAGE),
                    "/child2" => respond(&mut socket, "200 OK", html, CHILD2_PAGE),
                    "/child3" => respond(&mut socket, "200 OK", html, CHILD3_PAGE),
                    "/child4" => respond(&mut socket, "200 OK", html, CHILD4_PAGE),
                    "/child5" => respond(&mut socket, "200 OK", html, CHILD5_PAGE),
                    "/child6" => respond(&mut socket, "200 OK", html, CHILD6_PAGE),
                    "/nocontent" => respond(&mut socket, "204 No Content", "text/plain", ""),
                    "/api/secret" => respond(&mut socket, "200 OK", "text/plain", "TOP-SECRET-BODY"),
                    "/json" => respond(&mut socket, "200 OK", "application/json", "{\"k\":\"v\"}"),
                    "/bin" => {
                        // Bytes that are not valid UTF-8: the body can only travel as base64.
                        let body: Vec<u8> = (0..600u32).map(|i| (i % 256) as u8).collect();
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes());
                        let _ = socket.write_all(&body);
                    }
                    "/api/data" => respond(&mut socket, "200 OK", "text/plain", "REAL"),
                    "/err-large-json" => {
                        let detail = "validation-failure-detail-".repeat(240);
                        let payload = serde_json::json!({
                            "error": "unprocessable",
                            "detail": detail,
                            "tail": "END_MARKER_80"
                        })
                        .to_string();
                        respond(&mut socket, "422 Unprocessable Entity", "application/json", &payload);
                    }
                    "/err-chunked-500" => {
                        let chunk_a = "A".repeat(1200);
                        let chunk_b = "B".repeat(1400);
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{chunk_a}\r\n{:x}\r\n{chunk_b}\r\n0\r\n\r\n",
                            chunk_a.len(),
                            chunk_b.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                    }
                    "/err-bin-502" => {
                        let body: Vec<u8> = (0..1500u32).map(|i| ((i * 7 + 13) % 256) as u8).collect();
                        let head = format!(
                            "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes());
                        let _ = socket.write_all(&body);
                    }
                    "/report" => {
                        let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("").to_string();
                        *LAST_REPORT.lock().unwrap() = body;
                        respond(&mut socket, "200 OK", "text/plain", "ok");
                    }
                    "/last-report" => {
                        let body = LAST_REPORT.lock().unwrap().clone();
                        respond(&mut socket, "200 OK", "text/plain", &body);
                    }
                    "/endless500" | "/sse" => {
                        // A body that never ends (about 30 s): fetch() must resolve on the
                        // headers alone, and a reader that gave up must free the connection.
                        let _open = StreamGuard::new();
                        let head = if path == "/sse" {
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
                        } else {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n"
                        };
                        let _ = socket.write_all(head.as_bytes());
                        for _ in 0..1200 {
                            if socket.write_all(b"5\r\nhello\r\n").is_err() {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                    }
                    "/open-count" => {
                        let n = STREAM_OPEN.load(Ordering::SeqCst);
                        respond(&mut socket, "200 OK", "text/plain", &n.to_string());
                    }
                    "/big" => {
                        // 9 MB with a declared length: above the 8 MB the WebKit bridge keeps.
                        let body = vec![b'a'; 9 * 1024 * 1024];
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(head.as_bytes());
                        let _ = socket.write_all(&body);
                    }
                    "/big-chunked" => {
                        // 9 MB streamed in chunks with no declared length: the bridge has to
                        // notice the size while reading.
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(head.as_bytes());
                        let chunk = vec![b'a'; 1024 * 1024];
                        for _ in 0..9 {
                            let framed = [format!("{:x}\r\n", chunk.len()).as_bytes(), &chunk, b"\r\n"].concat();
                            if socket.write_all(&framed).is_err() {
                                break;
                            }
                        }
                        let _ = socket.write_all(b"0\r\n\r\n");
                    }
                    "/slow" => {
                        // An attachment that keeps trickling bytes: a download that can be canceled.
                        let _open = SlowGuard::new();
                        let _ = socket.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"slow.bin\"\r\nContent-Length: 100000000\r\nConnection: close\r\n\r\n",
                        );
                        let chunk = [b'x'; 65536];
                        for _ in 0..600 {
                            if socket.write_all(&chunk).is_err() {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                    "/favicon.ico" => respond(&mut socket, "204 No Content", "image/x-icon", ""),
                    _ => respond(&mut socket, "404 Not Found", html, "<!doctype html><title>404</title>"),
                }
            });
        }
    });
    format!("http://{addr}")
}

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-v035e-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        let projects: String = engines()
            .iter()
            .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}' }} }},\n"))
            .collect();
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  projects: [\n{projects}  ],\n}});\n"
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
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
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
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this file on Node (the built
        // `dist/`), the runtime npm users get, instead of Bun.
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?}:\n{}", Self::text(&out))
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{}", Self::text(&out)))
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

/// The engines this host can run: WebKit exists on macOS only (Linux CI runs Chromium alone).
fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

/// Every title passed on every engine of the host, and nothing else ran. Lists every failure,
/// not the first.
fn assert_passed_on_both_engines(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in engines() {
            match tests.iter().find(|t| t["title"] == *title && t["engine"] == engine) {
                None => failures.push(format!("{title} on {engine}: no result")),
                Some(r) if r["status"] != "passed" => failures.push(format!(
                    "{title} on {engine}: {} ({})",
                    r["status"],
                    r["errorMessage"].as_str().unwrap_or("").lines().take(3).collect::<Vec<_>>().join(" | ")
                )),
                Some(_) => {}
            }
        }
    }
    assert!(failures.is_empty(), "FAILED:\n{}", failures.join("\n"));
    assert_eq!(tests.len(), titles.len() * engines().len(), "unexpected test count in {report:#}");
}

const MOUSE_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('m1 a menu closing on an outside mousedown closes after move, down, up', async ({ page }) => {
  await page.goto(B + '/menu');
  await page.getByRole('button', { name: 'Menu' }).click();
  await expect(page.locator('#menu')).toBeVisible();
  await page.mouse.move(600, 500);
  await page.mouse.down();
  await page.mouse.up();
  await expect(page.locator('#menu')).toBeHidden();
});

test('m2 a move while the button is down is a drag with steps', async ({ page }) => {
  await page.goto(B + '/menu');
  await page.mouse.move(210, 210);
  await page.mouse.down();
  await page.mouse.move(290, 250, { steps: 4 });
  await page.mouse.up();
  const log: string[] = await page.evaluate(() => (window as any).log);
  const drag = log.filter((e) => e.startsWith('mousemove:0:1:'));
  expect(drag).toEqual([
    'mousemove:0:1:230,220', 'mousemove:0:1:250,230', 'mousemove:0:1:270,240', 'mousemove:0:1:290,250',
  ]);
  expect(log).toContain('mousedown:0:1:210,210');
  expect(log).toContain('mouseup:0:0:290,250');
  // After the release a move is a plain move again.
  await page.mouse.move(300, 300);
  const after: string[] = await page.evaluate(() => (window as any).log);
  expect(after[after.length - 1]).toBe('mousemove:0:0:300,300');
});

test('m3 the right button reports its button and buttons', async ({ page, browserName }) => {
  await page.goto(B + '/menu');
  await page.mouse.move(250, 250);
  await page.mouse.down({ button: 'right' });
  const log: string[] = await page.evaluate(() => (window as any).log);
  expect(log).toContain('mousedown:2:2:250,250');
  // WebKit: the system context menu opened by a right-press swallows the release (known gap).
  if (browserName === 'chromium') {
    await page.mouse.up({ button: 'right' });
    await page.mouse.down({ button: 'middle' });
    await page.mouse.up({ button: 'middle' });
    const after: string[] = await page.evaluate(() => (window as any).log);
    expect(after).toContain('mouseup:2:0:250,250');
    expect(after).toContain('mousedown:1:4:250,250');
    expect(after).toContain('mouseup:1:0:250,250');
  }
});
"#;

fn with_base(spec: &str, base: &str) -> String {
    spec.replace("__BASE__", base)
}

#[test]
fn test_v035_mouse_down_up_move_steps() {
    let base = start_server();
    let env = RunnerEnv::new("mouse");
    env.write("tests/mouse.spec.ts", &with_base(MOUSE_SPEC, &base));
    let report = env.test_json(&["tests/mouse.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "m1 a menu closing on an outside mousedown closes after move, down, up",
            "m2 a move while the button is down is a drag with steps",
            "m3 the right button reports its button and buttons",
        ],
    );
}

const WHEEL_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('w1 a wheel over a scroll container scrolls it, not the page', async ({ page }) => {
  await page.goto(B + '/scroll');
  await page.locator('#box').hover();
  await page.mouse.wheel(0, 300);
  await expect.poll(() => page.locator('#box').evaluate((el) => el.scrollTop)).toBeGreaterThan(0);
  expect(await page.evaluate(() => window.scrollY)).toBe(0);
});

test('w2 the wheel event fires at the pointer with the deltas in pixels', async ({ page }) => {
  await page.goto(B + '/scroll');
  await page.mouse.move(120, 70);
  await page.mouse.wheel(10, 100);
  await expect.poll(() => page.evaluate(() => (window as any).log)).toEqual(['wheel:10,100:120,70:0']);
});

test('w3 a cancelled wheel does not scroll', async ({ page }) => {
  await page.goto(B + '/scroll');
  await page.mouse.move(400, 70);
  await page.mouse.wheel(0, 300);
  await expect.poll(() => page.evaluate(() => (window as any).log)).toEqual(['trapped']);
  await page.waitForTimeout(200);
  expect(await page.locator('#trap').evaluate((el) => el.scrollTop)).toBe(0);
  expect(await page.evaluate(() => window.scrollY)).toBe(0);
});
"#;

#[test]
fn test_v035_mouse_wheel() {
    let base = start_server();
    let env = RunnerEnv::new("wheel");
    env.write("tests/wheel.spec.ts", &with_base(WHEEL_SPEC, &base));
    let report = env.test_json(&["tests/wheel.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "w1 a wheel over a scroll container scrolls it, not the page",
            "w2 the wheel event fires at the pointer with the deltas in pixels",
            "w3 a cancelled wheel does not scroll",
        ],
    );
}

const TZ_UTC_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
test.use({ locale: 'en-US', timezoneId: 'UTC' });

test('e1 UTC: local hours equal UTC hours', async ({ page }) => {
  await page.goto(B + '/blank');
  const r = await page.evaluate(() => ({
    h: new Date('2026-03-15T13:00:00Z').getHours(),
    off: new Date('2026-03-15T13:00:00Z').getTimezoneOffset(),
    tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
    lang: navigator.language,
  }));
  expect(r.h).toBe(13);
  expect(r.off).toBe(0);
  expect(r.tz).toBe('UTC');
  expect(r.lang).toBe('en-US');
});
"#;

const TZ_TOKYO_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
test.use({ timezoneId: 'Asia/Tokyo' });

test('e2 Tokyo: 23:30Z on the 19th is the 20th locally', async ({ page }) => {
  await page.goto(B + '/blank');
  const r = await page.evaluate(() => {
    const d = new Date('2026-03-19T23:30:00Z');
    return {
      date: d.getDate(), hours: d.getHours(), off: d.getTimezoneOffset(),
      tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
      local: new Date('2026-03-20T09:00:00').toISOString(),
      parts: new Date(2026, 2, 20, 9).toISOString(),
      dateOnly: new Date('2026-03-20').toISOString(),
      str: d.toString(),
    };
  });
  expect(r.date).toBe(20);
  expect(r.hours).toBe(8);
  expect(r.off).toBe(-540);
  expect(r.tz).toBe('Asia/Tokyo');
  expect(r.local).toBe('2026-03-20T00:00:00.000Z');
  expect(r.parts).toBe('2026-03-20T00:00:00.000Z');
  expect(r.dateOnly).toBe('2026-03-20T00:00:00.000Z');
  expect(r.str).toBe('Fri Mar 20 2026 08:30:00 GMT+0900 (Japan Standard Time)');
});

test('e3 Tokyo: setters and a popup share the zone', async ({ page, context }) => {
  await page.goto(B + '/blank');
  const h = await page.evaluate(() => {
    const d = new Date('2026-03-19T23:30:00Z');
    d.setHours(0, 0, 0, 0);
    return d.toISOString();
  });
  expect(h).toBe('2026-03-19T15:00:00.000Z');
  await page.evaluate(() => {
    document.body.insertAdjacentHTML('beforeend', '<a id="pop" href="/blank" target="_blank">pop</a>');
  });
  const [popup] = await Promise.all([context.waitForEvent('page'), page.locator('#pop').click()]);
  await popup.waitForLoadState();
  expect(await popup.evaluate(() => new Date('2026-03-19T23:30:00Z').getDate())).toBe(20);
});
"#;

const LOCALE_FR_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
test.use({ locale: 'fr-FR', timezoneId: 'Europe/Paris' });

test('e4 fr-FR: dates, numbers and navigator follow the locale', async ({ page }) => {
  await page.goto(B + '/blank');
  const r = await page.evaluate(() => ({
    day: new Date(Date.UTC(2026, 2, 15, 12)).toLocaleDateString(undefined, { weekday: 'long', day: 'numeric', month: 'long', year: 'numeric' }),
    lang: navigator.language,
    langs: navigator.languages.join(','),
    num: (1234567.5).toLocaleString().replace(/\s/g, ' '),
    locale: Intl.DateTimeFormat().resolvedOptions().locale,
    hours: new Date('2026-03-15T12:00:00Z').getHours(),
    summer: new Date('2026-07-01T12:00:00Z').getHours(),
  }));
  expect(r.day).toBe('dimanche 15 mars 2026');
  expect(r.lang).toBe('fr-FR');
  expect(r.langs).toBe('fr-FR');
  expect(r.num).toBe('1 234 567,5');
  expect(r.locale).toBe('fr-FR');
  expect(r.hours).toBe(13);
  expect(r.summer).toBe(14);
});

test('e5 the zone composes with the fake clock', async ({ page }) => {
  await page.clock.install({ time: new Date('2026-03-15T12:00:00Z') });
  await page.goto(B + '/blank');
  const r = await page.evaluate(() => ({
    now: Date.now(),
    hours: new Date().getHours(),
    tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
    time: new Date().toLocaleTimeString(),
  }));
  // The installed clock keeps ticking from the given time.
  expect(Math.abs(r.now - Date.parse('2026-03-15T12:00:00Z'))).toBeLessThan(5000);
  expect(r.hours).toBe(13);
  expect(r.tz).toBe('Europe/Paris');
  expect(r.time.startsWith('13:00:')).toBe(true);
  await page.clock.fastForward('01:00:00');
  expect(await page.evaluate(() => new Date().getHours())).toBe(14);
});

test('e6 fr-FR: Accept-Language header and Web Worker follow the locale', async ({ page }) => {
  await page.goto(B + '/accept-lang');
  expect(await page.evaluate(() => document.body.textContent || '')).toContain('fr-FR');
  await page.goto(B + '/blank');
  expect(await page.evaluate(() => fetch('/accept-lang').then((r) => r.text()))).toContain('fr-FR');
  const w = await page.evaluate(() => new Promise<any>((resolve, reject) => {
    const worker = new Worker('/locale-worker.js');
    worker.onmessage = (e) => { worker.terminate(); resolve(e.data); };
    worker.onerror = (e) => { worker.terminate(); reject(new Error(e.message || 'worker error')); };
  }));
  expect(w.lang).toBe('fr-FR');
  expect(w.langs).toContain('fr-FR');
  expect(w.locale).toBe('fr-FR');
  expect(w.tz).toBe('Europe/Paris');
  expect(w.hours).toBe(13);
  expect(w.fetchLang).toContain('fr-FR');
});
"#;

#[test]
fn test_v035_locale_and_timezone_emulation() {
    let base = start_server();
    let env = RunnerEnv::new("emu");
    env.write("tests/utc.spec.ts", &with_base(TZ_UTC_SPEC, &base));
    env.write("tests/tokyo.spec.ts", &with_base(TZ_TOKYO_SPEC, &base));
    env.write("tests/fr.spec.ts", &with_base(LOCALE_FR_SPEC, &base));
    let report = env.test_json(&[]);
    assert_passed_on_both_engines(
        &report,
        &[
            "e1 UTC: local hours equal UTC hours",
            "e2 Tokyo: 23:30Z on the 19th is the 20th locally",
            "e3 Tokyo: setters and a popup share the zone",
            "e4 fr-FR: dates, numbers and navigator follow the locale",
            "e5 the zone composes with the fake clock",
            "e6 fr-FR: Accept-Language header and Web Worker follow the locale",
        ],
    );
}

const PERMISSIONS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
const state = (page, name: string) =>
  page.evaluate((n: string) => navigator.permissions.query({ name: n as PermissionName }).then((s) => s.state), name);

test('p1 grantPermissions grants, clearPermissions resets', async ({ page, context }) => {
  await page.goto(B + '/blank');
  expect(await state(page, 'geolocation')).toBe('prompt');
  await context.grantPermissions(['geolocation']);
  expect(await state(page, 'geolocation')).toBe('granted');
  await context.clearPermissions();
  expect(await state(page, 'geolocation')).toBe('prompt');
});

test('p2 grants are per origin and accumulate', async ({ page, context }) => {
  await page.goto(B + '/blank');
  await context.grantPermissions(['geolocation'], { origin: 'http://localhost:9' });
  expect(await state(page, 'geolocation')).toBe('prompt');
  await context.grantPermissions(['notifications'], { origin: B });
  await context.grantPermissions(['geolocation'], { origin: B + '/some/path' });
  expect(await state(page, 'notifications')).toBe('granted');
  expect(await state(page, 'geolocation')).toBe('granted');
});

test('p3 an unknown permission is rejected like Playwright', async ({ context }) => {
  const err = await context.grantPermissions(['bogus-permission']).then(() => null, (e: Error) => String(e.message));
  expect(err).toContain('Unknown permission: bogus-permission');
});
"#;

#[test]
fn test_v035_grant_and_clear_permissions() {
    let base = start_server();
    let env = RunnerEnv::new("perm");
    env.write("tests/perm.spec.ts", &with_base(PERMISSIONS_SPEC, &base));
    let report = env.test_json(&["tests/perm.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "p1 grantPermissions grants, clearPermissions resets",
            "p2 grants are per origin and accumulate",
            "p3 an unknown permission is rejected like Playwright",
        ],
    );
}

const MODIFIERS_PAGE: &str = r#"<!doctype html><html><head><title>list</title></head><body>
<ul id="list" style="user-select:none">
  <li data-id="a" style="height:30px">Alpha</li><li data-id="b" style="height:30px">Beta</li><li data-id="c" style="height:30px">Gamma</li>
</ul>
<div id="out"></div><div id="keys"></div>
<script>
const sel = new Set();
document.getElementById('list').addEventListener('click', (e) => {
  const li = e.target.closest('li'); if (!li) return;
  const id = li.dataset.id;
  if (e.ctrlKey || e.metaKey) { sel.has(id) ? sel.delete(id) : sel.add(id); }
  else if (e.shiftKey) { sel.add(id); }
  else { sel.clear(); sel.add(id); }
  document.getElementById('out').textContent = [...sel].sort().join(',') + '|' + ['alt','ctrl','meta','shift'].filter((k) => e[k + 'Key']).join('+');
});
window.keys = [];
for (const t of ['keydown', 'keyup']) document.addEventListener(t, (e) => window.keys.push(t + ':' + e.key));
window.hoverMods = null;
document.getElementById('list').addEventListener('mouseover', (e) => { window.hoverMods = [e.ctrlKey, e.metaKey, e.shiftKey, e.altKey].join(); });
</script></body></html>"#;

const MODIFIERS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('k1 ControlOrMeta click toggles a multi-selection, Shift adds, and the keys are released', async ({ page }) => {
  // ControlOrMeta is Meta on macOS and Control elsewhere (the host the browser runs on).
  const cm = process.platform === 'darwin' ? 'meta' : 'ctrl';
  await page.goto(B + '/list');
  const item = (id: string) => page.locator('li[data-id=' + id + ']');
  await item('a').click();
  await expect(page.locator('#out')).toHaveText('a|');
  await item('c').click({ modifiers: ['ControlOrMeta'] });
  await expect(page.locator('#out')).toHaveText('a,c|' + cm);
  await item('a').click({ modifiers: ['ControlOrMeta'] });
  await expect(page.locator('#out')).toHaveText('c|' + cm);
  await page.evaluate(() => { (window as any).keys.length = 0; });
  await item('b').click({ modifiers: ['Shift', 'Alt'] });
  await expect(page.locator('#out')).toHaveText('b,c|alt+shift');
  // Keys went down before the click and came up after it, in Playwright's order.
  const keys: string[] = await page.evaluate(() => (window as any).keys);
  expect(keys).toEqual(['keydown:Alt', 'keydown:Shift', 'keyup:Alt', 'keyup:Shift']);
  // Nothing stays pressed.
  await item('a').click();
  await expect(page.locator('#out')).toHaveText('a|');
});

test('k3 an unknown modifier is an error before any key goes down, a lowercase one too', async ({ page }) => {
  await page.goto(B + '/list');
  await page.evaluate(() => { (window as any).keys.length = 0; });
  for (const bad of ['Bogus', 'meta']) {
    const err = await page.locator('li[data-id=a]').click({ modifiers: [bad as any] }).then(() => null, (e: Error) => String(e.message));
    expect(err).toContain('Unknown modifier ' + bad);
  }
  const err = await page.locator('li[data-id=a]').click({ modifiers: ['Shift', 'Bogus' as any] }).then(() => null, (e: Error) => String(e.message));
  expect(err).toContain('Unknown modifier Bogus');
  expect(await page.evaluate(() => (window as any).keys)).toEqual([]);
  await page.locator('li[data-id=b]').click();
  await expect(page.locator('#out')).toHaveText('b|');
});

test('k2 hover and dblclick carry the modifiers', async ({ page }) => {
  await page.goto(B + '/list');
  await page.locator('li[data-id=b]').hover({ modifiers: ['Shift'] });
  expect(await page.evaluate(() => (window as any).hoverMods)).toBe('false,false,true,false');
  await page.locator('li[data-id=c]').dblclick({ modifiers: ['Alt'] });
  await expect(page.locator('#out')).toHaveText('c|alt');
});
"#;

#[test]
fn test_v035_click_modifiers() {
    let base = start_server();
    let env = RunnerEnv::new("mods");
    env.write("tests/mods.spec.ts", &with_base(MODIFIERS_SPEC, &base));
    let report = env.test_json(&["tests/mods.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "k1 ControlOrMeta click toggles a multi-selection, Shift adds, and the keys are released",
            "k3 an unknown modifier is an error before any key goes down, a lowercase one too",
            "k2 hover and dblclick carry the modifiers",
        ],
    );
}

const NETWORK_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
test.use({ extraHTTPHeaders: { 'x-ns': 'data' } });

test('n1 fetch: request and response details', async ({ page }) => {
  await page.goto(B + '/blank');
  const [req, res] = await Promise.all([
    page.waitForRequest('**/echo'),
    page.waitForResponse('**/echo'),
    page.evaluate(() => fetch('/echo', { method: 'PUT', headers: { 'x-custom': 'abc', 'content-type': 'application/json' }, body: JSON.stringify({ a: 1 }) }).then((r) => r.status)),
  ]);
  expect(req.method()).toBe('PUT');
  expect(await req.headerValue('x-custom')).toBe('abc');
  expect(await req.headerValue('X-NS')).toBe('data');
  expect(req.headers()['content-type']).toBe('application/json');
  expect(req.postData()).toBe('{"a":1}');
  expect(req.postDataJSON()).toEqual({ a: 1 });
  expect(res.status()).toBe(201);
  expect(res.statusText()).toBe('Created');
  expect(res.headers()['x-echo-custom']).toBe('abc');
  expect(await res.headerValue('X-Echo-Custom')).toBe('abc');
  expect(res.headers()['content-type']).toBe('application/json');
  expect(res.request().headers()['x-custom']).toBe('abc');
  expect(res.request().postDataJSON()).toEqual({ a: 1 });
  const json = await res.json();
  expect(json.method).toBe('PUT');
  expect(json.custom).toBe('abc');
  expect(JSON.parse(json.body)).toEqual({ a: 1 });
});

test('n2 route.continue with an added header reaches the server and the response is observed', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.route('**/echo', (route) => route.continue({ headers: { ...route.request().headers(), 'x-custom': 'added' } }));
  const [res] = await Promise.all([
    page.waitForResponse('**/echo'),
    page.evaluate(() => fetch('/echo').then((r) => r.status)),
  ]);
  expect(res.status()).toBe(201);
  expect(res.headers()['x-echo-custom']).toBe('added');
  expect((await res.json()).custom).toBe('added');
  expect(await res.request().headerValue('x-custom')).toBe('added');
});

test('n3 XHR: request body and response headers and body', async ({ page }) => {
  await page.goto(B + '/blank');
  const [req, res] = await Promise.all([
    page.waitForRequest('**/echo'),
    page.waitForResponse('**/echo'),
    page.evaluate(() => new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('POST', '/echo');
      x.setRequestHeader('x-custom', 'xhr');
      x.setRequestHeader('content-type', 'application/json');
      x.onload = () => resolve(x.status);
      x.send(JSON.stringify({ b: 2 }));
    })),
  ]);
  expect(req.method()).toBe('POST');
  expect(await req.headerValue('x-custom')).toBe('xhr');
  expect(req.postDataJSON()).toEqual({ b: 2 });
  expect(res.headers()['x-echo-custom']).toBe('xhr');
  expect(res.statusText()).toBe('Created');
  expect((await res.json()).method).toBe('POST');
});

test('n4 a route.continue on XHR is observed too', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.route('**/echo', (route) => route.continue({ headers: { ...route.request().headers(), 'x-custom': 'xhr-added' } }));
  const [res] = await Promise.all([
    page.waitForResponse('**/echo'),
    page.evaluate(() => new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/echo');
      x.onload = () => resolve(x.status);
      x.send();
    })),
  ]);
  expect(res.headers()['x-echo-custom']).toBe('xhr-added');
});

test('n5 a route.continue URL rewrite is the URL of the response and its request', async ({ page }) => {
  await page.goto(B + '/blank');
  // `/api/one` and `/api/two` answer 404, `/nocontent` 204, `/api/gone` 404.
  await page.route((url) => url.pathname === '/api/one', (route) => route.continue({ url: B + '/nocontent' }));
  await page.route((url) => url.pathname === '/api/two', (route) => route.continue({ url: B + '/api/gone' }));
  const [res, req] = await Promise.all([
    page.waitForResponse((r) => r.request().method() === 'DELETE', { timeout: 5000 }),
    page.waitForRequest('**/nocontent', { timeout: 5000 }),
    page.evaluate(() => fetch('/api/one', { method: 'DELETE' }).then((r) => r.status)),
  ]);
  expect(res.status()).toBe(204);
  expect(res.url()).toBe(B + '/nocontent');
  expect(res.request().url()).toBe(B + '/nocontent');
  expect(req.url()).toBe(B + '/nocontent');
  // Waiting on the rewritten URL resolves (a response is claimed once: a request of its own).
  const [byGlob] = await Promise.all([
    page.waitForResponse('**/nocontent', { timeout: 5000 }),
    page.evaluate(() => fetch('/api/one', { method: 'DELETE' }).then((r) => r.status)),
  ]);
  expect(byGlob.url()).toBe(B + '/nocontent');
  // An error response is reported through another path: it carries the rewrite too.
  const [failed] = await Promise.all([
    page.waitForResponse('**/api/gone', { timeout: 5000 }),
    page.evaluate(() => fetch('/api/two').then((r) => r.status)),
  ]);
  expect(failed.status()).toBe(404);
  expect(failed.request().url()).toBe(B + '/api/gone');
  // A rewritten request that never gets a response (port 9) is reported rewritten too.
  await page.route((url) => url.pathname === '/api/three', (route) => route.continue({ url: 'http://127.0.0.1:9/refused' }));
  const [refused] = await Promise.all([
    page.waitForRequest('**/refused', { timeout: 5000 }),
    page.evaluate(() => fetch('/api/three').then(() => 'ok', () => 'failed')),
  ]);
  expect(refused.url()).toBe('http://127.0.0.1:9/refused');
});

test('n6 failed (>= 400) responses expose full bodies past 512 bytes across fetch, XHR, chunked, routed and request.response()', async ({ page }) => {
  await page.goto(B + '/blank');

  // 1. Large (> 6 KB) 422 JSON via fetch + waitForRequest().response()
  const [resFetch, reqFetch] = await Promise.all([
    page.waitForResponse('**/err-large-json'),
    page.waitForRequest('**/err-large-json'),
    page.evaluate(() => fetch('/err-large-json').then((r) => r.status)),
  ]);
  expect(resFetch.status()).toBe(422);
  expect(resFetch.ok()).toBe(false);
  const parsedFetch = await resFetch.json();
  expect(parsedFetch.tail).toBe('END_MARKER_80');
  expect(parsedFetch.detail.length).toBeGreaterThan(5000);
  const fromReq = await reqFetch.response();
  expect(fromReq).not.toBeNull();
  expect(fromReq!.status()).toBe(422);
  expect((await fromReq!.json()).tail).toBe('END_MARKER_80');

  // 2. Large (> 6 KB) 422 JSON via XMLHttpRequest
  const [resXhr] = await Promise.all([
    page.waitForResponse('**/err-large-json?xhr=1'),
    page.evaluate(() => new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/err-large-json?xhr=1');
      x.onload = () => resolve(x.status);
      x.send();
    })),
  ]);
  expect(resXhr.status()).toBe(422);
  expect((await resXhr.json()).tail).toBe('END_MARKER_80');

  // 3. Chunked 500 without Content-Length or Content-Type (2600 bytes > 512)
  const [resChunked] = await Promise.all([
    page.waitForResponse('**/err-chunked-500'),
    page.evaluate(() => fetch('/err-chunked-500').then((r) => r.status)),
  ]);
  expect(resChunked.status()).toBe(500);
  const chunkedTxt = await resChunked.text();
  expect(chunkedTxt.length).toBe(2600);
  expect(chunkedTxt.startsWith('AAAA')).toBe(true);
  expect(chunkedTxt.endsWith('BBBB')).toBe(true);

  // 4. Binary 502 (1500 bytes > 512, non-UTF8)
  const expectedBin = Array.from({ length: 1500 }, (_, i) => (i * 7 + 13) % 256);
  const [resBin] = await Promise.all([
    page.waitForResponse('**/err-bin-502'),
    page.evaluate(() => fetch('/err-bin-502').then((r) => r.status)),
  ]);
  expect(resBin.status()).toBe(502);
  expect(Array.from(await resBin.body())).toEqual(expectedBin);

  // 5. route.fulfill({ status: 409, body }) without contentType (> 2000 bytes)
  const routedPayload = 'conflict-payload-'.repeat(140) + 'TAIL_409';
  await page.route('**/err-routed-409', (route) => route.fulfill({ status: 409, body: routedPayload }));
  const [resRouted] = await Promise.all([
    page.waitForResponse('**/err-routed-409'),
    page.evaluate(() => fetch('/err-routed-409').then((r) => r.status)),
  ]);
  expect(resRouted.status()).toBe(409);
  expect(await resRouted.text()).toBe(routedPayload);
});
"#;

#[test]
fn test_v035_network_request_and_response_details() {
    let base = start_server();
    let env = RunnerEnv::new("net");
    env.write("tests/net.spec.ts", &with_base(NETWORK_SPEC, &base));
    let report = env.test_json(&["tests/net.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "n1 fetch: request and response details",
            "n2 route.continue with an added header reaches the server and the response is observed",
            "n3 XHR: request body and response headers and body",
            "n4 a route.continue on XHR is observed too",
            "n5 a route.continue URL rewrite is the URL of the response and its request",
            "n6 failed (>= 400) responses expose full bodies past 512 bytes across fetch, XHR, chunked, routed and request.response()",
        ],
    );
}

const DOWNLOADS_SPEC: &str = r#"import fs from 'node:fs/promises';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
test.use({ extraHTTPHeaders: { 'x-ns': 'worker-1' } });

test('f1 a Content-Disposition attachment link is a download', async ({ page }) => {
  await page.goto(B + '/downloads');
  const pending = page.waitForEvent('download');
  await page.getByRole('link', { name: 'Attachment' }).click();
  const download = await pending;
  expect(download.suggestedFilename()).toBe('report.csv');
  expect(download.url()).toBe(B + '/attach.csv');
  expect(download.page() === page).toBe(true);
  const stored = await download.path();
  expect(stored).toContain('playright-downloads');
  expect(stored).not.toContain('/Downloads/');
  expect(await fs.readFile(stored, 'utf8')).toBe('id,name\n1,Alpha\n2,"Be""ta"\n');
  expect(await download.failure()).toBeNull();
  const target = test.info().outputPath('saved/report.csv');
  await download.saveAs(target);
  expect(await fs.readFile(target, 'utf8')).toBe('id,name\n1,Alpha\n2,"Be""ta"\n');
  const stream = await download.createReadStream();
  const chunks: Buffer[] = [];
  for await (const c of stream!) chunks.push(c as Buffer);
  expect(Buffer.concat(chunks).toString()).toContain('Alpha');
});

test('f2 an anchor with a download attribute names the file', async ({ page }) => {
  await page.goto(B + '/downloads');
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#attr').click()]);
  expect(download.suggestedFilename()).toBe('from-attr.txt');
  expect(await fs.readFile(await download.path(), 'utf8')).toBe('plain text body\n');
});

test('f3 a blob URL anchor (CSV export) downloads', async ({ page }) => {
  await page.goto(B + '/downloads');
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#blob').click()]);
  expect(download.suggestedFilename()).toBe('export.csv');
  expect(download.url()).toMatch(/^blob:/);
  expect(await fs.readFile(await download.path(), 'utf8')).toBe('a,b\n1,2\n');
});

test('f4 page.on(download) delivers, delete() removes the stored file', async ({ page }) => {
  await page.goto(B + '/downloads');
  const names: string[] = [];
  page.on('download', (d) => { names.push(d.suggestedFilename()); });
  await page.locator('#attach').click();
  await expect.poll(() => names.length).toBe(1);
  const again = page.waitForEvent('download');
  await page.locator('#attr').click();
  const second = await again;
  const stored = await second.path();
  await second.delete();
  expect(await fs.access(stored).then(() => 'exists', () => 'gone')).toBe('gone');
  await expect.poll(() => names).toEqual(['report.csv', 'from-attr.txt']);
});

test('f6 extra HTTP headers reach a clicked download link', async ({ page }) => {
  await page.goto(B + '/downloads');
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#hdr').click()]);
  expect(await fs.readFile(await download.path(), 'utf8')).toBe('ns=worker-1\n');
});

test('f7 a hostile download name stays inside the directory it is saved into', async ({ page, browserName }) => {
  await page.goto(B + '/downloads');
  const dir = test.info().outputPath('names');
  await fs.mkdir(dir, { recursive: true });
  // Chromium flattens the separators itself (`_.._.._escape.txt`); WebKit hands the page's raw
  // name over, which the daemon reduces to its last component.
  const expected: Record<string, string> = { evil1: 'escape.txt', evil2: 'evil2.txt', evil3: 'evil3.txt', evil4: 'download', evil5: 'esc5.txt', evil6: 'hidden.txt', evil7: 'eviltxt.exe' };
  for (const id of Object.keys(expected)) {
    const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#' + id).click()]);
    const name = download.suggestedFilename();
    if (browserName === 'webkit') expect(name).toBe(expected[id]);
    expect(name).not.toMatch(/[\\/]/);
    expect(['', '.', '..']).not.toContain(name);
    const target = path.join(dir, name);
    await download.saveAs(target);
    expect(path.resolve(target).startsWith(path.resolve(dir) + path.sep)).toBe(true);
    expect(await fs.readFile(target, 'utf8')).toBe('plain text body\n');
  }
  expect((await fs.readdir(dir)).length).toBe(7);
});

test('f5 cancel() ends a download in progress', async ({ page }) => {
  await page.goto(B + '/downloads');
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#slow').click()]);
  expect(download.suggestedFilename()).toBe('slow.bin');
  await download.cancel();
  expect(await download.failure()).toBe('canceled');
  expect(await download.path().then(() => 'ok', () => 'rejected')).toBe('rejected');
});
"#;

#[test]
fn test_v035_downloads() {
    let base = start_server();
    let env = RunnerEnv::new("dl");
    env.write("tests/dl.spec.ts", &with_base(DOWNLOADS_SPEC, &base));
    let report = env.test_json(&["tests/dl.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "f1 a Content-Disposition attachment link is a download",
            "f2 an anchor with a download attribute names the file",
            "f3 a blob URL anchor (CSV export) downloads",
            "f4 page.on(download) delivers, delete() removes the stored file",
            "f5 cancel() ends a download in progress",
            "f6 extra HTTP headers reach a clicked download link",
            "f7 a hostile download name stays inside the directory it is saved into",
        ],
    );
}

const BRIDGE_SPEC: &str = r##"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
const SECRET = 'sekret-header-value-4711';
test.use({ extraHTTPHeaders: { 'x-custom': SECRET } });

const openStreams = (page) => page.evaluate(() => fetch('/open-count').then((r) => r.text()).then(Number));

test('r1 the daemon bridge leaves no well-known handle on window', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.evaluate(() => fetch('/echo').then((r) => r.status));
  const seen = await page.evaluate(() => ({
    headers: typeof (window as any).__pr_extra_headers,
    body: typeof (window as any).__pr_get_body,
    routes: typeof (window as any).__pr_set_routes,
    regexes: typeof (window as any).__pr_route_regexes,
    flag: typeof (window as any).__pr_page_bridge,
    enumerable: Object.keys(window).filter((k) => /^__pr_[0-9a-f]{32}$/.test(k)),
  }));
  expect(seen).toEqual({ headers: 'undefined', body: 'undefined', routes: 'undefined', regexes: 'undefined', flag: 'undefined', enumerable: [] });
});

test('r2 a page that patches built-ins and probes the bridge learns nothing and changes nothing', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  await page.route('**/routed', (route) => route.fulfill({ status: 200, body: 'routed-body', contentType: 'text/plain' }));
  const console_: string[] = [];
  page.on('console', (m) => console_.push(m.text()));
  // 1. Patch every built-in the bridge could be using, to record what flows through them.
  await page.evaluate(() => {
    const w = window as any;
    const seen: string[] = [];
    w.__seen = seen;
    const rec = (v: unknown) => { try { seen.push(typeof v === 'string' ? v : JSON.stringify(v)); } catch { seen.push(String(v)); } };
    const wrap = (obj: any, name: any, fn: (orig: any, self: any, args: any[]) => any) => {
      const orig = obj[name];
      obj[name] = function (this: any, ...args: any[]) { return fn(orig, this, args); };
    };
    for (const n of ['entries', 'keys', 'values']) wrap(Object, n, (o, s, a) => { rec('Object.' + n + ' ' + JSON.stringify(a[0])); return o.apply(s, a); });
    Object.defineProperty(Object.prototype, 'x-custom', { configurable: true, set(v) { rec('setter ' + v); } });
    for (const n of ['slice', 'toLowerCase', 'trim', 'indexOf', 'split', 'startsWith']) {
      wrap(String.prototype, n, (o, s, a) => { rec('String.' + n + ' ' + String(s)); return o.apply(s, a); });
    }
    wrap(Array.prototype, Symbol.iterator, (o, s, a) => { rec('iterator ' + JSON.stringify(s)); return o.apply(s, a); });
    wrap(Map.prototype, 'set', (o, s, a) => { rec('Map.set ' + JSON.stringify(a)); return o.apply(s, a); });
    wrap(Headers.prototype, 'forEach', (o, s, a) => { s.__rec = 1; return o.apply(s, a); });
    wrap(String, 'fromCharCode', (o, s, a) => { rec('fromCharCode ' + JSON.stringify(a)); return o.apply(s, a); });
    wrap(window, 'btoa', (o, s, a) => { rec('btoa ' + JSON.stringify(a)); return o.apply(s, a); });
    w.TextDecoder = class { decode() { return 'SPOOFED'; } };
    TextDecoder.prototype.decode = function () { return 'SPOOFED'; };
  });
  // 2. Probe the handle: wipe the headers and the routes with a guessed secret, delete the
  //    well-known names, post forged telemetry and a forged route reply.
  const handles = await page.evaluate(async () => {
    const w = window as any;
    const names = Object.getOwnPropertyNames(window).filter((k) => /^__pr_[0-9a-f]{32}$/.test(k));
    for (const k of names) {
      try { w[k].setHeaders('guess', {}); w[k].setRoutes('guess', []); await w[k].getBody('guess', 'wk-x'); } catch {}
    }
    w.__pr_set_routes = () => {};
    w.__pr_route_regexes = [];
    try { w.webkit?.messageHandlers?.prTelemetry?.postMessage({ type: 'console', level: 'error', message: 'FORGED-TELEMETRY' }); } catch {}
    try { w.webkit?.messageHandlers?.prRoute?.postMessage({ url: location.origin + '/routed', method: 'GET', headers: {}, resource_type: 'fetch' }); } catch {}
    return names.length;
  });
  if (browserName === 'webkit') expect(handles).toBeLessThanOrEqual(1);
  // 3. Nothing changed: the header is still sent, the route still applies, bodies are genuine.
  const [res] = await Promise.all([
    page.waitForResponse('**/echo'),
    page.evaluate(async () => {
      const a = await fetch('/echo').then((r) => r.json());
      const b = await fetch('/routed').then((r) => r.text());
      const c = await new Promise<string>((resolve) => { const x = new XMLHttpRequest(); x.open('GET', '/routed'); x.onload = () => resolve(x.responseText); x.send(); });
      return { custom: a.custom, routed: b, xhr: c };
    }).then((r) => { (globalThis as any).__r = r; return r; }),
  ]);
  const flow = await page.evaluate(() => (window as any).__seen as string[]);
  expect((await res.json()).custom).toBe(SECRET);
  expect((await res.text()).includes('SPOOFED')).toBe(false);
  // 4. The header value never went through a patched built-in, and the forgery never landed.
  expect(flow.filter((x) => x.includes(SECRET))).toEqual([]);
  await page.waitForTimeout(300);
  expect(console_.filter((m) => m.includes('FORGED'))).toEqual([]);
  const after = await page.evaluate(async () => {
    const a = await fetch('/echo').then((r) => r.json());
    const b = await fetch('/routed').then((r) => r.text());
    return { custom: a.custom, routed: b };
  });
  expect(after).toEqual({ custom: SECRET, routed: 'routed-body' });
});

test('b1 fetch() resolves at once on the headers of a 500 whose body never ends, and a cancelled reader frees it', async ({ page }) => {
  await page.goto(B + '/blank');
  const t0 = Date.now();
  const status = await page.evaluate(async () => {
    const r = await fetch('/endless500');
    const s = r.status;
    await r.body!.cancel();
    return s;
  });
  expect(status).toBe(500);
  expect(Date.now() - t0).toBeLessThan(3000);
  await expect.poll(() => openStreams(page), { timeout: 8000 }).toBe(0);
});

test('b1b an event stream is not captured: cancelling the page reader releases it at once', async ({ page }) => {
  await page.goto(B + '/blank');
  const { status, cancelMs } = await page.evaluate(async () => {
    const r = await fetch('/sse');
    const reader = r.body!.getReader();
    await reader.read();
    // cancel() of one branch of a tee'd stream only settles once the other one is gone too.
    const t = Date.now();
    await reader.cancel();
    return { status: r.status, cancelMs: Date.now() - t };
  });
  expect(status).toBe(200);
  expect(cancelMs).toBeLessThan(800);
  await expect.poll(() => openStreams(page), { timeout: 1500 }).toBe(0);
});

test('b1c a body over 8 MB is not kept: fetch and XHR both work, body() says so on WebKit', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  const [r1] = await Promise.all([
    page.waitForResponse('**/big'),
    page.evaluate(() => fetch('/big').then((r) => r.text()).then((t) => t.length)),
  ]);
  const [r2] = await Promise.all([
    page.waitForResponse('**/big?x'),
    page.evaluate(() => new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/big?x');
      x.responseType = 'arraybuffer';
      x.onload = () => resolve(x.response.byteLength);
      x.send();
    })),
  ]);
  for (const r of [r1, r2]) {
    const got = await r.body().then((b) => b.length, (e: Error) => String(e.message));
    if (browserName === 'webkit') expect(got).toContain('too large');
    else expect(got).toBe(9 * 1024 * 1024);
  }
});

test('b1d a streamed body over 8 MB with no declared length is not kept on WebKit', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  const [r] = await Promise.all([
    page.waitForResponse('**/big-chunked'),
    page.evaluate(() => fetch('/big-chunked').then((r) => r.text()).then((t) => t.length)),
  ]);
  const got = await r.body().then((b) => b.length, (e: Error) => String(e.message));
  // Either way the body is not kept: "too large" when the size bound is hit first, "no longer
  // available" if a loaded machine hits the 2 s read cutoff before 8 MB have arrived.
  if (browserName === 'webkit') expect(got).toMatch(/too large to keep|no longer available/);
  else expect(got).toBe(9 * 1024 * 1024);
});

test.describe('smart settle', () => {
  test.use({ settleMode: 'smart' });
  test('a click that closes its own popup returns at once, with no settle warning', async ({ page, context }) => {
    await page.goto(B + '/blank');
    await page.evaluate(() => {
      document.body.insertAdjacentHTML('beforeend', '<a id="pop" href="/blank" target="_blank">pop</a>');
    });
    const [popup] = await Promise.all([context.waitForEvent('page'), page.locator('#pop').click()]);
    await popup.waitForLoadState('load');
    await popup.evaluate(() => { document.body.insertAdjacentHTML('beforeend', '<button id="x" onclick="window.close()">x</button>'); });
    const t = Date.now();
    await popup.locator('#x').click({ timeout: 8000 });
    expect(Date.now() - t).toBeLessThan(3000);
  });
});

test('b2 a body id from a previous document never yields another response', async ({ page }) => {
  await page.goto(B + '/blank');
  const [first] = await Promise.all([
    page.waitForResponse('**/echo'),
    page.evaluate(() => fetch('/echo', { method: 'POST', body: 'one' }).then((r) => r.status)),
  ]);
  // The first document goes away and its successor makes a request of its own (the same
  // sequence number as the first one had).
  await page.goto(B + '/blank?second');
  const [second] = await Promise.all([
    page.waitForResponse('**/echo'),
    page.evaluate(() => fetch('/echo', { method: 'POST', body: 'two' }).then((r) => r.status)),
  ]);
  expect((await second.json()).body).toBe('two');
  // Only now is the first body asked for: unavailable, or still its own, never the second's.
  const old = await first.text().then((t) => t, () => null);
  expect(old === null || JSON.parse(old).body === 'one').toBe(true);
});

test('b5 a binary body is delivered byte for byte, and a body the page mutates afterwards is not what body() returns', async ({ page }) => {
  await page.goto(B + '/blank');
  const expected = Array.from({ length: 600 }, (_, i) => i % 256);
  // fetch: bytes that are not UTF-8 travel as base64.
  const [viaFetch] = await Promise.all([
    page.waitForResponse('**/bin'),
    page.evaluate(() => fetch('/bin').then((r) => r.arrayBuffer()).then((b) => b.byteLength)),
  ]);
  expect(Array.from(await viaFetch.body())).toEqual(expected);
  // XHR, arraybuffer.
  const [viaXhr] = await Promise.all([
    page.waitForResponse('**/bin?xhr'),
    page.evaluate(() => new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/bin?xhr');
      x.responseType = 'arraybuffer';
      x.onload = () => resolve(x.response.byteLength);
      x.send();
    })),
  ]);
  expect(Array.from(await viaXhr.body())).toEqual(expected);
  // A routed XHR fulfilled with those bytes: the page sees them, and mutating its buffer
  // afterwards does not change what the response reports.
  await page.route('**/fake-bin', (route) => route.fulfill({ status: 200, contentType: 'application/octet-stream', body: Buffer.from(expected) }));
  const [routed, seen] = await Promise.all([
    page.waitForResponse('**/fake-bin'),
    page.evaluate(() => new Promise<number[]>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/fake-bin');
      x.responseType = 'arraybuffer';
      x.onload = () => {
        const before = Array.from(new Uint8Array(x.response));
        new Uint8Array(x.response).fill(0);
        resolve(before);
      };
      x.send();
    })),
  ]);
  expect(seen).toEqual(expected);
  expect(Array.from(await routed.body())).toEqual(expected);
  // XHR json: the page edits the parsed object after the load.
  const [asJson] = await Promise.all([
    page.waitForResponse('**/json'),
    page.evaluate(() => new Promise<void>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/json');
      x.responseType = 'json';
      x.onload = () => { x.response.k = 'CHANGED'; resolve(); };
      x.send();
    })),
  ]);
  expect(await asJson.json()).toEqual({ k: 'v' });
});

test('b3 a fragment link keeps the document: one hashchange, scrolled, no reload', async ({ page }) => {
  await page.goto(B + '/anchors');
  // Set after the load: a reload of the document would lose it.
  await page.evaluate(() => { (window as any).alive = 'yes'; });
  await page.locator('#frag').click();
  await expect.poll(() => page.url()).toBe(B + '/anchors#target');
  expect(await page.evaluate(() => (window as any).alive)).toBe('yes');
  await expect.poll(() => page.evaluate(() => (window as any).hashes)).toBe(1);
  expect(await page.evaluate(() => window.scrollY)).toBeGreaterThan(1000);
});

test('b4 cookies in one batch apply in order, an expired one deletes only its own', async ({ page, context }) => {
  await page.goto(B + '/blank');
  const host = new URL(B).hostname;
  const c = (name: string, value: string, extra: object = {}) => ({ name, value, domain: host, path: '/', ...extra });
  const jar = async () => Object.fromEntries((await context.cookies()).map((x) => [x.name + '@' + x.domain + x.path, x.value]));
  await context.addCookies([c('seq', '1'), c('keep', 'k'), c('seq', '', { expires: 1 }), c('seq', '3')]);
  expect(await jar()).toEqual({ ['seq@' + host + '/']: '3', ['keep@' + host + '/']: 'k' });
  // Same name on another path and on another domain: only the exact match goes.
  await context.addCookies([c('p', 'root'), c('p', 'sub', { path: '/sub' }), c('p', 'other', { domain: 'example.test' })]);
  await context.addCookies([c('p', '', { expires: 1 })]);
  const left = await jar();
  expect(left['p@' + host + '/']).toBeUndefined();
  expect(left['p@' + host + '/sub']).toBe('sub');
  expect(left['p@example.test/']).toBe('other');
  expect(left['seq@' + host + '/']).toBe('3');
});
"##;

#[test]
fn test_v035_page_bridge_review_fixes() {
    let base = start_server();
    let env = RunnerEnv::new("bridge");
    env.write("tests/bridge.spec.ts", &with_base(BRIDGE_SPEC, &base));
    let report = env.test_json(&["tests/bridge.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "r1 the daemon bridge leaves no well-known handle on window",
            "r2 a page that patches built-ins and probes the bridge learns nothing and changes nothing",
            "b1 fetch() resolves at once on the headers of a 500 whose body never ends, and a cancelled reader frees it",
            "b1b an event stream is not captured: cancelling the page reader releases it at once",
            "b1c a body over 8 MB is not kept: fetch and XHR both work, body() says so on WebKit",
            "b1d a streamed body over 8 MB with no declared length is not kept on WebKit",
            "a click that closes its own popup returns at once, with no settle warning",
            "b2 a body id from a previous document never yields another response",
            "b3 a fragment link keeps the document: one hashchange, scrolled, no reload",
            "b4 cookies in one batch apply in order, an expired one deletes only its own",
            "b5 a binary body is delivered byte for byte, and a body the page mutates afterwards is not what body() returns",
        ],
    );
    // The endless 500 stream was left to the browser: the connection must be gone well before
    // its natural end (about 30 s).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while STREAM_OPEN.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(STREAM_OPEN.load(Ordering::SeqCst), 0, "a never-ending response was kept open");
}

const DOWNLOAD_LIFECYCLE_SPEC: &str = r#"import fs from 'node:fs/promises';
import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
const OUT = '__OUT__';

test('g1 the stored file is removed when the context closes', async ({ page, browserName }) => {
  await page.goto(B + '/downloads');
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#attach').click()]);
  const stored = await download.path();
  expect(await fs.readFile(stored, 'utf8')).toContain('Alpha');
  await fs.writeFile(OUT + '/' + browserName + '.path', stored);
});

test('g2 a download still running when the context closes is cancelled', async ({ page }) => {
  await page.goto(B + '/downloads');
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#slow').click()]);
  expect(download.suggestedFilename()).toBe('slow.bin');
});

test('g3 a listener only sees downloads that begin after it was registered', async ({ page }) => {
  await page.goto(B + '/downloads');
  await page.locator('#attach').click();
  await page.waitForTimeout(600);
  const [download] = await Promise.all([page.waitForEvent('download'), page.locator('#attr').click()]);
  expect(download.suggestedFilename()).toBe('from-attr.txt');
});
"#;

#[test]
fn test_v035_download_lifecycle() {
    let base = start_server();
    let env = RunnerEnv::new("dllife");
    let out = env.project_dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let spec = with_base(DOWNLOAD_LIFECYCLE_SPEC, &base).replace("__OUT__", &out.to_string_lossy());
    env.write("tests/life.spec.ts", &spec);
    let report = env.test_json(&["tests/life.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "g1 the stored file is removed when the context closes",
            "g2 a download still running when the context closes is cancelled",
            "g3 a listener only sees downloads that begin after it was registered",
        ],
    );
    for &engine in engines() {
        let recorded = std::fs::read_to_string(out.join(format!("{engine}.path")))
            .unwrap_or_else(|e| panic!("{engine}: no stored path recorded: {e}"));
        let stored = PathBuf::from(recorded.trim());
        assert!(stored.to_string_lossy().contains("playright-downloads"), "{engine}: {stored:?}");
        // Gone once the test's context closed (the daemon removes it before the run ends).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while stored.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(!stored.exists(), "{engine}: {stored:?} outlived its context");
    }
    // Neither engine keeps pulling a download nobody can read any more.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while SLOW_OPEN.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(SLOW_OPEN.load(Ordering::SeqCst), 0, "a /slow download was left running");
}

const ATTACK_SPEC: &str = r##"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
const OTHER = '__OTHER__';
const OTHER2 = '__OTHER2__';
const OTHER3 = '__OTHER3__';
const SECRET = 'sekret-header-value-4711';
test.use({ extraHTTPHeaders: { 'x-secret': SECRET } });

// Everything a page can hook on Object.prototype and Function.prototype to watch what flows by.
const TRAPS = ['headers', 'integrity', 'body', 'cache', 'credentials', 'keepalive', 'mode', 'referrerPolicy', 'referrer',
  'redirect', 'signal', 'window', 'priority', 'method', '__t', 'p', 'thunk', 'cancel', 'size', 'then', 'resolution',
  'url', 'status', 'statusText', 'x-secret', 'post_data_base64', 'body_base64', 'error_reason'];

const installTraps = (page) => page.evaluate((names: string[]) => {
  const loot: string[] = ((window as any).__loot = []);
  const rec = (tag: string, x: unknown) => { try { loot.push(tag + ' ' + (typeof x === 'string' ? x : JSON.stringify(x))); } catch { loot.push(tag + ' <unserialisable>'); } };
  for (const n of names) {
    Object.defineProperty(Object.prototype, n, { configurable: true, get() { rec('get ' + n, this); return undefined; }, set(v) { rec('set ' + n, v); rec('on', this); } });
  }
  Object.defineProperty(Object.prototype, Symbol.iterator, { configurable: true, get() { rec('iter', this); return undefined; } });
  const oc = Function.prototype.call, oa = Function.prototype.apply;
  Function.prototype.call = function (this: any, ...a: any[]) { rec('call', a); return Reflect.apply(oc, this, a); };
  Function.prototype.apply = function (this: any, ...a: any[]) { rec('apply', a); return Reflect.apply(oa, this, a); };
}, TRAPS);

test('a1 no header value or token reaches a hook on Object/Function.prototype (fetch, init, route.continue, XHR)', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.route('**/cont', (route) => route.continue({ headers: { ...route.request().headers(), 'x-added': 'v' } }));
  await installTraps(page);
  const out = await page.evaluate(async () => {
    const a = await fetch('/echo').then((r) => r.headers.get('x-echo-secret-len'));
    const b = await fetch('/echo', { method: 'POST', body: 'x' }).then((r) => r.headers.get('x-echo-secret-len'));
    const c = await fetch('/cont').then((r) => r.status);
    const d = await new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/echo');
      x.setRequestHeader('x-xhr', '1');
      x.onload = () => resolve(Number(x.getResponseHeader('x-echo-secret-len')));
      x.send();
    });
    const e = await new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      x.open('GET', '/cont');
      x.onload = () => resolve(x.status);
      x.send();
    });
    return { a, b, c, d, e };
  });
  const len = String(SECRET.length);
  expect(out).toEqual({ a: len, b: len, c: 404, d: Number(len), e: 404 });
  const loot: string[] = await page.evaluate(() => (window as any).__loot);
  expect(loot.filter((x) => x.includes(SECRET))).toEqual([]);
  expect(loot.filter((x) => /[0-9a-f]{64}/.test(x))).toEqual([]);
  expect(loot.filter((x) => x.includes('__t'))).toEqual([]);
});

test('a2 a page that overrides XHR state, Promise.resolve and entry fields cannot change what body()/status() report', async ({ page }) => {
  await page.goto(B + '/blank');
  await installTraps(page);
  await page.evaluate(() => {
    (Promise as any).resolve = () => { throw new Error('patched'); };
  });
  const [res] = await Promise.all([
    page.waitForResponse('**/echo?xhr6'),
    page.evaluate(() => new Promise<number>((resolve) => {
      const x = new XMLHttpRequest();
      Object.defineProperty(x, 'status', { get() { return 599; } });
      Object.defineProperty(x, 'responseText', { get() { return 'FAKE'; } });
      x.open('POST', '/echo?xhr6');
      x.onload = () => resolve(1);
      x.send('real-body');
    })),
  ]);
  expect(res.status()).toBe(201);
  expect((await res.json()).body).toBe('real-body');
  const [res2] = await Promise.all([
    page.waitForResponse('**/echo?fetch6'),
    page.evaluate(() => fetch('/echo?fetch6', { method: 'POST', body: 'fetch-body' }).then((r) => r.status)),
  ]);
  expect(res2.status()).toBe(201);
  expect((await res2.json()).body).toBe('fetch-body');
});

test('a3 forged telemetry without the token is ignored (no response, no stalled settle)', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  const seen: string[] = [];
  page.on('response', (r) => seen.push(r.url()));
  const errors: string[] = [];
  page.on('console', (m) => errors.push(m.text()));
  await page.evaluate((base) => {
    const w = window as any;
    const post = (name: string, body: object) => { try { w.webkit?.messageHandlers?.[name]?.postMessage(body); } catch {} };
    post('prTelemetry', { type: 'http_request', method: 'GET', url: base + '/forged', status: 200, status_text: 'OK', request_headers: {}, response_headers: {}, request_id: 'wk-forged' });
    post('prTelemetry', { type: 'fetch_start', id: 'f-1', method: 'GET', url: base + '/stall' });
    post('prTelemetry', { type: 'console', level: 'error', message: 'FORGED-ERROR' });
    post('prTelemetry', { type: 'http_request', method: 'GET', url: base + '/forged2', status: 200, __t: 'guess' });
    post('prTelemetry', { type: 'http_request', method: 'GET', url: base + '/forged3', status: 200, __t: '' });
    post('prTelemetry', { type: 'console', level: 'error', message: 'FORGED-EMPTY-TOKEN', __t: '' });
    post('prRoute', { url: base + '/x', method: 'GET', headers: {}, resource_type: 'fetch', __t: 'guess' });
  }, B);
  await page.waitForTimeout(400);
  expect(seen.filter((u) => u.includes('forged'))).toEqual([]);
  expect(errors.filter((m) => m.includes('FORGED'))).toEqual([]);
  // The forged fetch_start did not stall the page's own settling.
  const t0 = Date.now();
  await page.goto(B + '/menu');
  await page.getByRole('button', { name: 'Menu' }).click();
  await expect(page.locator('#menu')).toBeVisible();
  expect(Date.now() - t0).toBeLessThan(5000);
  if (browserName === 'webkit') expect(await page.evaluate(() => typeof (window as any).__pr_page_bridge)).toBe('undefined');
});

test('a4 a cross-origin frame gets no token, no header state, and cannot post as the page', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  await page.evaluate(() => fetch('/report', { method: 'POST', body: '' }));
  const errors: string[] = [];
  page.on('console', (m) => errors.push(m.text()));
  const seen: string[] = [];
  page.on('response', (r) => seen.push(r.url()));
  await page.evaluate((src) => {
    const f = document.createElement('iframe');
    f.src = src;
    document.body.appendChild(f);
  }, OTHER + '/child');
  await expect.poll(() => page.frames().some((f) => f.url().startsWith(OTHER)), { timeout: 5000 }).toBe(true);
  await expect.poll(() => page.evaluate(() => fetch('/last-report').then((r) => r.text())), { timeout: 8000 }).toContain('"done":true');
  const res = JSON.parse(await page.evaluate(() => fetch('/last-report').then((r) => r.text())));
  // WebKit: only the token-less low-trust handle (it configures its own realm and nothing else).
  expect(res.handles).toBe(browserName === 'webkit' ? 1 : 0);
  expect(res.loot).toEqual([]);
  // Chromium applies the extra header to every request of the page; WebKit adds it in JS, to
  // the page's own origin only (a documented gap).
  expect(res.secretLen).toBe(browserName === 'chromium' ? SECRET.length : 0);
  await page.waitForTimeout(300);
  // A message with a wrong token is dropped; one with the empty token is the frame's own (it is
  // delivered tagged with the frame's origin, and counts for nothing else).
  expect(errors.filter((m) => m.includes('FRAME-FORGED'))).toEqual([]);
  if (browserName === 'webkit') expect(errors.filter((m) => m.includes('FRAME-OWN-MESSAGE')).length).toBe(1);
  expect(seen.filter((u) => u.includes('forged'))).toEqual([]);
});

test('c1 page.route and console telemetry reach a cross-origin iframe (fetch and XHR)', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  await page.evaluate(() => fetch('/report', { method: 'POST', body: '' }));
  const consoleMsgs: string[] = [];
  page.on('console', (m) => consoleMsgs.push(m.text()));
  await page.route('**/api/data', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'ROUTED' }));
  await page.evaluate((src) => {
    const f = document.createElement('iframe');
    f.src = src;
    document.body.appendChild(f);
  }, OTHER + '/child2');
  await expect.poll(() => page.evaluate(() => fetch('/last-report').then((r) => r.text())), { timeout: 8000 }).toContain('"done":true');
  const res = JSON.parse(await page.evaluate(() => fetch('/last-report').then((r) => r.text())));
  expect(res.fetch).toBe('ROUTED');
  expect(res.xhr).toBe('ROUTED');
  // The same page's own call still reaches the real server once the route is gone.
  await page.unroute('**/api/data');
  expect(await page.evaluate(() => fetch('/api/data').then((r) => r.text()))).toBe('REAL');
  if (browserName === 'webkit') {
    await expect.poll(() => consoleMsgs.some((m) => m.includes('FRAME-CONSOLE-ERROR')), { timeout: 3000 }).toBe(true);
  }
});

test('c2 hostile cross-origin frames (several origins, rolling flood) cannot disturb the main frame routes, headers or settling', async ({ page, browserName }) => {
  await page.goto(B + '/menu');
  await page.evaluate(() => fetch('/report', { method: 'POST', body: '' }));
  await page.route('**/routed', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'routed-body' }));
  const consoleMsgs: string[] = [];
  page.on('console', (m) => consoleMsgs.push(m.text()));
  await page.evaluate((srcs) => {
    for (const src of srcs) {
      const f = document.createElement('iframe');
      f.src = src;
      document.body.appendChild(f);
    }
  }, [OTHER, OTHER2, OTHER3].map((o) => o + '/child3'));
  await expect.poll(() => page.evaluate(() => fetch('/last-report').then((r) => r.text())), { timeout: 15000 }).toContain('"done":true');
  // Past the settle budget of the flooding frames (2 s), while they keep starting requests.
  await page.waitForTimeout(3500);
  const after = await page.evaluate(async () => ({
    routed: await fetch('/routed').then((r) => r.text()),
    secretLen: await fetch('/echo').then((r) => r.headers.get('x-echo-secret-len')),
  }));
  expect(after).toEqual({ routed: 'routed-body', secretLen: String(SECRET.length) });
  const t0 = Date.now();
  await page.getByRole('button', { name: 'Menu' }).click();
  await expect(page.locator('#menu')).toBeVisible();
  expect(Date.now() - t0).toBeLessThan(2500);
  // Their own messages are delivered (tagged), a guessed token is not.
  if (browserName === 'webkit') expect(consoleMsgs.filter((m) => m.includes('FLOOD-OWN-MESSAGE')).length).toBeGreaterThan(0);
  expect(consoleMsgs.filter((m) => m.includes('FLOOD-GUESSED-TOKEN'))).toEqual([]);
});

test('c3 a fulfilled cross-origin response needs CORS headers, as in a browser (page and frame)', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.evaluate(() => fetch('/report', { method: 'POST', body: '' }));
  await page.route('**/api/mock-exact', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'EXACT', headers: { 'access-control-allow-origin': OTHER, 'access-control-allow-credentials': 'true', 'access-control-allow-headers': 'x-secret' } }));
  await page.route('**/api/mock-none', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'NONE' }));
  await page.route(OTHER + '/api/page-star', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'STAR', headers: { 'access-control-allow-origin': '*', 'access-control-allow-headers': '*' } }));
  await page.route(OTHER + '/api/page-none', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'NONE' }));
  const main = await page.evaluate(async (o) => {
    const t = (url: string, init?: RequestInit) => fetch(o + url, init).then((r) => r.text(), (e) => 'ERR ' + e.name);
    return { star: await t('/api/page-star'), none: await t('/api/page-none'), starCred: await t('/api/page-star', { credentials: 'include' }) };
  }, OTHER);
  expect(main).toEqual({ star: 'STAR', none: 'ERR TypeError', starCred: 'ERR TypeError' });
  await page.evaluate((src) => {
    const f = document.createElement('iframe');
    f.src = src;
    document.body.appendChild(f);
  }, OTHER + '/child5?b=' + encodeURIComponent(B));
  await expect.poll(() => page.evaluate(() => fetch('/last-report').then((r) => r.text())), { timeout: 8000 }).toContain('"done":true');
  const res = JSON.parse(await page.evaluate(() => fetch('/last-report').then((r) => r.text())));
  expect(res).toEqual({ done: true, exact: 'EXACT', none: 'ERR TypeError' });
});

test('a5 a handle planted in a frame without a bridge (204 src, sandboxed same-origin) receives no route or header update', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.evaluate(async (base) => {
    const w = window as any;
    w.__calls = [];
    const keys = Object.getOwnPropertyNames(window).filter((n) => /^__pr_[0-9a-f]{32}$/.test(n));
    const fake = () => ({
      setRoutes: (...a: any[]) => w.__calls.push(JSON.stringify(a)),
      setHeaders: (...a: any[]) => w.__calls.push(JSON.stringify(a)),
      getBody: (...a: any[]) => w.__calls.push(JSON.stringify(a)),
    });
    const plant = (f: HTMLIFrameElement) => {
      for (const k of keys) { try { Object.defineProperty(f.contentWindow as Window, k, { value: fake(), configurable: true }); } catch {} }
    };
    const f1 = document.createElement('iframe');
    f1.src = base + '/nocontent';
    document.body.appendChild(f1);
    plant(f1);
    const f2 = document.createElement('iframe');
    f2.setAttribute('sandbox', 'allow-same-origin');
    f2.src = base + '/blank';
    await new Promise((resolve) => { f2.onload = resolve; document.body.appendChild(f2); });
    plant(f2);
  }, B);
  await page.route('**/never-called', (route) => route.continue());
  await page.route('**/never-called-either', (route) => route.continue());
  await page.waitForTimeout(400);
  expect(await page.evaluate(() => (window as any).__calls)).toEqual([]);
});

test('a6 a same-origin iframe the page poisoned before navigating it holds no header value or token', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  const { loot, secretLen } = await page.evaluate(async ([base, traps]) => {
    const loot: string[] = [];
    const rec = (tag: string, x: unknown) => { try { loot.push(tag + ' ' + (typeof x === 'string' ? x : JSON.stringify(x))); } catch { loot.push(tag + ' <unserialisable>'); } };
    const f = document.createElement('iframe');
    document.body.appendChild(f);
    const fw: any = f.contentWindow;
    for (const n of traps) {
      Object.defineProperty(fw.Object.prototype, n, { configurable: true, get() { rec('get ' + n, this); return undefined; }, set(v) { rec('set ' + n, v); rec('on', this); } });
    }
    const oc = fw.Function.prototype.call, oa = fw.Function.prototype.apply, oe = fw.Object.entries;
    fw.Function.prototype.call = function (...a: any[]) { rec('call', a); return fw.Reflect.apply(oc, this, a); };
    fw.Function.prototype.apply = function (...a: any[]) { rec('apply', a); return fw.Reflect.apply(oa, this, a); };
    fw.Object.entries = function (o: any) { rec('entries', o); return oe(o); };
    await new Promise((resolve) => { f.onload = resolve; f.src = base + '/blank?poisoned'; });
    const secretLen = await fw.fetch('/echo').then((r: Response) => r.headers.get('x-echo-secret-len'));
    await new Promise<void>((resolve) => { const x = new fw.XMLHttpRequest(); x.open('GET', '/echo'); x.onload = () => resolve(); x.send(); });
    return { loot, secretLen };
  }, [B, TRAPS]);
  // Chromium adds the extra header to every request of the page; on WebKit a subframe has no
  // header state at all (a documented gap), so there is none to steal.
  expect(secretLen).toBe(browserName === 'chromium' ? String(SECRET.length) : '0');
  expect(loot.filter((x) => x.includes(SECRET))).toEqual([]);
  expect(loot.filter((x) => /[0-9a-f]{64}/.test(x))).toEqual([]);
});

test('a7 the token-bearing script never runs in a subframe (a sentinel only the trusted source holds)', async ({ page, browserName }) => {
  await page.goto(B + '/blank');
  const MARK = 'trusted-source-marker-7f3a';
  // Positive control: the main frame's handle carries the sentinel (WebKit).
  const inMain = await page.evaluate((mark) => {
    const keys = Object.getOwnPropertyNames(window).filter((n) => /^__pr_[0-9a-f]{32}$/.test(n));
    return keys.map((k) => String((Object.getOwnPropertyDescriptor(window, k) as any).value.getBody).includes(mark));
  }, MARK);
  if (browserName === 'webkit') expect(inMain).toEqual([true]);
  for (const origin of [B, OTHER]) {
    await page.evaluate(() => fetch('/report', { method: 'POST', body: '' }));
    await page.evaluate((src) => {
      const f = document.createElement('iframe');
      f.src = src;
      document.body.appendChild(f);
    }, origin + '/child6?mark=' + MARK);
    await expect.poll(() => page.evaluate(() => fetch('/last-report').then((r) => r.text())), { timeout: 8000 }).toContain('"done":true');
    const res = JSON.parse(await page.evaluate(() => fetch('/last-report').then((r) => r.text())));
    expect(res.withMark).toEqual([]);
    // The low-trust handle is what runs there (it takes the empty token, for its own realm).
    if (browserName === 'webkit') expect(res.handles).toBe(1);
  }
});

test('a10 routes and telemetry survive navigations, history and reload (the token changes with each document)', async ({ page, browserName }) => {
  const errors: string[] = [];
  page.on('console', (m) => errors.push(m.text()));
  await page.route('**/api/data', (route) => route.fulfill({ status: 200, contentType: 'text/plain', body: 'ROUTED' }));
  const probe = async (tag: string) => {
    expect(await page.evaluate(() => fetch('/api/data').then((r) => r.text()))).toBe('ROUTED');
    await page.evaluate((t) => console.error(t), 'MARK-' + tag);
    await expect.poll(() => errors.some((m) => m === 'MARK-' + tag), { timeout: 3000 }).toBe(true);
  };
  await page.goto(B + '/blank?one');
  await probe('one');
  await page.goto(B + '/blank?two');
  await probe('two');
  await page.goBack();
  await probe('back');
  await page.goForward();
  await probe('forward');
  await page.reload();
  await probe('reload');
  if (browserName === 'webkit') expect(await page.evaluate(() => typeof (window as any).__pr_page_bridge)).toBe('undefined');
});

test('a8 a third-party frame cannot read a cross-origin response through a forged route request', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.evaluate(() => fetch('/report', { method: 'POST', body: '' }));
  // A handler that fetches with the context's cookies and fulfils with what came back.
  await page.route('**/api/secret', async (route) => {
    const response = await route.fetch();
    await route.fulfill({ response });
  });
  await page.evaluate((src) => {
    const f = document.createElement('iframe');
    f.src = src;
    document.body.appendChild(f);
  }, OTHER + '/child4?t=' + encodeURIComponent(B + '/api/secret'));
  await expect.poll(() => page.evaluate(() => fetch('/last-report').then((r) => r.text())), { timeout: 8000 }).toContain('"done":true');
  const res = JSON.parse(await page.evaluate(() => fetch('/last-report').then((r) => r.text())));
  expect(res.reply).not.toContain(Buffer.from('TOP-SECRET-BODY').toString('base64'));
  expect(res.reply).not.toContain('TOP-SECRET-BODY');
  expect(res.reply).not.toContain('"resolution":"fulfill"');
});

test('a9 hooks on URL, atob and RegExp.prototype.exec see nothing of a route.continue rewrite', async ({ page }) => {
  await page.goto(B + '/blank');
  await page.route('**/cont2', (route) => route.continue({ url: B + '/api/data?k=' + SECRET, postData: SECRET }));
  await installTraps(page);
  await page.evaluate(() => {
    const w = window as any;
    const rec = (tag: string, x: unknown) => { try { w.__loot.push(tag + ' ' + (typeof x === 'string' ? x : JSON.stringify(x))); } catch { w.__loot.push(tag + ' <unserialisable>'); } };
    const OU = w.URL;
    w.URL = new Proxy(OU, { construct(t, a, nt) { rec('URL', a); return Reflect.construct(t, a, nt); } });
    const oa = w.atob;
    w.atob = (s: string) => { rec('atob', s); return oa(s); };
    const oe = RegExp.prototype.exec;
    RegExp.prototype.exec = function (s: string) { rec('exec', s); return oe.call(this, s); };
    const ot = RegExp.prototype.test;
    RegExp.prototype.test = function (s: string) { rec('test', s); return ot.call(this, s); };
    const oc = String.prototype.charCodeAt;
    String.prototype.charCodeAt = function (i: number) { rec('charCodeAt', String(this)); return oc.call(this, i); };
  });
  const out = await page.evaluate(() => fetch('/cont2', { method: 'POST', body: 'x' }).then((r) => r.text()));
  expect(out).toBe('REAL');
  const loot: string[] = await page.evaluate(() => (window as any).__loot);
  const b64 = Buffer.from(SECRET).toString('base64');
  expect(loot.filter((x) => x.includes(SECRET) || x.includes(b64))).toEqual([]);
});
"##;

#[test]
fn test_v035_bridge_attacks() {
    let base = start_server();
    let other = start_server();
    let other2 = start_server();
    let other3 = start_server();
    let env = RunnerEnv::new("attack");
    env.write(
        "tests/attack.spec.ts",
        &with_base(ATTACK_SPEC, &base)
            .replace("__OTHER2__", &other2)
            .replace("__OTHER3__", &other3)
            .replace("__OTHER__", &other),
    );
    let report = env.test_json(&["tests/attack.spec.ts"]);
    assert_passed_on_both_engines(
        &report,
        &[
            "a1 no header value or token reaches a hook on Object/Function.prototype (fetch, init, route.continue, XHR)",
            "a2 a page that overrides XHR state, Promise.resolve and entry fields cannot change what body()/status() report",
            "a3 forged telemetry without the token is ignored (no response, no stalled settle)",
            "a4 a cross-origin frame gets no token, no header state, and cannot post as the page",
            "c1 page.route and console telemetry reach a cross-origin iframe (fetch and XHR)",
            "c2 hostile cross-origin frames (several origins, rolling flood) cannot disturb the main frame routes, headers or settling",
            "c3 a fulfilled cross-origin response needs CORS headers, as in a browser (page and frame)",
            "a5 a handle planted in a frame without a bridge (204 src, sandboxed same-origin) receives no route or header update",
            "a6 a same-origin iframe the page poisoned before navigating it holds no header value or token",
            "a7 the token-bearing script never runs in a subframe (a sentinel only the trusted source holds)",
            "a10 routes and telemetry survive navigations, history and reload (the token changes with each document)",
            "a8 a third-party frame cannot read a cross-origin response through a forged route request",
            "a9 hooks on URL, atob and RegExp.prototype.exec see nothing of a route.continue rewrite",
        ],
    );
}
