use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use globset::Glob;
use playright_cdp::{
    build_hibernation_init_script, discover_chrome_binary_for_mode, ChromiumEngine,
    ChromiumLaunchConfig,
};
use playright_daemon::auth::{load_profile, save_profile};
use playright_daemon::config::RuntimePaths;
use playright_daemon::recorder::{compile_exported_test, ActionLogEntry, RecordedActionKind};
use playright_engine::{BrowserEngine, ContextOptions, EnginePage, OriginStorageSnapshot};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};

static HEADFUL_TMP_COUNTER: AtomicU32 = AtomicU32::new(1);

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keeps Chrome `SingletonSocket` paths well under macOS's 104-byte `sun_path` limit
/// even when `PLAYRIGHT_RUNTIME_DIR` sits inside a long `/var/folders/...` path.
fn create_short_headful_tmp_dir(tag: &str) -> anyhow::Result<PathBuf> {
    let seq = HEADFUL_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/pr-{tag}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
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

    let tmp_dir = create_short_headful_tmp_dir("au")?;
    let _guard = TempDirGuard(tmp_dir.clone());

    let engine = ChromiumEngine::launch(
        ChromiumLaunchConfig {
            binary_path: bin,
            user_data_dir: tmp_dir,
            headless: headless_test,
            renderer_process_limit: 2,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 128,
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

        let matcher = wait_url
            .map(|pat| Glob::new(pat).map(|g| g.compile_matcher()))
            .transpose()?;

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

const RECORDER_INIT_SCRIPT: &str = r#"(() => {
  if (window.__prRecInstalled) return;
  window.__prRecInstalled = true;
  const KEY = '__pr_rec_events';
  let memQueue = [];
  const load = () => {
    try { return JSON.parse(sessionStorage.getItem(KEY) || '[]'); } catch { return memQueue.slice(); }
  };
  const save = (arr) => {
    memQueue = arr.slice();
    try { sessionStorage.setItem(KEY, JSON.stringify(arr)); } catch {}
  };
  const pushEv = (ev) => {
    const arr = load();
    if (
      ev.kind === 'fill' &&
      arr.length > 0 &&
      arr[arr.length - 1].kind === 'fill' &&
      arr[arr.length - 1].locator === ev.locator &&
      arr[arr.length - 1].url === ev.url
    ) {
      arr[arr.length - 1].value = ev.value;
    } else {
      arr.push(ev);
    }
    save(arr);
  };
  window.__prDrainRecEvents = () => {
    const arr = load();
    memQueue = [];
    try { sessionStorage.removeItem(KEY); } catch {}
    return arr;
  };
  const lastFilledByEl = new WeakMap();
  const esc = (s) => JSON.stringify(String(s || ''));
  const isStableCssId = (id) => {
    if (!id || !/^[A-Za-z][A-Za-z0-9_-]{0,63}$/.test(id)) return false;
    if (/^(radix-|headlessui-|react-select-|mui-|ember\d|v-\d)/i.test(id)) return false;
    return true;
  };
  const toLocator = (el) => {
    if (!el || el.nodeType !== 1) return "page.locator('body')";
    const tid = el.getAttribute('data-testid') || el.getAttribute('data-test') || el.getAttribute('data-cy');
    if (tid) return `page.getByTestId(${esc(tid)})`;
    if (isStableCssId(el.id)) return `page.locator(${esc('#' + el.id)})`;
    if (el.labels && el.labels.length > 0 && el.labels[0].innerText.trim()) {
      return `page.getByLabel(${esc(el.labels[0].innerText.trim())})`;
    }
    const ph = el.getAttribute('placeholder');
    if (ph) return `page.getByPlaceholder(${esc(ph)})`;
    const tag = el.tagName.toLowerCase();
    const role = el.getAttribute('role') || (tag === 'button' ? 'button' : tag === 'a' ? 'link' : '');
    const text = (el.innerText || el.getAttribute('aria-label') || '').trim();
    if (role && text && text.length < 60) {
      return `page.getByRole(${esc(role)}, { name: ${esc(text)} })`;
    }
    const nameAttr = el.getAttribute('name');
    if (nameAttr && /^[A-Za-z0-9_.-]+$/.test(nameAttr)) {
      return `page.locator(${esc(tag + '[name="' + nameAttr + '"]')})`;
    }
    if (text && text.length < 60) return `page.getByText(${esc(text)})`;
    if (el.id) return `page.locator(${esc('[id=' + JSON.stringify(el.id) + ']')})`;
    return `page.locator(${esc(tag)})`;
  };
  const targetFromEvent = (e) => (e.composedPath && e.composedPath()[0]) || e.target;
  const isTextLikeInput = (el) => {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName.toLowerCase();
    if (tag === 'textarea') return true;
    return tag === 'input' && el.type !== 'checkbox' && el.type !== 'radio' && el.type !== 'button' && el.type !== 'submit' && el.type !== 'file';
  };
  document.addEventListener('click', (e) => {
    const raw = targetFromEvent(e);
    const el = raw && raw.closest ? raw.closest('button,a,input,select,textarea,[role=button],[role=link]') : raw;
    if (!el) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'input' && (el.type === 'checkbox' || el.type === 'radio')) {
      pushEv({ kind: 'check', locator: toLocator(el), checked: !!el.checked, url: location.href });
      return;
    }
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
    pushEv({ kind: 'click', locator: toLocator(el), url: location.href });
  }, true);
  document.addEventListener('input', (e) => {
    const el = targetFromEvent(e);
    if (!isTextLikeInput(el)) return;
    lastFilledByEl.set(el, el.value);
    pushEv({ kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
  }, true);
  document.addEventListener('change', (e) => {
    const el = targetFromEvent(e);
    if (!el || el.nodeType !== 1) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'select') {
      pushEv({ kind: 'select', locator: toLocator(el), value: el.value, url: location.href });
    } else if (isTextLikeInput(el)) {
      if (lastFilledByEl.get(el) === el.value) return;
      lastFilledByEl.set(el, el.value);
      pushEv({ kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
    }
  }, true);
  document.addEventListener('keydown', (e) => {
    const el = targetFromEvent(e);
    if (e.key === 'Enter' && el && el.nodeType === 1) {
      pushEv({ kind: 'press', locator: toLocator(el), key: 'Enter', url: location.href });
    }
  }, true);
})();"#;

#[derive(Debug, Deserialize)]
struct RecordedDomEvent {
    kind: String,
    locator: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    checked: Option<bool>,
    #[serde(default)]
    url: Option<String>,
}

pub async fn run_record(
    paths: &RuntimePaths,
    url: &str,
    output: Option<&str>,
    as_profile: Option<&str>,
    test_name: Option<&str>,
    headless_test: bool,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let bin = discover_chrome_binary_for_mode(&paths.runtime_dir, "auto", headless_test)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let tmp_dir = create_short_headful_tmp_dir("rc")?;
    let _guard = TempDirGuard(tmp_dir.clone());

    let engine = ChromiumEngine::launch(
        ChromiumLaunchConfig {
            binary_path: bin,
            user_data_dir: tmp_dir,
            headless: headless_test,
            renderer_process_limit: 2,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 128,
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

        ctx.add_init_script(RECORDER_INIT_SCRIPT)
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
                    value: ev.value.unwrap_or_default(),
                },
                "select" => RecordedActionKind::Select {
                    locator_ts: ev.locator,
                    value: ev.value.unwrap_or_default(),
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
                            prev.value = ev.value;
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
