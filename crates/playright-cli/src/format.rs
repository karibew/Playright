use playright_protocol::{
    ContextCapsule, ResponsePayload, ResponseStatus, RpcError, RpcResponse, TelemetryDelta,
    TelemetryEvent, TelemetryEventKind,
};

pub fn format_response_human(resp: &RpcResponse) -> String {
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
                out.push_str("No matching telemetry events.");
            } else {
                for ev in events {
                    out.push_str(&format_telemetry_line(ev));
                    out.push('\n');
                }
            }
        }
        Some(ResponsePayload::LeaseCreated { session_id }) => {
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

fn format_telemetry_line(ev: &TelemetryEvent) -> String {
    match &ev.kind {
        TelemetryEventKind::ConsoleError { message } => format!("console.error: {message}"),
        TelemetryEventKind::ConsoleWarn { message } => format!("console.warn: {message}"),
        TelemetryEventKind::ConsoleInfo { level, message } => format!("console.{level}: {message}"),
        TelemetryEventKind::UncaughtError { message } => format!("pageerror: {message}"),
        TelemetryEventKind::HttpFailure {
            method,
            url,
            status,
            body_preview,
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
        } => format!("HTTP {status} {method} {url}"),
        TelemetryEventKind::RequestFailed {
            method,
            url,
            error_text,
        } => format!("REQUEST FAILED {method} {url} ({error_text})"),
        TelemetryEventKind::FrameworkErrorOverlay { framework, message } => {
            format!("[{framework} overlay] {message}")
        }
        TelemetryEventKind::Dialog {
            dialog_type,
            message,
        } => format!("dialog({dialog_type}): {message}"),
    }
}
