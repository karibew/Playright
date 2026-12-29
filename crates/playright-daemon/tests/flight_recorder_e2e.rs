//! End-to-end & daemon-lifecycle integration tests for the Black-Box Flight Recorder (#231, #232, #233, #234).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use playright_daemon::config::{PlayRightConfig, RuntimePaths};
use playright_daemon::flight_recorder::{
    FlightFailureCapsule, FlightRecordExportResult, materialize_flight_record,
    read_store_zip_archive,
};
use playright_daemon::retention::{self, Kind};
use playright_daemon::rpc::handle_connection;
use playright_daemon::session::{DaemonState, sweeper_loop};
use playright_protocol::framing::{WireFormat, read_frame, send_handshake, write_frame};
use playright_protocol::{
    Command, EngineKind, ExportFlightRecordOpts, FillOpts, LocatorActionKind,
    LocatorAssertionKind, LocatorChain, LocatorStep, MouseButton, NetworkDetail, OpenOpts,
    ResponsePayload, ResponseStatus, RpcRequest, RpcResponse, StringMatcher, TabLifecycleState,
    TelemetryEventKind, PROTOCOL_VERSION,
};
use serde_json::Value;
use tokio::net::UnixStream;

fn fresh_daemon_state(tag: &str, modify_cfg: impl FnOnce(&mut PlayRightConfig)) -> Arc<DaemonState> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "pr-flight-e2e-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let paths = RuntimePaths::from_root(root);
    paths.ensure_dirs().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&paths.runtime_dir, fs::Permissions::from_mode(0o700));
    }
    let mut cfg = PlayRightConfig::default();
    modify_cfg(&mut cfg);
    Arc::new(DaemonState::new(paths, cfg))
}

async fn teardown_state(state: &Arc<DaemonState>) {
    state.shutdown().await;
    let _ = fs::remove_dir_all(&state.paths.runtime_dir);
}

fn start_local_auth_test_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test HTTP server");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else { break };
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                if path.starts_with("/api/auth") {
                    let body = r#"{"error":"invalid_credentials"}"#;
                    let resp = format!(
                        "HTTP/1.1 401 Unauthorized\r\n\
                         Content-Type: application/json\r\n\
                         Set-Cookie: sid=set-cookie-666; Path=/; HttpOnly\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n\
                         {body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                } else if path.starts_with("/favicon") {
                    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    let _ = stream.flush();
                } else {
                    let html = r#"<!doctype html>
<html>
<head><title>Flight Login</title></head>
<body>
  <form id="f">
    <label for="pw">Password</label>
    <input id="pw" name="password" type="password" value="dom-pw-secret-222" />
    <button id="login-btn" type="button">Sign in</button>
  </form>
  <p id="status">Ready</p>
  <script>
    document.getElementById('login-btn').addEventListener('click', async () => {
      console.error('Auth error Bearer console-bearer-333');
      try {
        await fetch('/api/auth', {
          method: 'POST',
          headers: {
            'Content-Type': 'application/x-www-form-urlencoded',
            'Authorization': 'Bearer req-bearer-444'
          },
          body: 'user=alice&password=post-pw-555'
        });
      } catch (_) {}
      document.getElementById('status').textContent = 'Invalid credentials';
    });
  </script>
</body>
</html>"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: text/html; charset=utf-8\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n\
                         {html}",
                        html.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });
        }
    });
    format!("http://{addr}")
}

async fn send_rpc(
    client: &mut UnixStream,
    fmt: WireFormat,
    req_id: u64,
    session_id: &str,
    command: Command,
) -> RpcResponse {
    let req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: req_id,
        session_id: session_id.to_string(),
        client_pid: Some(std::process::id()),
        command,
    };
    write_frame(client, fmt, &req).await.unwrap();
    read_frame::<_, RpcResponse>(client, fmt)
        .await
        .unwrap()
        .expect("expected RPC response")
}

#[tokio::test]
async fn symlink_output_targets_are_rejected_and_never_followed() {
    let state = fresh_daemon_state("symlink", |_| {});
    let fast_arc = state.get_or_create_session("sym-sess").await;
    {
        let entry = fast_arc.lock().await;
        entry.flight_recorder.activate(
            "sym-sess",
            EngineKind::Chromium,
            &playright_protocol::ViewportConfig::default(),
        );
        entry
            .flight_recorder
            .record_frame_navigated("http://127.0.0.1:8080/hello");
    }
    let handle = state
        .get_fast_session("sym-sess")
        .await
        .unwrap()
        .flight_recorder;

    let victim = state.paths.runtime_dir.join("victim.txt");
    fs::write(&victim, b"untouched-secret-content").unwrap();

    #[cfg(unix)]
    {
        let evil_dir = state.paths.runtime_dir.join("evil-out");
        fs::create_dir_all(&evil_dir).unwrap();
        let sym_trace = evil_dir.join("trace.zip");
        std::os::unix::fs::symlink(&victim, &sym_trace).unwrap();

        let err = materialize_flight_record(
            &state.paths,
            &handle,
            "http://127.0.0.1:8080/hello",
            "Hello",
            None,
            &ExportFlightRecordOpts {
                trace_path: Some(sym_trace.to_string_lossy().to_string()),
                capsule_path: Some(evil_dir.join("failure-capsule.json").to_string_lossy().to_string()),
                ..Default::default()
            },
            "trace.zip",
        );
        assert!(err.is_err(), "expected symlink trace target to be rejected");
        assert_eq!(fs::read(&victim).unwrap(), b"untouched-secret-content");

        // Also reject a symlinked ancestor directory (`evil_symlink/nested/trace.zip`).
        let outside_dir = state.paths.runtime_dir.join("outside-target-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        let sym_dir = state.paths.runtime_dir.join("evil-symlink-dir");
        std::os::unix::fs::symlink(&outside_dir, &sym_dir).unwrap();
        let nested_out = sym_dir.join("nested");
        let err_dir = materialize_flight_record(
            &state.paths,
            &handle,
            "http://127.0.0.1:8080/hello",
            "Hello",
            None,
            &ExportFlightRecordOpts {
                output_dir: Some(nested_out.to_string_lossy().to_string()),
                ..Default::default()
            },
            "trace.zip",
        );
        assert!(err_dir.is_err(), "expected symlinked ancestor directory to be rejected");
        assert!(
            !outside_dir.join("nested").exists(),
            "symlinked ancestor must never have nested subdirectories created inside it"
        );
    }

    teardown_state(&state).await;
}

#[tokio::test]
async fn attempt0_failure_materializes_show_trace_zip_and_capsule_while_passing_writes_zero_files() {
    let base_url = start_local_auth_test_server();
    let state = fresh_daemon_state("e2e", |cfg| {
        cfg.memory.freeze_after_secs = 1;
        cfg.memory.freeze_after_ms = Some(100);
        cfg.memory.hibernate_after_secs = 600;
    });

    let (mut client, server) = UnixStream::pair().unwrap();
    let server_state = Arc::clone(&state);
    let conn_task = tokio::spawn(async move {
        handle_connection(server, server_state).await;
    });

    let fmt = WireFormat::Json;
    send_handshake(&mut client, fmt).await.unwrap();

    // -----------------------------------------------------------------------
    // 1. Passing Attempt-0 Test: ZERO disk artifacts written & RAM freed on release
    // -----------------------------------------------------------------------
    let lease_pass = send_rpc(
        &mut client,
        fmt,
        1,
        "default",
        Command::LeaseTestContext(Box::default()),
    )
    .await;
    assert_eq!(lease_pass.status, ResponseStatus::Ok, "{lease_pass:?}");
    let pass_sid = match lease_pass.data {
        Some(ResponsePayload::LeaseCreated { session_id, .. }) => session_id,
        other => panic!("unexpected lease payload: {other:?}"),
    };

    let open_pass = send_rpc(
        &mut client,
        fmt,
        2,
        &pass_sid,
        Command::Open(OpenOpts {
            url: format!("{base_url}/login"),
            engine: Some(EngineKind::Chromium),
            as_profile: None,
            viewport: None,
            snap: false,
            strict_settle: false,
            timeout_ms: Some(5000),
            wait_until: None,
            referer: None,
        }),
    )
    .await;
    assert_eq!(open_pass.status, ResponseStatus::Ok, "{open_pass:?}");

    // Confirm flight recorder actively captured `page.goto` in RAM while HOT.
    let pass_fast = state.get_fast_session(&pass_sid).await.unwrap();
    assert!(pass_fast.flight_recorder.is_active());
    assert!(pass_fast.flight_recorder.used_bytes() > 0);

    // Release passing test context (`capture_failure_snap: None`).
    let rel_pass = send_rpc(
        &mut client,
        fmt,
        3,
        &pass_sid,
        Command::ReleaseTestContext {
            capture_failure_snap: None,
            failed: None,
            flight_output_dir: None,
            flight_trace_path: None,
            attempt: Some(0),
            dump_flight_record: None,
            title: None,
            failure_message: None,
            failure_stack: None,
        },
    )
    .await;
    assert_eq!(rel_pass.status, ResponseStatus::Ok);
    assert_eq!(pass_fast.flight_recorder.used_bytes(), 0);
    assert_eq!(pass_fast.flight_recorder.allocated_capacity_bytes(), 0);
    assert!(!state.paths.runtime_dir.join("flight-records").exists());

    // -----------------------------------------------------------------------
    // 2. Failing Attempt-0 Test: full `trace.zip` + `flight-trace.zip` + `failure-capsule.json`
    // -----------------------------------------------------------------------
    let lease_fail = send_rpc(
        &mut client,
        fmt,
        10,
        "default",
        Command::LeaseTestContext(Box::default()),
    )
    .await;
    let fail_sid = match lease_fail.data {
        Some(ResponsePayload::LeaseCreated { session_id, .. }) => session_id,
        other => panic!("unexpected lease payload: {other:?}"),
    };
    let fail_fast = state.get_fast_session(&fail_sid).await.unwrap();

    // Navigate with URL secret `?token=url-secret-111`
    let nav_resp = send_rpc(
        &mut client,
        fmt,
        11,
        &fail_sid,
        Command::Open(OpenOpts {
            url: format!("{base_url}/login?token=url-secret-111"),
            engine: Some(EngineKind::Chromium),
            as_profile: None,
            viewport: None,
            snap: false,
            strict_settle: false,
            timeout_ms: Some(5000),
            wait_until: None,
            referer: None,
        }),
    )
    .await;
    assert_eq!(nav_resp.status, ResponseStatus::Ok, "{nav_resp:?}");

    // Fill password input (`FillOpts`) -> value must be redacted BEFORE entering ring buffer!
    let fill_resp = send_rpc(
        &mut client,
        fmt,
        12,
        &fail_sid,
        Command::Fill(FillOpts {
            target: "#pw".to_string(),
            value: "typed-pw-secret-777".to_string(),
            clear: true,
            snap: false,
            strict_settle: false,
            timeout_ms: Some(3000),
        }),
    )
    .await;
    assert_eq!(fill_resp.status, ResponseStatus::Ok, "{fill_resp:?}");

    // Fill password input via `Command::LocatorAction` (`LocatorActionKind::Fill`) on opaque `#pw`
    // -> must be redacted BEFORE entering ring buffer!
    let pw_chain = LocatorChain {
        steps: vec![LocatorStep::Css {
            selector: "#pw".to_string(),
        }],
    };
    let loc_fill_resp = send_rpc(
        &mut client,
        fmt,
        120,
        &fail_sid,
        Command::LocatorAction {
            locator: pw_chain,
            action: LocatorActionKind::Fill {
                value: "locator-pw-secret-888".to_string(),
                force: false,
            },
            timeout_ms: Some(3000),
            settle_mode: None,
        },
    )
    .await;
    assert_eq!(loc_fill_resp.status, ResponseStatus::Ok, "{loc_fill_resp:?}");

    // Also type into the still-focused `#pw` input via `Command::KeyboardType`
    let kbd_resp = send_rpc(
        &mut client,
        fmt,
        121,
        &fail_sid,
        Command::KeyboardType {
            text: "kbd-pw-secret-999".to_string(),
            delay_ms: 0,
        },
    )
    .await;
    assert_eq!(kbd_resp.status, ResponseStatus::Ok, "{kbd_resp:?}");

    // Click `#login-btn` -> triggers console.error(Bearer ...) + POST /api/auth 401 (Authorization + Set-Cookie)
    let click_chain = LocatorChain {
        steps: vec![LocatorStep::Css {
            selector: "#login-btn".to_string(),
        }],
    };
    let click_resp = send_rpc(
        &mut client,
        fmt,
        13,
        &fail_sid,
        Command::LocatorAction {
            locator: click_chain,
            action: LocatorActionKind::Click {
                button: MouseButton::Left,
                click_count: 1,
                delay_ms: 0,
                force: false,
                modifiers: Vec::new(),
                trial: false,
                position: None,
            },
            timeout_ms: Some(3000),
            settle_mode: None,
        },
    )
    .await;
    assert_eq!(click_resp.status, ResponseStatus::Ok, "{click_resp:?}");

    // Failing Attempt-0 assertion: expect(#status).toHaveText("Welcome Dashboard")
    let status_chain = LocatorChain {
        steps: vec![LocatorStep::Css {
            selector: "#status".to_string(),
        }],
    };
    let assert_resp = send_rpc(
        &mut client,
        fmt,
        14,
        &fail_sid,
        Command::AssertLocator {
            locator: status_chain,
            assertion: LocatorAssertionKind::ToHaveText {
                expected: vec![StringMatcher::Exact {
                    value: "Welcome Dashboard".to_string(),
                }],
                use_inner_text: false,
                ignore_case: false,
                match_all: false,
            },
            negate: false,
            timeout_ms: 250,
        },
    )
    .await;
    assert_eq!(assert_resp.status, ResponseStatus::Error, "expected assertion failure");

    // Verify in-RAM ring buffer ALREADY scrubbed secrets prior to any export!
    let forbidden_secrets = [
        "url-secret-111",
        "dom-pw-secret-222",
        "console-bearer-333",
        "req-bearer-444",
        "post-pw-555",
        "set-cookie-666",
        "typed-pw-secret-777",
        "locator-pw-secret-888",
        "kbd-pw-secret-999",
    ];
    let ram_dump = fail_fast.flight_recorder.debug_retained_text_dump();
    for sec in forbidden_secrets {
        assert!(
            !ram_dump.contains(sec),
            "secret '{sec}' found unredacted in ring buffer RAM:\n{ram_dump}"
        );
    }

    // Exercise explicit `Command::ExportFlightRecord` RPC
    let explicit_dir = state.paths.runtime_dir.join("explicit-export");
    let export_resp = send_rpc(
        &mut client,
        fmt,
        15,
        &fail_sid,
        Command::ExportFlightRecord(ExportFlightRecordOpts {
            output_dir: Some(explicit_dir.to_string_lossy().to_string()),
            title: Some("auth.spec.ts :: login fails on Attempt 0".to_string()),
            attempt: 0,
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(export_resp.status, ResponseStatus::Ok, "{export_resp:?}");
    let exported_payload: FlightRecordExportResult = match export_resp.data {
        Some(ResponsePayload::QueryResult(v)) => serde_json::from_value(v).unwrap(),
        other => panic!("unexpected export payload: {other:?}"),
    };
    assert!(PathBuf::from(&exported_payload.trace_path).is_file());
    assert!(PathBuf::from(&exported_payload.capsule_path).is_file());

    // Exercise automatic Attempt-0 failure dump on `Command::ReleaseTestContext` (exact worker.ts call shape!)
    let release_dir = state.paths.runtime_dir.join("test-results").join("auth-login-chromium");
    let som_path = release_dir.join("failure-som.webp");
    let rel_fail = send_rpc(
        &mut client,
        fmt,
        16,
        &fail_sid,
        Command::ReleaseTestContext {
            capture_failure_snap: Some(som_path.to_string_lossy().to_string()),
            failed: None,
            flight_output_dir: None,
            flight_trace_path: None,
            attempt: None,
            dump_flight_record: None,
            title: None,
            failure_message: None,
            failure_stack: None,
        },
    )
    .await;
    assert_eq!(rel_fail.status, ResponseStatus::Ok, "{rel_fail:?}");

    // Immediately after ReleaseTestContext, ring buffer memory MUST be evicted to 0 bytes!
    assert!(!fail_fast.flight_recorder.is_active());
    assert_eq!(fail_fast.flight_recorder.used_bytes(), 0);
    assert_eq!(fail_fast.flight_recorder.allocated_capacity_bytes(), 0);

    let auto_trace = release_dir.join("flight-trace.zip");
    let auto_capsule = release_dir.join("failure-capsule.json");
    assert!(som_path.is_file(), "expected failure-som.webp");
    assert!(auto_trace.is_file(), "expected automatic Attempt-0 flight-trace.zip");
    assert!(auto_capsule.is_file(), "expected automatic Attempt-0 failure-capsule.json");

    // Verify 0600 file modes and 0700 dir modes (ADR-006)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&explicit_dir, &release_dir] {
            let mode = fs::symlink_metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "dir {} mode {:o} != 0700", dir.display(), mode);
        }
        for file in [
            PathBuf::from(&exported_payload.trace_path),
            PathBuf::from(&exported_payload.capsule_path),
            auto_trace.clone(),
            auto_capsule.clone(),
        ] {
            let mode = fs::symlink_metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "file {} mode {:o} != 0600", file.display(), mode);
        }
    }

    // Verify `retention-v1` tracks all 5 artifacts (explicit trace+capsule, auto som+trace+capsule) with 0 errors
    let gc_preview = retention::collect(&state.paths, &state.config, true).unwrap();
    assert_eq!(gc_preview.errors, 0, "retention errors: {gc_preview:?}");
    assert_eq!(gc_preview.kinds[&Kind::Results].files, 5);

    // Parse & validate `flight-trace.zip` structure for 100% `playright show-trace` compatibility
    let zip_bytes = fs::read(&auto_trace).unwrap();
    let entries = read_store_zip_archive(&zip_bytes).unwrap();
    let trace_text = String::from_utf8(entries["trace.trace"].clone()).unwrap();
    let net_text = String::from_utf8(entries["trace.network"].clone()).unwrap();

    let trace_events: Vec<Value> = trace_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(trace_events[0]["type"], "context-options");
    assert_eq!(trace_events[0]["version"], 7);
    assert_eq!(trace_events[0]["browserName"], "chromium");

    let api_names: Vec<&str> = trace_events
        .iter()
        .filter(|e| e["type"] == "before")
        .filter_map(|e| e["apiName"].as_str())
        .collect();
    assert!(api_names.contains(&"page.goto"), "actions: {api_names:?}");
    assert!(api_names.contains(&"page.fill"), "actions: {api_names:?}");
    assert!(api_names.contains(&"locator.click"), "actions: {api_names:?}");
    assert!(api_names.contains(&"expect.toHaveText"), "actions: {api_names:?}");

    // Failed step carries structured error in `after` event
    let has_failed_after = trace_events
        .iter()
        .any(|e| e["type"] == "after" && e["error"]["name"] == "ASSERTION_FAILED");
    assert!(has_failed_after, "missing failed after event in trace.trace");

    // Screencast keyframe exists and decodes as valid WebP
    let frame_ev = trace_events
        .iter()
        .find(|e| e["type"] == "screencast-frame")
        .expect("expected screencast-frame in trace.trace");
    let sha1_name = frame_ev["sha1"].as_str().unwrap();
    let webp_data = entries
        .get(&format!("resources/{sha1_name}"))
        .expect("missing WebP resource in trace.zip");
    assert!(webp_data.starts_with(b"RIFF") && &webp_data[8..12] == b"WEBP");

    // DOM + ARIA frame-snapshot exists
    let snap_ev = trace_events
        .iter()
        .find(|e| e["type"] == "frame-snapshot")
        .expect("expected frame-snapshot in trace.trace");
    assert!(snap_ev["snapshot"]["domSnippet"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(snap_ev["snapshot"]["ariaSnapshot"].as_str().is_some_and(|s| !s.is_empty()));

    // Network `resource-snapshot` contains the 401 `/api/auth` exchange
    let net_events: Vec<Value> = net_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        net_events.iter().any(|e| {
            e["type"] == "resource-snapshot"
                && e["snapshot"]["response"]["status"] == 401
                && e["snapshot"]["request"]["url"]
                    .as_str()
                    .is_some_and(|u| u.contains("/api/auth"))
        }),
        "expected 401 /api/auth in trace.network: {net_text}"
    );

    // Parse & validate `failure-capsule.json`
    let capsule_raw = fs::read_to_string(&auto_capsule).unwrap();
    let capsule: FlightFailureCapsule = serde_json::from_str(&capsule_raw).unwrap();
    assert_eq!(capsule.schema_version, 1);
    assert_eq!(capsule.attempt, 0);
    assert!(capsule.redacted);
    let fail_info = capsule.failure.as_ref().expect("expected primary failure summary");
    assert_eq!(fail_info.error_code, "ASSERTION_FAILED");
    assert_eq!(fail_info.api_name.as_deref(), Some("expect.toHaveText"));
    assert!(capsule.dom_snippet.as_deref().is_some_and(|s| s.contains("Invalid credentials")));
    assert!(capsule.aria_snapshot.as_deref().is_some_and(|s| s.contains("button")));
    assert!(capsule.ai_prompt_markdown.contains("# PlayRight Attempt-0 Flight Recorder Failure Capsule"));

    // Assert ZERO secret leakage across all materialized files!
    let explicit_capsule_raw = fs::read_to_string(&exported_payload.capsule_path).unwrap();
    let all_output = format!("{trace_text}\n{net_text}\n{capsule_raw}\n{explicit_capsule_raw}");
    for sec in forbidden_secrets {
        assert!(
            !all_output.contains(sec),
            "secret '{sec}' leaked into materialized files:\n{all_output}"
        );
    }

    // -----------------------------------------------------------------------
    // 3. `HOT` -> `FROZEN` (sweeper_loop) and `HOT` -> `COLD` (`dehydrate_entry`) eviction
    // -----------------------------------------------------------------------
    let hib_sid = "hib-flight-session";
    let open_hib = send_rpc(
        &mut client,
        fmt,
        20,
        hib_sid,
        Command::Open(OpenOpts {
            url: format!("{base_url}/login"),
            engine: Some(EngineKind::Chromium),
            as_profile: None,
            viewport: None,
            snap: false,
            strict_settle: false,
            timeout_ms: Some(5000),
            wait_until: None,
            referer: None,
        }),
    )
    .await;
    assert_eq!(open_hib.status, ResponseStatus::Ok);
    let hib_fast = state.get_fast_session(hib_sid).await.unwrap();
    assert!(hib_fast.flight_recorder.is_active());
    assert!(hib_fast.flight_recorder.used_bytes() > 0);

    // Spawn `sweeper_loop` (`freeze_after_ms = 100`, `sweep = 25ms`) and wait for automatic `HOT` -> `FROZEN` transition
    let prev_sweep = std::env::var_os("PLAYRIGHT_SWEEP_INTERVAL_MS");
    std::env::set_var("PLAYRIGHT_SWEEP_INTERVAL_MS", "25");
    let sweep_state = Arc::clone(&state);
    let sweep_handle = tokio::spawn(async move {
        sweeper_loop(sweep_state).await;
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let cur_state = hib_fast.meta.read().unwrap().state;
        if cur_state == TabLifecycleState::Frozen {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "session did not transition to FROZEN in time (state={cur_state})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sweep_handle.abort();
    if let Some(prev) = prev_sweep {
        std::env::set_var("PLAYRIGHT_SWEEP_INTERVAL_MS", prev);
    } else {
        std::env::remove_var("PLAYRIGHT_SWEEP_INTERVAL_MS");
    }

    // Ring buffer MUST be deactivated and shrunk to 0 bytes immediately upon `FROZEN`!
    assert!(!hib_fast.flight_recorder.is_active());
    assert_eq!(hib_fast.flight_recorder.used_bytes(), 0);
    assert_eq!(hib_fast.flight_recorder.allocated_capacity_bytes(), 0);

    // Wake back to `HOT`, push synthetic telemetry, then dehydrate to `COLD`
    let hib_arc = state.get_or_create_session(hib_sid).await;
    {
        let mut entry = hib_arc.lock().await;
        state
            .ensure_session_hot(&mut entry, None, None, None, false)
            .await
            .unwrap();
        assert_eq!(entry.state, TabLifecycleState::Hot);
        assert!(entry.flight_recorder.is_active());
        entry.flight_recorder.record_telemetry(&TelemetryEventKind::HttpRequest {
            method: "GET".to_string(),
            url: format!("{base_url}/ping"),
            status: 200,
            request_id: None,
            detail: NetworkDetail::default(),
        });
        assert!(entry.flight_recorder.used_bytes() > 0);

        state.dehydrate_entry(&mut entry).await;
        assert_eq!(entry.state, TabLifecycleState::Cold);
        assert!(!entry.flight_recorder.is_active());
        assert_eq!(entry.flight_recorder.used_bytes(), 0);
        assert_eq!(entry.flight_recorder.allocated_capacity_bytes(), 0);
    }

    drop(client);
    let _ = conn_task.await;
    teardown_state(&state).await;
}
