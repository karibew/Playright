//! One private runner connection per webServer lease. EOF releases the lease even
//! when a runner is killed. Never log a request: it carries the runner's environment.
pub(crate) mod recovery;

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use playright_protocol::framing::{read_frame, write_frame, WireFormat::MsgPack};
use regex_automata::{meta, util::syntax, PatternID};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::{config::DaemonConfig, reaper, session::DaemonState};

pub const SOCKET: &str = "servers.sock";

/// Maximum compiled regex pattern source length (4 KiB).
const MAX_WAIT_PATTERN_BYTES: usize = 4 * 1024;
/// Maximum rolling stdout/stderr match window per stream (256 KiB).
const MAX_WAIT_BUFFER_BYTES: usize = 256 * 1024;
/// Maximum length of a single captured env value (64 KiB).
const MAX_CAPTURED_VALUE_BYTES: usize = 64 * 1024;
/// Maximum NFA/DFA memory per compiled regex (1 MiB).
const MAX_REGEX_MEMORY_BYTES: usize = 1024 * 1024;

/// How often a queued request rechecks the pool even without a wake-up (a server can die
/// or go idle without any lease being released).
const QUEUE_POLL: Duration = Duration::from_millis(200);

/// The umask the daemon had before it tightened its own to 0o077. Web servers get this
/// one back, so the files they write keep the user's usual modes.
static SPAWN_UMASK: AtomicU32 = AtomicU32::new(0o022);

pub fn set_spawn_umask(mask: u32) {
    SPAWN_UMASK.store(mask, Ordering::Relaxed);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegexSpec {
    pub source: String,
    #[serde(default)]
    pub flags: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<RegexSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<RegexSpec>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub cwd: PathBuf,
    pub command: String,
    pub env: BTreeMap<OsString, OsString>,
    /// Target HTTP(S) readiness URL, or empty string `""` for wait-only (`webServer.wait`) servers.
    pub url: String,
    pub reuse_existing: bool,
    pub timeout_ms: u64,
    /// Leases this run already holds. A run that holds every slot cannot wait for another.
    #[serde(default)]
    pub held: usize,
    /// Optional stdout/stderr readiness regexes (`webServer.wait`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitSpec>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Address {
    pub origin: String,
    pub port: u16,
    pub dynamic: bool,
    /// The daemon runs this server and it takes a pool slot. False for a user-started
    /// server on a fixed port, which the daemon only borrows.
    #[serde(default)]
    pub managed: bool,
    /// Named capture groups extracted from `webServer.wait` regexes (uppercased keys).
    #[serde(default)]
    pub captured_env: BTreeMap<String, String>,
}

/// `Queued` may precede the final `Ready` or `Failed`: every slot is leased and this
/// request waits its turn.
#[derive(Serialize, Deserialize)]
pub enum Reply {
    Queued,
    Ready(Address),
    Failed(String),
}

#[derive(Clone)]
enum WaitState {
    Pending,
    Ready(BTreeMap<String, String>),
    Failed(String),
}

struct CompiledStreamRegex {
    re: meta::Regex,
    cross_line: bool,
}

struct CompiledWait {
    stdout: Option<CompiledStreamRegex>,
    stderr: Option<CompiledStreamRegex>,
}

type DrainHandleList = Arc<std::sync::Mutex<(bool, Vec<JoinHandle<()>>)>>;

struct AbortOnDrop(DrainHandleList);

impl AbortOnDrop {
    fn new() -> Self {
        Self(Arc::new(std::sync::Mutex::new((false, Vec::new()))))
    }

    fn handle_list(&self) -> DrainHandleList {
        Arc::clone(&self.0)
    }

    fn push_to(list: &DrainHandleList, handle: JoinHandle<()>) {
        if let Ok(mut guard) = list.lock() {
            if guard.0 {
                handle.abort();
            } else {
                guard.1.push(handle);
            }
        } else {
            handle.abort();
        }
    }

    fn abort_list(list: &DrainHandleList) {
        if let Ok(mut guard) = list.lock() {
            guard.0 = true;
            for handle in guard.1.drain(..) {
                handle.abort();
            }
        }
    }

    fn abort_all(&self) {
        Self::abort_list(&self.0);
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.abort_all();
    }
}

fn is_blocked_captured_env(upper: &str) -> bool {
    matches!(
        upper,
        "PATH"
            | "NODE_OPTIONS"
            | "NODE_PATH"
            | "NODE_REPL_EXTERNAL_MODULE"
            | "NODE_TLS_REJECT_UNAUTHORIZED"
            | "IFS"
            | "BASH_ENV"
            | "ENV"
            | "ZDOTDIR"
            | "HOME"
            | "SHELL"
            | "USER"
            | "TMPDIR"
            | "TMP"
            | "TEMP"
            | "SSL_CERT_FILE"
            | "SSL_CERT_DIR"
            | "CURL_CA_BUNDLE"
            | "REQUESTS_CA_BUNDLE"
            | "NODE_EXTRA_CA_CERTS"
            | "OPENSSL_CONF"
            | "OPENSSL_MODULES"
            | "OPENSSL_ENGINES"
            | "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "GIT_CONFIG"
            | "GIT_SSH"
            | "GIT_SSH_COMMAND"
            | "GIT_ASKPASS"
            | "GIT_EXTERNAL_DIFF"
            | "GIT_PROXY_COMMAND"
            | "GIT_EXEC_PATH"
            | "GIT_TEMPLATE_DIR"
            | "SSH_AUTH_SOCK"
            | "PYTHONSTARTUP"
            | "PYTHONPATH"
            | "PYTHONHOME"
            | "PERL5OPT"
            | "PERL5LIB"
            | "RUBYOPT"
            | "RUBYLIB"
            | "GCONV_PATH"
            | "JAVA_TOOL_OPTIONS"
            | "XDG_CONFIG_HOME"
            | "XDG_DATA_HOME"
            | "XDG_CACHE_HOME"
            | "PWDEBUG"
    ) || upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || upper.starts_with("PLAYRIGHT_")
        || upper.starts_with("PLAYWRIGHT_")
        || upper.starts_with("BUN_")
        || upper.starts_with("GIT_CONFIG_")
        || upper.starts_with("NPM_CONFIG_")
}

fn is_valid_env_ident(upper: &str) -> bool {
    let mut chars = upper.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_uppercase() || first == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Returns true when a regex can match across a `\n` boundary.
/// Carefully ignores `\n`/`\r` inside negated character classes (`[^...]`) and escaped `\\n`,
/// while recognizing `/s`, inline `(?s)`, `\n`, `\x0a`, `\u000a`, `\s`, `[\s\S]`, etc.
fn regex_can_match_newline(source: &str, dot_matches_new_line: bool) -> bool {
    if dot_matches_new_line {
        return true;
    }
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut in_class = false;
    let mut negated_class = false;
    let mut class_has_pos_neg_pair = 0u8; // bit 0: \s, bit 1: \S, bit 2: \d, bit 3: \D, bit 4: \w, bit 5: \W
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if !in_class || !negated_class {
                match next {
                    b'n' | b's' | b'v' | b'f' => {
                        if !in_class {
                            return true;
                        }
                        if next == b's' {
                            class_has_pos_neg_pair |= 1 << 0;
                        } else {
                            return true;
                        }
                    }
                    b'S' if in_class => class_has_pos_neg_pair |= 1 << 1,
                    b'd' if in_class => class_has_pos_neg_pair |= 1 << 2,
                    b'D' if in_class => class_has_pos_neg_pair |= 1 << 3,
                    b'w' if in_class => class_has_pos_neg_pair |= 1 << 4,
                    b'W' if in_class => class_has_pos_neg_pair |= 1 << 5,
                    b'x' if i + 3 < bytes.len()
                        && bytes[i + 2..i + 4].eq_ignore_ascii_case(b"0a") =>
                    {
                        return true;
                    }
                    b'u' => {
                        if i + 5 < bytes.len() && bytes[i + 2..i + 6].eq_ignore_ascii_case(b"000a") {
                            return true;
                        }
                        if i + 4 < bytes.len() && bytes[i + 2] == b'{' {
                            if let Some(rel_end) = bytes[i + 3..].iter().position(|&c| c == b'}') {
                                let hex = &source[i + 3..i + 3 + rel_end];
                                if u32::from_str_radix(hex, 16).ok() == Some(0x0a) {
                                    return true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            i += 2;
            continue;
        }
        if !in_class {
            if b == b'\n' {
                return true;
            }
            if b == b'[' {
                in_class = true;
                negated_class = i + 1 < bytes.len() && bytes[i + 1] == b'^';
                class_has_pos_neg_pair = 0;
                i += if negated_class { 2 } else { 1 };
                continue;
            }
            if b == b'(' && i + 2 < bytes.len() && bytes[i + 1] == b'?' {
                // Check inline flags like `(?s)` or `(?is:...)` before `-`.
                let mut j = i + 2;
                let mut saw_minus = false;
                while j < bytes.len() && bytes[j] != b')' && bytes[j] != b':' {
                    match bytes[j] {
                        b'-' => saw_minus = true,
                        b's' if !saw_minus => return true,
                        b'i' | b'm' | b'u' | b'x' | b'U' | b'R' | b's' => {}
                        _ => break,
                    }
                    j += 1;
                }
            }
        } else {
            if b == b'\n' && !negated_class {
                return true;
            }
            if b == b']' {
                if !negated_class
                    && ((class_has_pos_neg_pair & 0b000011) == 0b000011
                        || (class_has_pos_neg_pair & 0b001100) == 0b001100
                        || (class_has_pos_neg_pair & 0b110000) == 0b110000
                        || (class_has_pos_neg_pair & 0b000001) != 0)
                {
                    return true;
                }
                in_class = false;
                negated_class = false;
                class_has_pos_neg_pair = 0;
            }
        }
        i += 1;
    }
    false
}

fn pool_key_for(request: &Request, key_origin: &str) -> anyhow::Result<[u8; 32]> {
    let wait_tuple = request
        .wait
        .as_ref()
        .map(|w| (w.stdout.as_ref(), w.stderr.as_ref()));
    Ok(Sha256::digest(rmp_serde::to_vec_named(&(
        &request.cwd,
        &request.command,
        &request.env,
        key_origin,
        wait_tuple,
    ))?)
    .into())
}

fn compile_js_regex(stream_name: &str, spec: &RegexSpec) -> anyhow::Result<CompiledStreamRegex> {
    anyhow::ensure!(
        spec.source.len() <= MAX_WAIT_PATTERN_BYTES,
        "webServer.wait.{stream_name} regex exceeds {MAX_WAIT_PATTERN_BYTES} bytes"
    );
    let mut case_insensitive = false;
    let mut multi_line = false;
    let mut dot_matches_new_line = false;
    for ch in spec.flags.chars() {
        match ch {
            'i' => case_insensitive = true,
            'm' => multi_line = true,
            's' => dot_matches_new_line = true,
            'g' | 'u' | 'v' | 'd' => {}
            other => {
                anyhow::bail!("unsupported RegExp flag '{other}' in webServer.wait.{stream_name}");
            }
        }
    }
    let re = meta::Builder::new()
        .syntax(
            syntax::Config::new()
                .case_insensitive(case_insensitive)
                .multi_line(multi_line)
                .crlf(true)
                .dot_matches_new_line(dot_matches_new_line),
        )
        .configure(
            meta::Config::new()
                .nfa_size_limit(Some(MAX_REGEX_MEMORY_BYTES))
                .dfa_size_limit(Some(MAX_REGEX_MEMORY_BYTES))
                .hybrid_cache_capacity(MAX_REGEX_MEMORY_BYTES),
        )
        .build(&spec.source)
        .map_err(|e| anyhow::anyhow!("invalid webServer.wait.{stream_name} regex: {e}"))?;

    for name in re.group_info().pattern_names(PatternID::ZERO).flatten() {
        let upper = name.to_ascii_uppercase();
        anyhow::ensure!(
            is_valid_env_ident(&upper),
            "invalid capture group name '{name}' in webServer.wait.{stream_name}"
        );
        anyhow::ensure!(
            !is_blocked_captured_env(&upper),
            "webServer.wait.{stream_name} cannot capture protected environment variable '{upper}'"
        );
    }
    let cross_line = regex_can_match_newline(&spec.source, dot_matches_new_line);
    Ok(CompiledStreamRegex { re, cross_line })
}

fn compile_wait_spec(spec: &WaitSpec) -> anyhow::Result<CompiledWait> {
    anyhow::ensure!(
        spec.stdout.is_some() || spec.stderr.is_some(),
        "webServer.wait must specify at least one of `stdout` or `stderr`"
    );
    let stdout = match spec.stdout.as_ref() {
        Some(s) => Some(compile_js_regex("stdout", s)?),
        None => None,
    };
    let stderr = match spec.stderr.as_ref() {
        Some(s) => Some(compile_js_regex("stderr", s)?),
        None => None,
    };
    Ok(CompiledWait { stdout, stderr })
}

fn trim_front_utf8(buf: &mut String, max_bytes: usize) {
    if buf.len() <= max_bytes {
        return;
    }
    let mut cut = buf.len() - max_bytes;
    while cut < buf.len() && !buf.is_char_boundary(cut) {
        cut += 1;
    }
    buf.drain(..cut);
}

fn push_normalized_str(buf: &mut String, pending_cr: &mut bool, text: &str) {
    for ch in text.chars() {
        if *pending_cr {
            *pending_cr = false;
            if ch == '\n' {
                buf.push('\n');
                continue;
            }
            buf.push('\r');
        }
        if ch == '\r' {
            *pending_cr = true;
        } else {
            buf.push(ch);
        }
    }
}

fn append_normalized_chunk(
    buf: &mut String,
    pending_cr: &mut bool,
    pending_utf8: &mut Vec<u8>,
    raw: &[u8],
) {
    let mut slice: &[u8];
    let mut combined: Vec<u8>;
    if pending_utf8.is_empty() {
        slice = raw;
    } else {
        combined = std::mem::take(pending_utf8);
        combined.extend_from_slice(raw);
        slice = &combined;
    }
    while !slice.is_empty() {
        match std::str::from_utf8(slice) {
            Ok(valid) => {
                push_normalized_str(buf, pending_cr, valid);
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    // SAFETY: std::str::from_utf8 guaranteed `slice[..valid_up_to]` is valid UTF-8.
                    let valid = std::str::from_utf8(&slice[..valid_up_to]).unwrap_or_default();
                    push_normalized_str(buf, pending_cr, valid);
                }
                match err.error_len() {
                    Some(invalid_len) => {
                        push_normalized_str(buf, pending_cr, "\u{FFFD}");
                        slice = &slice[valid_up_to + invalid_len..];
                    }
                    None => {
                        // Incomplete multi-byte UTF-8 sequence at chunk end: carry up to 3 bytes.
                        pending_utf8.extend_from_slice(&slice[valid_up_to..]);
                        break;
                    }
                }
            }
        }
    }
}

fn extract_named_captures(
    re: &meta::Regex,
    haystack: &str,
    caps: &regex_automata::util::captures::Captures,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (idx, name_opt) in re
        .group_info()
        .pattern_names(PatternID::ZERO)
        .enumerate()
    {
        let Some(name) = name_opt else {
            continue;
        };
        let Some(span) = caps.get_group(idx) else {
            continue;
        };
        let val = &haystack[span.start..span.end];
        if val.contains('\0') {
            return Err("webServer.wait captured value contains a NUL byte".to_string());
        }
        if val.len() > MAX_CAPTURED_VALUE_BYTES {
            return Err(format!(
                "webServer.wait captured value exceeds {MAX_CAPTURED_VALUE_BYTES} bytes"
            ));
        }
        let upper = name.to_ascii_uppercase();
        if is_blocked_captured_env(&upper) || !is_valid_env_ident(&upper) {
            return Err(format!(
                "webServer.wait cannot capture protected environment variable '{upper}'"
            ));
        }
        out.insert(upper, val.to_string());
    }
    Ok(out)
}

async fn match_and_drain_stream<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    compiled: CompiledStreamRegex,
    stream_name: &'static str,
    drain_handles: DrainHandleList,
) -> Result<BTreeMap<String, String>, String> {
    let mut buf = String::new();
    let mut pending_cr = false;
    let mut pending_utf8 = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut caps = compiled.re.create_captures();
    let mut last_line_end = 0usize;
    let spawn_drain = |mut r: R| {
        let h = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
        });
        AbortOnDrop::push_to(&drain_handles, h);
    };
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if !pending_utf8.is_empty() {
                    let rem = std::mem::take(&mut pending_utf8);
                    let tail = String::from_utf8_lossy(&rem);
                    push_normalized_str(&mut buf, &mut pending_cr, &tail);
                }
                if pending_cr {
                    buf.push('\r');
                }
                if !buf.is_empty() {
                    trim_front_utf8(&mut buf, MAX_WAIT_BUFFER_BYTES);
                    compiled.re.captures(&buf, &mut caps);
                    if caps.is_match() {
                        return extract_named_captures(&compiled.re, &buf, &caps);
                    }
                }
                return Err(format!(
                    "webServer {stream_name} closed before webServer.wait.{stream_name} matched"
                ));
            }
            Ok(n) => {
                let prev_len = buf.len();
                append_normalized_chunk(&mut buf, &mut pending_cr, &mut pending_utf8, &chunk[..n]);
                if !compiled.cross_line {
                    // Line-oriented O(N) scanning: match only complete `\n`-terminated lines so
                    // greedy captures (`\d+`, `\S+`, `(?m)^...$`) are never truncated mid-write
                    // and noisy startup logs never trigger quadratic 256 KiB rescans/memmoves.
                    let mut offset = 0;
                    while let Some(rel_nl) = buf[offset..].find('\n') {
                        let line = &buf[offset..offset + rel_nl];
                        compiled.re.captures(line, &mut caps);
                        if caps.is_match() {
                            let captured = extract_named_captures(&compiled.re, line, &caps)?;
                            spawn_drain(reader);
                            return Ok(captured);
                        }
                        offset += rel_nl + 1;
                    }
                    if offset > 0 {
                        buf.drain(..offset);
                    }
                    if buf.len() > MAX_WAIT_BUFFER_BYTES {
                        trim_front_utf8(&mut buf, MAX_WAIT_BUFFER_BYTES);
                    }
                } else {
                    // Cross-line regex (`/s`, `\s`, `[\s\S]`, explicit `\n`): first test each
                    // newly completed line (so `^...$` without `/m` still works on single lines
                    // like `/^Started\s+port=(?<port>\d+)$/`), then test `&buf[..last_nl]` across
                    // lines (stripping trailing `\n` so `$` matches the end of the completed block).
                    if buf[prev_len..].contains('\n') {
                        let mut line_off = last_line_end.min(buf.len());
                        while let Some(rel_nl) = buf[line_off..].find('\n') {
                            let line = &buf[line_off..line_off + rel_nl];
                            compiled.re.captures(line, &mut caps);
                            if caps.is_match() {
                                let captured = extract_named_captures(&compiled.re, line, &caps)?;
                                spawn_drain(reader);
                                return Ok(captured);
                            }
                            line_off += rel_nl + 1;
                        }
                        last_line_end = line_off;
                        if let Some(last_nl) = buf.rfind('\n') {
                            let complete = &buf[..last_nl];
                            compiled.re.captures(complete, &mut caps);
                            if caps.is_match() {
                                let captured =
                                    extract_named_captures(&compiled.re, complete, &caps)?;
                                spawn_drain(reader);
                                return Ok(captured);
                            }
                        }
                    }
                    if buf.len() >= MAX_WAIT_BUFFER_BYTES * 2 {
                        let before = buf.len();
                        trim_front_utf8(&mut buf, MAX_WAIT_BUFFER_BYTES);
                        let drained = before - buf.len();
                        last_line_end = last_line_end.saturating_sub(drained);
                    }
                }
            }
            Err(_) => {
                return Err(format!(
                    "failed reading webServer {stream_name} while waiting for webServer.wait.{stream_name}"
                ));
            }
        }
    }
}

struct Endpoint {
    host: String,
    port: u16,
    https: bool,
    path: String,
}

impl Endpoint {
    fn parse(url: &str) -> anyhow::Result<Self> {
        let https = url.starts_with("https://");
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .unwrap_or(url);
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(idx) => {
                let tail = &rest[idx..];
                let path = match tail.split_once('#') {
                    Some((before_hash, _)) => before_hash,
                    None => tail,
                };
                let path = if path.starts_with('/') {
                    path.to_string()
                } else {
                    format!("/{path}")
                };
                (&rest[..idx], path)
            }
            None => (rest, "/".to_string()),
        };
        let authority = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !authority.ends_with(']') => (host, port.parse::<u16>()?),
            _ => (authority, if https { 443 } else { 80 }),
        };
        anyhow::ensure!(
            !host.is_empty() && !url.bytes().any(|b| b.is_ascii_control()),
            "invalid webServer URL"
        );
        if port == 0 {
            anyhow::ensure!(
                matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
                "webServer port 0 requires a loopback URL"
            );
        }
        Ok(Self {
            host: host.into(),
            port,
            https,
            path,
        })
    }

    fn address(&self, port: u16) -> Address {
        let scheme = if self.https { "https" } else { "http" };
        Address {
            origin: format!("{scheme}://{}:{port}", self.host),
            port,
            dynamic: self.port == 0,
            managed: false,
            captured_env: BTreeMap::new(),
        }
    }

    async fn connect(&self, port: u16) -> std::io::Result<TcpStream> {
        TcpStream::connect(format!("{}:{port}", self.host)).await
    }

    async fn ready(&self, port: u16) -> bool {
        if self.https {
            let url = format!("{}{}", self.address(port).origin, self.path);
            let output = Command::new("/usr/bin/curl")
                .env_clear()
                .kill_on_drop(true)
                .args([
                    "-q",
                    "--noproxy",
                    "*",
                    "--max-time",
                    "2",
                    "--silent",
                    "--globoff",
                    "--output",
                    "/dev/null",
                    "--write-out",
                    "%{http_code}",
                    "--",
                    &url,
                ])
                .output()
                .await;
            return output.is_ok_and(|out| out.status.success() && valid_status(&out.stdout));
        }
        let Ok(mut stream) = self.connect(port).await else {
            return false;
        };
        let req = format!(
            "GET {} HTTP/1.0\r\nHost: {}:{port}\r\nConnection: close\r\n\r\n",
            self.path, self.host
        );
        let mut head = [0; 13];
        stream.write_all(req.as_bytes()).await.is_ok()
            && stream.read_exact(&mut head).await.is_ok()
            && head.starts_with(b"HTTP/1.")
            && head[8] == b' '
            && head[12].is_ascii_whitespace()
            && valid_status(&head[9..12])
    }
}

fn valid_status(code: &[u8]) -> bool {
    matches!(
        code,
        [b'2'..=b'3', b'0'..=b'9', b'0'..=b'9'] | b"400" | b"401" | b"402" | b"403"
    )
}

struct Server {
    id: u64,
    key: [u8; 32],
    _marker: Option<recovery::Marker>,
    port: u16,
    pgid: i32,
    child: Child,
    leases: usize,
    idle_since: Option<Instant>,
    wait_rx: Option<watch::Receiver<WaitState>>,
    wait_task: Option<JoinHandle<()>>,
    wait_drains: AbortOnDrop,
}

impl Server {
    fn wait_failed(&self) -> bool {
        self.wait_rx
            .as_ref()
            .is_some_and(|rx| matches!(&*rx.borrow(), WaitState::Failed(_)))
    }
    fn spawn(
        dir: &std::path::Path,
        id: u64,
        request: Request,
        key: [u8; 32],
        endpoint: Option<&Endpoint>,
        port: u16,
        compiled_wait: Option<CompiledWait>,
    ) -> anyhow::Result<Self> {
        let has_stdout_wait = compiled_wait.as_ref().is_some_and(|w| w.stdout.is_some());
        let has_stderr_wait = compiled_wait.as_ref().is_some_and(|w| w.stderr.is_some());
        let umask = SPAWN_UMASK.load(Ordering::Relaxed) as libc::mode_t;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &request.command])
            .current_dir(&request.cwd)
            .env_clear()
            .envs(&request.env)
            .stdin(Stdio::null())
            .stdout(if has_stdout_wait {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(if has_stderr_wait {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .process_group(0)
            .kill_on_drop(true);
        if endpoint.is_some_and(|ep| ep.port == 0) {
            command.env("PORT", port.to_string());
        }
        {
            let max_fd = unsafe {
                let mut rlim: libc::rlimit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) == 0 && rlim.rlim_cur > 0 {
                    rlim.rlim_cur.clamp(256, 4096) as libc::c_int
                } else {
                    1024
                }
            };
            unsafe {
                command.pre_exec(move || {
                    libc::umask(umask);
                    for fd in 3..max_fd {
                        let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                    Ok(())
                });
            }
        }
        let mut child = command.spawn()?;
        let pgid = child.id().expect("just spawned") as i32;
        reaper::track(reaper::Target::Group(pgid));

        let wait_drains = AbortOnDrop::new();
        let (wait_rx, wait_task) = if let Some(cw) = compiled_wait {
            let (tx, rx) = watch::channel(WaitState::Pending);
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();
            let drain_list = wait_drains.handle_list();
            let handle = tokio::spawn(async move {
                let out_drains = Arc::clone(&drain_list);
                let stdout_fut = async {
                    match (cw.stdout, stdout_pipe) {
                        (Some(re), Some(pipe)) => {
                            match_and_drain_stream(pipe, re, "stdout", out_drains).await
                        }
                        (Some(_), None) => Err("webServer stdout pipe unavailable".to_string()),
                        (None, _) => Ok(BTreeMap::new()),
                    }
                };
                let err_drains = Arc::clone(&drain_list);
                let stderr_fut = async {
                    match (cw.stderr, stderr_pipe) {
                        (Some(re), Some(pipe)) => {
                            match_and_drain_stream(pipe, re, "stderr", err_drains).await
                        }
                        (Some(_), None) => Err("webServer stderr pipe unavailable".to_string()),
                        (None, _) => Ok(BTreeMap::new()),
                    }
                };
                let final_state = match tokio::try_join!(stdout_fut, stderr_fut) {
                    Ok((mut merged, err_caps)) => {
                        merged.extend(err_caps);
                        WaitState::Ready(merged)
                    }
                    Err(msg) => {
                        AbortOnDrop::abort_list(&drain_list);
                        WaitState::Failed(msg)
                    }
                };
                let _ = tx.send(final_state);
            });
            (Some(rx), Some(handle))
        } else {
            (None, None)
        };

        Ok(Self {
            id,
            key,
            port,
            pgid,
            _marker: recovery::Marker::create(dir, pgid),
            child,
            leases: 1,
            idle_since: None,
            wait_rx,
            wait_task,
            wait_drains,
        })
    }

    fn kill_group(&mut self) {
        if let Some(handle) = self.wait_task.take() {
            handle.abort();
        }
        self.wait_drains.abort_all();
        if self.pgid > 1 {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
            reaper::untrack(reaper::Target::Group(self.pgid));
            self.pgid = 0;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill_group();
    }
}

pub(crate) struct Pool {
    servers: Vec<Server>,
    dir: PathBuf,
    next_id: u64,
    mutation_epoch: u64,
    limit: usize,
    idle: Duration,
    closed: bool,
    /// Requests waiting for a slot, in arrival order. Only the head may start a server.
    queue: VecDeque<u64>,
    next_ticket: u64,
    changed: Arc<Notify>,
}

enum AcquireDecision {
    Granted {
        id: Option<u64>,
        address: Address,
        reused_idle: bool,
    },
    NeedsFixedPortProbe {
        epoch: u64,
    },
    /// Every slot is leased (or an earlier request is queued): wait with this ticket.
    Full {
        ticket: u64,
    },
}

impl Pool {
    pub(crate) fn new(config: &DaemonConfig, dir: PathBuf) -> Self {
        Self {
            servers: Vec::new(),
            dir,
            next_id: 0,
            mutation_epoch: 0,
            limit: config.max_web_servers,
            idle: Duration::from_secs(config.web_server_idle_secs),
            closed: false,
            queue: VecDeque::new(),
            next_ticket: 0,
            changed: Arc::new(Notify::new()),
        }
    }

    /// Drop a request from the queue (granted, failed, or its runner went away).
    fn leave(&mut self, ticket: u64) {
        self.queue.retain(|t| *t != ticket);
        self.changed.notify_waiters();
    }

    async fn remove(&mut self, index: usize) {
        self.mutation_epoch += 1;
        let mut server = self.servers.swap_remove(index);
        server.kill_group();
        let _ = server.child.wait().await;
        self.changed.notify_waiters();
    }

    pub(crate) fn active_lease_count(&self) -> u32 {
        let leases: usize = self.servers.iter().map(|s| s.leases).sum();
        u32::try_from(leases).unwrap_or(u32::MAX)
    }

    pub(crate) fn snapshot(&self) -> Vec<crate::top::Server> {
        self.servers.iter().map(|s| crate::top::Server {
            pid: s.pgid as u32,
            port: s.port,
            leases: s.leases,
            idle_secs: s.idle_since.map(|t| t.elapsed().as_secs()),
        }).collect()
    }

    pub(crate) async fn shutdown(&mut self) {
        self.closed = true;
        while !self.servers.is_empty() {
            self.remove(0).await;
        }
    }

    pub(crate) async fn sweep(&mut self) -> bool {
        for i in (0..self.servers.len()).rev() {
            let server = &mut self.servers[i];
            if server.idle_since.is_some_and(|t| t.elapsed() >= self.idle)
                || (server.leases == 0 && server.wait_failed())
                || matches!(server.child.try_wait(), Ok(Some(_)))
            {
                self.remove(i).await;
            }
        }
        !self.servers.is_empty()
    }

    fn allocate(&self, endpoint: &Endpoint) -> anyhow::Result<u16> {
        // A server can be starting and not listening yet. Reserve its number in the pool too.
        let host = if endpoint.host == "[::1]" {
            "::1"
        } else {
            "127.0.0.1"
        };
        for _ in 0..16 {
            let listener = std::net::TcpListener::bind((host, 0))?;
            let port = listener.local_addr()?.port();
            if endpoint.host == "localhost" {
                match std::net::TcpListener::bind(("::1", port)) {
                    Ok(_v6) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                    Err(_) => {}
                }
            }
            drop(listener);
            if !self.servers.iter().any(|s| s.port == port) {
                return Ok(port);
            }
        }
        anyhow::bail!("could not allocate a free webServer port")
    }

    async fn acquire(
        &mut self,
        request: Request,
        endpoint: Option<&Endpoint>,
        probed: Option<(u64, bool)>,
        ticket: Option<u64>,
        compiled_wait: &mut Option<CompiledWait>,
    ) -> anyhow::Result<AcquireDecision> {
        anyhow::ensure!(!self.closed, "daemon shutting down");
        self.sweep().await;
        let key_origin = endpoint
            .map(|ep| ep.address(ep.port).origin)
            .unwrap_or_default();
        // Keep only a fingerprint, never a second long-lived copy of the runner's
        // environment. The BTreeMap gives stable ordering. Each run probes its own path.
        let key = pool_key_for(&request, &key_origin)?;
        let make_address = |port: u16| -> Address {
            match endpoint {
                Some(ep) => ep.address(port),
                None => Address {
                    origin: String::new(),
                    port: 0,
                    dynamic: false,
                    managed: false,
                    captured_env: BTreeMap::new(),
                },
            }
        };
        if let Some(server) = self.servers.iter_mut().find(|s| {
            s.key == key
                && !s.wait_failed()
                && !(endpoint.is_none() && !request.reuse_existing && s.idle_since.is_some())
        }) {
            let reused_idle = server.idle_since.is_some();
            server.leases += 1;
            server.idle_since = None;
            return Ok(AcquireDecision::Granted {
                id: Some(server.id),
                address: make_address(server.port),
                reused_idle,
            });
        }
        if let Some(ep) = endpoint.filter(|ep| ep.port != 0) {
            anyhow::ensure!(
                !self.servers.iter().any(|s| s.port == ep.port),
                "webServer port {} belongs to a different managed server. Use port 0 for automatic allocation",
                ep.port
            );
            let Some((epoch, occupied)) = probed.filter(|(ep_epoch, _)| *ep_epoch == self.mutation_epoch)
            else {
                return Ok(AcquireDecision::NeedsFixedPortProbe {
                    epoch: self.mutation_epoch,
                });
            };
            let _ = epoch;
            if occupied {
                anyhow::ensure!(
                    request.reuse_existing,
                    "webServer port {} is already in use",
                    ep.port
                );
                return Ok(AcquireDecision::Granted {
                    id: None,
                    address: ep.address(ep.port),
                    reused_idle: false,
                });
            }
        }
        // First come, first served: only the head of the queue may take a free slot.
        let behind_others = match ticket {
            Some(t) => self.queue.front() != Some(&t),
            None => !self.queue.is_empty(),
        };
        let oldest_idle = self
            .servers
            .iter()
            .enumerate()
            .filter_map(|(i, s)| Some((s.idle_since?, i)))
            .min();
        if behind_others || (self.servers.len() >= self.limit && oldest_idle.is_none()) {
            anyhow::ensure!(
                request.held < self.limit,
                "this run holds {} webServers and daemon.max_web_servers is {}: it can never get another",
                request.held,
                self.limit
            );
            let ticket = ticket.unwrap_or_else(|| {
                self.next_ticket += 1;
                self.queue.push_back(self.next_ticket);
                self.next_ticket
            });
            return Ok(AcquireDecision::Full { ticket });
        }
        if self.servers.len() >= self.limit {
            let (_, i) = oldest_idle.expect("checked above");
            self.remove(i).await;
        }
        if let Some(t) = ticket {
            self.leave(t);
        }
        let port = match endpoint {
            Some(ep) if ep.port == 0 => self.allocate(ep)?,
            Some(ep) => ep.port,
            None => 0,
        };
        self.next_id += 1;
        self.mutation_epoch += 1;
        self.servers.push(Server::spawn(
            &self.dir,
            self.next_id,
            request,
            key,
            endpoint,
            port,
            compiled_wait.take(),
        )?);
        Ok(AcquireDecision::Granted {
            id: Some(self.next_id),
            address: make_address(port),
            reused_idle: false,
        })
    }

    async fn release(&mut self, id: u64, keep_warm: bool) {
        let Some(i) = self.servers.iter().position(|s| s.id == id) else {
            return;
        };
        let server = &mut self.servers[i];
        server.leases -= 1;
        if server.leases == 0 {
            if keep_warm && !self.idle.is_zero() {
                server.idle_since = Some(Instant::now());
            } else {
                self.remove(i).await;
            }
        }
        self.changed.notify_waiters();
    }
}

type Acquired = (Option<Endpoint>, Option<u64>, Address, bool);

/// `Ok(None)`: the runner went away while queued.
async fn acquire(
    state: &DaemonState,
    mut req: Request,
    stream: &mut UnixStream,
    announced: &mut bool,
) -> anyhow::Result<Option<Acquired>> {
    let endpoint = if req.url.trim().is_empty() {
        anyhow::ensure!(
            req.wait.is_some(),
            "webServer must specify `url`, `port`, or `wait`"
        );
        None
    } else {
        Some(Endpoint::parse(&req.url)?)
    };
    if endpoint.as_ref().is_some_and(|ep| ep.port == 0) {
        req.env.remove(std::ffi::OsStr::new("PORT"));
    }
    // Validate & compile wait regexes ONCE before acquiring the global pool mutex.
    let mut compiled_wait = match req.wait.as_ref() {
        Some(spec) => Some(compile_wait_spec(spec)?),
        None => None,
    };
    let changed = state.web_servers.lock().await.changed.clone();
    let mut ticket = None;
    let result = acquire_in_turn(
        state,
        &req,
        endpoint.as_ref(),
        stream,
        &changed,
        &mut ticket,
        announced,
        &mut compiled_wait,
    )
    .await;
    if let Some(t) = ticket {
        state.web_servers.lock().await.leave(t);
    }
    Ok(result?.map(|(id, address, reused_idle)| (endpoint, id, address, reused_idle)))
}

#[allow(clippy::too_many_arguments)]
async fn acquire_in_turn(
    state: &DaemonState,
    req: &Request,
    endpoint: Option<&Endpoint>,
    stream: &mut UnixStream,
    changed: &Notify,
    ticket: &mut Option<u64>,
    announced: &mut bool,
    compiled_wait: &mut Option<CompiledWait>,
) -> anyhow::Result<Option<(Option<u64>, Address, bool)>> {
    let mut probed: Option<(u64, bool)> = None;
    let mut probes = 0;
    loop {
        // Arm the wake-up before looking at the pool so a release cannot slip between.
        let wake = changed.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        // Check managed entries under the lock first so a releasing managed server on a
        // fixed port cannot race with an unlocked TCP occupancy probe.
        let decision = state
            .web_servers
            .lock()
            .await
            .acquire(req.clone(), endpoint, probed, *ticket, compiled_wait)
            .await?;
        match decision {
            AcquireDecision::Granted {
                id,
                address,
                reused_idle,
            } => return Ok(Some((id, address, reused_idle))),
            AcquireDecision::NeedsFixedPortProbe { epoch } => {
                let ep = endpoint.expect("NeedsFixedPortProbe requires endpoint");
                probes += 1;
                anyhow::ensure!(
                    probes <= 4,
                    "webServer port {} state kept changing during startup",
                    ep.port
                );
                let occupied = matches!(
                    timeout(Duration::from_millis(500), ep.connect(ep.port)).await,
                    Ok(Ok(_))
                );
                probed = Some((epoch, occupied));
            }
            AcquireDecision::Full { ticket: t } => {
                *ticket = Some(t);
                // The runner prints one wait notice; retries do not repeat the frame.
                if !*announced {
                    *announced = true;
                    if write_frame(&mut *stream, MsgPack, &Reply::Queued)
                        .await
                        .is_err()
                    {
                        return Ok(None);
                    }
                }
                probes = 0;
                probed = None;
                let mut byte = [0];
                tokio::select! {
                    _ = &mut wake => {}
                    _ = tokio::time::sleep(QUEUE_POLL) => {}
                    // The runner never writes after its request: EOF (or anything) means it left.
                    _ = stream.read(&mut byte) => return Ok(None),
                }
            }
        }
    }
}

async fn wait_ready(
    state: &DaemonState,
    id: Option<u64>,
    endpoint: Option<&Endpoint>,
    port: u16,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut wait_rx = if let Some(id) = id {
        let pool = state.web_servers.lock().await;
        pool.servers
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.wait_rx.clone())
    } else {
        None
    };

    let mut captured_env: Option<BTreeMap<String, String>> = if wait_rx.is_some() {
        None
    } else {
        Some(BTreeMap::new())
    };
    let mut http_ready = endpoint.is_none();

    loop {
        let wait_snapshot = wait_rx.as_ref().map(|rx| rx.borrow().clone());
        if let Some(ws) = wait_snapshot {
            match ws {
                WaitState::Ready(caps) => {
                    captured_env = Some(caps);
                    wait_rx = None;
                }
                WaitState::Failed(msg) => {
                    anyhow::bail!("{msg}");
                }
                WaitState::Pending => {}
            }
        }

        if let Some(id) = id {
            let mut pool = state.web_servers.lock().await;
            let Some(i) = pool.servers.iter().position(|s| s.id == id) else {
                anyhow::bail!("webServer exited before it was ready");
            };
            if let Some(status) = pool.servers[i].child.try_wait()? {
                // If regex already matched before exit, still surface exit since the server died.
                pool.remove(i).await;
                anyhow::bail!("webServer exited before it was ready ({status})");
            }
        }

        if http_ready && captured_env.is_some() {
            return Ok(captured_env.unwrap_or_default());
        }

        if !http_ready {
            if let Some(ep) = endpoint {
                if timeout(Duration::from_secs(2), ep.ready(port))
                    .await
                    .unwrap_or(false)
                {
                    // A competing listener can answer while the child is still exiting
                    // with EADDRINUSE. Recheck the group leader before granting the lease.
                    http_ready = true;
                    continue;
                }
            }
        }

        if let Some(rx) = wait_rx.as_mut() {
            match timeout(Duration::from_millis(50), rx.changed()).await {
                Ok(Ok(())) | Err(_) => {}
                Ok(Err(_)) => {
                    anyhow::bail!("webServer wait monitor terminated unexpectedly");
                }
            }
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

pub(crate) async fn serve(mut stream: UnixStream, state: Arc<DaemonState>) {
    if !stream
        .peer_cred()
        .is_ok_and(|p| p.uid() == unsafe { libc::geteuid() })
    {
        return;
    }
    let Ok(Ok(Some(req))) = timeout(
        Duration::from_secs(10),
        read_frame::<_, Request>(&mut stream, MsgPack),
    )
    .await
    else {
        return;
    };
    state.touch_activity();
    let mut announced = false;
    let mut started_at: Option<Instant> = None;
    for attempt in 0..3 {
        let mut byte = [0];
        let (endpoint, id, mut address, reused_idle) =
            match acquire(&state, req.clone(), &mut stream, &mut announced).await {
                Ok(Some(acquired)) => acquired,
                Ok(None) => return,
                Err(err) => {
                    let _ = write_frame(&mut stream, MsgPack, &Reply::Failed(err.to_string())).await;
                    return;
                }
            };
        address.managed = id.is_some();
        // Time spent queued does not count against the server's startup timeout; retries share one budget.
        let started = *started_at.get_or_insert_with(Instant::now);
        let ms = req
            .timeout_ms
            .saturating_sub(started.elapsed().as_millis() as u64);
        let dynamic = address.dynamic;
        let wait_only = endpoint.is_none();
        let has_wait = req.wait.is_some();
        let port = address.port;
        let ready = tokio::select! {
            _ = stream.read(&mut byte) => None,
            res = timeout(Duration::from_millis(ms), wait_ready(&state, id, endpoint.as_ref(), address.port)) => {
                Some(match res {
                    Ok(Ok(captured_env)) => {
                        address.captured_env = captured_env;
                        Reply::Ready(address)
                    }
                    Ok(Err(err)) => Reply::Failed(err.to_string()),
                    Err(_) => {
                        if wait_only {
                            Reply::Failed(format!("webServer.wait regex did not match within {ms}ms"))
                        } else if has_wait {
                            Reply::Failed(format!("webServer did not become reachable at {} and match webServer.wait within {ms}ms", address.origin))
                        } else {
                            Reply::Failed(format!("webServer did not become reachable at {} within {ms}ms", address.origin))
                        }
                    }
                })
            }
        };
        // Retry if a warm-idle server died right as we reused it, or if a dynamic launch lost
        // its port to another listener. Concurrent waiters rejoin through normal pool lookup.
        if attempt < 2
            && matches!(&ready, Some(Reply::Failed(_)))
            && started.elapsed() < Duration::from_millis(req.timeout_ms)
            && (reused_idle
                || (dynamic
                    && endpoint.as_ref().is_some_and(|ep| {
                        // Checked async below when endpoint is present
                        ep.port == 0
                    })
                    && match endpoint.as_ref() {
                        Some(ep) => matches!(
                            timeout(Duration::from_millis(100), ep.connect(port)).await,
                            Ok(Ok(_))
                        ),
                        None => false,
                    }))
        {
            if let Some(id) = id {
                state.web_servers.lock().await.release(id, false).await;
            }
            continue;
        }
        let mut keep_warm = false;
        if let Some(reply) = ready {
            if write_frame(&mut stream, MsgPack, &reply).await.is_ok()
                && matches!(reply, Reply::Ready(_))
            {
                keep_warm = dynamic || (wait_only && req.reuse_existing);
                let _ = stream.read(&mut byte).await;
            }
        }
        if let Some(id) = id {
            state.web_servers.lock().await.release(id, keep_warm).await;
        }
        state.touch_activity();
        break;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parse_rejects_ascii_control_chars() {
        assert!(Endpoint::parse("http://127.0.0.1:3000/health").is_ok());
        for bad in [
            "http://127.0.0.1:3000/\r\nX-Injected: 1",
            "http://127.0.0.1:3000/a\nb",
            "http://127.0.0.1:3000/a\0b",
            "http://127.0.0.1:3000/a\tb",
            "http://127.0.0.1:3000/a\x1fb",
            "http://127.0.0.1:3000/a\x7fb",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn compile_wait_spec_blocks_sensitive_env_names_and_bad_flags() {
        for blocked in [
            "path",
            "PATH",
            "ld_preload",
            "DYLD_INSERT_LIBRARIES",
            "playright_runtime_dir",
            "NODE_OPTIONS",
            "node_tls_reject_unauthorized",
            "BUN_CONFIG_REGISTRY",
            "HOME",
            "TMPDIR",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_GLOBAL",
            "GIT_TEMPLATE_DIR",
            "SSH_AUTH_SOCK",
            "HTTPS_PROXY",
            "OPENSSL_CONF",
            "OPENSSL_MODULES",
            "SSL_CERT_DIR",
            "CURL_CA_BUNDLE",
            "ZDOTDIR",
            "PERL5OPT",
            "RUBYOPT",
            "GCONV_PATH",
            "PLAYWRIGHT_BROWSERS_PATH",
            "NPM_CONFIG_REGISTRY",
            "XDG_CONFIG_HOME",
            "PWDEBUG",
            "PYTHONPATH",
        ] {
            let spec = WaitSpec {
                stdout: Some(RegexSpec {
                    source: format!("ready (?<{blocked}>\\w+)"),
                    flags: String::new(),
                }),
                stderr: None,
            };
            let err = compile_wait_spec(&spec).err().expect("must reject blocked env");
            assert!(
                err.to_string().contains("protected environment variable"),
                "unexpected error for {blocked}: {err}"
            );
        }

        // Empty wait spec fails closed
        assert!(compile_wait_spec(&WaitSpec::default()).is_err());

        // Unknown flag fails closed
        let bad_flag = WaitSpec {
            stdout: Some(RegexSpec {
                source: "ok".to_string(),
                flags: "z".to_string(),
            }),
            stderr: None,
        };
        assert!(compile_wait_spec(&bad_flag).is_err());

        // Sticky 'y' flag and > 4 KiB patterns fail closed
        let sticky_flag = WaitSpec {
            stdout: Some(RegexSpec {
                source: "ok".to_string(),
                flags: "y".to_string(),
            }),
            stderr: None,
        };
        assert!(compile_wait_spec(&sticky_flag).is_err());

        let too_big = WaitSpec {
            stdout: Some(RegexSpec {
                source: "a".repeat(MAX_WAIT_PATTERN_BYTES + 1),
                flags: String::new(),
            }),
            stderr: None,
        };
        assert!(compile_wait_spec(&too_big).is_err());

        // Valid named captures with JS flags (i, m, s, g) and Unicode word boundaries (\b/\B) compile cleanly
        let ok = WaitSpec {
            stdout: Some(RegexSpec {
                source: r"\bListening on port (?<dyn_port>\d+)\b tag=(?<server_tag>\w+)\b".to_string(),
                flags: "img".to_string(),
            }),
            stderr: None,
        };
        assert!(compile_wait_spec(&ok).is_ok());
    }

    #[test]
    fn trim_front_utf8_preserves_multibyte_char_boundaries() {
        let mut s = "é".repeat(200); // 400 bytes
        trim_front_utf8(&mut s, 101);
        assert!(s.len() <= 101);
        assert!(s.chars().all(|c| c == 'é'));
    }

    #[tokio::test]
    async fn match_and_drain_stream_extracts_crlf_captures_and_drains_large_tail() {
        let re = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"\bREADY port=(?<dyn_port>\d+) tag=(?<server_tag>[^\r\n]+)$".to_string(),
                flags: "mi".to_string(),
            },
        )
        .unwrap();
        let drains = AbortOnDrop::new();
        let (mut writer, reader) = tokio::io::duplex(4096);
        let matcher = tokio::spawn(match_and_drain_stream(
            reader,
            re,
            "stdout",
            drains.handle_list(),
        ));
        // Split `\r\n`, greedy `\d+` ("4" + "3210"), AND 2-byte UTF-8 (`é` = [0xC3, 0xA9])
        // across separate flushed writes to prove mid-chunk captures are NEVER truncated!
        writer.write_all(b"booting...\r").await.unwrap();
        writer.write_all(b"\nready port=4").await.unwrap();
        tokio::task::yield_now().await;
        writer.write_all(b"3210 tag=caf\xc3").await.unwrap();
        tokio::task::yield_now().await;
        writer.write_all(b"\xa9-1\r\n").await.unwrap();
        // Write >300 KiB after match to verify continuous background draining never stalls!
        let big = vec![b'x'; 300 * 1024];
        writer.write_all(&big).await.unwrap();
        drop(writer);

        let caps = matcher.await.unwrap().expect("expected regex match");
        assert_eq!(caps.get("DYN_PORT").map(String::as_str), Some("43210"));
        assert_eq!(caps.get("SERVER_TAG").map(String::as_str), Some("café-1"));
    }

    #[tokio::test]
    async fn match_and_drain_stream_handles_eof_nul_and_oversized_captures() {
        // 1. EOF without match fails cleanly.
        let re1 = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"READY (?<tok>\w+)".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        let drains1 = AbortOnDrop::new();
        let (mut w1, r1) = tokio::io::duplex(256);
        w1.write_all(b"starting...\n").await.unwrap();
        drop(w1);
        let err1 = match_and_drain_stream(r1, re1, "stdout", drains1.handle_list())
            .await
            .unwrap_err();
        assert!(err1.contains("closed before"), "unexpected error: {err1}");

        // 2. Unterminated trailing line matches cleanly at EOF.
        let re2 = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"READY (?<tok>\w+)".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        let drains2 = AbortOnDrop::new();
        let (mut w2, r2) = tokio::io::duplex(256);
        w2.write_all(b"READY eof_ok").await.unwrap();
        drop(w2);
        let caps2 = match_and_drain_stream(r2, re2, "stdout", drains2.handle_list())
            .await
            .unwrap();
        assert_eq!(caps2.get("TOK").map(String::as_str), Some("eof_ok"));

        // 3. NUL byte in captured value fails closed without leaking the value.
        let re3 = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"SECRET=(?<my_val>[^\n]+)".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        let drains3 = AbortOnDrop::new();
        let (mut w3, r3) = tokio::io::duplex(256);
        w3.write_all(b"SECRET=super\0secret\n").await.unwrap();
        drop(w3);
        let err3 = match_and_drain_stream(r3, re3, "stdout", drains3.handle_list())
            .await
            .unwrap_err();
        assert!(err3.contains("NUL byte"), "unexpected error: {err3}");
        assert!(!err3.contains("super"), "error must not leak captured secret: {err3}");

        // 4. Captured value > 64 KiB fails closed.
        let re4 = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"BIG=(?<my_big>[a-z]+)".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        let drains4 = AbortOnDrop::new();
        let (mut w4, r4) = tokio::io::duplex(128 * 1024);
        let payload = format!("BIG={}\n", "a".repeat(MAX_CAPTURED_VALUE_BYTES + 10));
        w4.write_all(payload.as_bytes()).await.unwrap();
        drop(w4);
        let err4 = match_and_drain_stream(r4, re4, "stdout", drains4.handle_list())
            .await
            .unwrap_err();
        assert!(err4.contains("exceeds"), "unexpected error: {err4}");
    }

    #[test]
    fn pool_key_distinguishes_stdout_and_stderr_wait_specs() {
        let base_req = Request {
            cwd: PathBuf::from("/tmp/project"),
            command: "node server.mjs".to_string(),
            url: String::new(),
            env: BTreeMap::new(),
            reuse_existing: true,
            timeout_ms: 15_000,
            held: 0,
            wait: None,
        };
        let mut req_out = base_req.clone();
        req_out.wait = Some(WaitSpec {
            stdout: Some(RegexSpec {
                source: "READY".to_string(),
                flags: String::new(),
            }),
            stderr: None,
        });
        let mut req_err = base_req;
        req_err.wait = Some(WaitSpec {
            stdout: None,
            stderr: Some(RegexSpec {
                source: "READY".to_string(),
                flags: String::new(),
            }),
        });
        assert_ne!(
            pool_key_for(&req_out, "").unwrap(),
            pool_key_for(&req_err, "").unwrap(),
            "wait.stdout and wait.stderr must NEVER collide on the same warm-pool SHA-256 key"
        );
    }

    #[tokio::test]
    async fn cross_line_classification_handles_negated_classes_and_multiline_patterns() {
        // 1. Negated class `[^\r\n]+` MUST stay on single-line path so `$` and `^` without `/m` match!
        let re_end = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"READY=(?<val>[^\r\n]+)$".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        assert!(!re_end.cross_line, "[^\\r\\n]+ must not be classified as cross_line");
        let (mut w1, r1) = tokio::io::duplex(256);
        w1.write_all(b"booting...\nREADY=ok-end\r\n").await.unwrap();
        drop(w1);
        let d1 = AbortOnDrop::new();
        let c1 = match_and_drain_stream(r1, re_end, "stdout", d1.handle_list())
            .await
            .unwrap();
        assert_eq!(c1.get("VAL").map(String::as_str), Some("ok-end"));

        let re_start = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"^READY=(?<val>[^\r\n]+)".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        assert!(!re_start.cross_line);
        let (mut w2, r2) = tokio::io::duplex(256);
        w2.write_all(b"booting...\nREADY=ok-start\n").await.unwrap();
        drop(w2);
        let d2 = AbortOnDrop::new();
        let c2 = match_and_drain_stream(r2, re_start, "stdout", d2.handle_list())
            .await
            .unwrap();
        assert_eq!(c2.get("VAL").map(String::as_str), Some("ok-start"));

        // 2. Genuine cross-line `\s+` pattern matches both single-line `^...$` AND across two lines.
        let re_ws = compile_js_regex(
            "stdout",
            &RegexSpec {
                source: r"Started\s+port=(?<port>\d+)$".to_string(),
                flags: String::new(),
            },
        )
        .unwrap();
        assert!(re_ws.cross_line);
        let (mut w3, r3) = tokio::io::duplex(256);
        w3.write_all(b"booting...\nStarted\nport=8123\n").await.unwrap();
        drop(w3);
        let d3 = AbortOnDrop::new();
        let c3 = match_and_drain_stream(r3, re_ws, "stdout", d3.handle_list())
            .await
            .unwrap();
        assert_eq!(c3.get("PORT").map(String::as_str), Some("8123"));
    }
}
