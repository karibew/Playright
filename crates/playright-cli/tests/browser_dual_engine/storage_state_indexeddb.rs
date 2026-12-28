//! `context.storageState({ indexedDB: true })` (issue #55): saves and restores
//! Playwright-compatible IndexedDB state (inline keyPath, compound keyPathArray,
//! out-of-line keys, indexes, encoded structured-clone values) and writes
//! storage-state files with strict 0600 permissions.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_all_passed, respond, start_http_server, RunnerEnv,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/app" => (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><html><head><title>IDB App</title></head>\
                 <body><h1 id='heading'>IndexedDB Test</h1></body></html>",
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-idb", name, Some(base))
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
    let env = new_env("indexeddb", &base);
    env.write("tests/indexeddb.spec.ts", INDEXEDDB_SPEC);
    let report = env.test_json(&[]);
    assert_all_passed(
        &report,
        &["storageState omits indexedDB by default and includes it with indexedDB: true"],
    );
}
