use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use globset::Glob;
use playright_cdp::{
    build_hibernation_init_script, discover_chrome_binary_for_mode, ChromiumEngine,
    ChromiumLaunchConfig,
};
use playright_daemon::auth::{load_profile, save_profile};
use playright_daemon::config::RuntimePaths;
use playright_daemon::recorder::{compile_exported_test, ActionLogEntry, RecordedActionKind};
use playright_engine::{BrowserEngine, ContextOptions};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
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

    let tmp_dir = paths
        .runtime_dir
        .join(format!("auth-login-tmp-{}-{}", std::process::id(), now_millis()));
    std::fs::create_dir_all(&tmp_dir)?;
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
        let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
        let mut stdin_eof = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);

        loop {
            if let Some(ref glob) = matcher {
                if let Ok(cur) = page.current_url().await {
                    if !cur.is_empty() && cur != "about:blank" && glob.is_match(&cur) {
                        break;
                    }
                    let _ = &initial_url;
                }
            }

            if let Ok(h) = engine.health_check().await {
                if !h.alive {
                    break;
                }
            } else {
                break;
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

        let final_url = page.current_url().await.unwrap_or(nav.final_url);
        let cookies = ctx.get_cookies().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        let (origin_storage, _, _, _) = page
            .capture_page_state()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let summary = save_profile(&paths.profiles_dir, name, final_url, cookies, origin_storage)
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
  const load = () => {
    try { return JSON.parse(sessionStorage.getItem(KEY) || '[]'); } catch { return []; }
  };
  const pushEv = (ev) => {
    const arr = load();
    arr.push(ev);
    try { sessionStorage.setItem(KEY, JSON.stringify(arr)); } catch {}
  };
  const esc = (s) => JSON.stringify(String(s || ''));
  const toLocator = (el) => {
    if (!el || el.nodeType !== 1) return "page.locator('body')";
    const tid = el.getAttribute('data-testid') || el.getAttribute('data-test');
    if (tid) return `page.getByTestId(${esc(tid)})`;
    if (el.id) return `page.locator(${esc('#' + el.id)})`;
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
    if (text && text.length < 60) return `page.getByText(${esc(text)})`;
    return `page.locator(${esc(tag)})`;
  };
  document.addEventListener('click', (e) => {
    const el = e.target && e.target.closest ? e.target.closest('button,a,input,select,textarea,[role=button],[role=link]') : e.target;
    if (!el) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'input' && (el.type === 'checkbox' || el.type === 'radio')) {
      pushEv({ kind: 'check', locator: toLocator(el), checked: !!el.checked, url: location.href });
      return;
    }
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
    pushEv({ kind: 'click', locator: toLocator(el), url: location.href });
  }, true);
  document.addEventListener('change', (e) => {
    const el = e.target;
    if (!el || el.nodeType !== 1) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'select') {
      pushEv({ kind: 'select', locator: toLocator(el), value: el.value, url: location.href });
    } else if ((tag === 'input' && el.type !== 'checkbox' && el.type !== 'radio') || tag === 'textarea') {
      pushEv({ kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
    }
  }, true);
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && e.target && e.target.nodeType === 1) {
      pushEv({ kind: 'press', locator: toLocator(e.target), key: 'Enter', url: location.href });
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

    let tmp_dir = paths
        .runtime_dir
        .join(format!("record-tmp-{}-{}", std::process::id(), now_millis()));
    std::fs::create_dir_all(&tmp_dir)?;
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
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);

        loop {
            if let Ok(h) = engine.health_check().await {
                if !h.alive {
                    break;
                }
            } else {
                break;
            }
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

        let raw_events = page
            .eval_json("(() => { try { return JSON.parse(sessionStorage.getItem('__pr_rec_events') || '[]'); } catch { return []; } })()", false)
            .await
            .unwrap_or_else(|_| json!([]));

        let heading = page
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
            .ok()
            .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string));

        let events: Vec<RecordedDomEvent> =
            serde_json::from_value(raw_events).unwrap_or_default();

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

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
