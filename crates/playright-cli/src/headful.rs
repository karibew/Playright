use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use playright_cdp::{
    build_hibernation_init_script, discover_chrome_binary_for_mode, ChromiumEngine,
    ChromiumLaunchConfig, IgnoreDefaultArgs,
};
use playright_daemon::auth::{load_profile, save_profile};
use playright_daemon::config::RuntimePaths;
use playright_daemon::recorder::{compile_exported_test, ActionLogEntry, RecordedActionKind};
use playright_daemon::retention;
use playright_engine::{
    BrowserEngine, ContextOptions, EnginePage, GlobMatcher, OriginStorageSnapshot,
};
use playright_protocol::ViewportConfig;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};

pub(crate) fn is_headless_or_ci() -> bool {
    #[cfg(all(unix, not(target_os = "macos")))]
    if !["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
    {
        return true;
    }
    std::env::var("CI")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

pub async fn run_auth_login(
    paths: &RuntimePaths,
    name: &str,
    url: &str,
    wait_url: Option<&str>,
    headless_test: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let bin = discover_chrome_binary_for_mode(&paths.runtime_dir, "auto", headless_test)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Keep the SingletonSocket path below the macOS limit.
    let tmp_dir = retention::ScratchDir::new(paths, Path::new("/tmp"))?;
    retention::init_downloads(paths)?;

    let engine = ChromiumEngine::launch(
        ChromiumLaunchConfig {
            binary_path: bin,
            user_data_dir: tmp_dir.path.clone(),
            headless: headless_test,
            renderer_process_limit: 2,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 128,
            gpu: !headless_test,
            extra_args: Vec::new(),
            ignore_default_args: IgnoreDefaultArgs::None,
            devtools: false,
            env: BTreeMap::new(),
            proxy_server: None,
            proxy_bypass: None,
            launch_timeout_ms: None,
        },
        1,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    let res: anyhow::Result<()> = async {
        let ctx = engine
            .claim_context(ContextOptions {
                viewport: Default::default(),
                extra_headers: BTreeMap::new(),
                ignore_https_errors: false,
                is_mobile: false,
                has_touch: false,
                user_agent: None,
                http_credentials: None,
                javascript_enabled: true,
                accept_downloads: true,
                offline: false,
                proxy: None,
                bypass_csp: false,
                service_workers: playright_engine::ServiceWorkersPolicy::Allow,
                use_default_context: false,
                no_viewport: false,
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        if let Ok(existing) = load_profile(&paths.profiles_dir, name) {
            if !existing.cookies.is_empty() {
                let _ = ctx.set_cookies(existing.cookies).await;
            }
            if !existing.origin_storage.is_empty() {
                let init_js = build_hibernation_init_script(&existing.origin_storage);
                let _ = ctx.add_init_script(&init_js).await;
            }
        }

        let page = ctx.primary_page().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let nav = page
            .navigate(url, 30_000)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let matcher = wait_url.map(GlobMatcher::new).transpose()?;

        eprintln!(
            "[playright] Opened {url} (headless={headless_test}). Complete login in the browser, then press ENTER to save profile '{name}'..."
        );

        let initial_url = nav.final_url.clone();
        let wait_matched_start = matcher
            .as_ref()
            .is_some_and(|g| initial_url == url && g.is_match(&initial_url));
        let mut saw_url_change = initial_url != url;
        let mut last_url = initial_url.clone();
        let mut last_cookies = ctx.get_cookies().await.unwrap_or_default();
        let mut origin_map: BTreeMap<String, OriginStorageSnapshot> = BTreeMap::new();
        if let Ok((origins, _, _, _)) = page.capture_page_state().await {
            for snap in origins {
                origin_map.insert(snap.origin.clone(), snap);
            }
        }

        let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
        let mut stdin_eof = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);

        loop {
            if let Ok(h) = engine.health_check().await {
                if !h.alive {
                    break;
                }
            } else {
                break;
            }

            let Ok(cur) = page.current_url().await else {
                // Tab/window was closed manually by the user
                break;
            };
            if !cur.is_empty() && cur != "about:blank" {
                if cur != initial_url {
                    saw_url_change = true;
                }
                last_url = cur.clone();
                if let Ok(ck) = ctx.get_cookies().await {
                    last_cookies = ck;
                }
                if let Ok((origins, _, _, _)) = page.capture_page_state().await {
                    for snap in origins {
                        origin_map.insert(snap.origin.clone(), snap);
                    }
                }
                if let Some(ref glob) = matcher {
                    if glob.is_match(&cur) && (!wait_matched_start || saw_url_change) {
                        break;
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("timed out waiting for auth login completion");
            }

            if !stdin_eof {
                tokio::select! {
                    line = stdin_lines.next_line() => {
                        match line {
                            Ok(Some(_)) => break,
                            Ok(None) | Err(_) => {
                                stdin_eof = true;
                            }
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        anyhow::bail!("auth login cancelled");
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            } else {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        anyhow::bail!("auth login cancelled");
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            }
        }

        if let Ok(cur) = page.current_url().await {
            if !cur.is_empty() && cur != "about:blank" {
                last_url = cur;
            }
        }
        if let Ok(ck) = ctx.get_cookies().await {
            last_cookies = ck;
        }
        if let Ok((origins, _, _, _)) = page.capture_page_state().await {
            for snap in origins {
                origin_map.insert(snap.origin.clone(), snap);
            }
        }

        let origin_storage: Vec<OriginStorageSnapshot> = origin_map.into_values().collect();
        let summary = save_profile(
            &paths.profiles_dir,
            name,
            last_url,
            last_cookies,
            origin_storage,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;

        if json_out {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        } else {
            println!(
                "[playright] saved auth profile '{}' ({} cookies, {} origin storage entries, mode 0600)",
                summary.name, summary.cookie_count, summary.origin_count
            );
        }
        Ok(())
    }
    .await;

    let _ = engine.shutdown().await;
    res
}

/// Page-side recorder, installed in every document of a `record` session.
const RECORDER_INIT_SCRIPT: &str = include_str!("recorder_init.js");

#[derive(Debug, Deserialize)]
struct RecordedDomEvent {
    kind: String,
    locator: String,
    #[serde(default)]
    value: Option<String>,
    /// Set by the page for credential fields; `value` is then empty.
    #[serde(default)]
    secret: bool,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    checked: Option<bool>,
    #[serde(default)]
    url: Option<String>,
}

pub struct RecordOpts<'a> {
    pub url: &'a str,
    pub output: Option<&'a str>,
    pub as_profile: Option<&'a str>,
    pub test_name: Option<&'a str>,
    pub viewport: Option<ViewportConfig>,
    pub headless_test: bool,
}

pub async fn run_record(paths: &RuntimePaths, opts: RecordOpts<'_>) -> anyhow::Result<()> {
    let RecordOpts {
        url,
        output,
        as_profile,
        test_name,
        viewport,
        headless_test,
    } = opts;
    paths.ensure_dirs()?;
    let bin = discover_chrome_binary_for_mode(&paths.runtime_dir, "auto", headless_test)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Keep the SingletonSocket path below the macOS limit.
    let tmp_dir = retention::ScratchDir::new(paths, Path::new("/tmp"))?;
    retention::init_downloads(paths)?;

    let engine = ChromiumEngine::launch(
        ChromiumLaunchConfig {
            binary_path: bin,
            user_data_dir: tmp_dir.path.clone(),
            headless: headless_test,
            renderer_process_limit: 2,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 128,
            gpu: !headless_test,
            extra_args: Vec::new(),
            ignore_default_args: IgnoreDefaultArgs::None,
            devtools: false,
            env: BTreeMap::new(),
            proxy_server: None,
            proxy_bypass: None,
            launch_timeout_ms: None,
        },
        1,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    let res: anyhow::Result<()> = async {
        let ctx = engine
            .claim_context(ContextOptions {
                viewport: viewport.unwrap_or_default(),
                extra_headers: BTreeMap::new(),
                ignore_https_errors: false,
                is_mobile: false,
                has_touch: false,
                user_agent: None,
                http_credentials: None,
                javascript_enabled: true,
                accept_downloads: true,
                offline: false,
                proxy: None,
                bypass_csp: false,
                service_workers: playright_engine::ServiceWorkersPolicy::Allow,
                use_default_context: false,
                no_viewport: false,
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        if let Some(prof_name) = as_profile {
            let prof = load_profile(&paths.profiles_dir, prof_name).map_err(|e| anyhow::anyhow!("{e}"))?;
            if !prof.cookies.is_empty() {
                let _ = ctx.set_cookies(prof.cookies).await;
            }
            if !prof.origin_storage.is_empty() {
                let init_js = build_hibernation_init_script(&prof.origin_storage);
                let _ = ctx.add_init_script(&init_js).await;
            }
        }

        let recorder_script = RECORDER_INIT_SCRIPT
            .replace("__PR_SECRET_FIELD_FN__", playright_engine::dom_js::SECRET_FIELD_FN_JS);
        ctx.add_init_script(&recorder_script)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let page = ctx.primary_page().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let nav = page
            .navigate(url, 30_000)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        eprintln!(
            "[playright] Recording interactions on {url} (headless={headless_test}). Press ENTER when done to compile TypeScript spec..."
        );

        let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
        let mut stdin_eof = false;
        let mut collected_events: Vec<RecordedDomEvent> = Vec::new();
        let mut last_heading: Option<String> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);

        loop {
            if let Ok(h) = engine.health_check().await {
                if !h.alive {
                    break;
                }
            } else {
                break;
            }
            if page.current_url().await.is_err() {
                break;
            }
            drain_recorder_step(page.as_ref(), &mut collected_events, &mut last_heading).await;
            if tokio::time::Instant::now() >= deadline {
                break;
            }

            if !stdin_eof {
                tokio::select! {
                    line = stdin_lines.next_line() => {
                        match line {
                            Ok(Some(_)) => break,
                            Ok(None) | Err(_) => {
                                stdin_eof = true;
                            }
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            } else {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            }
        }

        drain_recorder_step(page.as_ref(), &mut collected_events, &mut last_heading).await;

        let events = collected_events;
        let heading = last_heading;

        let mut entries = vec![ActionLogEntry {
            kind: RecordedActionKind::Goto {
                url: nav.final_url.clone(),
            },
            url_before: nav.final_url.clone(),
            url_after: nav.final_url.clone(),
        }];

        let mut last_url = nav.final_url;
        for ev in events {
            let cur_url = ev.url.unwrap_or_else(|| last_url.clone());
            let kind = match ev.kind.as_str() {
                "click" => RecordedActionKind::Click {
                    locator_ts: ev.locator,
                },
                "fill" => RecordedActionKind::Fill {
                    locator_ts: ev.locator,
                    value: if ev.secret { String::new() } else { ev.value.unwrap_or_default() },
                    secret: ev.secret,
                },
                "select" => RecordedActionKind::Select {
                    locator_ts: ev.locator,
                    value: if ev.secret { String::new() } else { ev.value.unwrap_or_default() },
                    secret: ev.secret,
                },
                "check" => RecordedActionKind::Check {
                    locator_ts: ev.locator,
                    checked: ev.checked.unwrap_or(true),
                },
                "press" => RecordedActionKind::Press {
                    locator_ts: Some(ev.locator),
                    key: ev.key.unwrap_or_else(|| "Enter".to_string()),
                },
                _ => continue,
            };
            entries.push(ActionLogEntry {
                kind,
                url_before: last_url.clone(),
                url_after: cur_url.clone(),
            });
            last_url = cur_url;
        }

        let title = test_name.unwrap_or("recorded workflow");
        let (code, step_count) = compile_exported_test(title, as_profile, &entries, heading.as_deref(), true);

        if let Some(out_path) = output {
            let p = std::path::Path::new(out_path);
            if let Some(parent) = p.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(p, &code)?;
            println!("[playright] recorded {step_count} step(s) -> {out_path}");
        } else {
            println!("{code}");
        }

        Ok(())
    }
    .await;

    let _ = engine.shutdown().await;
    res
}

async fn drain_recorder_step(
    page: &dyn EnginePage,
    collected: &mut Vec<RecordedDomEvent>,
    last_heading: &mut Option<String>,
) {
    if let Ok(raw) = page
        .eval_json(
            "(() => window.__prDrainRecEvents ? window.__prDrainRecEvents() : [])()",
            false,
        )
        .await
    {
        if let Ok(batch) = serde_json::from_value::<Vec<RecordedDomEvent>>(raw) {
            for ev in batch {
                if ev.kind == "fill" {
                    if let Some(prev) = collected.last_mut() {
                        if prev.kind == "fill" && prev.locator == ev.locator && prev.url == ev.url {
                            prev.secret |= ev.secret;
                            prev.value = if prev.secret { Some(String::new()) } else { ev.value };
                            continue;
                        }
                    }
                }
                collected.push(ev);
            }
        }
    }

    if let Ok(val) = page
        .eval_json(
            r#"(() => {
              const list = document.querySelectorAll('h1, h2, [role="heading"]');
              for (const h of list) {
                const st = window.getComputedStyle(h);
                const r = h.getBoundingClientRect();
                if (st.display !== 'none' && st.visibility !== 'hidden' && r.width > 0 && r.height > 0) {
                  const t = (h.innerText || h.textContent || '').trim();
                  if (t) return t;
                }
              }
              return null;
            })()"#,
            false,
        )
        .await
    {
        if let Some(h) = val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
        {
            *last_heading = Some(h);
        }
    }
}
