use super::*;

fn state() -> Arc<Mutex<PageTelemetryState>> {
    let mut st = PageTelemetryState::new();
    st.browser_context_id = "ctx".to_string();
    Arc::new(Mutex::new(st))
}

fn hdr(v: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("x".to_string(), v.to_string())])
}

fn track(st: &mut PageTelemetryState, id: &str, frame: &str, loader: &str) {
    st.in_flight.insert(
        id.to_string(),
        TrackedRequest {
            method: "GET".into(),
            url: format!("http://x/{id}"),
            resource_type: "Fetch".into(),
            failed_status: None,
            request_headers: BTreeMap::new(),
            post_data: None,
            has_post_data: false,
            frame_id: frame.into(),
            loader_id: loader.into(),
            rewritten_url: None,
            active_hop_id: id.to_string(),
            redirect_count: 0,
            redirected_from_hop_id: None,
            frame_url: None,
            wall_time: None,
            has_request_extra_info: false,
            has_response_extra_info: false,
            response_extra_headers: BTreeMap::new(),
            pending_skipped_request_extra: 0,
            pending_skipped_response_extra: 0,
            headers_overridden_by_route: false,
        },
    );
}

#[test]
fn a_continue_to_another_url_is_kept_for_its_request_only() {
    let mut st = PageTelemetryState::new();
    let mut rx = st.events_tx.subscribe();
    track(&mut st, "N1", "MAIN", "L1");
    track(&mut st, "N2", "MAIN", "L1");
    st.intercept_network_ids.insert("I1".into(), "N1".into());
    st.intercept_network_ids.insert("I2".into(), "N2".into());

    st.settle_intercept("I1", Some("http://x/rewritten"));
    st.settle_intercept("I2", None);

    assert_eq!(st.in_flight["N1"].rewritten_url.as_deref(), Some("http://x/rewritten"));
    assert_eq!(st.in_flight["N2"].rewritten_url, None);
    assert!(st.intercept_network_ids.is_empty(), "a settled intercept is forgotten");
    match rx.try_recv() {
        Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestStarted { url, .. })) => {
            assert_eq!(url, "http://x/rewritten");
        }
        other => panic!("expected RequestStarted for rewritten URL, got {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "unchanged settle_intercept must not emit a duplicate RequestStarted"
    );
}

#[test]
fn a_rewrite_settled_before_chrome_reports_the_request_waits_for_it() {
    let mut st = PageTelemetryState::new();
    st.intercept_network_ids.insert("I3".into(), "N3".into());

    st.settle_intercept("I3", Some("http://x/later"));

    assert!(st.in_flight.is_empty());
    assert_eq!(st.take_early_rewrite("N3", false).as_deref(), Some("http://x/later"));
    assert!(st.early_rewrites.is_empty());

    // Reported first as a redirect hop: the rewrite is dropped, not applied.
    st.intercept_network_ids.insert("I4".into(), "N4".into());
    st.settle_intercept("I4", Some("http://x/other"));
    assert_eq!(st.take_early_rewrite("N4", true), None);
    assert!(st.early_rewrites.is_empty());
}

fn in_flight_ids(st: &PageTelemetryState) -> Vec<String> {
    let mut ids: Vec<String> = st.in_flight.keys().cloned().collect();
    ids.sort();
    ids
}

#[test]
fn main_frame_navigation_forgets_the_old_document_and_its_iframes() {
    let mut st = PageTelemetryState::new();
    track(&mut st, "old-main", "MAIN", "L1");
    track(&mut st, "old-iframe", "CHILD", "C1");
    track(&mut st, "new-main", "MAIN", "L2");
    track(&mut st, "no-loader", "MAIN", "");
    track(&mut st, "worker", "", "");
    st.pending_error_bodies.insert(
        "old-main".into(),
        PendingErrorBody {
            method: "GET".into(),
            url: "http://x/old-main".into(),
            status: 500,
            hop_id: "old-main".into(),
            detail: NetworkDetail::default(),
            has_extra_info: false,
            got_request_extra: true,
            got_response_extra: true,
            headers_overridden_by_route: false,
        },
    );
    let mut rx = st.events_tx.subscribe();

    st.forget_requests_of_gone_documents("MAIN", Some("L2"), true);

    assert_eq!(in_flight_ids(&st), ["new-main", "no-loader", "worker"]);
    // The 5xx still waiting for its body is reported once, without it.
    match rx.try_recv() {
        Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpFailure { url, body_preview, .. })) => {
            assert_eq!(url, "http://x/old-main");
            assert!(body_preview.is_none());
        }
        other => panic!("expected one HttpFailure, got {other:?}"),
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn iframe_navigation_and_removal_touch_that_frame_only() {
    let mut st = PageTelemetryState::new();
    track(&mut st, "main", "MAIN", "L1");
    track(&mut st, "child-old", "CHILD", "C1");
    track(&mut st, "child-new", "CHILD", "C2");
    track(&mut st, "other", "OTHER", "O1");

    st.forget_requests_of_gone_documents("CHILD", Some("C2"), false);
    assert_eq!(in_flight_ids(&st), ["child-new", "main", "other"]);

    st.forget_requests_of_gone_documents("OTHER", None, false);
    assert_eq!(in_flight_ids(&st), ["child-new", "main"]);
}

#[tokio::test]
async fn early_headers_evict_the_oldest_arrival() {
    let mut st = PageTelemetryState::new();
    for i in 0..EARLY_HEADERS_MAX + 5 {
        st.stash_early_headers(format!("r{i}"), hdr("v"));
    }
    assert_eq!(st.early_request_headers.len(), EARLY_HEADERS_MAX);
    for i in 0..5 {
        assert!(!st.early_request_headers.contains_key(&format!("r{i}")), "r{i} should be evicted");
    }
    assert!(st.early_request_headers.contains_key("r5"));
    assert!(st.early_request_headers.contains_key(&format!("r{}", EARLY_HEADERS_MAX + 4)));
    // A second set for a known request merges instead of evicting.
    st.stash_early_headers("r5".to_string(), BTreeMap::from([("y".to_string(), "w".to_string())]));
    assert_eq!(st.early_request_headers.len(), EARLY_HEADERS_MAX);
    assert_eq!(st.early_request_headers["r5"].len(), 2);
}

#[tokio::test]
async fn download_events_wait_for_their_frame_and_keep_the_terminal_progress() {
    let page = state();
    let mut rx = page.lock().await.events_tx.subscribe();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    dispatchers.write().await.insert("sess".to_string(), page.clone());
    let mut owners: DownloadOwners = HashMap::new();
    let mut queue = VecDeque::new();
    let begin = json!({ "frameId": "F1", "guid": "g1", "url": "http://x/f", "suggestedFilename": "f.csv" });
    let done = json!({ "guid": "g1", "state": "completed" });
    // Neither the begin nor the (terminal) progress has an owner yet: both are held.
    for (is_begin, params) in [(true, &begin), (false, &done)] {
        if !route_download_event(&dispatchers, &mut owners, is_begin, params).await {
            queue.push_back((std::time::Instant::now(), is_begin, params.clone()));
        }
    }
    assert_eq!(queue.len(), 2);
    retry_unrouted_downloads(&dispatchers, &mut owners, &mut queue).await;
    assert_eq!(queue.len(), 2, "still no page owns frame F1");
    // The page registers its frame: the next retry delivers both, in order.
    page.lock().await.frames.insert("F1".to_string());
    retry_unrouted_downloads(&dispatchers, &mut owners, &mut queue).await;
    assert!(queue.is_empty());
    let mut states = Vec::new();
    while let Ok(EngineRawEvent::Telemetry(TelemetryEventKind::Download { state, path, .. })) = rx.try_recv() {
        states.push((state, path.is_some()));
    }
    assert_eq!(states, vec![("started".to_string(), false), ("completed".to_string(), true)]);
}

#[test]
fn mac_user_agent_without_a_version_never_gets_a_non_mac_host_version() {
    let got = derive_platform_version("Mozilla/5.0 (Macintosh)", "macOS", Some("6.8.0"));
    assert_eq!(got, if cfg!(target_os = "macos") { "6.8.0" } else { "" });
}

#[test]
fn linux_user_agent_never_gets_a_non_linux_host_version() {
    let linux_ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
    let got = derive_platform_version(linux_ua, "Linux", Some("26.2.0"));
    assert_eq!(got, if cfg!(target_os = "linux") { "26.2.0" } else { "" });
}

#[test]
fn derive_ua_metadata_populates_vendor_brand_and_platform_version() {
    let mac_chrome = derive_ua_metadata(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.7499.41 Safari/537.36",
        "Chrome/143.0.7499.41",
        Some(Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")),
        Some("15.4.1"),
    )
    .expect("derived metadata");
    let brands: Vec<&str> = mac_chrome["brands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["brand"].as_str())
        .collect();
    assert!(brands.contains(&"Chromium"), "brands={brands:?}");
    assert!(brands.contains(&"Google Chrome"), "brands={brands:?}");
    assert_eq!(
        mac_chrome["fullVersionList"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["brand"] == "Google Chrome")
            .and_then(|b| b["version"].as_str()),
        Some("143.0.7499.41")
    );
    assert_eq!(mac_chrome["platform"], "macOS");
    let expected_mac_ver = if cfg!(target_os = "macos") {
        "15.4.1"
    } else {
        "10.15.7"
    };
    assert_eq!(mac_chrome["platformVersion"], expected_mac_ver);

    // Google Chrome in `--headless=new` reports `HeadlessChrome/...` in Browser.getVersion
    // and navigator.userAgent, yet keeps `"Google Chrome"` in `userAgentData.brands`.
    let mac_headless_chrome = derive_ua_metadata(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/143.0.7499.41 Safari/537.36",
        "HeadlessChrome/143.0.7499.41",
        Some(Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")),
        Some("15.4.1"),
    )
    .expect("mac headless chrome metadata");
    assert!(mac_headless_chrome["brands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["brand"] == "Google Chrome"));

    let headless_linux = derive_ua_metadata(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/146.0.7680.153 Safari/537.36",
        "HeadlessChrome/146.0.7680.153",
        Some(Path::new("/opt/playright/browsers/chromium-146/chrome-headless-shell")),
        Some("6.8.0"),
    )
    .expect("headless metadata");
    let hl_brands: Vec<&str> = headless_linux["brands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["brand"].as_str())
        .collect();
    assert!(hl_brands.contains(&"Chromium"));
    assert!(hl_brands.contains(&"HeadlessChrome"), "brands={hl_brands:?}");
    assert_eq!(headless_linux["platform"], "Linux");
    // Only a Linux host knows a Linux version; any other host's version is never borrowed.
    assert_eq!(
        headless_linux["platformVersion"],
        if cfg!(target_os = "linux") { "6.8.0" } else { "" }
    );

    let unbranded = derive_ua_metadata(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36",
        "Chrome/140.0.0.0",
        Some(Path::new("/usr/bin/chromium")),
        Some("6.5.12"),
    )
    .expect("unbranded metadata");
    let ub_brands: Vec<&str> = unbranded["brands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["brand"].as_str())
        .collect();
    assert_eq!(ub_brands, vec!["Chromium", "Not.A/Brand"]);

    let win = derive_ua_metadata(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.1.2 Safari/537.36 Edg/142.0.1.2",
        "Chrome/142.0.1.2",
        None,
        None,
    )
    .expect("windows edge metadata");
    assert_eq!(win["platform"], "Windows");
    assert_eq!(win["platformVersion"], "10.0.0");
    assert!(win["brands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["brand"] == "Microsoft Edge" && b["version"] == "142"));

    let opt_chrome = derive_ua_metadata(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/146.0.0.0 Safari/537.36",
        "HeadlessChrome/146.0.0.0",
        Some(Path::new("/opt/google/chrome/chrome")),
        Some("6.8.0"),
    )
    .expect("opt google chrome metadata");
    assert!(opt_chrome["brands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["brand"] == "Google Chrome"));

    let cft = derive_ua_metadata(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36",
        "Chrome/146.0.0.0",
        Some(Path::new("/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing")),
        Some("15.4.1"),
    )
    .expect("chrome for testing metadata");
    assert!(cft["brands"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["brand"] == "Google Chrome for Testing"));
}

#[test]
fn print_to_pdf_defaults_match_playwright() {
    let params = build_print_to_pdf_params(&playright_protocol::PdfOpts::default())
        .expect("default pdf params");
    assert_eq!(params["landscape"], false);
    assert_eq!(params["displayHeaderFooter"], false);
    assert_eq!(params["printBackground"], false);
    assert_eq!(params["scale"], 1.0);
    assert_eq!(params["paperWidth"], 8.5);
    assert_eq!(params["paperHeight"], 11.0);
    assert_eq!(params["marginTop"], 0.0);
    assert_eq!(params["marginBottom"], 0.0);
    assert_eq!(params["marginLeft"], 0.0);
    assert_eq!(params["marginRight"], 0.0);
    assert_eq!(params["pageRanges"], "");
    assert_eq!(params["headerTemplate"], "");
    assert_eq!(params["footerTemplate"], "");
    assert_eq!(params["preferCSSPageSize"], false);
    assert_eq!(params["generateDocumentOutline"], false);
    assert_eq!(params["generateTaggedPDF"], false);
    assert_eq!(params["transferMode"], "ReturnAsBase64");
}

#[test]
fn print_to_pdf_formats_units_and_validation() {
    // Case-insensitive paper format takes priority over width/height.
    let a4 = build_print_to_pdf_params(&playright_protocol::PdfOpts {
        format: Some("a4".to_string()),
        width: Some("200px".to_string()),
        height: Some("300px".to_string()),
        landscape: Some(true),
        print_background: Some(true),
        scale: Some(0.5),
        margin: Some(playright_protocol::PdfMargin {
            top: Some("1in".to_string()),
            right: Some("2.54cm".to_string()),
            bottom: Some("25.4mm".to_string()),
            left: Some("96px".to_string()),
        }),
        page_ranges: Some("1-2".to_string()),
        display_header_footer: Some(true),
        header_template: Some("<span>H</span>".to_string()),
        footer_template: Some("<span>F</span>".to_string()),
        prefer_css_page_size: Some(true),
        outline: Some(true),
        tagged: Some(true),
    })
    .expect("a4 params");
    assert_eq!(a4["paperWidth"], 8.27);
    assert_eq!(a4["paperHeight"], 11.7);
    assert_eq!(a4["landscape"], true);
    assert_eq!(a4["printBackground"], true);
    assert_eq!(a4["scale"], 0.5);
    assert!((a4["marginTop"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!((a4["marginRight"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!((a4["marginBottom"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!((a4["marginLeft"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert_eq!(a4["pageRanges"], "1-2");
    assert_eq!(a4["displayHeaderFooter"], true);
    assert_eq!(a4["headerTemplate"], "<span>H</span>");
    assert_eq!(a4["footerTemplate"], "<span>F</span>");
    assert_eq!(a4["preferCSSPageSize"], true);
    assert_eq!(a4["generateDocumentOutline"], true);
    assert_eq!(a4["generateTaggedPDF"], true);

    // Custom width/height with unitless CSS px and inches.
    let custom = build_print_to_pdf_params(&playright_protocol::PdfOpts {
        width: Some("480".to_string()),
        height: Some("6in".to_string()),
        ..Default::default()
    })
    .expect("custom dimensions");
    assert!((custom["paperWidth"].as_f64().unwrap() - 5.0).abs() < 1e-9);
    assert!((custom["paperHeight"].as_f64().unwrap() - 6.0).abs() < 1e-9);

    // Unknown format rejected with InvalidRequest.
    let err = build_print_to_pdf_params(&playright_protocol::PdfOpts {
        format: Some("B5".to_string()),
        ..Default::default()
    })
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidRequest);

    // Out-of-range scale rejected with InvalidRequest.
    for bad_scale in [0.05, 2.5, f64::NAN] {
        let err = build_print_to_pdf_params(&playright_protocol::PdfOpts {
            scale: Some(bad_scale),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidRequest);
    }

    // Invalid unit rejected with InvalidRequest.
    let err = build_print_to_pdf_params(&playright_protocol::PdfOpts {
        width: Some("10em".to_string()),
        ..Default::default()
    })
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidRequest);
}

#[test]
fn media_emulation_merges_and_resets_contrast() {
    let mut state = MediaEmulation::default();
    assert_eq!(state.cdp_params(), json!({ "media": "", "features": [] }));

    state.apply(None, Some("dark"), None, None, Some("more"));
    assert_eq!(
        state.cdp_params(),
        json!({
            "media": "",
            "features": [
                { "name": "prefers-color-scheme", "value": "dark" },
                { "name": "prefers-contrast", "value": "more" }
            ]
        })
    );

    // Omitting contrast preserves it while updating another dimension.
    state.apply(Some("print"), None, Some("reduce"), None, None);
    assert_eq!(
        state.cdp_params(),
        json!({
            "media": "print",
            "features": [
                { "name": "prefers-color-scheme", "value": "dark" },
                { "name": "prefers-reduced-motion", "value": "reduce" },
                { "name": "prefers-contrast", "value": "more" }
            ]
        })
    );

    // Changing contrast to no-preference updates only prefers-contrast.
    state.apply(None, None, None, None, Some("no-preference"));
    assert_eq!(
        state.cdp_params(),
        json!({
            "media": "print",
            "features": [
                { "name": "prefers-color-scheme", "value": "dark" },
                { "name": "prefers-reduced-motion", "value": "reduce" },
                { "name": "prefers-contrast", "value": "no-preference" }
            ]
        })
    );

    // Resetting contrast via "null" removes prefers-contrast while keeping the rest.
    state.apply(None, None, None, None, Some("null"));
    assert_eq!(
        state.cdp_params(),
        json!({
            "media": "print",
            "features": [
                { "name": "prefers-color-scheme", "value": "dark" },
                { "name": "prefers-reduced-motion", "value": "reduce" }
            ]
        })
    );
}

#[test]
fn http_credentials_helpers_handle_origins_and_always_headers() {
    assert!(origins_match("http://localhost:8080", "http://localhost:8080/api"));
    assert!(origins_match("HTTP://EXAMPLE.COM:80", "http://example.com"));
    assert!(!origins_match("http://localhost:8080", "http://localhost:8081"));
    assert!(!origins_match("https://example.com", "http://example.com"));

    let always_all = HttpCredentialsSpec {
        username: "alice".to_string(),
        password: "s3cr3t".to_string(),
        origin: None,
        send: Some("always".to_string()),
    };
    let merged = merge_always_auth_headers(&BTreeMap::new(), Some(&always_all));
    assert_eq!(
        merged.get("Authorization").map(String::as_str),
        Some("Basic YWxpY2U6czNjcjN0")
    );

    // Explicit Authorization header is not overwritten.
    let mut custom = BTreeMap::new();
    custom.insert("authorization".to_string(), "Bearer tok".to_string());
    let merged_custom = merge_always_auth_headers(&custom, Some(&always_all));
    assert_eq!(merged_custom.len(), 1);
    assert_eq!(merged_custom.get("authorization").map(String::as_str), Some("Bearer tok"));

    // Origin-scoped send: always uses Fetch pattern rather than global extra headers.
    let always_scoped = HttpCredentialsSpec {
        username: "alice".to_string(),
        password: "s3cr3t".to_string(),
        origin: Some("http://127.0.0.1:9000".to_string()),
        send: Some("always".to_string()),
    };
    assert!(merge_always_auth_headers(&BTreeMap::new(), Some(&always_scoped)).is_empty());
    assert_eq!(
        fetch_enable_params_for_auth(&always_scoped),
        json!({
            "handleAuthRequests": true,
            "patterns": [{ "urlPattern": "http://127.0.0.1:9000*", "requestStage": "Request" }],
        })
    );

    let always_unnormalized = HttpCredentialsSpec {
        username: "alice".to_string(),
        password: "s3cr3t".to_string(),
        origin: Some("HTTP://EXAMPLE.COM:80/".to_string()),
        send: Some("always".to_string()),
    };
    assert_eq!(
        fetch_enable_params_for_auth(&always_unnormalized),
        json!({
            "handleAuthRequests": true,
            "patterns": [{ "urlPattern": "http://example.com*", "requestStage": "Request" }],
        })
    );
}

#[test]
fn cdp_console_preview_and_location_extraction() {
    use crate::isolated_world::parse_cdp_preview_value;
    let obj_preview = json!({
        "type": "object",
        "description": "Object",
        "overflow": false,
        "properties": [
            { "name": "a", "type": "number", "value": "42" },
            { "name": "b", "type": "string", "value": "hello" },
            { "name": "c", "type": "boolean", "value": "true" },
            { "name": "d", "type": "object", "subtype": "null", "value": "null" }
        ]
    });
    assert_eq!(
        parse_cdp_preview_value(&obj_preview),
        Some(json!({ "a": 42, "b": "hello", "c": true, "d": null }))
    );

    let arr_preview = json!({
        "type": "object",
        "subtype": "array",
        "overflow": false,
        "properties": [
            { "name": "0", "type": "number", "value": "1" },
            { "name": "1", "type": "string", "value": "two" }
        ]
    });
    assert_eq!(
        parse_cdp_preview_value(&arr_preview),
        Some(json!([1, "two"]))
    );

    let overflow_preview = json!({
        "type": "object",
        "overflow": true,
        "properties": [{ "name": "a", "type": "number", "value": "1" }]
    });
    assert_eq!(parse_cdp_preview_value(&overflow_preview), None);

    let params = json!({
        "stackTrace": {
            "callFrames": [
                {
                    "functionName": "logIt",
                    "url": "http://127.0.0.1:8080/script.js",
                    "lineNumber": 9,
                    "columnNumber": 14
                }
            ]
        }
    });
    assert_eq!(
        extract_cdp_console_location(&params),
        Some(ConsoleLocation {
            url: "http://127.0.0.1:8080/script.js".to_string(),
            line_number: 9,
            column_number: 14,
        })
    );
    assert_eq!(extract_cdp_console_location(&json!({})), None);
}

fn make_test_page(
    conn: &Arc<CdpConnection>,
    target_id: &str,
    cdp_session_id: &str,
    telemetry: Arc<Mutex<PageTelemetryState>>,
) -> ChromiumPage {
    let events_tx = {
        let g = telemetry.try_lock().expect("uncontended test telemetry");
        g.events_tx.clone()
    };
    ChromiumPage {
        conn: Arc::clone(conn),
        target_id: target_id.to_string(),
        cdp_session_id: cdp_session_id.to_string(),
        telemetry,
        events_tx,
        viewport: Arc::new(Mutex::new(ViewportConfig {
            width: 1280,
            height: 800,
            device_scale_factor: 1.0,
        })),
        headless: true,
        binary_path: Arc::from(Path::new("/usr/bin/chromium")),
        mouse: std::sync::Mutex::new(MouseState::default()),
        browser_context_id: "bctx-1".to_string(),
        is_default_context: false,
        raw_sessions: Mutex::new(HashMap::new()),
        is_mobile: false,
        user_agent: None,
        context_extra_headers: Arc::new(Mutex::new(BTreeMap::new())),
        http_credentials: Arc::new(Mutex::new(None)),
        proxy_credentials: None,
        javascript_enabled: true,
        screencast_task: Mutex::new(None),
        handles: Mutex::new(CdpHandleRegistry::default()),
        context_emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
    }
}

#[tokio::test]
async fn focus_emulation_is_enabled_per_session_without_per_action_bring_to_front() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    type CommandLog = Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;
    let seen_commands: CommandLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_commands);

    // 1x1 transparent PNG in base64 for `Page.captureScreenshot`.
    const TINY_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default().to_string();
            seen_clone
                .lock()
                .unwrap()
                .push((sid.clone(), method.clone()));
            let result = match method.as_str() {
                "Page.createIsolatedWorld" => json!({ "executionContextId": 99 }),
                "Page.captureScreenshot" => json!({ "data": TINY_PNG_B64 }),
                "DOM.resolveNode" => json!({ "object": { "objectId": "obj-node-1" } }),
                "Runtime.callFunctionOn" => {
                    let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                    if decl.contains("isConnected") {
                        json!({ "result": { "type": "boolean", "value": true } })
                    } else {
                        json!({
                            "result": {
                                "type": "object",
                                "value": { "status": "ready", "x": 10.0, "y": 20.0 }
                            }
                        })
                    }
                }
                _ => json!({}),
            };
            let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": result }));
        }
    });

    prime_target_activity(&conn, "tab-a").await;
    prime_target_activity(&conn, "tab-b").await;

    let mut st_a = PageTelemetryState::new();
    st_a.init_main_frame("target-a".into(), "tab-a".into());
    let mut st_b = PageTelemetryState::new();
    st_b.init_main_frame("target-b".into(), "tab-b".into());
    let page_a = make_test_page(&conn, "target-a", "tab-a", Arc::new(Mutex::new(st_a)));
    let page_b = make_test_page(&conn, "target-b", "tab-b", Arc::new(Mutex::new(st_b)));

    // Interleave pointer, touch, wheel, actionability, screenshot, and lifecycle wakeups across both tabs.
    page_a
        .check_actionability(Some(42), None, None, None, false, 500)
        .await
        .unwrap();
    page_b
        .mouse_click(12.0, 24.0, MouseButton::Left, 1)
        .await
        .unwrap();
    page_a.mouse_down(MouseButton::Left, 1).await.unwrap();
    page_a.mouse_up(MouseButton::Left, 1).await.unwrap();
    page_b.mouse_wheel(0.0, 120.0).await.unwrap();
    page_a.touchscreen_tap(15.0, 30.0).await.unwrap();
    page_b.capture_trace_jpeg(60).await.unwrap();
    page_a
        .capture_frame(CaptureOptions {
            full_page: false,
            omit_background: false,
        })
        .await
        .unwrap();
    page_b
        .set_lifecycle_state(LifecycleState::Active)
        .await
        .unwrap();

    {
        let log = seen_commands.lock().unwrap();
        assert!(
            log.iter().any(|(s, m)| s.as_deref() == Some("tab-a")
                && m == "Emulation.setFocusEmulationEnabled"),
            "tab-a must receive Emulation.setFocusEmulationEnabled"
        );
        assert!(
            log.iter().any(|(s, m)| s.as_deref() == Some("tab-b")
                && m == "Emulation.setFocusEmulationEnabled"),
            "tab-b must receive Emulation.setFocusEmulationEnabled"
        );
        assert!(
            !log.iter().any(|(_, m)| m == "Page.bringToFront"),
            "actions/screenshots must NEVER send Page.bringToFront in shared headless sessions: {log:?}"
        );
    }

    // Explicit `page.bringToFront()` still dispatches `Page.bringToFront` on that session.
    page_b.bring_to_front().await.unwrap();
    {
        let log = seen_commands.lock().unwrap();
        let fronts: Vec<_> = log
            .iter()
            .filter(|(_, m)| m == "Page.bringToFront")
            .collect();
        assert_eq!(fronts.len(), 1);
        assert_eq!(fronts[0].0.as_deref(), Some("tab-b"));
    }
}

#[tokio::test]
async fn oopif_attach_initializes_domains_and_routes_dialogs_and_intercepts_to_originating_session() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_clone = Arc::clone(&wire_log);
    let msg_tx_responder = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            wire_clone.lock().unwrap().push(cmd);
            let _ = msg_tx_responder.send(json!({
                "id": id,
                "sessionId": sid,
                "result": { "identifier": "script-1" }
            }));
        }
    });

    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let download_notify = Arc::new(Notify::new());
    let shutting_down = Arc::new(AtomicBool::new(false));

    let ctx_scripts = Arc::new(Mutex::new(vec!["window.__ctx_init = 1;".to_string()]));
    let ctx_headers = Arc::new(Mutex::new(BTreeMap::from([(
        "x-tenant".to_string(),
        "acme".to_string(),
    )])));
    let ctx_offline = Arc::new(AtomicBool::new(true));

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-frame".into(), "main-sid".into());
    st.context_init_scripts = Some(ctx_scripts);
    st.page_init_scripts = vec!["window.__page_init = 2;".to_string()];
    st.context_extra_headers = Some(ctx_headers);
    st.context_offline = Some(ctx_offline);
    st.user_agent = Some("PlayRightTestUA/1.0".to_string());
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-sid".to_string(), Arc::clone(&telemetry));

    let main_rx = conn.subscribe_session("main-sid");
    spawn_cdp_session_event_router(
        "main-sid".to_string(),
        main_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers.clone(),
        Arc::clone(&download_notify),
        Arc::clone(&shutting_down),
    );

    let page = make_test_page(&conn, "main-frame", "main-sid", Arc::clone(&telemetry));
    page.set_fetch_patterns(vec!["*://*/api/*".to_string()])
        .await
        .unwrap();
    page.set_dialog_interception(true).await.unwrap();

    // 1. Attach an OOPIF (`type: "iframe"`, `waitingForDebugger: true`).
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": "oopif-sid",
                "targetInfo": {
                    "type": "iframe",
                    "targetId": "frame-oopif",
                    "url": "https://sub.example.test/widget"
                },
                "waitingForDebugger": true
            }
        }))
        .unwrap();

    // Wait until `Runtime.runIfWaitingForDebugger` arrives on `oopif-sid`.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let done = wire_log.lock().unwrap().iter().any(|c| {
            c["sessionId"].as_str() == Some("oopif-sid")
                && c["method"].as_str() == Some("Runtime.runIfWaitingForDebugger")
        });
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for OOPIF initialization"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    {
        let log = wire_log.lock().unwrap();
        let oopif_cmds: Vec<&Value> = log
            .iter()
            .filter(|c| c["sessionId"].as_str() == Some("oopif-sid"))
            .collect();
        let methods: Vec<&str> = oopif_cmds
            .iter()
            .filter_map(|c| c["method"].as_str())
            .collect();
        let resume_pos = methods
            .iter()
            .position(|&m| m == "Runtime.runIfWaitingForDebugger")
            .expect("runIfWaitingForDebugger sent");
        for required in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "DOM.enable",
            "Emulation.setFocusEmulationEnabled",
            "Page.addScriptToEvaluateOnNewDocument",
            "Network.setExtraHTTPHeaders",
            "Network.emulateNetworkConditions",
            "Emulation.setUserAgentOverride",
            "Fetch.enable",
        ] {
            let pos = methods
                .iter()
                .position(|&m| m == required)
                .unwrap_or_else(|| panic!("missing {required} on OOPIF: {methods:?}"));
            assert!(
                pos < resume_pos,
                "{required} (pos {pos}) must execute BEFORE Runtime.runIfWaitingForDebugger (pos {resume_pos})"
            );
        }
        let new_doc_sources: Vec<&str> = oopif_cmds
            .iter()
            .filter(|c| c["method"].as_str() == Some("Page.addScriptToEvaluateOnNewDocument"))
            .filter_map(|c| c["params"]["source"].as_str())
            .collect();
        assert!(new_doc_sources.iter().any(|s| s.contains("__ctx_init")));
        assert!(new_doc_sources.iter().any(|s| s.contains("__page_init")));
    }

    // 2. Emit `Fetch.requestPaused` on BOTH `oopif-sid` and `main-sid` and verify resolutions
    //    target their exact originating `cdp_session_id`.
    msg_tx
        .send(json!({
            "sessionId": "oopif-sid",
            "method": "Fetch.requestPaused",
            "params": {
                "requestId": "fetch-oopif-1",
                "networkId": "net-oopif-1",
                "resourceType": "Fetch",
                "request": { "url": "https://sub.example.test/api/data", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Fetch.requestPaused",
            "params": {
                "requestId": "fetch-main-1",
                "networkId": "net-main-1",
                "resourceType": "Fetch",
                "request": { "url": "https://main.example.test/api/root", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();

    let p1 = page.poll_route_intercept(1000).await.unwrap().expect("intercept 1");
    let p2 = page.poll_route_intercept(1000).await.unwrap().expect("intercept 2");
    for p in [p1, p2] {
        if p.intercept_id == "fetch-oopif-1" {
            assert_eq!(p.frame_origin.as_deref(), Some("https://sub.example.test"));
            page.resolve_route_intercept(
                &p.intercept_id,
                RouteResolution::Fulfill {
                    status: 200,
                    headers: BTreeMap::new(),
                    body_base64: None,
                },
            )
            .await
            .unwrap();
        } else {
            assert_eq!(p.intercept_id, "fetch-main-1");
            page.resolve_route_intercept(
                &p.intercept_id,
                RouteResolution::Abort { error_reason: None },
            )
            .await
            .unwrap();
        }
    }

    // 3. Emit queued `Page.javascriptDialogOpening` across `oopif-sid` AND `main-sid` simultaneously.
    msg_tx
        .send(json!({
            "sessionId": "oopif-sid",
            "method": "Page.javascriptDialogOpening",
            "params": { "type": "confirm", "message": "oopif-confirm" }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Page.javascriptDialogOpening",
            "params": { "type": "prompt", "message": "main-prompt", "defaultPrompt": "d" }
        }))
        .unwrap();

    let d1 = page.poll_dialog(1000).await.unwrap().expect("dialog 1");
    let d2 = page.poll_dialog(1000).await.unwrap().expect("dialog 2");
    for d in [d1, d2] {
        if d.message == "oopif-confirm" {
            page.resolve_dialog(&d.dialog_id, true, None).await.unwrap();
        } else {
            assert_eq!(d.message, "main-prompt");
            page.resolve_dialog(&d.dialog_id, true, Some("ok"))
                .await
                .unwrap();
        }
    }

    {
        let log = wire_log.lock().unwrap();
        let fulfill = log
            .iter()
            .find(|c| c["method"].as_str() == Some("Fetch.fulfillRequest"))
            .expect("Fetch.fulfillRequest sent");
        assert_eq!(fulfill["sessionId"].as_str(), Some("oopif-sid"));
        assert_eq!(fulfill["params"]["requestId"].as_str(), Some("fetch-oopif-1"));

        let abort = log
            .iter()
            .find(|c| c["method"].as_str() == Some("Fetch.failRequest"))
            .expect("Fetch.failRequest sent");
        assert_eq!(abort["sessionId"].as_str(), Some("main-sid"));
        assert_eq!(abort["params"]["requestId"].as_str(), Some("fetch-main-1"));

        let dlg_calls: Vec<&Value> = log
            .iter()
            .filter(|c| c["method"].as_str() == Some("Page.handleJavaScriptDialog"))
            .collect();
        assert_eq!(dlg_calls.len(), 2);
        assert!(dlg_calls.iter().any(|c| {
            c["sessionId"].as_str() == Some("oopif-sid")
                && c["params"]["accept"].as_bool() == Some(true)
                && c["params"].get("promptText").is_none()
        }));
        assert!(dlg_calls.iter().any(|c| {
            c["sessionId"].as_str() == Some("main-sid")
                && c["params"]["promptText"].as_str() == Some("ok")
        }));
    }
}

#[tokio::test]
async fn notify_poller_never_misses_wakeups_under_concurrent_races() {
    let telemetry = state();
    const TOTAL: u64 = 300;

    let prod_tel = Arc::clone(&telemetry);
    let producer = tokio::spawn(async move {
        for i in 1..=TOTAL {
            if i % 3 == 0 {
                tokio::task::yield_now().await;
            }
            let mut g = prod_tel.lock().await;
            g.dialog_queue.push_back(InterceptedDialogPayload {
                dialog_id: format!("dlg-{i}"),
                dialog_type: "alert".to_string(),
                message: i.to_string(),
                default_value: None,
            });
            g.dialog_notify.notify_one();
        }
    });

    let cons1_tel = Arc::clone(&telemetry);
    let cons1 = tokio::spawn(async move {
        let mut got = Vec::new();
        while let Some(item) = poll_telemetry_queue(
            &cons1_tel,
            150,
            |g| g.dialog_queue.pop_front(),
            |g| Arc::clone(&g.dialog_notify),
        )
        .await
        {
            got.push(item.message.parse::<u64>().unwrap());
        }
        got
    });

    let cons2_tel = Arc::clone(&telemetry);
    let cons2 = tokio::spawn(async move {
        let mut got = Vec::new();
        while let Some(item) = poll_telemetry_queue(
            &cons2_tel,
            150,
            |g| g.dialog_queue.pop_front(),
            |g| Arc::clone(&g.dialog_notify),
        )
        .await
        {
            got.push(item.message.parse::<u64>().unwrap());
        }
        got
    });

    producer.await.unwrap();
    let mut all = cons1.await.unwrap();
    all.extend(cons2.await.unwrap());
    all.sort_unstable();
    let expected: Vec<u64> = (1..=TOTAL).collect();
    assert_eq!(all, expected);
}

#[tokio::test]
async fn event_driven_load_wait_and_about_blank_popup_settle_promptly_without_busy_polling() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let ready_state = Arc::new(std::sync::Mutex::new("loading".to_string()));
    let popup_url = Arc::new(std::sync::Mutex::new("about:blank".to_string()));
    let eval_count = Arc::new(AtomicUsize::new(0));

    let rs_clone = Arc::clone(&ready_state);
    let pop_url_clone = Arc::clone(&popup_url);
    let eval_cnt_clone = Arc::clone(&eval_count);
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default();
            let result = match method {
                "Runtime.evaluate" => {
                    let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                    if expr == "document.readyState" {
                        eval_cnt_clone.fetch_add(1, Ordering::Relaxed);
                        let cur = rs_clone.lock().unwrap().clone();
                        json!({ "result": { "type": "string", "value": cur } })
                    } else {
                        let u = pop_url_clone.lock().unwrap().clone();
                        json!({ "result": { "type": "object", "value": { "u": u, "r": "complete" } } })
                    }
                }
                "Target.getTargetInfo" => {
                    let u = pop_url_clone.lock().unwrap().clone();
                    json!({ "targetInfo": { "url": u } })
                }
                _ => json!({}),
            };
            let _ = msg_tx_resp.send(json!({ "id": id, "sessionId": sid, "result": result }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-t".into(), "main-s".into());
    let page = make_test_page(&conn, "main-t", "main-s", Arc::new(Mutex::new(st)));

    // 1. `wait_load_event` waits passively for `Page.domContentEventFired` instead of 4ms polling.
    let rs_flip = Arc::clone(&ready_state);
    let tx_flip = msg_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        *rs_flip.lock().unwrap() = "interactive".to_string();
        let _ = tx_flip.send(json!({
            "sessionId": "main-s",
            "method": "Page.domContentEventFired",
            "params": { "timestamp": 1.0 }
        }));
    });
    page.wait_load_event(2000).await.unwrap();
    let evals = eval_count.load(Ordering::Relaxed);
    assert!(
        evals <= 3,
        "expected event-driven readyState checks (<=3), got {evals} busy-poll evaluations"
    );

    // 2. True `window.open('about:blank')` settles after the ~60ms grace window (well under 1.2s).
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let mut pop_st = PageTelemetryState::new();
    pop_st.init_main_frame("pop-t".into(), "pop-s".into());
    let pop_tel = Arc::new(Mutex::new(pop_st));
    let events_tx = pop_tel.lock().await.events_tx.clone();
    let child_ctx = ChromiumContext {
        conn: Arc::clone(&conn),
        browser_context_id: "bctx-1".to_string(),
        target_id: "pop-t".to_string(),
        cdp_session_id: "pop-s".to_string(),
        telemetry: pop_tel,
        events_tx,
        page_dispatchers: dispatchers,
        download_retry_notify: Arc::new(Notify::new()),
        shutting_down: Arc::new(AtomicBool::new(false)),
        viewport: Arc::new(Mutex::new(ViewportConfig {
            width: 1280,
            height: 800,
            device_scale_factor: 1.0,
        })),
        owns_browser_context: false,
        is_default_context: false,
        is_external_attached: false,
        no_viewport: false,
        init_scripts: Arc::new(Mutex::new(Vec::new())),
        extra_headers: Arc::new(Mutex::new(BTreeMap::new())),
        known_targets: Arc::new(Mutex::new(HashSet::new())),
        context_sessions: Arc::new(Mutex::new(HashSet::new())),
        origin_seeds: Arc::new(Mutex::new(HashMap::new())),
        target_create_lock: Arc::new(Mutex::new(())),
        headless: true,
        binary_path: Arc::from(Path::new("/usr/bin/chromium")),
        permissions: Arc::new(Mutex::new(BTreeMap::new())),
        ignore_https_errors: false,
        offline: Arc::new(AtomicBool::new(false)),
        geolocation: Arc::new(Mutex::new(None)),
        is_mobile: false,
        has_touch: false,
        user_agent: None,
        http_credentials: Arc::new(Mutex::new(None)),
        proxy_credentials: None,
        proxy_spec: None,
        javascript_enabled: true,
        bypass_csp: false,
        block_service_workers: false,
        emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
    };

    let t0 = tokio::time::Instant::now();
    child_ctx
        .settle_popup_initial_navigation(
            &child_ctx,
            "about:blank",
            t0 + Duration::from_secs(5),
        )
        .await;
    assert!(
        t0.elapsed() < Duration::from_millis(350),
        "about:blank popup must not stall 1,200ms (took {:?})",
        t0.elapsed()
    );
}

#[tokio::test]
async fn release_object_group_batches_ref_cleanup_and_extract_interactive_pipelines_describe_node() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let max_inflight_describe = Arc::new(AtomicUsize::new(0));
    let wire_clone = Arc::clone(&wire_log);
    let max_describe_clone = Arc::clone(&max_inflight_describe);

    tokio::spawn(async move {
        let mut next_oid = 1u64;
        while let Some(cmd) = cmd_rx.recv().await {
            // If this is the first `DOM.describeNode` in a batch, pause briefly and drain all
            // pipelined `DOM.describeNode` commands already queued on the pipe before replying!
            if cmd["method"].as_str() == Some("DOM.describeNode") {
                tokio::time::sleep(Duration::from_millis(15)).await;
                let mut batch = vec![cmd];
                while let Ok(more) = cmd_rx.try_recv() {
                    batch.push(more);
                }
                let describe_in_batch = batch
                    .iter()
                    .filter(|c| c["method"].as_str() == Some("DOM.describeNode"))
                    .count();
                max_describe_clone.fetch_max(describe_in_batch, Ordering::Relaxed);
                for item in batch {
                    let id = item["id"].as_u64().unwrap();
                    let sid = item["sessionId"].as_str().map(ToString::to_string);
                    let bnid = id as i64 + 100;
                    wire_clone.lock().unwrap().push(item);
                    let _ = msg_tx.send(json!({
                        "id": id,
                        "sessionId": sid,
                        "result": { "node": { "backendNodeId": bnid } }
                    }));
                }
                continue;
            }

            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default().to_string();
            let return_by_val = cmd["params"]["returnByValue"].as_bool().unwrap_or(false);
            let expr = cmd["params"]["expression"].as_str().unwrap_or("").to_string();
            wire_clone.lock().unwrap().push(cmd);

            let result = match method.as_str() {
                "Page.createIsolatedWorld" => json!({ "executionContextId": 99 }),
                "Runtime.evaluate" if !return_by_val => {
                    let oid = format!("oid-{next_oid}");
                    next_oid += 1;
                    json!({ "result": { "type": "object", "subtype": "node", "description": "div", "objectId": oid } })
                }
                "Runtime.evaluate" => {
                    if expr.contains("__pr_last_nodes") || expr.contains("extract") || expr.contains("maxBadges") || expr.len() > 64 {
                        let elems: Vec<Value> = (0..10)
                            .map(|i| {
                                json!({
                                    "role": "button",
                                    "name": format!("Btn {i}"),
                                    "value": null,
                                    "placeholder": null,
                                    "disabled": false,
                                    "checked": null,
                                    "x": 0.0,
                                    "y": 0.0,
                                    "width": 50.0,
                                    "height": 20.0,
                                    "fallback_css": format!("#b{i}"),
                                    "backend_node_id": null
                                })
                            })
                            .collect();
                        json!({ "result": { "type": "object", "value": elems } })
                    } else {
                        json!({ "result": { "type": "undefined" } })
                    }
                }
                "Runtime.callFunctionOn" if !return_by_val => {
                    let oid = format!("oid-{next_oid}");
                    next_oid += 1;
                    json!({ "result": { "type": "object", "objectId": oid } })
                }
                "Runtime.getProperties" => {
                    let props: Vec<Value> = (0..10)
                        .map(|i| {
                            json!({
                                "name": i.to_string(),
                                "enumerable": true,
                                "value": { "type": "object", "subtype": "node", "objectId": format!("el-{i}") }
                            })
                        })
                        .collect();
                    json!({ "result": props })
                }
                _ => json!({}),
            };
            let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": result }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-t".into(), "main-s".into());
    st.oopif_sessions
        .insert("oopif-s".to_string(), "frame-sub".to_string());
    st.frame_tree.insert(
        "frame-sub".to_string(),
        TrackedFrame {
            frame_id: "frame-sub".to_string(),
            parent_frame_id: Some("main-t".to_string()),
            name: String::new(),
            url: "https://sub.test/".to_string(),
            cdp_session_id: "oopif-s".to_string(),
            execution_context_id: Some(7),
            loader_id: None,
            attached_emitted: true,
            order: 1,
        },
    );
    let page = make_test_page(&conn, "main-t", "main-s", Arc::new(Mutex::new(st)));

    // Allocate 20 handles on `main-s` and 10 handles on `oopif-s`.
    let mut first_hid = String::new();
    for i in 0..20 {
        let v = page
            .eval_handle("document.body", &[], false, false, None, Some(2000))
            .await
            .unwrap();
        if i == 0 {
            first_hid = v["handle_id"].as_str().unwrap().to_string();
        }
    }
    page.call_on_handle(&first_hid, "function() { return this; }", &[], false, false, Some(2000))
        .await
        .unwrap();
    for _ in 0..10 {
        page.eval_handle("document.body", &[], false, false, Some("frame-sub"), Some(2000))
            .await
            .unwrap();
    }

    wire_log.lock().unwrap().clear();
    page.release_all_handles().await;

    {
        let log = wire_log.lock().unwrap();
        let individual_releases = log
            .iter()
            .filter(|c| c["method"].as_str() == Some("Runtime.releaseObject"))
            .count();
        assert_eq!(
            individual_releases, 0,
            "release_all_handles must not emit serial Runtime.releaseObject calls"
        );
        let group_releases: Vec<(&str, &str)> = log
            .iter()
            .filter(|c| c["method"].as_str() == Some("Runtime.releaseObjectGroup"))
            .map(|c| {
                (
                    c["sessionId"].as_str().unwrap_or(""),
                    c["params"]["objectGroup"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(group_releases.len(), 2, "expected 1 releaseObjectGroup per session");
        assert!(group_releases.contains(&("main-s", PLAYRIGHT_REFS_OBJECT_GROUP)));
        assert!(group_releases.contains(&("oopif-s", PLAYRIGHT_REFS_OBJECT_GROUP)));
    }

    // Now verify `extract_interactive` pipelines all 10 `DOM.describeNode` calls in one burst
    // and cleans up with 1 `Runtime.releaseObjectGroup` call.
    wire_log.lock().unwrap().clear();
    let extracted = page.extract_interactive(false, 20).await.unwrap();
    assert_eq!(extracted.len(), 10);
    assert!(extracted.iter().all(|e| e.backend_node_id.is_some()));
    assert!(
        max_inflight_describe.load(Ordering::Relaxed) >= 5,
        "expected pipelined DOM.describeNode burst, max concurrent seen = {}",
        max_inflight_describe.load(Ordering::Relaxed)
    );
    {
        let log = wire_log.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|c| c["method"].as_str() == Some("Runtime.releaseObject"))
                .count(),
            0
        );
        let interactive_groups: Vec<&str> = log
            .iter()
            .filter(|c| c["method"].as_str() == Some("Runtime.releaseObjectGroup"))
            .filter_map(|c| c["params"]["objectGroup"].as_str())
            .collect();
        assert_eq!(interactive_groups, vec![PLAYRIGHT_INTERACTIVE_OBJECT_GROUP]);
    }

    // Verify cached backend_node_id fast-path emits 0 CDP calls in `bind_last_nodes_backend_ids`.
    wire_log.lock().unwrap().clear();
    let mut already_bound = extracted;
    crate::isolated_world::bind_last_nodes_backend_ids(
        &conn,
        &page.telemetry,
        &page.cdp_session_id,
        &page.target_id,
        PLAYRIGHT_INTERACTIVE_OBJECT_GROUP,
        &mut already_bound,
    )
    .await;
    assert_eq!(
        wire_log.lock().unwrap().len(),
        0,
        "cached backend_node_id elements must skip all DOM.describeNode CDP calls"
    );
}

#[test]
fn chain_has_enter_frame_detects_direct_and_nested_steps() {
    let plain = LocatorChain {
        steps: vec![LocatorStep::Css { selector: "#btn".into() }],
    };
    assert!(!chain_has_enter_frame(&plain));

    let direct = LocatorChain {
        steps: vec![
            LocatorStep::Css { selector: "iframe".into() },
            LocatorStep::EnterFrame,
            LocatorStep::Css { selector: "button".into() },
        ],
    };
    assert!(chain_has_enter_frame(&direct));

    let nested = LocatorChain {
        steps: vec![LocatorStep::Filter {
            has_text: None,
            has_not_text: None,
            has: Some(Box::new(direct)),
            has_not: None,
            visible: None,
        }],
    };
    assert!(chain_has_enter_frame(&nested));
}

#[tokio::test]
async fn extra_info_race_waits_for_late_request_and_response_extra_info_and_skips_when_false() {
    let (conn, _cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let download_notify = Arc::new(Notify::new());
    let shutting_down = Arc::new(AtomicBool::new(false));

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-f".into(), "main-s".into());
    let mut rx = st.events_tx.subscribe();
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-s".to_string(), Arc::clone(&telemetry));

    let session_rx = conn.subscribe_session("main-s");
    spawn_cdp_session_event_router(
        "main-s".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers,
        download_notify,
        shutting_down,
    );

    // Case 1: `responseReceived(hasExtraInfo: true)` + `loadingFinished` arrive BEFORE
    // `requestWillBeSentExtraInfo` and `responseReceivedExtraInfo` (fast localhost race).
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-late",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/", "method": "GET", "headers": { "User-Agent": "pr" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-late",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/", "status": 200, "statusText": "OK", "headers": { "Content-Type": "text/html" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFinished",
            "params": { "requestId": "req-late" }
        }))
        .unwrap();

    // Wait briefly and send the late `*ExtraInfo` events.
    tokio::time::sleep(Duration::from_millis(15)).await;
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": {
                "requestId": "req-late",
                "headers": { "Cookie": "a=1; b=2" }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": {
                "requestId": "req-late",
                "headers": { "set-cookie": "s=1\nt=2" }
            }
        }))
        .unwrap();

    // Case 2: `hasExtraInfo: false` (cache / route.fulfill / SW) emits immediately without waiting.
    let cached_start = tokio::time::Instant::now();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-cached",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/cached", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-cached",
                "hasExtraInfo": false,
                "response": { "url": "http://127.0.0.1:39978/cached", "status": 200, "statusText": "OK", "headers": { "x-cache": "hit" } }
            }
        }))
        .unwrap();

    // Case 3: `hasExtraInfo: true` where Chromium never sends `*ExtraInfo` flushes cleanly at ~150ms.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-timeout",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/dropped-extra", "method": "GET", "headers": { "x-init": "1" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-timeout",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/dropped-extra", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();

    let mut seen: HashMap<String, NetworkDetail> = HashMap::new();
    let mut cached_elapsed: Option<Duration> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while seen.len() < 3 && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
            request_id: Some(rid),
            detail,
            ..
        }))) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            if rid == "req-cached" {
                cached_elapsed = Some(cached_start.elapsed());
            }
            seen.insert(rid, detail);
        }
    }

    let late = seen.get("req-late").expect("req-late HttpRequest emitted");
    assert_eq!(late.request_headers.get("cookie").map(String::as_str), Some("a=1; b=2"));
    assert_eq!(late.response_headers.get("set-cookie").map(String::as_str), Some("s=1\nt=2"));

    let cached = seen.get("req-cached").expect("req-cached HttpRequest emitted");
    assert_eq!(cached.response_headers.get("x-cache").map(String::as_str), Some("hit"));
    assert!(
        cached_elapsed.expect("req-cached elapsed") < Duration::from_millis(80),
        "hasExtraInfo: false must emit immediately without waiting for the 150ms fallback"
    );

    let timed_out = seen.get("req-timeout").expect("req-timeout fallback HttpRequest emitted");
    assert_eq!(timed_out.request_headers.get("x-init").map(String::as_str), Some("1"));

    // Case 4: Redirect hop 0 late `*ExtraInfo` arriving AFTER hop 1 starts must NOT contaminate hop 1.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-redir",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/step1", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-redir",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/step2", "method": "GET", "headers": {} },
                "redirectHasExtraInfo": true,
                "redirectResponse": { "url": "http://127.0.0.1:39978/step1", "status": 302, "statusText": "Found", "headers": { "location": "/step2" } }
            }
        }))
        .unwrap();
    // Late hop-0 extraInfo (must be skipped!)
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-redir", "headers": { "cookie": "hop0=stale" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-redir", "statusCode": 302, "headers": { "set-cookie": "hop0=302" } }
        }))
        .unwrap();
    // Now hop-1 responseReceived + hop-1 extraInfo
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-redir",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/step2", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-redir", "headers": { "cookie": "hop1=fresh" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-redir", "statusCode": 200, "headers": { "set-cookie": "hop1=200" } }
        }))
        .unwrap();

    let mut hop1_detail: Option<NetworkDetail> = None;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while hop1_detail.is_none() && tokio::time::Instant::now() < deadline2 {
        if let Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
            request_id: Some(rid),
            detail,
            ..
        }))) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            if rid == "req-redir#r1" {
                hop1_detail = Some(detail);
            }
        }
    }
    let hop1 = hop1_detail.expect("hop-1 HttpRequest emitted");
    assert_eq!(hop1.request_headers.get("cookie").map(String::as_str), Some("hop1=fresh"));
    assert_eq!(hop1.response_headers.get("set-cookie").map(String::as_str), Some("hop1=200"));
}

#[tokio::test]
async fn extra_info_redirect_chains_304_false_extra_and_loading_finished_race() {
    let (conn, _cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let download_notify = Arc::new(Notify::new());
    let shutting_down = Arc::new(AtomicBool::new(false));

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-f".into(), "main-s".into());
    let mut rx = st.events_tx.subscribe();
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-s".to_string(), Arc::clone(&telemetry));

    let session_rx = conn.subscribe_session("main-s");
    spawn_cdp_session_event_router(
        "main-s".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers,
        download_notify,
        shutting_down,
    );

    // B1a: In-order 2-hop redirect `302 -> 302 -> 200` preserves hop 1 & hop 2 set-cookie without 150ms stall.
    let multi_start = tokio::time::Instant::now();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-multi",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/h0", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-multi", "headers": { "cookie": "h0=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-multi", "statusCode": 302, "headers": { "set-cookie": "h0=302" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-multi",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/h1", "method": "GET", "headers": {} },
                "redirectHasExtraInfo": true,
                "redirectResponse": { "url": "http://127.0.0.1:39978/h0", "status": 302, "statusText": "Found", "headers": { "location": "/h1" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-multi", "headers": { "cookie": "h1=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-multi", "statusCode": 302, "headers": { "set-cookie": "h1=302" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-multi",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/h2", "method": "GET", "headers": {} },
                "redirectHasExtraInfo": true,
                "redirectResponse": { "url": "http://127.0.0.1:39978/h1", "status": 302, "statusText": "Found", "headers": { "location": "/h2" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-multi", "headers": { "cookie": "h2=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-multi", "statusCode": 200, "headers": { "set-cookie": "h2=200" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-multi",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/h2", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();

    // B1b: Redirect ending in `304 Not Modified` keeps its `responseReceivedExtraInfo` without stalling.
    let r304_start = tokio::time::Instant::now();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-304",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/old", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-304", "headers": { "cookie": "c=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-304", "statusCode": 302, "headers": { "location": "/etag" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-304",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/etag", "method": "GET", "headers": {} },
                "redirectHasExtraInfo": true,
                "redirectResponse": { "url": "http://127.0.0.1:39978/old", "status": 302, "statusText": "Found", "headers": { "location": "/etag" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-304", "headers": { "cookie": "c=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-304", "statusCode": 304, "headers": { "etag": "\"v1\"", "set-cookie": "r304=ok" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-304",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/etag", "status": 304, "statusText": "Not Modified", "headers": {} }
            }
        }))
        .unwrap();

    // B2: Redirect with `redirectHasExtraInfo: false` (route.fulfill 302 / cached 301 / HSTS 307 / SW)
    // must NOT drop destination `cookie` / `set-cookie` or stall 150ms.
    let no_extra_start = tokio::time::Instant::now();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-fulfill-302",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/start", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-fulfill-302",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/dest", "method": "GET", "headers": {} },
                "redirectHasExtraInfo": false,
                "redirectResponse": { "url": "http://127.0.0.1:39978/start", "status": 302, "statusText": "Found", "headers": { "location": "/dest" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-fulfill-302", "headers": { "cookie": "dest=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-fulfill-302", "statusCode": 200, "headers": { "set-cookie": "dest=200" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-fulfill-302",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/dest", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();

    // S2: Fast-localhost redirect where hop 1's `responseReceived` AND `loadingFinished` arrive
    // BEFORE hop 0's late `*ExtraInfo` must still drop hop 0's stale cookie and keep hop 1's fresh cookie.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-s2",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/s2-a", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-s2",
                "type": "Document",
                "request": { "url": "http://127.0.0.1:39978/s2-b", "method": "GET", "headers": {} },
                "redirectHasExtraInfo": true,
                "redirectResponse": { "url": "http://127.0.0.1:39978/s2-a", "status": 302, "statusText": "Found", "headers": { "location": "/s2-b" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-s2",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/s2-b", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFinished",
            "params": { "requestId": "req-s2" }
        }))
        .unwrap();
    // Late hop-0 extraInfo arriving AFTER hop 1's loadingFinished (must be skipped!)
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-s2", "headers": { "cookie": "hop0=stale" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-s2", "statusCode": 302, "headers": { "set-cookie": "hop0=302" } }
        }))
        .unwrap();
    // Hop-1's own extraInfo arrives right after.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-s2", "headers": { "cookie": "hop1=fresh" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-s2", "statusCode": 200, "headers": { "set-cookie": "hop1=200" } }
        }))
        .unwrap();

    let mut seen: HashMap<String, (NetworkDetail, Duration)> = HashMap::new();
    let mut s2_header_updates: Vec<BTreeMap<String, String>> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (!seen.contains_key("req-multi#r1")
        || !seen.contains_key("req-multi#r2")
        || !seen.contains_key("req-304#r1")
        || !seen.contains_key("req-fulfill-302#r1")
        || !seen.contains_key("req-s2#r1"))
        && tokio::time::Instant::now() < deadline
    {
        match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
                request_id: Some(rid),
                detail,
                ..
            }))) => {
                let elapsed = match rid.as_str() {
                    "req-multi#r2" => multi_start.elapsed(),
                    "req-304#r1" => r304_start.elapsed(),
                    "req-fulfill-302#r1" => no_extra_start.elapsed(),
                    _ => Duration::ZERO,
                };
                seen.insert(rid, (detail, elapsed));
            }
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestHeadersUpdated {
                request_id,
                request_headers,
            }))) if request_id == "req-s2#r1" => {
                s2_header_updates.push(request_headers);
            }
            _ => {}
        }
    }

    // B1a assertions
    let (h1, _) = seen.get("req-multi#r1").expect("hop 1 emitted");
    assert_eq!(h1.response_headers.get("set-cookie").map(String::as_str), Some("h1=302"));
    let (h2, h2_elapsed) = seen.get("req-multi#r2").expect("hop 2 emitted");
    assert_eq!(h2.request_headers.get("cookie").map(String::as_str), Some("h2=1"));
    assert_eq!(h2.response_headers.get("set-cookie").map(String::as_str), Some("h2=200"));
    assert!(*h2_elapsed < Duration::from_millis(80), "2-hop redirect stalled: {h2_elapsed:?}");

    // B1b assertions
    let (r304, r304_elapsed) = seen.get("req-304#r1").expect("304 hop emitted");
    assert_eq!(r304.response_headers.get("etag").map(String::as_str), Some("\"v1\""));
    assert_eq!(r304.response_headers.get("set-cookie").map(String::as_str), Some("r304=ok"));
    assert!(*r304_elapsed < Duration::from_millis(80), "302->304 stalled: {r304_elapsed:?}");

    // B2 assertions
    let (dest, dest_elapsed) = seen.get("req-fulfill-302#r1").expect("redirectHasExtraInfo=false dest emitted");
    assert_eq!(dest.request_headers.get("cookie").map(String::as_str), Some("dest=1"));
    assert_eq!(dest.response_headers.get("set-cookie").map(String::as_str), Some("dest=200"));
    assert!(*dest_elapsed < Duration::from_millis(80), "redirectHasExtraInfo=false stalled: {dest_elapsed:?}");

    // S2 assertions
    let (s2, _) = seen.get("req-s2#r1").expect("S2 hop 1 emitted");
    assert_eq!(s2.request_headers.get("cookie").map(String::as_str), Some("hop1=fresh"));
    assert_eq!(s2.response_headers.get("set-cookie").map(String::as_str), Some("hop1=200"));
    assert!(
        !s2_header_updates
            .iter()
            .any(|h| h.get("cookie").map(String::as_str) == Some("hop0=stale")),
        "S2 leaked hop-0 stale cookie via RequestHeadersUpdated: {s2_header_updates:?}"
    );
}

#[tokio::test]
async fn extra_info_4xx_late_and_canceled_request_headers_complete() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let download_notify = Arc::new(Notify::new());
    let shutting_down = Arc::new(AtomicBool::new(false));

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-f".into(), "main-s".into());
    let mut rx = st.events_tx.subscribe();
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-s".to_string(), Arc::clone(&telemetry));

    let session_rx = conn.subscribe_session("main-s");
    spawn_cdp_session_event_router(
        "main-s".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers,
        download_notify,
        shutting_down,
    );

    // Respond to `Network.getResponseBody` for the 401 request so `HttpFailure` completes immediately.
    let msg_tx_reply = msg_tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if cmd["method"].as_str() == Some("Network.getResponseBody") {
                let id = cmd["id"].as_u64().unwrap_or(0);
                let _ = msg_tx_reply.send(json!({
                    "id": id,
                    "result": { "body": "unauthorized", "base64Encoded": false }
                }));
            }
        }
    });

    // Minor 4a: 401 where `loadingFinished` arrives BEFORE late `*ExtraInfo`.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-401",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/auth", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-401",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/auth", "status": 401, "statusText": "Unauthorized", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFinished",
            "params": { "requestId": "req-401" }
        }))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-401", "headers": { "cookie": "auth=1" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-401", "statusCode": 401, "headers": { "set-cookie": "err=401" } }
        }))
        .unwrap();

    // S1 (Rust side): `loadingFailed` with `canceled: true` before `*ExtraInfo` marks headers complete
    // via `RequestHeadersUpdated` without emitting a noisy `RequestFailed`.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-canceled",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/aborted", "method": "GET", "headers": { "x-init": "1" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFailed",
            "params": {
                "requestId": "req-canceled",
                "errorText": "net::ERR_ABORTED",
                "canceled": true
            }
        }))
        .unwrap();

    // Minor 3: `loadingFailed` while a 4xx `PendingExtraInfoResponse` is waiting flushes `HttpFailure`, not `HttpRequest`.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-500-fail",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/err500", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-500-fail",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/err500", "status": 500, "statusText": "Err", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFinished",
            "params": { "requestId": "req-500-fail" }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFailed",
            "params": {
                "requestId": "req-500-fail",
                "errorText": "net::ERR_ABORTED",
                "canceled": true
            }
        }))
        .unwrap();

    let mut got_401: Option<(u16, NetworkDetail)> = None;
    let mut got_500_failure = false;
    let mut got_500_as_http_request = false;
    let mut got_canceled_headers_complete = false;
    let mut got_canceled_request_failed = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (got_401.is_none() || !got_canceled_headers_complete || !got_500_failure)
        && tokio::time::Instant::now() < deadline
    {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpFailure {
                request_id: Some(rid),
                status,
                detail,
                ..
            }))) => {
                if rid == "req-401" {
                    got_401 = Some((status, detail));
                } else if rid == "req-500-fail" {
                    got_500_failure = true;
                }
            }
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
                request_id: Some(rid),
                ..
            }))) if rid == "req-500-fail" => {
                got_500_as_http_request = true;
            }
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestHeadersUpdated {
                request_id,
                ..
            }))) if request_id == "req-canceled" => {
                got_canceled_headers_complete = true;
            }
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestFailed {
                request_id: Some(rid),
                ..
            }))) if rid == "req-canceled" => {
                got_canceled_request_failed = true;
            }
            _ => {}
        }
    }

    let (status_401, detail_401) = got_401.expect("401 HttpFailure emitted");
    assert_eq!(status_401, 401);
    assert_eq!(detail_401.request_headers.get("cookie").map(String::as_str), Some("auth=1"));
    assert_eq!(detail_401.response_headers.get("set-cookie").map(String::as_str), Some("err=401"));
    assert!(got_canceled_headers_complete, "canceled loadingFailed must emit RequestHeadersUpdated");
    assert!(!got_canceled_request_failed, "canceled loadingFailed must not emit noisy RequestFailed");
    assert!(got_500_failure, "500 pending_extra_info flushed on loadingFailed must emit HttpFailure");
    assert!(!got_500_as_http_request, "500 pending_extra_info must not flush as HttpRequest");
}

#[tokio::test]
async fn extra_info_timeout_restores_redirect_skip_counters_and_304_revalidation_matches_200() {
    let (conn, _cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let download_retry = Arc::new(Notify::new());
    let shutting_down = Arc::new(AtomicBool::new(false));

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-f".into(), "main-s".into());
    let mut rx = st.events_tx.subscribe();
    let state = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-s".to_string(), Arc::clone(&state));

    let ev_rx = conn.subscribe_session("main-s");
    spawn_cdp_session_event_router(
        "main-s".into(),
        ev_rx,
        Arc::clone(&conn),
        Arc::clone(&state),
        dispatchers,
        download_retry,
        Arc::clone(&shutting_down),
    );
    tokio::task::yield_now().await;

    // Case 1 (Part 2 Serious #1): Slow-body redirect where pending_extra_info expires at 150ms
    // while in_flight is still open. Late Hop-0 requestWillBeSentExtraInfo must still be skipped
    // and NEVER leak Hop-0 cookies into Hop-1 via RequestHeadersUpdated.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-timeout-skip",
                "type": "Document",
                "request": { "url": "http://origin-a.test/auth", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-timeout-skip",
                "type": "Document",
                "redirectHasExtraInfo": true,
                "redirectResponse": { "url": "http://origin-a.test/auth", "status": 302, "statusText": "Found", "headers": { "location": "http://origin-b.test/stream" } },
                "request": { "url": "http://origin-b.test/stream", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-timeout-skip",
                "hasExtraInfo": true,
                "response": { "url": "http://origin-b.test/stream", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();

    // Wait past the 400ms pending_extra_info deadline (no loadingFinished sent, so in_flight stays open).
    tokio::time::sleep(Duration::from_millis(450)).await;

    // Now Hop-0's very late requestWillBeSentExtraInfo arrives carrying origin-a's secret cookie.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": {
                "requestId": "req-timeout-skip",
                "headers": { "cookie": "origin_a_secret=leak" }
            }
        }))
        .unwrap();

    // Case 2 (Part 1 Minor #3): Conditional 304 cache revalidation — Chromium emits
    // responseReceived(status: 200, hasExtraInfo: true) followed by responseReceivedExtraInfo(statusCode: 304).
    let t_304_start = tokio::time::Instant::now();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-reval-304",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/cached", "method": "GET", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-reval-304",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/cached", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": {
                "requestId": "req-reval-304",
                "headers": { "cookie": "reval=1" }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": {
                "requestId": "req-reval-304",
                "statusCode": 304,
                "headers": { "etag": "\"v2\"", "set-cookie": "refreshed=1" }
            }
        }))
        .unwrap();

    let mut leaked_hop0_cookie = false;
    let mut got_reval: Option<(Duration, NetworkDetail)> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(80), rx.recv()).await {
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestHeadersUpdated {
                request_id,
                request_headers,
            }))) if request_id == "req-timeout-skip#r1"
                && request_headers.get("cookie").map(String::as_str)
                    == Some("origin_a_secret=leak") =>
            {
                leaked_hop0_cookie = true;
            }
            Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
                request_id: Some(rid),
                detail,
                ..
            }))) if rid == "req-reval-304" => {
                got_reval = Some((t_304_start.elapsed(), detail));
                break;
            }
            Err(_) if got_reval.is_some() => break,
            _ => {}
        }
    }

    assert!(
        !leaked_hop0_cookie,
        "expired pending_extra_info must restore pending_skipped_request_extra onto in_flight"
    );
    let (elapsed_304, detail_304) = got_reval.expect("304 cache revalidation HttpRequest emitted");
    assert!(
        elapsed_304 < Duration::from_millis(120),
        "304 cache revalidation must emit immediately without 150ms stall (took {elapsed_304:?})"
    );
    assert_eq!(detail_304.request_headers.get("cookie").map(String::as_str), Some("reval=1"));
    assert_eq!(detail_304.response_headers.get("set-cookie").map(String::as_str), Some("refreshed=1"));
    assert_eq!(detail_304.response_headers.get("etag").map(String::as_str), Some("\"v2\""));
}

#[tokio::test]
async fn fetch_auth_required_strictly_isolates_proxy_and_server_credentials() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let auth_replies: Arc<std::sync::Mutex<Vec<(String, Value)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let replies_clone = Arc::clone(&auth_replies);
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            if cmd["method"].as_str() == Some("Fetch.continueWithAuth") {
                let rid = cmd["params"]["requestId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let resp = cmd["params"]["authChallengeResponse"].clone();
                replies_clone.lock().unwrap().push((rid, resp));
            }
            let _ = msg_tx_resp.send(json!({ "id": id, "sessionId": sid, "result": {} }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-t".into(), "main-s".into());
    st.proxy_credentials = Some(Arc::new(("proxy-u".to_string(), "proxy-p".to_string())));
    st.http_credentials = Some(HttpCredentialsSpec {
        username: "origin-u".to_string(),
        password: "origin-p".to_string(),
        origin: Some("http://origin.test:9000".to_string()),
        send: None,
    });
    let st_arc = Arc::new(Mutex::new(st));
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    dispatchers
        .write()
        .await
        .insert("main-s".to_string(), Arc::clone(&st_arc));
    let session_rx = conn.subscribe_session("main-s");
    spawn_cdp_session_event_router(
        "main-s".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&st_arc),
        dispatchers,
        Arc::new(Notify::new()),
        Arc::new(AtomicBool::new(false)),
    );

    // 1. Same requestId gets BOTH a "Proxy" 407 challenge AND a "Server" 401 Digest challenge
    //    (Digest uses native ProvideCredentials; Basic unauthorized uses zero-HttpAuthCache 307 replay).
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Fetch.authRequired",
            "params": {
                "requestId": "req-both",
                "authChallenge": {
                    "source": "Proxy",
                    "origin": "http://127.0.0.1:8888",
                    "scheme": "basic",
                    "realm": "proxy"
                }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Fetch.authRequired",
            "params": {
                "requestId": "req-both",
                "authChallenge": {
                    "source": "Server",
                    "origin": "http://origin.test:9000",
                    "scheme": "digest",
                    "realm": "origin"
                }
            }
        }))
        .unwrap();
    // 2. Mismatched origin "Server" challenge MUST NOT receive proxy OR origin credentials.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Fetch.authRequired",
            "params": {
                "requestId": "req-other-origin",
                "authChallenge": {
                    "source": "Server",
                    "origin": "http://other.test:9000",
                    "scheme": "basic",
                    "realm": "other"
                }
            }
        }))
        .unwrap();
    // 3. Missing/unknown source MUST fail closed with CancelAuth.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Fetch.authRequired",
            "params": {
                "requestId": "req-unknown-source",
                "authChallenge": {
                    "origin": "http://origin.test:9000",
                    "scheme": "basic"
                }
            }
        }))
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if auth_replies.lock().unwrap().len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let replies = auth_replies.lock().unwrap().clone();
    assert_eq!(replies.len(), 4, "expected 4 Fetch.continueWithAuth replies: {replies:?}");
    let both: Vec<&Value> = replies
        .iter()
        .filter(|(rid, _)| rid == "req-both")
        .map(|(_, v)| v)
        .collect();
    assert!(both.iter().any(|v| v["response"] == "ProvideCredentials"
        && v["username"] == "proxy-u"
        && v["password"] == "proxy-p"));
    assert!(both.iter().any(|v| v["response"] == "ProvideCredentials"
        && v["username"] == "origin-u"
        && v["password"] == "origin-p"));

    let other = replies
        .iter()
        .find(|(rid, _)| rid == "req-other-origin")
        .map(|(_, v)| v)
        .unwrap();
    assert_eq!(other["response"], "CancelAuth");

    let unknown = replies
        .iter()
        .find(|(rid, _)| rid == "req-unknown-source")
        .map(|(_, v)| v)
        .unwrap();
    assert_eq!(unknown["response"], "CancelAuth");

    // 4. With http_credentials = None and proxy_credentials still set:
    //    "Server" MUST get CancelAuth (NEVER proxy creds!), while "Proxy" still gets proxy creds!
    st_arc.lock().await.http_credentials = None;
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Fetch.authRequired",
            "params": {
                "requestId": "req-server-only-after-clear",
                "authChallenge": {
                    "source": "Server",
                    "origin": "http://origin.test:9000",
                    "scheme": "basic"
                }
            }
        }))
        .unwrap();
    // 5. With proxy_credentials = None and http_credentials set:
    //    "Proxy" MUST get CancelAuth (NEVER http_credentials!).
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline2 {
        if auth_replies.lock().unwrap().len() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let after_clear = auth_replies
        .lock()
        .unwrap()
        .iter()
        .find(|(rid, _)| rid == "req-server-only-after-clear")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert_eq!(after_clear["response"], "CancelAuth");

    {
        let mut g = st_arc.lock().await;
        g.proxy_credentials = None;
        g.http_credentials = Some(HttpCredentialsSpec {
            username: "origin-u".to_string(),
            password: "origin-p".to_string(),
            origin: None,
            send: None,
        });
    }
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Fetch.authRequired",
            "params": {
                "requestId": "req-proxy-without-proxy-creds",
                "authChallenge": {
                    "source": "Proxy",
                    "origin": "http://127.0.0.1:8888",
                    "scheme": "basic"
                }
            }
        }))
        .unwrap();
    let deadline3 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline3 {
        if auth_replies.lock().unwrap().len() >= 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let proxy_cancel = auth_replies
        .lock()
        .unwrap()
        .iter()
        .find(|(rid, _)| rid == "req-proxy-without-proxy-creds")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert_eq!(proxy_cancel["response"], "CancelAuth");
}

#[tokio::test]
async fn set_http_credentials_revokes_always_auth_headers_and_preserves_proxy_fetch() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_clone = Arc::clone(&wire_log);
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            wire_clone.lock().unwrap().push(cmd);
            let _ = msg_tx_resp.send(json!({ "id": id, "sessionId": sid, "result": {} }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("t1".into(), "s1".into());
    st.proxy_credentials = Some(Arc::new(("pu".into(), "pp".into())));
    let st_arc = Arc::new(Mutex::new(st));
    let events_tx = st_arc.lock().await.events_tx.clone();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    dispatchers
        .write()
        .await
        .insert("s1".to_string(), Arc::clone(&st_arc));

    let mut extra = BTreeMap::new();
    extra.insert("X-Keep".to_string(), "1".to_string());
    let mut ctx_sessions = HashSet::new();
    ctx_sessions.insert("s1".to_string());

    let ctx = ChromiumContext {
        conn: Arc::clone(&conn),
        browser_context_id: "bctx-auth".to_string(),
        target_id: "t1".to_string(),
        cdp_session_id: "s1".to_string(),
        telemetry: Arc::clone(&st_arc),
        events_tx,
        page_dispatchers: dispatchers,
        download_retry_notify: Arc::new(Notify::new()),
        shutting_down: Arc::new(AtomicBool::new(false)),
        viewport: Arc::new(Mutex::new(ViewportConfig::default())),
        owns_browser_context: true,
        is_default_context: false,
        is_external_attached: false,
        no_viewport: false,
        init_scripts: Arc::new(Mutex::new(Vec::new())),
        extra_headers: Arc::new(Mutex::new(extra)),
        known_targets: Arc::new(Mutex::new(HashSet::new())),
        context_sessions: Arc::new(Mutex::new(ctx_sessions)),
        origin_seeds: Arc::new(Mutex::new(HashMap::new())),
        target_create_lock: Arc::new(Mutex::new(())),
        headless: true,
        binary_path: Arc::from(Path::new("/usr/bin/chromium")),
        permissions: Arc::new(Mutex::new(BTreeMap::new())),
        ignore_https_errors: false,
        offline: Arc::new(AtomicBool::new(false)),
        geolocation: Arc::new(Mutex::new(None)),
        is_mobile: false,
        has_touch: false,
        user_agent: None,
        http_credentials: Arc::new(Mutex::new(Some(HttpCredentialsSpec {
            username: "u".into(),
            password: "p".into(),
            origin: None,
            send: Some("always".into()),
        }))),
        proxy_credentials: Some(Arc::new(("pu".into(), "pp".into()))),
        proxy_spec: None,
        javascript_enabled: true,
        bypass_csp: false,
        block_service_workers: false,
        emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
    };

    // Clearing http_credentials while proxy_credentials is present MUST:
    // 1) Strip Authorization from Network.setExtraHTTPHeaders (keeping X-Keep).
    // 2) Keep Fetch.enable { handleAuthRequests: true } active (NOT Fetch.disable).
    ctx.set_http_credentials(None).await.unwrap();
    {
        let log = wire_log.lock().unwrap();
        let hdr_call = log
            .iter()
            .find(|c| c["method"] == "Network.setExtraHTTPHeaders")
            .expect("Network.setExtraHTTPHeaders sent");
        assert_eq!(hdr_call["params"]["headers"]["X-Keep"], "1");
        assert!(hdr_call["params"]["headers"].get("Authorization").is_none());
        let fetch_en = log
            .iter()
            .find(|c| c["method"] == "Fetch.enable")
            .expect("Fetch.enable kept for proxy auth");
        assert_eq!(fetch_en["params"]["handleAuthRequests"], true);
        assert!(
            !log.iter().any(|c| c["method"] == "Fetch.disable"),
            "must NOT disable Fetch while proxy auth is configured"
        );
    }

    // Without proxy_credentials and without user routes, clearing http_credentials calls Fetch.disable.
    st_arc.lock().await.proxy_credentials = None;
    wire_log.lock().unwrap().clear();
    ctx.set_http_credentials(None).await.unwrap();
    {
        let log = wire_log.lock().unwrap();
        assert!(
            log.iter().any(|c| c["method"] == "Fetch.disable"),
            "Fetch.disable must be sent when neither proxy auth, httpCredentials, nor user routes remain"
        );
    }
}

#[test]
fn compute_fetch_enable_params_captures_request_stage_for_default_auth_with_user_routes_and_matches_patterns() {
    let creds = HttpCredentialsSpec {
        username: "u".into(),
        password: "p".into(),
        origin: Some("http://127.0.0.1:8080".into()),
        send: None,
    };
    let params = compute_fetch_enable_params(&["*://*/other*".to_string()], Some(&creds), false)
        .expect("fetch params");
    let patterns = params["patterns"].as_array().expect("patterns array");
    assert!(
        patterns.iter().any(|p| {
            p["urlPattern"] == "http://127.0.0.1:8080*" && p["requestStage"] == "Request"
        }),
        "must capture Request stage for auth origin alongside scoped user routes: {params}"
    );
    assert!(
        patterns.iter().any(|p| {
            p["urlPattern"] == "http://127.0.0.1:8080*" && p["requestStage"] == "Response"
        }),
        "must capture Response stage for auth origin: {params}"
    );

    assert!(cdp_url_pattern_matches("*://*/other*", "http://127.0.0.1:8080/other/x"));
    assert!(!cdp_url_pattern_matches("*://*/other*", "http://127.0.0.1:8080/protected"));
    assert!(cdp_url_pattern_matches("http://127.0.0.1:8080/a?c", "http://127.0.0.1:8080/abc"));
    assert!(cdp_url_pattern_matches(r"http://example.com/\*", "http://example.com/*"));
    assert!(!cdp_url_pattern_matches(r"http://example.com/\*", "http://example.com/abc"));
    assert_eq!(
        format_cdp_proxy_bypass_list(".internal.test; [::1], skip.example"),
        "*.internal.test,[::1],skip.example"
    );
}

fn mock_cdp_connection_recording() -> (Arc<CdpConnection>, Arc<std::sync::Mutex<Vec<Value>>>) {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_clone = Arc::clone(&wire_log);
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            wire_clone.lock().unwrap().push(cmd);
            let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": {} }));
        }
    });
    (conn, wire_log)
}

#[tokio::test]
async fn page_set_extra_headers_is_isolated_from_sibling_tabs_and_preserves_on_context_update() {
    let (conn, wire_log) = mock_cdp_connection_recording();

    let mut st1 = PageTelemetryState::new();
    st1.init_main_frame("t1".into(), "s1".into());
    st1.oopif_sessions.insert("oopif-1".into(), "f-oopif-1".into());
    let st1_arc = Arc::new(Mutex::new(st1));

    let mut st2 = PageTelemetryState::new();
    st2.init_main_frame("t2".into(), "s2".into());
    let st2_arc = Arc::new(Mutex::new(st2));

    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    {
        let mut w = dispatchers.write().await;
        w.insert("s1".to_string(), Arc::clone(&st1_arc));
        w.insert("s2".to_string(), Arc::clone(&st2_arc));
    }

    let mut initial_ctx_hdrs = BTreeMap::new();
    initial_ctx_hdrs.insert("X-Ctx".to_string(), "base".to_string());
    initial_ctx_hdrs.insert("X-Shared".to_string(), "from-ctx".to_string());
    let ctx_hdrs_arc = Arc::new(Mutex::new(initial_ctx_hdrs));

    let mut ctx_sessions = HashSet::new();
    ctx_sessions.insert("s1".to_string());
    ctx_sessions.insert("s2".to_string());

    let ctx = ChromiumContext {
        conn: Arc::clone(&conn),
        browser_context_id: "bctx-hdr".to_string(),
        target_id: "t1".to_string(),
        cdp_session_id: "s1".to_string(),
        telemetry: Arc::clone(&st1_arc),
        events_tx: st1_arc.lock().await.events_tx.clone(),
        page_dispatchers: dispatchers,
        download_retry_notify: Arc::new(Notify::new()),
        shutting_down: Arc::new(AtomicBool::new(false)),
        viewport: Arc::new(Mutex::new(ViewportConfig::default())),
        owns_browser_context: true,
        is_default_context: false,
        is_external_attached: false,
        no_viewport: false,
        init_scripts: Arc::new(Mutex::new(Vec::new())),
        extra_headers: Arc::clone(&ctx_hdrs_arc),
        known_targets: Arc::new(Mutex::new(HashSet::new())),
        context_sessions: Arc::new(Mutex::new(ctx_sessions)),
        origin_seeds: Arc::new(Mutex::new(HashMap::new())),
        target_create_lock: Arc::new(Mutex::new(())),
        headless: true,
        binary_path: Arc::from(Path::new("/usr/bin/chromium")),
        permissions: Arc::new(Mutex::new(BTreeMap::new())),
        ignore_https_errors: false,
        offline: Arc::new(AtomicBool::new(false)),
        geolocation: Arc::new(Mutex::new(None)),
        is_mobile: false,
        has_touch: false,
        user_agent: None,
        http_credentials: Arc::new(Mutex::new(None)),
        proxy_credentials: None,
        proxy_spec: None,
        javascript_enabled: true,
        bypass_csp: false,
        block_service_workers: false,
        emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
    };

    let page1 = ctx.primary_page().await.unwrap();
    let mut p1_hdrs = BTreeMap::new();
    p1_hdrs.insert("X-Page".to_string(), "only-p1".to_string());
    p1_hdrs.insert("x-shared".to_string(), "from-p1".to_string());
    page1.set_extra_headers(p1_hdrs).await.unwrap();

    // 1. Page 1 + its OOPIF received merged headers; sibling s2 was NOT touched; context map untouched.
    {
        let log = wire_log.lock().unwrap();
        let hdr_calls: Vec<_> = log
            .iter()
            .filter(|c| c["method"] == "Network.setExtraHTTPHeaders")
            .collect();
        assert_eq!(hdr_calls.len(), 2, "expected s1 + oopif-1 only: {hdr_calls:?}");
        for call in &hdr_calls {
            let sid = call["sessionId"].as_str().unwrap();
            assert!(sid == "s1" || sid == "oopif-1", "unexpected session {sid}");
            assert_eq!(call["params"]["headers"]["X-Ctx"], "base");
            assert_eq!(call["params"]["headers"]["X-Page"], "only-p1");
            assert_eq!(call["params"]["headers"]["x-shared"], "from-p1");
            assert!(
                call["params"]["headers"].get("X-Shared").is_none(),
                "case-insensitive override must replace X-Shared"
            );
        }
        assert!(
            !hdr_calls.iter().any(|c| c["sessionId"] == "s2"),
            "sibling page s2 must NOT receive page1 headers"
        );
    }
    assert_eq!(
        ctx_hdrs_arc.lock().await.get("X-Shared").map(String::as_str),
        Some("from-ctx")
    );

    // 2. Updating context headers re-merges page1's headers on s1+oopif-1 while keeping s2 clean.
    wire_log.lock().unwrap().clear();
    let mut updated_ctx = BTreeMap::new();
    updated_ctx.insert("X-Ctx".to_string(), "v2".to_string());
    ctx.set_extra_headers(updated_ctx).await.unwrap();
    {
        let log = wire_log.lock().unwrap();
        let s1_call = log
            .iter()
            .find(|c| c["method"] == "Network.setExtraHTTPHeaders" && c["sessionId"] == "s1")
            .expect("s1 updated");
        assert_eq!(s1_call["params"]["headers"]["X-Ctx"], "v2");
        assert_eq!(s1_call["params"]["headers"]["X-Page"], "only-p1");

        let s2_call = log
            .iter()
            .find(|c| c["method"] == "Network.setExtraHTTPHeaders" && c["sessionId"] == "s2")
            .expect("s2 updated");
        assert_eq!(s2_call["params"]["headers"]["X-Ctx"], "v2");
        assert!(s2_call["params"]["headers"].get("X-Page").is_none());
    }
}

#[tokio::test]
async fn basic_auth_replay_updates_route_continue_overrides_and_blocks_cross_origin_leak() {
    let (conn, wire_log) = mock_cdp_connection_recording();
    let mut st = PageTelemetryState::new();
    st.init_main_frame("t1".into(), "s1".into());
    st.http_credentials = Some(HttpCredentialsSpec {
        username: "u".into(),
        password: "SECRET".into(),
        origin: Some("http://trusted.test".into()),
        send: None,
    });
    st.has_user_routes = true;
    st.user_route_patterns = vec!["*://untrusted.test/*".to_string()];
    let st_arc = Arc::new(Mutex::new(st));
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    dispatchers.write().await.insert("s1".into(), Arc::clone(&st_arc));

    let page = make_test_page(&conn, "t1", "s1", Arc::clone(&st_arc));
    *page.http_credentials.lock().await = st_arc.lock().await.http_credentials.clone();

    let (tx, rx) = mpsc::unbounded_channel();
    spawn_cdp_session_event_router(
        "s1".into(),
        rx,
        Arc::clone(&conn),
        Arc::clone(&st_arc),
        dispatchers,
        Arc::new(Notify::new()),
        Arc::new(AtomicBool::new(false)),
    );

    // 1. Scoped non-user-matching URL pauses for auth capture and auto-continues without queuing to JS!
    tx.send(CdpEvent {
        method: "Fetch.requestPaused".into(),
        session_id: Some("s1".into()),
        params: json!({
            "requestId": "req-auto",
            "resourceType": "Fetch",
            "request": {
                "url": "http://trusted.test/api",
                "method": "POST",
                "headers": { "X-CSRF": "tok123" },
                "hasPostData": true,
                "postData": "{\"hello\":1}"
            }
        }),
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    {
        let g = st_arc.lock().await;
        assert!(g.intercept_queue.is_empty(), "non-user-route request must not wake JS");
        let meta = g.auth_request_meta.get("req-auto").expect("auth_request_meta captured");
        assert_eq!(meta.post_data.as_deref(), Some(b"{\"hello\":1}".as_slice()));
        assert_eq!(meta.headers.get("X-CSRF").map(String::as_str), Some("tok123"));
    }

    // 2. User-matching request rewritten via route.continue({ url, method, headers, postData }):
    //    auth_request_meta MUST reflect the rewritten URL/method/headers/body, never stale pre-route URL.
    tx.send(CdpEvent {
        method: "Fetch.requestPaused".into(),
        session_id: Some("s1".into()),
        params: json!({
            "requestId": "req-rewrite",
            "resourceType": "Fetch",
            "request": {
                "url": "http://untrusted.test/api",
                "method": "GET",
                "headers": { "X-Old": "1" }
            }
        }),
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let popped = page.poll_route_intercept(200).await.unwrap().expect("queued for JS route");
    assert_eq!(popped.intercept_id, "req-rewrite");

    let mut new_hdrs = BTreeMap::new();
    new_hdrs.insert("X-New".to_string(), "2".to_string());
    use base64::Engine as _;
    page.resolve_route_intercept(
        "req-rewrite",
        RouteResolution::Continue {
            url: Some("http://trusted.test/rewritten".to_string()),
            method: Some("POST".to_string()),
            headers: Some(new_hdrs),
            post_data_base64: Some(base64::engine::general_purpose::STANDARD.encode(b"raw-body")),
        },
    )
    .await
    .unwrap();

    // Now simulate 401 Basic from trusted.test
    tx.send(CdpEvent {
        method: "Fetch.authRequired".into(),
        session_id: Some("s1".into()),
        params: json!({
            "requestId": "req-rewrite",
            "request": {
                "url": "http://trusted.test/rewritten",
                "method": "POST"
            },
            "authChallenge": {
                "source": "Server",
                "origin": "http://trusted.test",
                "scheme": "Basic"
            }
        }),
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    {
        let g = st_arc.lock().await;
        let queued = g
            .pending_basic_auth_response_retry
            .get("req-rewrite")
            .expect("queued replay for rewritten trusted.test request");
        assert_eq!(queued.url, "http://trusted.test/rewritten");
        assert_eq!(queued.method, "POST");
        assert_eq!(queued.headers.get("X-New").map(String::as_str), Some("2"));
        assert!(!queued.headers.contains_key("X-Old"));
        assert_eq!(queued.post_data.as_deref(), Some(b"raw-body".as_slice()));
    }

    // 3. Cross-origin mismatch between authChallenge.origin and request.url MUST fail closed!
    tx.send(CdpEvent {
        method: "Fetch.authRequired".into(),
        session_id: Some("s1".into()),
        params: json!({
            "requestId": "req-mismatch",
            "request": {
                "url": "http://untrusted.test/leak",
                "method": "GET"
            },
            "authChallenge": {
                "source": "Server",
                "origin": "http://trusted.test",
                "scheme": "Basic"
            }
        }),
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    {
        let g = st_arc.lock().await;
        assert!(
            !g.pending_basic_auth_response_retry.contains_key("req-mismatch"),
            "mismatched request.url vs authChallenge.origin must NEVER queue replay"
        );
    }
    let _ = wire_log;
}

#[tokio::test]
async fn mouse_click_with_delay_deadline_releases_button_on_timeout() {
    let (conn, wire_log) = mock_cdp_connection_recording();
    let mut st = PageTelemetryState::new();
    st.init_main_frame("t1".into(), "s1".into());
    let page = make_test_page(&conn, "t1", "s1", Arc::new(Mutex::new(st)));

    let deadline = tokio::time::Instant::now() + Duration::from_millis(25);
    let err = page
        .mouse_click_with_delay_deadline(10.0, 20.0, MouseButton::Left, 1, 500, deadline)
        .await
        .expect_err("must time out during 500ms hold against 25ms deadline");
    assert_eq!(err.code(), ErrorCode::SettleTimeout);

    let log = wire_log.lock().unwrap();
    let types: Vec<&str> = log
        .iter()
        .filter(|c| c["method"] == "Input.dispatchMouseEvent")
        .filter_map(|c| c["params"]["type"].as_str())
        .collect();
    assert!(
        types.contains(&"mousePressed") && types.last() == Some(&"mouseReleased"),
        "mouseReleased MUST run even when deadline expires mid-hold: {types:?}"
    );
}

#[tokio::test]
async fn apply_emulation_falls_back_to_browser_version_ua_and_merges_custom_ua_with_locale() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_clone = Arc::clone(&wire_log);
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default().to_string();
            let expr = cmd["params"]["expression"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            wire_clone.lock().unwrap().push(cmd);

            if method == "Runtime.evaluate" && expr == "navigator.userAgent" {
                let _ = msg_tx_resp.send(json!({
                    "id": id,
                    "sessionId": sid,
                    "error": { "code": -32000, "message": "Cannot find context with specified id" }
                }));
            } else if method == "Browser.getVersion" {
                let _ = msg_tx_resp.send(json!({
                    "id": id,
                    "sessionId": sid,
                    "result": {
                        "product": "HeadlessChrome/146.0.7680.153",
                        "userAgent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/146.0.7680.153 Safari/537.36"
                    }
                }));
            } else {
                let _ = msg_tx_resp.send(json!({
                    "id": id,
                    "sessionId": sid,
                    "result": {}
                }));
            }
        }
    });

    // 1. Default UA: Runtime.evaluate("navigator.userAgent") fails on brand-new about:blank ->
    //    apply_emulation falls back to Browser.getVersion["userAgent"] and still sends
    //    Emulation.setUserAgentOverride with acceptLanguage: "fr-FR".
    let mut st = PageTelemetryState::new();
    st.init_main_frame("t1".into(), "s1".into());
    let page = make_test_page(&conn, "t1", "s1", Arc::new(Mutex::new(st)));
    page.apply_emulation(None, Some("fr-FR"), Some("Europe/Paris"))
        .await
        .expect("apply_emulation must succeed via Browser.getVersion fallback");

    {
        let log = wire_log.lock().unwrap();
        let ua_call = log
            .iter()
            .find(|c| c["method"] == "Emulation.setUserAgentOverride")
            .expect("Emulation.setUserAgentOverride sent");
        assert_eq!(ua_call["params"]["acceptLanguage"], "fr-FR");
        assert!(
            ua_call["params"]["userAgent"]
                .as_str()
                .unwrap_or_default()
                .contains("HeadlessChrome/146.0.7680.153"),
            "fallback UA missing: {ua_call}"
        );
    }
    {
        let emu = page.context_emulation.lock().await;
        assert_eq!(emu.locale.as_deref(), Some("fr-FR"));
        assert_eq!(emu.timezone_id.as_deref(), Some("Europe/Paris"));
        assert!(emu.ua_override.is_some());
    }

    // 2. Custom userAgent + locale must send BOTH userAgent and acceptLanguage in one call.
    wire_log.lock().unwrap().clear();
    let mut st2 = PageTelemetryState::new();
    st2.init_main_frame("t2".into(), "s2".into());
    let mut custom_page = make_test_page(&conn, "t2", "s2", Arc::new(Mutex::new(st2)));
    custom_page.user_agent = Some("CustomAgent/2.0".to_string());
    custom_page
        .apply_emulation(None, Some("fr-FR"), None)
        .await
        .expect("custom UA + locale apply_emulation");

    let log = wire_log.lock().unwrap();
    let ua_calls: Vec<&Value> = log
        .iter()
        .filter(|c| c["method"] == "Emulation.setUserAgentOverride")
        .collect();
    assert_eq!(ua_calls.len(), 1);
    assert_eq!(ua_calls[0]["params"]["userAgent"], "CustomAgent/2.0");
    assert_eq!(ua_calls[0]["params"]["acceptLanguage"], "fr-FR");
}

#[tokio::test]
async fn popup_close_detach_during_mouse_released_resolves_click_and_rejects_subsequent_calls() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default();
            if method == "Input.dispatchMouseEvent"
                && cmd["params"]["type"].as_str() == Some("mouseReleased")
            {
                // Simulate window.close(): Chrome detaches the popup target without replying
                // to the in-flight mouseReleased command.
                let _ = msg_tx_resp.send(json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "popup-sid" }
                }));
                continue;
            }
            let _ = msg_tx_resp.send(json!({ "id": id, "sessionId": sid, "result": {} }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("popup-t".into(), "popup-sid".into());
    let page = make_test_page(&conn, "popup-t", "popup-sid", Arc::new(Mutex::new(st)));

    let t0 = tokio::time::Instant::now();
    page.mouse_click_with_delay_deadline(
        10.0,
        20.0,
        MouseButton::Left,
        1,
        0,
        t0 + Duration::from_secs(8),
    )
    .await
    .expect("click that closes its own popup must resolve cleanly");
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "popup-close click stalled for {:?}",
        t0.elapsed()
    );
    assert!(
        conn.is_alive(),
        "underlying browser CDP connection must remain alive after popup target detaches"
    );

    // Subsequent calls on the detached popup session must fail immediately with Disconnected.
    let t1 = tokio::time::Instant::now();
    let err = conn
        .call_with_timeout(
            Some("popup-sid"),
            "Runtime.evaluate",
            Some(json!({ "expression": "window.location.href", "returnByValue": true })),
            Duration::from_secs(5),
        )
        .await
        .expect_err("detached session call must fail immediately");
    assert!(
        matches!(err, EngineError::Disconnected(_)),
        "expected Disconnected, got {err:?}"
    );
    assert!(
        t1.elapsed() < Duration::from_millis(50),
        "detached session call stalled for {:?}",
        t1.elapsed()
    );
}

#[tokio::test]
async fn late_request_extra_info_after_loading_finished_and_expiry_emits_headers_updated() {
    let (conn, _cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-f".into(), "main-s".into());
    let mut rx = st.events_tx.subscribe();
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-s".to_string(), Arc::clone(&telemetry));

    let session_rx = conn.subscribe_session("main-s");
    spawn_cdp_session_event_router(
        "main-s".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers,
        Arc::new(Notify::new()),
        Arc::new(AtomicBool::new(false)),
    );
    tokio::task::yield_now().await;

    // 1. Late extraInfo arriving at ~200ms (past the old 150ms cliff, within new 400ms window)
    //    after loadingFinished already removed in_flight: HttpRequest still includes cookie and
    //    request_headers_complete == Some(true).
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-200ms",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/warm", "method": "GET", "headers": { "x-init": "1" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-200ms",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/warm", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFinished",
            "params": { "requestId": "req-200ms" }
        }))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-200ms", "headers": { "cookie": "a=1; b=2" } }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceivedExtraInfo",
            "params": { "requestId": "req-200ms", "statusCode": 200, "headers": { "set-cookie": "s=1" } }
        }))
        .unwrap();

    let mut got_200ms: Option<NetworkDetail> = None;
    let dl1 = tokio::time::Instant::now() + Duration::from_secs(2);
    while got_200ms.is_none() && tokio::time::Instant::now() < dl1 {
        if let Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
            request_id: Some(rid),
            detail,
            ..
        }))) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            if rid == "req-200ms" {
                got_200ms = Some(detail);
            }
        }
    }
    let detail_200ms = got_200ms.expect("req-200ms HttpRequest emitted");
    assert_eq!(detail_200ms.request_headers.get("cookie").map(String::as_str), Some("a=1; b=2"));
    assert_eq!(detail_200ms.request_headers.get("x-init").map(String::as_str), Some("1"));
    assert_eq!(
        detail_200ms
            .extra
            .as_ref()
            .and_then(|e| e.request_headers_complete),
        Some(true)
    );

    // 2. Very late requestWillBeSentExtraInfo arriving AFTER the 400ms expiry + loadingFinished:
    //    HttpRequest marks request_headers_complete == Some(false), and the subsequent late
    //    extraInfo still emits RequestHeadersUpdated containing the cookie + initial headers.
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSent",
            "params": {
                "requestId": "req-post-expiry",
                "type": "Fetch",
                "request": { "url": "http://127.0.0.1:39978/slow-extra", "method": "GET", "headers": { "x-keep": "yes" } }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.responseReceived",
            "params": {
                "requestId": "req-post-expiry",
                "hasExtraInfo": true,
                "response": { "url": "http://127.0.0.1:39978/slow-extra", "status": 200, "statusText": "OK", "headers": {} }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.loadingFinished",
            "params": { "requestId": "req-post-expiry" }
        }))
        .unwrap();

    let mut expired_detail: Option<NetworkDetail> = None;
    let dl2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while expired_detail.is_none() && tokio::time::Instant::now() < dl2 {
        if let Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
            request_id: Some(rid),
            detail,
            ..
        }))) = tokio::time::timeout(Duration::from_millis(600), rx.recv()).await
        {
            if rid == "req-post-expiry" {
                expired_detail = Some(detail);
            }
        }
    }
    let expired_detail = expired_detail.expect("req-post-expiry HttpRequest emitted after expiry");
    assert_eq!(
        expired_detail
            .extra
            .as_ref()
            .and_then(|e| e.request_headers_complete),
        Some(false),
        "expired PendingExtraInfoResponse without requestWillBeSentExtraInfo must mark incomplete"
    );

    msg_tx
        .send(json!({
            "sessionId": "main-s",
            "method": "Network.requestWillBeSentExtraInfo",
            "params": { "requestId": "req-post-expiry", "headers": { "cookie": "late=1; b=2" } }
        }))
        .unwrap();

    let mut late_update: Option<BTreeMap<String, String>> = None;
    let dl3 = tokio::time::Instant::now() + Duration::from_secs(1);
    while late_update.is_none() && tokio::time::Instant::now() < dl3 {
        if let Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestHeadersUpdated {
            request_id,
            request_headers,
        }))) = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await
        {
            if request_id == "req-post-expiry" {
                late_update = Some(request_headers);
            }
        }
    }
    let late_hdrs = late_update.expect("late RequestHeadersUpdated emitted after expiry");
    assert_eq!(late_hdrs.get("cookie").map(String::as_str), Some("late=1; b=2"));
    assert_eq!(late_hdrs.get("x-keep").map(String::as_str), Some("yes"));
}

#[tokio::test]
async fn eval_in_frame_detached_subframe_never_falls_back_to_main_frame() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_clone = Arc::clone(&wire_log);
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default().to_string();
            wire_clone.lock().unwrap().push(cmd);

            if method == "Page.createIsolatedWorld" {
                let _ = msg_tx_resp.send(json!({
                    "id": id,
                    "sessionId": sid,
                    "error": { "code": -32000, "message": "No frame for given id found" }
                }));
            } else {
                let _ = msg_tx_resp.send(json!({
                    "id": id,
                    "sessionId": sid,
                    "result": { "result": { "type": "string", "value": "http://main-leak.test/" } }
                }));
            }
        }
    });

    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-frame".into(), "main-sid".into());
    st.frame_tree.insert(
        "sub-1".to_string(),
        TrackedFrame {
            frame_id: "sub-1".to_string(),
            parent_frame_id: Some("main-frame".to_string()),
            name: "child1".to_string(),
            url: "about:blank".to_string(),
            cdp_session_id: "main-sid".to_string(),
            execution_context_id: None,
            loader_id: None,
            attached_emitted: true,
            order: 1,
        },
    );
    st.frame_tree.insert(
        "sub-2".to_string(),
        TrackedFrame {
            frame_id: "sub-2".to_string(),
            parent_frame_id: Some("main-frame".to_string()),
            name: "child2".to_string(),
            url: "about:blank".to_string(),
            cdp_session_id: "main-sid".to_string(),
            execution_context_id: None,
            loader_id: None,
            attached_emitted: true,
            order: 2,
        },
    );
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-sid".to_string(), Arc::clone(&telemetry));

    let session_rx = conn.subscribe_session("main-sid");
    spawn_cdp_session_event_router(
        "main-sid".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers,
        Arc::new(Notify::new()),
        Arc::new(AtomicBool::new(false)),
    );

    let page = make_test_page(&conn, "main-frame", "main-sid", Arc::clone(&telemetry));

    // Case 1: Subframe detaches mid-wait.
    let detach_tx = msg_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        let _ = detach_tx.send(json!({
            "sessionId": "main-sid",
            "method": "Page.frameDetached",
            "params": { "frameId": "sub-1", "reason": "remove" }
        }));
    });
    let err1 = page
        .eval_in_frame("sub-1", "location.href", false, Some(2000))
        .await
        .expect_err("detached subframe eval must fail");
    assert_eq!(err1.code(), ErrorCode::InvalidRequest);

    // Case 2: Subframe stays in frame_tree without default context and createIsolatedWorld fails.
    let err2 = page
        .eval_in_frame("sub-2", "location.href", false, Some(100))
        .await
        .expect_err("failed createIsolatedWorld must fail instead of falling back to main frame");
    assert_eq!(err2.code(), ErrorCode::InvalidRequest);

    // Case 3: resolve_handle_frame_context refuses in-process subframe lacking contextId.
    let err3 = page
        .resolve_handle_frame_context(Some("sub-2"))
        .await
        .expect_err("handle context resolution must refuse subframe without contextId");
    assert_eq!(err3.code(), ErrorCode::InvalidRequest);

    // Zero Runtime.evaluate calls without contextId may ever have been sent on main-sid.
    let log = wire_log.lock().unwrap();
    let leaked = log.iter().any(|c| {
        c["method"] == "Runtime.evaluate"
            && c["sessionId"] == "main-sid"
            && c["params"].get("contextId").is_none()
    });
    assert!(
        !leaked,
        "subframe eval must NEVER send Runtime.evaluate without contextId on main-sid: {log:?}"
    );
}

#[tokio::test]
async fn early_execution_context_created_attaches_on_frame_register_and_rejects_stale_or_cross_session() {
    let (conn, _cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-frame".into(), "main-sid".into());
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-sid".to_string(), Arc::clone(&telemetry));

    let session_rx = conn.subscribe_session("main-sid");
    spawn_cdp_session_event_router(
        "main-sid".to_string(),
        session_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers,
        Arc::new(Notify::new()),
        Arc::new(AtomicBool::new(false)),
    );
    tokio::task::yield_now().await;

    // 1. Positive: Runtime.executionContextCreated arrives BEFORE Page.frameAttached on same session.
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Runtime.executionContextCreated",
            "params": {
                "context": {
                    "id": 42,
                    "auxData": { "isDefault": true, "frameId": "sub-early" }
                }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Page.frameAttached",
            "params": { "frameId": "sub-early", "parentFrameId": "main-frame" }
        }))
        .unwrap();

    // 2. Negative: context is destroyed before Page.frameAttached -> must NOT adopt stale ctx_id.
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Runtime.executionContextCreated",
            "params": {
                "context": {
                    "id": 43,
                    "auxData": { "isDefault": true, "frameId": "sub-destroyed" }
                }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Runtime.executionContextDestroyed",
            "params": { "executionContextId": 43 }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Page.frameAttached",
            "params": { "frameId": "sub-destroyed", "parentFrameId": "main-frame" }
        }))
        .unwrap();

    // 3. Negative: early context on main-sid followed by OOPIF session swap -> must NOT adopt
    //    parent-session ctx_id across sessions.
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Runtime.executionContextCreated",
            "params": {
                "context": {
                    "id": 44,
                    "auxData": { "isDefault": true, "frameId": "sub-oopif" }
                }
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": "oopif-sid",
                "targetInfo": { "type": "iframe", "targetId": "sub-oopif", "url": "https://cross.test/" },
                "waitingForDebugger": false
            }
        }))
        .unwrap();
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Page.frameAttached",
            "params": { "frameId": "sub-oopif", "parentFrameId": "main-frame" }
        }))
        .unwrap();
    // Sentinel event guarantees all prior main-sid events (including sub-oopif's frameAttached)
    // have been processed in FIFO order before we assert on frame_tree.
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Page.frameAttached",
            "params": { "frameId": "sub-sentinel", "parentFrameId": "main-frame" }
        }))
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        {
            let g = telemetry.lock().await;
            if g.frame_tree.contains_key("sub-sentinel") {
                assert_eq!(g.frame_tree["sub-early"].execution_context_id, Some(42));
                assert_eq!(g.frame_tree["sub-destroyed"].execution_context_id, None);
                assert_eq!(g.frame_tree["sub-oopif"].cdp_session_id, "oopif-sid");
                assert_eq!(g.frame_tree["sub-oopif"].execution_context_id, None);
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for frame_tree entries"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn apply_emulation_ignores_already_in_effect_locale_and_timezone_and_still_sets_accept_language() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let seen_ua_override = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = Arc::clone(&seen_ua_override);

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let method = cmd["method"].as_str().unwrap_or("");
            let reply = match method {
                "Emulation.setLocaleOverride" => {
                    let loc = cmd["params"]["locale"].as_str().unwrap_or("");
                    if loc == "invalid-locale!!!" {
                        json!({ "id": id, "error": { "code": -32602, "message": "Invalid locale" } })
                    } else {
                        json!({ "id": id, "error": { "code": -32000, "message": "Another locale override is already in effect" } })
                    }
                }
                "Emulation.setTimezoneOverride" => {
                    let tz = cmd["params"]["timezoneId"].as_str().unwrap_or("");
                    if tz == "Mars/Olympus" {
                        json!({ "id": id, "error": { "code": -32602, "message": "Invalid timezone ID: Mars/Olympus" } })
                    } else {
                        json!({ "id": id, "error": { "code": -32000, "message": "Timezone override is already in effect" } })
                    }
                }
                "Browser.getVersion" => json!({
                    "id": id,
                    "result": { "product": "Chrome/130.0.0.0", "userAgent": "Mozilla/5.0 Chrome/130.0.0.0" }
                }),
                "Runtime.evaluate" => json!({
                    "id": id,
                    "result": { "result": { "type": "string", "value": "Mozilla/5.0 Chrome/130.0.0.0" } }
                }),
                "Emulation.setUserAgentOverride" => {
                    seen_clone.lock().await.push(cmd["params"].clone());
                    json!({ "id": id, "result": {} })
                }
                _ => json!({ "id": id, "result": {} }),
            };
            let _ = msg_tx.send(reply);
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("t2".into(), "s2".into());
    let page = make_test_page(&conn, "t2", "s2", Arc::new(Mutex::new(st)));

    // Second tab sharing renderer process: both "already in effect" errors must be ignored AND
    // Emulation.setUserAgentOverride MUST still be sent with acceptLanguage: "fr-FR".
    page.apply_emulation(None, Some("fr-FR"), Some("Europe/Paris"))
        .await
        .expect("already-in-effect locale/timezone overrides must succeed");

    let ua_calls = seen_ua_override.lock().await;
    assert_eq!(ua_calls.len(), 1, "setUserAgentOverride must still run");
    assert_eq!(ua_calls[0]["acceptLanguage"], "fr-FR");
    drop(ua_calls);

    // Invalid locale and invalid timezone must STILL be rejected with InvalidRequest.
    let err_loc = page
        .apply_emulation(None, Some("invalid-locale!!!"), None)
        .await
        .expect_err("invalid locale must fail");
    assert!(matches!(
        err_loc,
        EngineError::Coded { code: ErrorCode::InvalidRequest, .. }
    ));

    let err_tz = page
        .apply_emulation(None, None, Some("Mars/Olympus"))
        .await
        .expect_err("invalid timezone must fail");
    assert!(matches!(
        err_tz,
        EngineError::Coded { code: ErrorCode::InvalidRequest, .. }
    ));
}

#[tokio::test]
async fn emulate_media_does_not_mutate_context_emulation_while_apply_emulation_records_color_scheme() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": {} }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("t1".into(), "s1".into());
    let page = make_test_page(&conn, "t1", "s1", Arc::new(Mutex::new(st)));

    // Per-page emulate_media must NOT leak into context_emulation (sibling tabs / popups).
    page.emulate_media(
        Some("print"),
        Some("dark"),
        Some("reduce"),
        Some("active"),
        Some("more"),
    )
    .await
    .expect("per-page emulate_media");

    assert!(
        page.context_emulation.lock().await.color_scheme.is_none(),
        "page.emulate_media must not mutate context_emulation.color_scheme"
    );
    {
        let tel = page.telemetry.lock().await;
        assert_eq!(tel.media_emulation.media.as_deref(), Some("print"));
        assert_eq!(tel.media_emulation.color_scheme.as_deref(), Some("dark"));
        assert_eq!(tel.media_emulation.reduced_motion.as_deref(), Some("reduce"));
        assert_eq!(tel.media_emulation.forced_colors.as_deref(), Some("active"));
        assert_eq!(tel.media_emulation.contrast.as_deref(), Some("more"));
    }

    // Context-wide apply_emulation records color_scheme, and a subsequent per-page
    // emulate_media must not overwrite it.
    page.apply_emulation(Some("dark"), None, None)
        .await
        .expect("context apply_emulation");
    assert_eq!(
        page.context_emulation.lock().await.color_scheme.as_deref(),
        Some("dark")
    );

    page.emulate_media(Some("screen"), Some("light"), None, None, None)
        .await
        .expect("per-page override after apply_emulation");
    assert_eq!(
        page.context_emulation.lock().await.color_scheme.as_deref(),
        Some("dark"),
        "per-page emulate_media must not overwrite context_emulation.color_scheme"
    );

    page.apply_emulation(Some("null"), None, None)
        .await
        .expect("clear context color_scheme");
    assert!(page.context_emulation.lock().await.color_scheme.is_none());
}

#[tokio::test]
async fn target_crash_during_mouse_released_is_not_swallowed_as_ok() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let msg_tx_resp = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            let method = cmd["method"].as_str().unwrap_or_default();
            if method == "Input.dispatchMouseEvent"
                && cmd["params"]["type"].as_str() == Some("mouseReleased")
            {
                // Simulate a renderer crash during click: Inspector.targetCrashed must never
                // be swallowed as Ok(()).
                let _ = msg_tx_resp.send(json!({
                    "sessionId": "crash-sid",
                    "method": "Inspector.targetCrashed",
                    "params": {}
                }));
                continue;
            }
            let _ = msg_tx_resp.send(json!({ "id": id, "sessionId": sid, "result": {} }));
        }
    });

    let mut st = PageTelemetryState::new();
    st.init_main_frame("crash-t".into(), "crash-sid".into());
    let page = make_test_page(&conn, "crash-t", "crash-sid", Arc::new(Mutex::new(st)));

    assert!(page.is_target_session_detached(&EngineError::Disconnected(
        crate::transport::CDP_TARGET_DETACHED_REASON.to_string()
    )));
    assert!(!page.is_target_session_detached(&EngineError::Disconnected(
        crate::transport::CDP_TARGET_CRASHED_REASON.to_string()
    )));

    let t0 = tokio::time::Instant::now();
    let err = page
        .mouse_click_with_delay_deadline(
            10.0,
            20.0,
            MouseButton::Left,
            1,
            0,
            t0 + Duration::from_secs(8),
        )
        .await
        .expect_err("target crash during mouseReleased must propagate as an error");
    assert!(
        matches!(
            err,
            EngineError::Disconnected(ref msg)
                if msg.contains(crate::transport::CDP_TARGET_CRASHED_REASON)
        ),
        "expected CDP target crashed Disconnected error, got {err:?}"
    );
}

#[tokio::test]
async fn recently_expired_extra_info_respects_ttl_and_clears_on_main_frame_navigation() {
    let mut st = PageTelemetryState::new();
    st.init_main_frame("MAIN".into(), "S1".into());
    let now = tokio::time::Instant::now();
    let make_pending = |hop_id: &str| PendingExtraInfoResponse {
        cdp_session_id: "S1".to_string(),
        method: "GET".to_string(),
        url: format!("http://x/{hop_id}"),
        status: 200,
        hop_id: hop_id.to_string(),
        detail: NetworkDetail::default(),
        needs_post_data: false,
        is_error: false,
        got_request_extra: false,
        got_response_extra: true,
        pending_skipped_request_extra: 0,
        pending_skipped_response_extra: 0,
        headers_overridden_by_route: false,
        deadline: now,
    };

    st.stash_pending_extra_info("req-1".to_string(), make_pending("hop-1"));
    let expired = st.take_expired_pending_extra_info(now + Duration::from_millis(1));
    assert_eq!(expired.len(), 1);
    assert!(st.recently_expired_extra_info.contains_key("req-1"));

    // Retained before the 5s TTL elapses.
    st.prune_expired_recently_expired_extra_info(now + Duration::from_secs(1));
    assert!(st.recently_expired_extra_info.contains_key("req-1"));

    // Pruned once past the 5s TTL.
    st.prune_expired_recently_expired_extra_info(
        now + RECENTLY_EXPIRED_EXTRA_INFO_TTL + Duration::from_secs(1),
    );
    assert!(st.recently_expired_extra_info.is_empty());
    assert!(st.recently_expired_extra_info_order.is_empty());

    // Re-populate and verify main-frame navigation clears both map and order queue,
    // while subframe navigation preserves unrelated entries.
    st.stash_pending_extra_info("req-2".to_string(), make_pending("hop-2"));
    let _ = st.take_expired_pending_extra_info(now + Duration::from_millis(1));
    assert!(st.recently_expired_extra_info.contains_key("req-2"));

    st.forget_requests_of_gone_documents("SUBFRAME", Some("L-sub"), false);
    assert!(
        st.recently_expired_extra_info.contains_key("req-2"),
        "subframe navigation must not clear unrelated expired extra info"
    );

    st.forget_requests_of_gone_documents("MAIN", Some("L-new"), true);
    assert!(st.recently_expired_extra_info.is_empty());
    assert!(st.recently_expired_extra_info_order.is_empty());
}

#[tokio::test]
async fn oopif_attach_propagates_bypass_csp_and_block_service_workers() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_clone = Arc::clone(&wire_log);
    let msg_tx_responder = msg_tx.clone();

    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let id = cmd["id"].as_u64().unwrap();
            let sid = cmd["sessionId"].as_str().map(ToString::to_string);
            wire_clone.lock().unwrap().push(cmd);
            let _ = msg_tx_responder.send(json!({
                "id": id,
                "sessionId": sid,
                "result": { "identifier": "script-sw" }
            }));
        }
    });

    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let download_notify = Arc::new(Notify::new());
    let shutting_down = Arc::new(AtomicBool::new(false));

    let ctx_scripts = Arc::new(Mutex::new(vec![
        BLOCK_SERVICE_WORKERS_INIT_SCRIPT.to_string(),
    ]));
    let mut st = PageTelemetryState::new();
    st.init_main_frame("main-frame".into(), "main-sid".into());
    st.bypass_csp = true;
    st.block_service_workers = true;
    st.context_init_scripts = Some(ctx_scripts);
    let telemetry = Arc::new(Mutex::new(st));
    dispatchers
        .write()
        .await
        .insert("main-sid".to_string(), Arc::clone(&telemetry));

    let main_rx = conn.subscribe_session("main-sid");
    spawn_cdp_session_event_router(
        "main-sid".to_string(),
        main_rx,
        Arc::clone(&conn),
        Arc::clone(&telemetry),
        dispatchers.clone(),
        Arc::clone(&download_notify),
        Arc::clone(&shutting_down),
    );

    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": "oopif-csp-sw",
                "targetInfo": {
                    "type": "iframe",
                    "targetId": "frame-oopif-csp-sw",
                    "url": "https://sub.example.test/strict"
                },
                "waitingForDebugger": true
            }
        }))
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let done = wire_log.lock().unwrap().iter().any(|c| {
            c["sessionId"].as_str() == Some("oopif-csp-sw")
                && c["method"].as_str() == Some("Runtime.runIfWaitingForDebugger")
        });
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for OOPIF initialization"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    {
        let log = wire_log.lock().unwrap();
        let oopif_cmds: Vec<&Value> = log
            .iter()
            .filter(|c| c["sessionId"].as_str() == Some("oopif-csp-sw"))
            .collect();
        let resume_pos = oopif_cmds
            .iter()
            .position(|c| c["method"].as_str() == Some("Runtime.runIfWaitingForDebugger"))
            .expect("runIfWaitingForDebugger sent");

        let csp_pos = oopif_cmds
            .iter()
            .position(|c| {
                c["method"].as_str() == Some("Page.setBypassCSP")
                    && c["params"]["enabled"] == json!(true)
            })
            .expect("Page.setBypassCSP({ enabled: true }) must be sent to OOPIF");
        assert!(
            csp_pos < resume_pos,
            "Page.setBypassCSP must execute before Runtime.runIfWaitingForDebugger"
        );

        let sw_pos = oopif_cmds
            .iter()
            .position(|c| {
                c["method"].as_str() == Some("Network.setBypassServiceWorker")
                    && c["params"]["bypass"] == json!(true)
            })
            .expect("Network.setBypassServiceWorker({ bypass: true }) must be sent to OOPIF");
        assert!(
            sw_pos < resume_pos,
            "Network.setBypassServiceWorker must execute before Runtime.runIfWaitingForDebugger"
        );

        let sw_script_pos = oopif_cmds
            .iter()
            .position(|c| {
                c["method"].as_str() == Some("Page.addScriptToEvaluateOnNewDocument")
                    && c["params"]["source"]
                        .as_str()
                        .is_some_and(|s| s.contains("ServiceWorkerContainer"))
            })
            .expect("BLOCK_SERVICE_WORKERS_INIT_SCRIPT must be registered on OOPIF");
        assert!(
            sw_script_pos < resume_pos,
            "BLOCK_SERVICE_WORKERS_INIT_SCRIPT must execute before Runtime.runIfWaitingForDebugger"
        );
    }

    // Verify default flags (both false) do NOT emit Page.setBypassCSP or Network.setBypassServiceWorker.
    {
        let mut guard = telemetry.lock().await;
        guard.bypass_csp = false;
        guard.block_service_workers = false;
    }
    msg_tx
        .send(json!({
            "sessionId": "main-sid",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": "oopif-default",
                "targetInfo": {
                    "type": "iframe",
                    "targetId": "frame-oopif-default",
                    "url": "https://sub.example.test/plain"
                },
                "waitingForDebugger": true
            }
        }))
        .unwrap();

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let done = wire_log.lock().unwrap().iter().any(|c| {
            c["sessionId"].as_str() == Some("oopif-default")
                && c["method"].as_str() == Some("Runtime.runIfWaitingForDebugger")
        });
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "timed out waiting for default OOPIF initialization"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    {
        let log = wire_log.lock().unwrap();
        let default_cmds: Vec<&Value> = log
            .iter()
            .filter(|c| c["sessionId"].as_str() == Some("oopif-default"))
            .collect();
        assert!(
            !default_cmds
                .iter()
                .any(|c| c["method"].as_str() == Some("Page.setBypassCSP")),
            "Page.setBypassCSP must NOT be sent when bypass_csp is false"
        );
        assert!(
            !default_cmds
                .iter()
                .any(|c| c["method"].as_str() == Some("Network.setBypassServiceWorker")),
            "Network.setBypassServiceWorker must NOT be sent when block_service_workers is false"
        );
    }
}

#[tokio::test]
async fn default_context_omits_browser_context_id_and_uses_default_download_dir() {
    assert_eq!(download_dir(""), download_root().join("default"));
    assert_eq!(download_dir("bctx-9"), download_root().join("bctx-9"));

    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_log_bg = Arc::clone(&wire_log);
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            wire_log_bg.lock().unwrap().push(cmd.clone());
            let id = cmd["id"].as_u64().unwrap_or(0);
            let method = cmd["method"].as_str().unwrap_or("");
            let result = match method {
                "Storage.getCookies" => json!({ "cookies": [] }),
                _ => json!({}),
            };
            let _ = msg_tx.send(json!({ "id": id, "result": result }));
        }
    });

    let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    let mut st = PageTelemetryState::new();
    st.init_main_frame("t-def".into(), "s-def".into());
    st.browser_context_id = "DEFAULT-GUID".into();
    st.is_default_context = true;
    let st_arc = Arc::new(Mutex::new(st));
    let events_tx = st_arc.lock().await.events_tx.clone();
    dispatchers
        .write()
        .await
        .insert("s-def".to_string(), Arc::clone(&st_arc));

    let ctx = ChromiumContext {
        conn: Arc::clone(&conn),
        browser_context_id: "DEFAULT-GUID".to_string(),
        target_id: "t-def".to_string(),
        cdp_session_id: "s-def".to_string(),
        telemetry: Arc::clone(&st_arc),
        events_tx,
        page_dispatchers: dispatchers,
        download_retry_notify: Arc::new(Notify::new()),
        shutting_down: Arc::new(AtomicBool::new(false)),
        viewport: Arc::new(Mutex::new(ViewportConfig::default())),
        owns_browser_context: false,
        is_default_context: true,
        is_external_attached: false,
        no_viewport: true,
        init_scripts: Arc::new(Mutex::new(Vec::new())),
        extra_headers: Arc::new(Mutex::new(BTreeMap::new())),
        known_targets: Arc::new(Mutex::new(HashSet::new())),
        context_sessions: Arc::new(Mutex::new(HashSet::new())),
        origin_seeds: Arc::new(Mutex::new(HashMap::new())),
        target_create_lock: Arc::new(Mutex::new(())),
        headless: true,
        binary_path: Arc::from(Path::new("/usr/bin/chromium")),
        permissions: Arc::new(Mutex::new(BTreeMap::new())),
        ignore_https_errors: false,
        offline: Arc::new(AtomicBool::new(false)),
        geolocation: Arc::new(Mutex::new(None)),
        is_mobile: false,
        has_touch: false,
        user_agent: None,
        http_credentials: Arc::new(Mutex::new(None)),
        proxy_credentials: None,
        proxy_spec: None,
        javascript_enabled: true,
        bypass_csp: false,
        block_service_workers: false,
        emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
    };

    ctx.set_cookies(vec![CookieRecord {
        name: "k".into(),
        value: "v".into(),
        url: Some("http://127.0.0.1/".into()),
        domain: String::new(),
        path: "/".into(),
        expires: None,
        http_only: false,
        secure: false,
        same_site: None,
    }])
    .await
    .unwrap();
    let _ = ctx.get_cookies().await.unwrap();
    ctx.clear_cookies().await.unwrap();
    ctx.grant_permissions(&["geolocation".to_string()], None)
        .await
        .unwrap();
    ctx.clear_permissions().await.unwrap();
    let page = ctx.primary_page().await.unwrap();
    page.cancel_download("dl-1").await.unwrap();

    {
        let log = wire_log.lock().unwrap();
        for expected in [
            "Storage.setCookies",
            "Storage.getCookies",
            "Storage.clearCookies",
            "Browser.grantPermissions",
            "Browser.resetPermissions",
            "Browser.cancelDownload",
        ] {
            let call = log
                .iter()
                .find(|c| c["method"].as_str() == Some(expected))
                .unwrap_or_else(|| panic!("missing CDP call {expected}"));
            assert!(
                call["params"].get("browserContextId").is_none(),
                "{expected} must omit browserContextId for default context: {call:?}"
            );
        }
    }

    // Completed download on a default context with a non-empty Chromium GUID must resolve
    // under `<download_root>/default/<guid>`, matching `attach_default_context_slot`.
    let mut dl_rx = st_arc.lock().await.events_tx.subscribe();
    let dl_dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
    dl_dispatchers
        .write()
        .await
        .insert("s-def".to_string(), Arc::clone(&st_arc));
    let mut owners: DownloadOwners = HashMap::new();
    let begin = json!({
        "frameId": "t-def",
        "guid": "dl-default-1",
        "url": "http://127.0.0.1/file.txt",
        "suggestedFilename": "file.txt"
    });
    let done = json!({ "guid": "dl-default-1", "state": "completed" });
    assert!(route_download_event(&dl_dispatchers, &mut owners, true, &begin).await);
    assert!(route_download_event(&dl_dispatchers, &mut owners, false, &done).await);
    let mut completed_path = None;
    while let Ok(EngineRawEvent::Telemetry(TelemetryEventKind::Download { state, path, .. })) =
        dl_rx.try_recv()
    {
        if state == "completed" {
            completed_path = path;
        }
    }
    assert_eq!(
        completed_path,
        Some(download_dir("").join("dl-default-1").to_string_lossy().to_string()),
        "default-context download path must resolve under default/ even when browserContextId is non-empty"
    );
}

#[tokio::test]
async fn external_attached_dispose_detaches_on_shutdown_and_closes_on_explicit_close() {
    let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
    let wire_log: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let wire_log_bg = Arc::clone(&wire_log);
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            wire_log_bg.lock().unwrap().push(cmd.clone());
            let id = cmd["id"].as_u64().unwrap_or(0);
            let _ = msg_tx.send(json!({ "id": id, "result": {} }));
        }
    });

    let make_ctx = |tid: &str, sid: &str, shutting_down: Arc<AtomicBool>| {
        let mut st = PageTelemetryState::new();
        st.init_main_frame(tid.into(), sid.into());
        let events_tx = st.events_tx.clone();
        ChromiumContext {
            conn: Arc::clone(&conn),
            browser_context_id: String::new(),
            target_id: tid.to_string(),
            cdp_session_id: sid.to_string(),
            telemetry: Arc::new(Mutex::new(st)),
            events_tx,
            page_dispatchers: Arc::new(RwLock::new(HashMap::new())),
            download_retry_notify: Arc::new(Notify::new()),
            shutting_down,
            viewport: Arc::new(Mutex::new(ViewportConfig::default())),
            owns_browser_context: false,
            is_default_context: true,
            is_external_attached: true,
            no_viewport: true,
            init_scripts: Arc::new(Mutex::new(Vec::new())),
            extra_headers: Arc::new(Mutex::new(BTreeMap::new())),
            known_targets: Arc::new(Mutex::new(HashSet::new())),
            context_sessions: Arc::new(Mutex::new(HashSet::new())),
            origin_seeds: Arc::new(Mutex::new(HashMap::new())),
            target_create_lock: Arc::new(Mutex::new(())),
            headless: true,
            binary_path: Arc::from(Path::new("")),
            permissions: Arc::new(Mutex::new(BTreeMap::new())),
            ignore_https_errors: false,
            offline: Arc::new(AtomicBool::new(false)),
            geolocation: Arc::new(Mutex::new(None)),
            is_mobile: false,
            has_touch: false,
            user_agent: None,
            http_credentials: Arc::new(Mutex::new(None)),
            proxy_credentials: None,
            proxy_spec: None,
            javascript_enabled: true,
            bypass_csp: false,
            block_service_workers: false,
            emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
        }
    };

    // 1. Shutdown path: MUST detach only, NEVER closeTarget or disposeBrowserContext.
    let ctx_shutdown = make_ctx("t-ext-1", "s-ext-1", Arc::new(AtomicBool::new(true)));
    ctx_shutdown.dispose().await.unwrap();
    {
        let log = wire_log.lock().unwrap();
        assert!(log.iter().any(|c| {
            c["method"] == "Target.detachFromTarget" && c["params"]["sessionId"] == "s-ext-1"
        }));
        assert!(!log.iter().any(|c| {
            c["method"] == "Target.closeTarget" && c["params"]["targetId"] == "t-ext-1"
        }));
        assert!(!log.iter().any(|c| c["method"] == "Target.disposeBrowserContext"));
    }

    // 2. Normal explicit page.close() path (shutting_down == false): MUST closeTarget.
    let ctx_close = make_ctx("t-ext-2", "s-ext-2", Arc::new(AtomicBool::new(false)));
    ctx_close.dispose().await.unwrap();
    {
        let log = wire_log.lock().unwrap();
        assert!(log.iter().any(|c| {
            c["method"] == "Target.closeTarget" && c["params"]["targetId"] == "t-ext-2"
        }));
        assert!(!log.iter().any(|c| c["method"] == "Target.disposeBrowserContext"));
    }
}

#[tokio::test]
async fn navigate_commit_wait_fails_on_disconnect_and_timeout() {
    // 1. Timeout before commit must return NavigationTimeout (never Ok), and a stray
    //    `Page.frameStoppedLoading` without `Page.frameStartedLoading` must be ignored.
    {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        let responder = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap_or(0);
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                if cmd["method"].as_str() == Some("Page.navigate") {
                    let _ = msg_tx.send(json!({
                        "id": id,
                        "sessionId": sid,
                        "result": { "frameId": "t-timeout", "loaderId": "loader-new" }
                    }));
                    // Stale stop event without a preceding frameStartedLoading must NOT commit.
                    let _ = msg_tx.send(json!({
                        "sessionId": "s-timeout",
                        "method": "Page.frameStoppedLoading",
                        "params": { "frameId": "t-timeout" }
                    }));
                } else {
                    let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": {} }));
                }
            }
        });

        let mut st = PageTelemetryState::new();
        st.init_main_frame("t-timeout".into(), "s-timeout".into());
        let page = make_test_page(&conn, "t-timeout", "s-timeout", Arc::new(Mutex::new(st)));
        let err = page
            .navigate_with_referer("http://127.0.0.1/hang", None, 120)
            .await
            .expect_err("uncommitted navigation must time out, never succeed");
        assert_eq!(
            err.code(),
            ErrorCode::NavigationTimeout,
            "expected NavigationTimeout, got {err:?}"
        );
        responder.abort();
    }

    // 2. Transport disconnect mid-commit (`nav_rx` closes -> Ok(None)) must immediately return
    //    Disconnected without busy-spinning until the 10s deadline.
    {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap_or(0);
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                if cmd["method"].as_str() == Some("Page.navigate") {
                    let _ = msg_tx.send(json!({
                        "id": id,
                        "sessionId": sid,
                        "result": { "frameId": "t-eof", "loaderId": "loader-eof" }
                    }));
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    // Dropping `msg_tx` closes the mock server pipe write end -> reader EOF.
                    break;
                }
            }
        });

        let mut st = PageTelemetryState::new();
        st.init_main_frame("t-eof".into(), "s-eof".into());
        let page = make_test_page(&conn, "t-eof", "s-eof", Arc::new(Mutex::new(st)));
        let started = std::time::Instant::now();
        let err = page
            .navigate_with_referer("http://127.0.0.1/drop", None, 10_000)
            .await
            .expect_err("disconnected navigation must fail");
        assert!(
            matches!(err, EngineError::Disconnected(_)),
            "expected Disconnected on EOF mid-commit, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "disconnect mid-commit took too long (possible spin): {:?}",
            started.elapsed()
        );
    }

    // 3. Target.detachedFromTarget mid-commit must immediately return Disconnected.
    {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        let responder = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap_or(0);
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                if cmd["method"].as_str() == Some("Page.navigate") {
                    let _ = msg_tx.send(json!({
                        "id": id,
                        "sessionId": sid,
                        "result": { "frameId": "t-det", "loaderId": "loader-det" }
                    }));
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = msg_tx.send(json!({
                        "method": "Target.detachedFromTarget",
                        "params": { "sessionId": "s-det" }
                    }));
                } else {
                    let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": {} }));
                }
            }
        });

        let mut st = PageTelemetryState::new();
        st.init_main_frame("t-det".into(), "s-det".into());
        let page = make_test_page(&conn, "t-det", "s-det", Arc::new(Mutex::new(st)));
        let started = std::time::Instant::now();
        let err = page
            .navigate_with_referer("http://127.0.0.1/detach", None, 10_000)
            .await
            .expect_err("detached target during navigation must fail");
        assert!(
            matches!(err, EngineError::Disconnected(_)),
            "expected Disconnected on Target.detachedFromTarget, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "detach mid-commit took too long: {:?}",
            started.elapsed()
        );
        responder.abort();
    }
}
