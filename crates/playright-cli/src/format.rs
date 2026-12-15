use playright_protocol::{
    ContextCapsule, ResponsePayload, ResponseStatus, RpcError, RpcResponse, TelemetryDelta,
    TelemetryEvent, TelemetryEventKind,
};

use playright_protocol::is_sensitive_query_key;

/// Offset just past the next scheme separator that opens an authority: `://` for any scheme, and
/// for http(s), ws(s) and ftp the colon plus any run of `/` and `\`, the way a browser reads
/// `https:/u:p@host`, `https:u:p@host` and `https:\\u:p@host`.
fn next_authority_start(text: &str) -> Option<usize> {
    for (colon, _) in text.match_indices(':') {
        let before = &text[..colon];
        let scheme_start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric())
            .last()
            .map_or(colon, |(i, _)| i);
        let scheme = &before[scheme_start..];
        let after = &text[colon + 1..];
        if ["http", "https", "ws", "wss", "ftp"].iter().any(|s| scheme.eq_ignore_ascii_case(s)) {
            let slashes = after.chars().take_while(|c| matches!(c, '/' | '\\')).count();
            return Some(colon + 1 + slashes);
        }
        if after.starts_with("//") {
            return Some(colon + 3);
        }
    }
    None
}

/// Replaces the value of secret-bearing query parameters (`?token=…`, `&code=…`, `*_key=…`)
/// with `[REDACTED]`, in a URL or in any text that embeds URLs. Host, path and harmless
/// parameters are left untouched.
pub fn redact_url_secrets(text: &str) -> String {
    // `scheme://user:password@host` first: the user info is a credential as a whole.
    let mut without_userinfo = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(start) = next_authority_start(remaining) {
        let (head, tail) = remaining.split_at(start);
        without_userinfo.push_str(head);
        let authority_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#'))
            .unwrap_or(tail.len());
        match tail[..authority_end].rfind('@') {
            Some(at) => {
                without_userinfo.push_str("[REDACTED]");
                remaining = &tail[at..];
            }
            None => remaining = tail,
        }
    }
    without_userinfo.push_str(remaining);
    let text = without_userinfo.as_str();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    // '#' covers OAuth implicit-flow fragments (`#access_token=…`), ';' matrix parameters.
    while let Some(pos) = rest.find(['?', '&', '#', ';']) {
        let (head, tail) = rest.split_at(pos + 1);
        out.push_str(head);
        let key_len = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']' | '%')))
            .unwrap_or(tail.len());
        let key = &tail[..key_len];
        let after_key = &tail[key_len..];
        if !key.is_empty() && after_key.starts_with('=') && is_sensitive_query_key(key) {
            let value = &after_key[1..];
            let value_len = value
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | '#' | '"' | '\'' | '<' | '>' | ')' | '`')
                })
                .unwrap_or(value.len());
            out.push_str(key);
            out.push('=');
            if value_len > 0 {
                out.push_str("[REDACTED]");
            }
            rest = &value[value_len..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Human rendering of a daemon response. Secret-looking URL query values are redacted unless
/// `show_secrets` is set; `--json` output is never passed through here and stays verbatim.
pub fn format_response_human(resp: &RpcResponse, show_secrets: bool) -> String {
    let rendered = render_response_human(resp);
    // Values the caller computed itself (`eval`, locator queries, exported code) are data, not
    // URLs to display: never rewrite them.
    let verbatim = matches!(
        resp.data,
        Some(
            ResponsePayload::EvalResult(_)
                | ResponsePayload::QueryResult(_)
                | ResponsePayload::ExportedTest { .. }
        )
    );
    if show_secrets || verbatim {
        rendered
    } else {
        redact_url_secrets(&rendered)
    }
}

fn render_response_human(resp: &RpcResponse) -> String {
    if resp.status == ResponseStatus::Error {
        if let Some(ref err) = resp.error {
            return format_error_human(err, resp.telemetry_delta.as_ref());
        }
        return "[playright] Unknown error".to_string();
    }

    let mut out = String::new();
    match resp.data.as_ref() {
        Some(ResponsePayload::Capsule(cap)) => {
            out.push_str(&format_capsule_human(cap, resp.telemetry_delta.as_ref()));
        }
        Some(ResponsePayload::Pong) => {
            out.push_str("[playright] pong");
        }
        Some(ResponsePayload::Ack { message }) => {
            out.push_str(&format!("[playright] {message}"));
        }
        Some(ResponsePayload::EvalResult(val)) => {
            out.push_str(&serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string()));
        }
        Some(ResponsePayload::Status(st)) => {
            let total_mb = st.total_rss_bytes as f64 / (1024.0 * 1024.0);
            let daemon_mb = st.daemon_rss_bytes as f64 / (1024.0 * 1024.0);
            let chrome_mb = st.chromium_tree_rss_bytes as f64 / (1024.0 * 1024.0);
            let wk_mb = st.webkit_tree_rss_bytes as f64 / (1024.0 * 1024.0);
            out.push_str(&format!(
                "[playrightd] pid={} uptime={}s rss={:.1} MB (daemon={:.1} MB, chromium={:.1} MB, webkit={:.1} MB)\n",
                st.daemon_pid, st.uptime_secs, total_mb, daemon_mb, chrome_mb, wk_mb
            ));
            out.push_str(&format!(
                "Chromium pid={} | WebKit pid={} | Tabs: HOT={} FROZEN={} COLD={} PREWARMED={} (cap={})",
                st.chromium_pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                st.webkit_pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                st.hot_tabs,
                st.frozen_tabs,
                st.cold_tabs,
                st.prewarmed_contexts,
                st.max_hot_tabs
            ));
        }
        Some(ResponsePayload::Sessions(list)) => {
            if list.is_empty() {
                out.push_str("No active or hibernated sessions.");
            } else {
                for s in list {
                    let pin_tag = if s.pinned { " [PIN]" } else { "" };
                    let auth_tag = s
                        .auth_profile
                        .as_deref()
                        .map(|a| format!(" as={a}"))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "{:<20} state={:<6} engine={:<8} idle={}s{}{}  {}\n",
                        s.session_id, s.state, s.engine, s.idle_secs, pin_tag, auth_tag, s.url
                    ));
                }
            }
        }
        Some(ResponsePayload::AuthList(list)) => {
            if list.is_empty() {
                out.push_str("No saved auth profiles.");
            } else {
                for p in list {
                    out.push_str(&format!(
                        "{:<18} cookies={} origins={} origin={}\n",
                        p.name, p.cookie_count, p.origin_count, p.origin_hint
                    ));
                }
            }
        }
        Some(ResponsePayload::TelemetryList(events)) => {
            if events.is_empty() {
                match resp.telemetry_total_recorded {
                    Some(n) => out.push_str(&format!(
                        "No matching telemetry events (0 matched / {n} recorded in session)."
                    )),
                    None => out.push_str("No matching telemetry events."),
                }
            } else {
                for ev in events {
                    out.push_str(&format_telemetry_line(ev));
                    out.push('\n');
                }
            }
        }
        Some(ResponsePayload::LeaseCreated { session_id, .. }) => {
            out.push_str(&format!("[playright] leased test context {session_id}"));
        }
        Some(ResponsePayload::QueryResult(val)) => {
            out.push_str(&serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string()));
        }
        Some(ResponsePayload::RouteIntercepted(opt)) => {
            out.push_str(
                &serde_json::to_string_pretty(opt).unwrap_or_else(|_| "null".to_string()),
            );
        }
        Some(ResponsePayload::DialogIntercepted(opt)) => {
            out.push_str(
                &serde_json::to_string_pretty(opt).unwrap_or_else(|_| "null".to_string()),
            );
        }
        Some(ResponsePayload::ExportedTest {
            code,
            output_path,
            step_count,
        }) => {
            if let Some(p) = output_path {
                out.push_str(&format!(
                    "[playright] exported {step_count} step(s) -> {p}"
                ));
            } else {
                out.push_str(code);
            }
        }
        Some(ResponsePayload::EngineDiff(d)) => {
            let status_txt = if d.within_threshold {
                "within threshold"
            } else {
                "EXCEEDED threshold"
            };
            out.push_str(&format!(
                "[playright] diff-engines session={} ({}ms)\nURL: {}\nVisual divergence: {:.2}% ({status_txt}, {}/{} px)\nChromium: {}\nWebKit:   {}\nDiff:     {}\n",
                d.session_id,
                d.elapsed_ms,
                d.url,
                d.divergence_pct,
                d.diff_pixels,
                d.total_pixels,
                d.chromium_frame_path,
                d.webkit_frame_path,
                d.diff_frame_path,
            ));
            if !d.layout_shifts.is_empty() {
                out.push_str(&format!("\nLayout shifts ({}):\n", d.layout_shifts.len()));
                for s in &d.layout_shifts {
                    out.push_str(&format!(
                        "  @{} [{}] {:?}: dx={:+.1} dy={:+.1} dw={:+.1} dh={:+.1}\n",
                        s.ref_id, s.role, s.name, s.dx, s.dy, s.dw, s.dh
                    ));
                }
            }
            if !d.chromium_errors.is_empty() {
                out.push_str(&format!("Chromium errors: {}\n", d.chromium_errors.len()));
            }
            if !d.webkit_errors.is_empty() {
                out.push_str(&format!("WebKit errors: {}\n", d.webkit_errors.len()));
            }
        }
        None => out.push_str("[playright] ok"),
    }
    out.trim_end().to_string()
}

pub fn format_capsule_human(cap: &ContextCapsule, delta: Option<&TelemetryDelta>) -> String {
    let mut flags = Vec::new();
    if cap.rehydrated {
        flags.push("rehydrated".to_string());
    }
    if cap.dirty_live_state_warning {
        flags.push("dirty-state-warning".to_string());
    }
    if !cap.settled {
        flags.push("unsettled".to_string());
    }
    if let Some(steps) = cap.batch_steps_completed {
        flags.push(format!("steps={steps}"));
    }
    let flags_str = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(", "))
    };

    let mut out = format!(
        "[playright] session={} engine={} state={} ({}ms){}\nURL: {}\nTitle: {}\n",
        cap.session_id, cap.engine, cap.state, cap.elapsed_ms, flags_str, cap.url, cap.title
    );

    if let Some(ref warn) = cap.settle_warning {
        out.push_str(&format!("Warning: {warn}\n"));
    }

    if let Some(ref path) = cap.frame_path {
        let size_kb = cap.frame_bytes.unwrap_or(0) / 1024;
        out.push_str(&format!(
            "Frame: {} ({}x{}, {} KB)\n",
            path,
            cap.frame_width.unwrap_or(0),
            cap.frame_height.unwrap_or(0),
            size_kb
        ));
        if let Some(ref raw) = cap.raw_frame_path {
            out.push_str(&format!("Raw: {raw}\n"));
        }
    }

    if !cap.refs.is_empty() {
        out.push_str(&format!("\nInteractive Refs ({} visible):\n", cap.refs.len()));
        for r in &cap.refs {
            let mut extras = Vec::new();
            if let Some(ref v) = r.value {
                extras.push(format!("value=\"{v}\""));
            }
            if let Some(ref p) = r.placeholder {
                if r.name != *p {
                    extras.push(format!("placeholder=\"{p}\""));
                }
            }
            if let Some(c) = r.checked {
                extras.push(format!("checked={c}"));
            }
            if r.disabled {
                extras.push("disabled".to_string());
            }
            let extra_str = if extras.is_empty() {
                String::new()
            } else {
                format!("  {}", extras.join(" "))
            };
            out.push_str(&format!(
                "  @{:<3} [{:<9}] {:?}{}\n",
                r.ref_id, r.role, r.name, extra_str
            ));
        }
    }

    if let Some(d) = delta {
        if !d.events.is_empty() {
            out.push_str("\nTelemetry Delta (since last command):\n");
            for ev in &d.events {
                out.push_str("  ! ");
                out.push_str(&format_telemetry_line(ev));
                out.push('\n');
            }
        }
    }

    out.trim_end().to_string()
}

fn format_error_human(err: &RpcError, delta: Option<&TelemetryDelta>) -> String {
    let mut out = format!("[playright ERROR {:?}] {}", err.code, err.message);
    if let Some(idx) = err.failed_step_index {
        out.push_str(&format!("\nFailed batch step index: {idx}"));
    }
    if let Some(ref snap) = err.snapshot_path {
        out.push_str(&format!("\nFailure frame: {snap}"));
    }
    if let Some(ref matches) = err.near_matches {
        if !matches.is_empty() {
            out.push_str("\nNear matches on page:");
            for m in matches {
                out.push_str(&format!("\n  @{} [{}] {:?}", m.ref_id, m.role, m.name));
            }
        }
    }
    if let Some(d) = delta {
        if !d.events.is_empty() {
            out.push_str("\nTelemetry Delta:");
            for ev in &d.events {
                out.push_str("\n  ! ");
                out.push_str(&format_telemetry_line(ev));
            }
        }
    }
    out
}

/// ` [frame <origin>]` for an event a subframe reported, nothing for the main frame.
fn frame_tag(origin: &Option<String>) -> String {
    origin.as_ref().map(|o| format!(" [frame {o}]")).unwrap_or_default()
}

fn format_telemetry_line(ev: &TelemetryEvent) -> String {
    match &ev.kind {
        TelemetryEventKind::ConsoleError { message, frame_origin, .. } => format!("console.error{}: {message}", frame_tag(frame_origin)),
        TelemetryEventKind::ConsoleWarn { message, frame_origin, .. } => format!("console.warn{}: {message}", frame_tag(frame_origin)),
        TelemetryEventKind::ConsoleInfo { level, message, frame_origin, .. } => format!("console.{level}{}: {message}", frame_tag(frame_origin)),
        TelemetryEventKind::UncaughtError { message, frame_origin } => format!("pageerror{}: {message}", frame_tag(frame_origin)),
        TelemetryEventKind::HttpFailure {
            method,
            url,
            status,
            body_preview,
            ..
        } => {
            if let Some(body) = body_preview {
                format!("HTTP {status} {method} {url} -> {body}")
            } else {
                format!("HTTP {status} {method} {url}")
            }
        }
        TelemetryEventKind::HttpRequest {
            method,
            url,
            status,
            ..
        } => format!("HTTP {status} {method} {url}"),
        TelemetryEventKind::RequestStarted { method, url, .. } => {
            format!("REQUEST {method} {url}")
        }
        TelemetryEventKind::RequestFailed {
            method,
            url,
            error_text,
            ..
        } => format!("REQUEST FAILED {method} {url} ({error_text})"),
        TelemetryEventKind::FrameworkErrorOverlay { framework, message } => {
            format!("[{framework} overlay] {message}")
        }
        TelemetryEventKind::Dialog {
            dialog_type,
            message,
        } => format!("dialog({dialog_type}): {message}"),
        TelemetryEventKind::Download {
            url,
            suggested_filename,
            state,
            ..
        } => format!("download {state}: {suggested_filename} ({url})"),
        TelemetryEventKind::FrameAttached { frame_id, url, .. } => {
            format!("frame attached: {frame_id} ({url})")
        }
        TelemetryEventKind::FrameNavigated { frame_id, url, .. } => {
            format!("frame navigated: {frame_id} ({url})")
        }
        TelemetryEventKind::FrameDetached { frame_id } => {
            format!("frame detached: {frame_id}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_redaction_covers_user_info_and_odd_keys() {
        assert_eq!(redact_url_secrets("GET https://admin:S3cret@host.test/x ok"), "GET https://[REDACTED]@host.test/x ok");
        // Spellings without the literal `://` are still userinfo to a browser.
        for text in [
            "https:/u1:pw-S3cret@host.test/x",
            "https:u1:pw-S3cret@host.test/x",
            "see HTTPS:\\\\u1:pw-S3cret@host.test/x now",
            "ws:///u1:pw-S3cret@host.test",
        ] {
            let out = redact_url_secrets(text);
            assert!(!out.contains("pw-S3cret") && out.contains("[REDACTED]@host.test"), "{text} -> {out}");
        }
        assert_eq!(redact_url_secrets("note: http: is a scheme, mail a@b.test"), "note: http: is a scheme, mail a@b.test");
        assert_eq!(redact_url_secrets("mail me@host.test about https://host.test/x"), "mail me@host.test about https://host.test/x");
        assert!(!redact_url_secrets("https://h.test/cb?user[token]=abc123").contains("abc123"));
        assert_eq!(redact_url_secrets("https://alice:s3cr,et@example.com/"), "https://[REDACTED]@example.com/");
        // S-82-8: `)` and `'` inside userinfo passwords must not terminate authority early.
        assert_eq!(redact_url_secrets("https://admin:pa)ss@host.test/"), "https://[REDACTED]@host.test/");
        assert_eq!(redact_url_secrets("https://admin:pa'ss@host.test/x"), "https://[REDACTED]@host.test/x");
        assert_eq!(redact_url_secrets("(https://admin:pa)ss@host.test)"), "(https://[REDACTED]@host.test)");
        assert_eq!(redact_url_secrets("(https://host.test)"), "(https://host.test)");
        assert!(!redact_url_secrets("https://h.test/cb?%74oken=abc123").contains("abc123"));
        assert_eq!(redact_url_secrets("https://h.test/list?page=2"), "https://h.test/list?page=2");
    }

    #[test]
    fn redacts_only_sensitive_query_values() {
        assert_eq!(
            redact_url_secrets("http://127.0.0.1:3000/magic-link?token=secret123&item=42"),
            "http://127.0.0.1:3000/magic-link?token=[REDACTED]&item=42"
        );
        assert_eq!(
            redact_url_secrets("https://x.dev/cb?page=2&code=abc&State=xyz#frag"),
            "https://x.dev/cb?page=2&code=[REDACTED]&State=[REDACTED]#frag"
        );
        assert_eq!(
            redact_url_secrets("https://x.dev/a?stripe_key=sk_1&upload_token=t&foo=bar"),
            "https://x.dev/a?stripe_key=[REDACTED]&upload_token=[REDACTED]&foo=bar"
        );
        assert_eq!(
            redact_url_secrets("https://x.dev/cb#access_token=AT&expires_in=3600"),
            "https://x.dev/cb#access_token=[REDACTED]&expires_in=3600"
        );
        assert_eq!(
            redact_url_secrets("https://s3.test/o?X-Amz-Signature=abc&X-Amz-Security-Token=t&X-Amz-Date=20260101"),
            "https://s3.test/o?X-Amz-Signature=[REDACTED]&X-Amz-Security-Token=[REDACTED]&X-Amz-Date=20260101"
        );
    }

    #[test]
    fn leaves_harmless_text_and_urls_alone() {
        for s in [
            "http://localhost:3000/list?item=42&page=2",
            "Is this ok? yes & no",
            "URL: http://localhost:3000/?keyboard=1&tokens=3",
            "https://x.dev/a?token=",
        ] {
            assert_eq!(redact_url_secrets(s), s);
        }
    }

    #[test]
    fn redacts_urls_embedded_in_messages() {
        assert_eq!(
            redact_url_secrets("HTTP 401 GET http://a.test/api?api_key=K1 -> {\"e\":1}\nnext"),
            "HTTP 401 GET http://a.test/api?api_key=[REDACTED] -> {\"e\":1}\nnext"
        );
    }
}
