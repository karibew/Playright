//! `context.storageState({ indexedDB: true })` (issue #55): saves and restores
//! Playwright-compatible IndexedDB state (inline keyPath, compound keyPathArray,
//! out-of-line keys, indexes, encoded structured-clone values) and writes
//! storage-state files with strict 0600 permissions.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

fn start_server() -> String {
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
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let (status, ctype, body) = match path.as_str() {
                    "/app" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>IDB App</title></head>\
                         <body><h1 id='heading'>IndexedDB Test</h1></body></html>",
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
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
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-idb-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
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
        self.command(args).output().expect("failed to execute playright")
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
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

const PROJECTS: &[&str] = if cfg!(target_os = "macos") {
    &["chromium", "webkit"]
} else {
    &["chromium"]
};

fn assert_all_passed(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        for engine in PROJECTS {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == *engine)
                .unwrap_or_else(|| panic!("no result titled {title:?} on {engine} in {report:#}"));
            assert_eq!(r["status"], "passed", "{title} on {engine}: {r:#}");
        }
    }
    assert_eq!(tests.len(), titles.len() * PROJECTS.len(), "unexpected test count in {report:#}");
}

const INDEXEDDB_SPEC: &str = r#"import fs from 'node:fs';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

test('storageState omits indexedDB by default and includes it with indexedDB: true', async ({
  page,
  context,
  browser,
}, testInfo) => {
  await page.goto('/app');

  // Seed IndexedDB (Firebase-style inline keyPath + out-of-line store + compound keyPathArray + indexes + Date/Uint8Array)
  await page.evaluate(async () => {
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      const req = indexedDB.open('firebaseLocalStorageDb', 2);
      req.onupgradeneeded = () => {
        const d = req.result;
        const auth = d.createObjectStore('firebaseLocalStorage', { keyPath: 'fbase_key' });
        auth.createIndex('by_uid', 'uid', { unique: true });

        const kv = d.createObjectStore('kvStore', { autoIncrement: true });
        kv.createIndex('by_tags', 'tags', { multiEntry: true });

        const compound = d.createObjectStore('compoundStore', { keyPath: ['tenant', 'id'] });
        compound.createIndex('by_pair', ['tenant', 'role'], { unique: false });
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });

    const tx = db.transaction(['firebaseLocalStorage', 'kvStore', 'compoundStore'], 'readwrite');
    tx.objectStore('firebaseLocalStorage').put({
      fbase_key: 'firebase:authUser:demo',
      uid: 'u-123',
      token: 'jwt-secret-token',
    });
    tx.objectStore('kvStore').put(
      {
        label: 'binary-session',
        tags: ['a', 'b'],
        issuedAt: new Date('2026-01-02T03:04:05.000Z'),
        bytes: new Uint8Array([1, 2, 3, 255]),
      },
      'custom-key'
    );
    tx.objectStore('compoundStore').put({
      tenant: 'acme',
      id: 7,
      role: 'admin',
    });
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onerror = () => reject(tx.error);
    });
    db.close();
  });

  // Default storageState() omits indexedDB (and since localStorage is empty, origins is empty).
  const withoutIdb = await context.storageState();
  expect(withoutIdb.origins.every((o) => o.indexedDB === undefined)).toBe(true);

  // storageState({ indexedDB: true, path }) captures IndexedDB and writes with 0600 mode.
  const statePath = path.join(testInfo.outputDir, 'auth', 'state.json');
  const withIdb = await context.storageState({ indexedDB: true, path: statePath });
  expect(withIdb.origins.length).toBe(1);
  const originEntry = withIdb.origins[0];
  expect(originEntry.localStorage).toEqual([]);
  expect(Array.isArray(originEntry.indexedDB)).toBe(true);
  const dbSnap = originEntry.indexedDB!.find((d) => d.name === 'firebaseLocalStorageDb');
  expect(dbSnap).toBeDefined();
  expect(dbSnap!.version).toBe(2);
  expect(dbSnap!.stores.length).toBe(3);

  const authStore = dbSnap!.stores.find((s) => s.name === 'firebaseLocalStorage')!;
  expect(authStore.keyPath).toBe('fbase_key');
  expect(authStore.indexes.some((i) => i.name === 'by_uid' && i.unique && i.keyPath === 'uid')).toBe(true);

  const compoundStore = dbSnap!.stores.find((s) => s.name === 'compoundStore')!;
  expect(compoundStore.keyPathArray).toEqual(['tenant', 'id']);

  if (process.platform !== 'win32') {
    const mode = fs.statSync(statePath).mode & 0o777;
    expect(mode).toBe(0o600);
  }

  // Restore into a brand-new context from the saved file path.
  const restoredCtx = await browser.newContext({ storageState: statePath });
  try {
    const restoredPage = await restoredCtx.newPage();
    await restoredPage.goto('/app');
    const verified = await restoredPage.evaluate(async () => {
      const db = await new Promise<IDBDatabase>((resolve, reject) => {
        const req = indexedDB.open('firebaseLocalStorageDb');
        req.onsuccess = () => resolve(req.result);
        req.onerror = () => reject(req.error);
      });
      const tx = db.transaction(['firebaseLocalStorage', 'kvStore', 'compoundStore'], 'readonly');
      const authRec = await new Promise<any>((res, rej) => {
        const r = tx.objectStore('firebaseLocalStorage').get('firebase:authUser:demo');
        r.onsuccess = () => res(r.result);
        r.onerror = () => rej(r.error);
      });
      const kvRec = await new Promise<any>((res, rej) => {
        const r = tx.objectStore('kvStore').get('custom-key');
        r.onsuccess = () => res(r.result);
        r.onerror = () => rej(r.error);
      });
      const compRec = await new Promise<any>((res, rej) => {
        const r = tx.objectStore('compoundStore').get(['acme', 7]);
        r.onsuccess = () => res(r.result);
        r.onerror = () => rej(r.error);
      });
      const hasUidIdx = tx.objectStore('firebaseLocalStorage').indexNames.contains('by_uid');
      const hasTagsIdx = tx.objectStore('kvStore').indexNames.contains('by_tags');
      db.close();
      return {
        version: db.version,
        authUid: authRec?.uid,
        authToken: authRec?.token,
        kvLabel: kvRec?.label,
        kvDateIso: kvRec?.issuedAt instanceof Date ? kvRec.issuedAt.toISOString() : null,
        kvBytes: kvRec?.bytes instanceof Uint8Array ? Array.from(kvRec.bytes) : null,
        compRole: compRec?.role,
        hasUidIdx,
        hasTagsIdx,
      };
    });
    expect(verified).toEqual({
      version: 2,
      authUid: 'u-123',
      authToken: 'jwt-secret-token',
      kvLabel: 'binary-session',
      kvDateIso: '2026-01-02T03:04:05.000Z',
      kvBytes: [1, 2, 3, 255],
      compRole: 'admin',
      hasUidIdx: true,
      hasTagsIdx: true,
    });
  } finally {
    await restoredCtx.close();
  }
});
"#;

#[test]
fn storage_state_indexeddb_save_and_restore() {
    let base = start_server();
    let env = RunnerEnv::new("indexeddb", &base);
    env.write("tests/indexeddb.spec.ts", INDEXEDDB_SPEC);
    let report = env.test_json(&[]);
    assert_all_passed(
        &report,
        &["storageState omits indexedDB by default and includes it with indexedDB: true"],
    );
}
