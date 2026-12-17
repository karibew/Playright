// src/workerFixtures.ts
function start(name, def, fixtures, info) {
  let resume;
  const teardown = new Promise((resolve) => {
    resume = resolve;
  });
  let provide;
  let fail;
  const ready = new Promise((resolve, reject) => {
    provide = resolve;
    fail = reject;
  });
  let used = false;
  const running = (async () => {
    await def.fn(fixtures, async (value) => {
      if (used)
        throw new Error(`use() was called twice in fixture "${name}"`);
      used = true;
      provide({ value });
      await teardown;
    }, info);
    if (!used)
      throw new Error(`use() was not called in fixture "${name}"`);
  })();
  running.catch(fail);
  return {
    ready,
    async dispose() {
      resume();
      if (used)
        await running;
    }
  };
}

class WorkerFixtures {
  ids = new Map;
  pools = new Map;
  active;
  closing = false;
  firstIndex;
  stride;
  resources;
  constructor(firstIndex, stride, resources) {
    this.resources = resources;
    this.firstIndex = firstIndex;
    this.stride = stride;
  }
  id(value) {
    if (!this.ids.has(value))
      this.ids.set(value, this.ids.size);
    return this.ids.get(value);
  }
  signature(test) {
    const options = test.useOptions;
    const signature = Object.entries(test.customFixtures).filter(([, def]) => def.scope === "worker").map(([name, def]) => {
      const layers = [];
      let optionId;
      for (let layer = def;layer; layer = layer.parent) {
        layers.push(this.id(layer.origin ?? layer));
        if (layer.isOption && Object.hasOwn(options, name)) {
          optionId = this.id(options[name]);
        }
      }
      return [name, layers, optionId];
    }).sort(([a], [b]) => a.localeCompare(b));
    return JSON.stringify(signature);
  }
  compatible(test) {
    return this.active !== undefined && this.pools.get(this.signature(test)) === this.active;
  }
  forTest(test) {
    const key = this.signature(test);
    let pool = this.pools.get(key);
    if (!pool) {
      pool = { index: this.firstIndex + this.pools.size * this.stride, instances: new Map };
      this.pools.set(key, pool);
    }
    this.active = pool;
    process.env.TEST_WORKER_INDEX = String(pool.index);
    return pool.index;
  }
  async resolve(name, def, fixtures, info, builtins) {
    const key = def.origin ?? def;
    const instances = this.active.instances;
    let instance = instances.get(key);
    if (!instance) {
      const inputs = { ...fixtures };
      if (builtins && this.resources) {
        for (const [key, value] of Object.entries(this.resources(info))) {
          if (inputs[key] === builtins[key])
            inputs[key] = value;
        }
      }
      instance = start(name, def, inputs, { ...info });
      instances.set(key, instance);
    }
    let result;
    try {
      result = await instance.ready;
    } catch (error) {
      if (instances.get(key) === instance)
        instances.delete(key);
      throw error;
    }
    fixtures[name] = result.value;
  }
  hasInstances() {
    for (const pool of this.pools.values()) {
      if (pool.instances.size)
        return true;
    }
    return false;
  }
  async close(timeoutMs = 30000) {
    this.closing = true;
    let timer;
    const timeout = new Promise((_, reject) => {
      if (timeoutMs > 0)
        timer = setTimeout(() => reject(new Error(`Worker fixture teardown timeout of ${timeoutMs}ms exceeded.`)), timeoutMs);
    });
    try {
      await Promise.race([this.disposePools(), timeout]);
    } finally {
      if (timer)
        clearTimeout(timer);
    }
  }
  async disposePools() {
    const errors = [];
    for (const pool of [...this.pools.values()].reverse()) {
      process.env.TEST_WORKER_INDEX = String(pool.index);
      for (const instance of [...pool.instances.values()].reverse()) {
        try {
          await instance.dispose();
        } catch (error) {
          errors.push(String(error));
        }
      }
    }
    this.pools.clear();
    if (errors.length)
      throw new Error(errors.join(`
`));
  }
}

// src/worker.ts
import { once } from "node:events";
import { createHash as createHash4, randomUUID as randomUUID4 } from "node:crypto";
import fsSync3 from "node:fs";
import fs10 from "node:fs/promises";
import path9 from "node:path";
import { pathToFileURL } from "node:url";

// src/apiCall.ts
import { AsyncLocalStorage } from "node:async_hooks";

// src/ipc.ts
import fs from "node:fs";
import net from "node:net";
var PROTOCOL_VERSION = 1;
function pageUrlListeners() {
  const g = globalThis;
  return g.__playrightPageUrlListeners ??= new Map;
}
function onPageUrl(sessionId, watch) {
  if (watch)
    pageUrlListeners().set(sessionId, watch);
  else
    pageUrlListeners().delete(sessionId);
}
async function refreshPageUrls() {
  await Promise.all([...pageUrlListeners().values()].map((w) => w.refresh().catch(() => {
    return;
  })));
}

class PlayRightRpcError extends Error {
  code;
  expected;
  actual;
  snapshotPath;
  nearMatches;
  constructor(err) {
    super(err.message);
    this.name = "PlayRightRpcError";
    this.code = err.code;
    this.expected = err.expected;
    this.actual = err.actual;
    this.snapshotPath = err.snapshot_path;
    this.nearMatches = err.near_matches;
  }
}

class TestAbortedError extends Error {
  constructor(message) {
    super(message);
    this.name = "TestAbortedError";
  }
}
function testAbortState() {
  const g = globalThis;
  if (!g.__playrightTestAbort) {
    g.__playrightTestAbort = {
      aborted: null,
      abortedSessions: new Set,
      currentAborted: new Set,
      deadlineAt: null,
      timers: new Set,
      clients: new Set
    };
  }
  return g.__playrightTestAbort;
}
function beginTestAbortScope() {
  const st = testAbortState();
  st.aborted = null;
  st.deadlineAt = null;
  st.currentAborted = new Set;
}
function liftTestAbort() {
  const st = testAbortState();
  st.aborted = null;
  for (const id of st.currentAborted)
    st.abortedSessions.delete(id);
  st.currentAborted = new Set;
}
function isTestAbortedError(err) {
  return err instanceof TestAbortedError || err?.name === "TestAbortedError";
}
function endTestAbortScope() {
  const st = testAbortState();
  st.aborted = null;
  st.deadlineAt = null;
}
function setTestDeadline(deadlineAt) {
  testAbortState().deadlineAt = deadlineAt;
}
function abortRunningTest(err, sessionIds) {
  const st = testAbortState();
  st.aborted = err;
  st.deadlineAt = null;
  for (const id of sessionIds) {
    st.abortedSessions.add(id);
    st.currentAborted.add(id);
  }
  for (const reject of [...st.timers])
    reject(err);
  st.timers.clear();
  for (const client of st.clients)
    client.rejectSessions(st.abortedSessions, err);
}
function rejectOnNextTick(err) {
  return new Promise((_resolve, reject) => setTimeout(() => reject(err), 5));
}
function abortableDelay(ms) {
  const st = testAbortState();
  if (st.aborted)
    return rejectOnNextTick(st.aborted);
  return new Promise((resolve, reject) => {
    const onAbort = (err) => {
      clearTimeout(timer);
      reject(err);
    };
    const timer = setTimeout(() => {
      st.timers.delete(onAbort);
      resolve();
    }, ms);
    st.timers.add(onAbort);
  });
}
function raceTestAbort(promise) {
  const st = testAbortState();
  if (st.aborted)
    return rejectOnNextTick(st.aborted);
  return new Promise((resolve, reject) => {
    const onAbort = (err) => reject(err);
    st.timers.add(onAbort);
    promise.then((value) => {
      st.timers.delete(onAbort);
      resolve(value);
    }, (err) => {
      st.timers.delete(onAbort);
      reject(err);
    });
  });
}
async function runHooks(hooks, phase) {
  for (const hook of hooks) {
    try {
      await hook[phase]();
    } catch {}
  }
}
var DEADLINE_SLACK_MS = 250;
var SLOW_MO_COMMANDS = new Set([
  "open",
  "navigate_history",
  "navigate_frame",
  "set_content",
  "locator_action",
  "press",
  "keyboard_down",
  "keyboard_up",
  "keyboard_type",
  "keyboard_insert_text",
  "mouse_move",
  "mouse_down",
  "mouse_up",
  "mouse_click_at",
  "touchscreen_tap",
  "mouse_wheel",
  "bring_to_front",
  "set_viewport"
]);
var REMOTE_AUTH_TIMEOUT_MS = 1e4;
var MAX_FRAME_BYTES = 64 * 1024 * 1024;
function parseRemoteEndpoint(raw) {
  const trimmed = raw.trim();
  if (!trimmed.startsWith("tcp://")) {
    throw new Error(`Invalid PLAYRIGHT_REMOTE '${trimmed}': expected tcp://<host>:<port> (e.g. tcp://127.0.0.1:9444)`);
  }
  const rest = trimmed.slice("tcp://".length);
  if (!rest || rest.includes("/") || rest.includes("?") || rest.includes("#") || rest.includes("@") || /\s/.test(rest)) {
    throw new Error(`Invalid PLAYRIGHT_REMOTE '${trimmed}': expected tcp://<host>:<port> with no path, query, or userinfo`);
  }
  let host;
  let portStr;
  if (rest.startsWith("[")) {
    const closeIdx = rest.indexOf("]:");
    if (closeIdx < 0) {
      throw new Error(`Invalid IPv6 PLAYRIGHT_REMOTE '${trimmed}': expected tcp://[<ipv6>]:<port>`);
    }
    host = rest.slice(1, closeIdx);
    portStr = rest.slice(closeIdx + 2);
    if (!host || !net.isIPv6(host)) {
      throw new Error(`Invalid IPv6 address '${host}' in PLAYRIGHT_REMOTE '${trimmed}'`);
    }
  } else {
    const colonIdx = rest.lastIndexOf(":");
    if (colonIdx <= 0) {
      throw new Error(`Invalid PLAYRIGHT_REMOTE '${trimmed}': missing :<port>`);
    }
    host = rest.slice(0, colonIdx);
    portStr = rest.slice(colonIdx + 1);
    if (host.includes(":")) {
      throw new Error(`Invalid host in PLAYRIGHT_REMOTE '${trimmed}': wrap IPv6 addresses in brackets, e.g. tcp://[::1]:9444`);
    }
  }
  if (!/^\d+$/.test(portStr)) {
    throw new Error(`Invalid port '${portStr}' in PLAYRIGHT_REMOTE '${trimmed}'`);
  }
  const port = Number.parseInt(portStr, 10);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`Invalid port '${portStr}' in PLAYRIGHT_REMOTE '${trimmed}': must be 1..=65535`);
  }
  const displayUrl = host.includes(":") ? `tcp://[${host}]:${port}` : `tcp://${host}:${port}`;
  return { host, port, displayUrl };
}
function resolveRemoteTcpConfig() {
  const rawRemote = process.env.PLAYRIGHT_REMOTE?.trim();
  if (!rawRemote)
    return null;
  const endpoint = parseRemoteEndpoint(rawRemote);
  let token = "";
  const tokenFile = process.env.PLAYRIGHT_REMOTE_TOKEN_FILE?.trim();
  if (tokenFile) {
    token = fs.readFileSync(tokenFile, "utf8").trim();
  } else if (process.env.PLAYRIGHT_REMOTE_TOKEN !== undefined) {
    token = process.env.PLAYRIGHT_REMOTE_TOKEN.trim();
  }
  if (!token) {
    throw new Error(`PLAYRIGHT_REMOTE (${endpoint.displayUrl}) requires authentication: set PLAYRIGHT_REMOTE_TOKEN or PLAYRIGHT_REMOTE_TOKEN_FILE`);
  }
  return { ...endpoint, token };
}

class DaemonSocketClient {
  socketPath;
  socket = null;
  connectingSock = null;
  buffer = Buffer.alloc(0);
  nextReqId = 1;
  pending = new Map;
  authPending = null;
  connecting = null;
  closed = false;
  constructor(socketPath) {
    this.socketPath = socketPath;
    testAbortState().clients.add(this);
  }
  abandoned = new Set;
  rejectSessions(sessionIds, err) {
    for (const [reqId, item] of [...this.pending]) {
      if (!item.privileged && sessionIds.has(item.sessionId)) {
        this.pending.delete(reqId);
        this.abandoned.add(reqId);
        item.reject(err);
      }
    }
  }
  rejectAllPending(err) {
    for (const item of this.pending.values()) {
      item.reject(err);
    }
    this.pending.clear();
  }
  async connect() {
    if (this.closed) {
      throw new Error("DaemonSocketClient is closed");
    }
    if (this.socket && !this.socket.destroyed)
      return;
    if (this.connecting)
      return this.connecting;
    this.connecting = new Promise((resolve, reject) => {
      let settled = false;
      this.buffer = Buffer.alloc(0);
      let remote;
      try {
        remote = resolveRemoteTcpConfig();
      } catch (err) {
        settled = true;
        reject(err instanceof Error ? err : new Error(String(err)));
        return;
      }
      if (remote) {
        const remoteCfg = remote;
        const sock = net.createConnection({ host: remoteCfg.host, port: remoteCfg.port }, () => {
          if (this.closed) {
            sock.destroy();
            if (!settled) {
              settled = true;
              reject(new Error("DaemonSocketClient closed"));
            }
            return;
          }
          sock.setNoDelay(true);
          const timer = setTimeout(() => {
            if (this.authPending?.sock === sock) {
              this.authPending = null;
            }
            if (!settled) {
              settled = true;
              sock.destroy();
              reject(new Error(`Timed out authenticating with remote playrightd at ${remoteCfg.displayUrl}`));
            }
          }, REMOTE_AUTH_TIMEOUT_MS);
          this.authPending = {
            sock,
            timer,
            displayUrl: remoteCfg.displayUrl,
            resolve: () => {
              if (!settled) {
                settled = true;
                resolve();
              }
            },
            reject: (err) => {
              if (!settled) {
                settled = true;
                reject(err);
              }
            }
          };
          const authBytes = Buffer.from(JSON.stringify({ token: remoteCfg.token }), "utf8");
          const header = Buffer.allocUnsafe(5);
          header[0] = 74;
          header.writeUInt32LE(authBytes.length, 1);
          sock.write(Buffer.concat([header, authBytes]));
        });
        this.connectingSock = sock;
        sock.on("error", (err) => {
          if (this.connectingSock === sock) {
            this.connectingSock = null;
          }
          if (this.authPending?.sock === sock) {
            clearTimeout(this.authPending.timer);
            this.authPending = null;
          }
          const wrapped = new Error(`Failed to connect to remote playrightd at ${remoteCfg.displayUrl}: ${err.message}`);
          if (!settled) {
            settled = true;
            reject(wrapped);
          }
          this.rejectAllPending(wrapped);
        });
        sock.on("data", (chunk) => this.onData(chunk));
        sock.on("close", () => {
          if (this.connectingSock === sock) {
            this.connectingSock = null;
          }
          if (this.authPending?.sock === sock) {
            clearTimeout(this.authPending.timer);
            this.authPending = null;
          }
          this.buffer = Buffer.alloc(0);
          if (this.socket === sock) {
            this.socket = null;
          }
          if (!settled) {
            settled = true;
            reject(new Error(`Remote playrightd (${remoteCfg.displayUrl}) closed connection during authentication`));
          }
          this.abandoned.clear();
          this.rejectAllPending(new Error(`Remote playrightd (${remoteCfg.displayUrl}) closed connection unexpectedly`));
        });
        return;
      }
      const sock = net.createConnection({ path: this.socketPath }, () => {
        if (this.closed) {
          sock.destroy();
          if (!settled) {
            settled = true;
            reject(new Error("DaemonSocketClient closed"));
          }
          return;
        }
        sock.write(Buffer.from([74]));
        this.connectingSock = null;
        this.socket = sock;
        settled = true;
        resolve();
      });
      this.connectingSock = sock;
      sock.on("error", (err) => {
        if (this.connectingSock === sock) {
          this.connectingSock = null;
        }
        if (!settled) {
          settled = true;
          reject(err);
        }
        this.rejectAllPending(err instanceof Error ? err : new Error(String(err)));
      });
      sock.on("data", (chunk) => this.onData(chunk));
      sock.on("close", () => {
        if (this.connectingSock === sock) {
          this.connectingSock = null;
        }
        this.buffer = Buffer.alloc(0);
        if (this.socket === sock) {
          this.socket = null;
        }
        if (!settled) {
          settled = true;
          reject(new Error("playrightd socket closed before handshake"));
        }
        this.abandoned.clear();
        this.rejectAllPending(new Error("playrightd socket closed unexpectedly"));
      });
    }).finally(() => {
      this.connecting = null;
    });
    return this.connecting;
  }
  onData(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    while (this.buffer.length >= 4) {
      const frameLen = this.buffer.readUInt32LE(0);
      if (frameLen > MAX_FRAME_BYTES) {
        const err = new Error(`playrightd frame length ${frameLen} exceeds maximum allowed ${MAX_FRAME_BYTES}`);
        this.buffer = Buffer.alloc(0);
        if (this.authPending) {
          clearTimeout(this.authPending.timer);
          const pendingAuth = this.authPending;
          this.authPending = null;
          pendingAuth.sock.destroy();
          pendingAuth.reject(err);
        } else if (this.socket && !this.socket.destroyed) {
          this.socket.destroy();
        }
        this.rejectAllPending(err);
        return;
      }
      if (this.buffer.length < 4 + frameLen)
        break;
      const payload = this.buffer.subarray(4, 4 + frameLen).toString("utf8");
      this.buffer = this.buffer.subarray(4 + frameLen);
      if (this.authPending) {
        const pendingAuth = this.authPending;
        this.authPending = null;
        clearTimeout(pendingAuth.timer);
        let authResp;
        try {
          authResp = JSON.parse(payload);
        } catch (err) {
          pendingAuth.sock.destroy();
          pendingAuth.reject(new Error(`Invalid auth response from remote playrightd (${pendingAuth.displayUrl}): ${err instanceof Error ? err.message : String(err)}`));
          return;
        }
        if (authResp.ok === true) {
          if (this.connectingSock === pendingAuth.sock) {
            this.connectingSock = null;
          }
          this.socket = pendingAuth.sock;
          pendingAuth.resolve();
          continue;
        }
        pendingAuth.sock.destroy();
        pendingAuth.reject(new Error(`Remote playrightd authentication failed (${pendingAuth.displayUrl}): ${authResp.error ?? "unauthorized"}`));
        return;
      }
      let resp;
      try {
        resp = JSON.parse(payload);
      } catch (err) {
        const parseErr = err instanceof Error ? err : new Error(String(err));
        const firstKey = this.pending.keys().next().value;
        if (firstKey !== undefined) {
          const item = this.pending.get(firstKey);
          this.pending.delete(firstKey);
          item?.reject(parseErr);
        }
        continue;
      }
      if (resp.page_url) {
        try {
          pageUrlListeners().get(resp.session_id)?.listener(resp.page_url.url, resp.page_url.seq);
        } catch {}
      }
      if (this.abandoned.delete(resp.request_id))
        continue;
      const item = this.pending.get(resp.request_id);
      if (item) {
        this.pending.delete(resp.request_id);
        item.resolve(resp);
      } else if (this.pending.size > 0) {
        const fallbackKey = this.pending.keys().next().value;
        if (fallbackKey !== undefined) {
          const fb = this.pending.get(fallbackKey);
          this.pending.delete(fallbackKey);
          fb?.resolve(resp);
        }
      }
    }
  }
  sessionHooks = new Map;
  sessionSlowMo = new Map;
  setSessionSlowMo(sessionId, slowMoMs) {
    if (typeof slowMoMs === "number" && Number.isFinite(slowMoMs) && slowMoMs > 0) {
      this.sessionSlowMo.set(sessionId, slowMoMs);
    } else {
      this.sessionSlowMo.delete(sessionId);
    }
  }
  setSessionHook(sessionId, hook, key = "default") {
    let hooks = this.sessionHooks.get(sessionId);
    if (hook) {
      if (!hooks)
        this.sessionHooks.set(sessionId, hooks = new Map);
      hooks.set(key, hook);
    } else if (hooks) {
      hooks.delete(key);
      if (hooks.size === 0)
        this.sessionHooks.delete(sessionId);
    }
  }
  async send(sessionId, cmdType, args, opts) {
    const hooks = this.sessionHooks.get(sessionId);
    let resp;
    if (!hooks || hooks.size === 0) {
      resp = await this.sendRaw(sessionId, cmdType, args, opts);
    } else {
      const list = [...hooks.values()];
      await runHooks(list, "before");
      try {
        resp = await this.sendRaw(sessionId, cmdType, args, opts);
      } finally {
        await runHooks(list, "after");
      }
    }
    if (!opts?.privileged && SLOW_MO_COMMANDS.has(cmdType)) {
      const slowMo = this.sessionSlowMo.get(sessionId);
      if (slowMo && slowMo > 0) {
        await abortableDelay(slowMo);
      }
    }
    return resp;
  }
  async sendRaw(sessionId, cmdType, args, opts) {
    if (this.closed) {
      throw new Error("DaemonSocketClient is closed");
    }
    const callSite = new Error;
    const privileged = !!opts?.privileged;
    const abortState = testAbortState();
    if (!privileged && abortState.abortedSessions.has(sessionId)) {
      return rejectOnNextTick(abortState.aborted ?? new TestAbortedError("Test was aborted after its timeout."));
    }
    if (!privileged && abortState.deadlineAt !== null && args !== null && typeof args === "object") {
      const left = Math.max(1, abortState.deadlineAt - Date.now() + DEADLINE_SLACK_MS);
      const asked = args.timeout_ms;
      if (asked === undefined && cmdType === "eval") {
        args = { ...args, timeout_ms: Math.ceil(left) };
      } else if (asked === undefined && cmdType === "locator_query") {
        args = { ...args, timeout_ms: Math.ceil(Math.min(left, 5000)) };
      } else if (typeof asked === "number" && asked > left) {
        args = { ...args, timeout_ms: Math.ceil(left) };
      }
    }
    await this.connect();
    if (!this.socket || this.socket.destroyed) {
      await this.connect();
    }
    const reqId = this.nextReqId++;
    const req = {
      protocol_version: PROTOCOL_VERSION,
      request_id: reqId,
      session_id: sessionId,
      client_pid: process.pid,
      command: args !== undefined ? { type: cmdType, args } : { type: cmdType }
    };
    const jsonBytes = Buffer.from(JSON.stringify(req), "utf8");
    const lenBuf = Buffer.allocUnsafe(4);
    lenBuf.writeUInt32LE(jsonBytes.length, 0);
    const resp = await new Promise((resolve, reject) => {
      if (this.closed || !this.socket || this.socket.destroyed) {
        reject(new Error("playrightd socket is closed"));
        return;
      }
      this.pending.set(reqId, { resolve, reject, sessionId, privileged });
      this.socket.write(Buffer.concat([lenBuf, jsonBytes]), (writeErr) => {
        if (writeErr) {
          const entry = this.pending.get(reqId);
          if (entry) {
            this.pending.delete(reqId);
            entry.reject(writeErr);
          }
        }
      });
    });
    if (resp.status === "error" && resp.error) {
      const err = new PlayRightRpcError(resp.error);
      const frames = (callSite.stack ?? "").split(`
`).slice(1).join(`
`);
      if (frames)
        err.stack = `${err.name}: ${err.message}
${frames}`;
      throw err;
    }
    return resp;
  }
  close() {
    this.closed = true;
    testAbortState().clients.delete(this);
    if (this.authPending) {
      clearTimeout(this.authPending.timer);
      const pendingAuth = this.authPending;
      this.authPending = null;
      pendingAuth.sock.destroy();
      pendingAuth.reject(new Error("DaemonSocketClient closed"));
    }
    if (this.connectingSock && !this.connectingSock.destroyed) {
      this.connectingSock.destroy();
    }
    this.connectingSock = null;
    this.buffer = Buffer.alloc(0);
    this.rejectAllPending(new Error("DaemonSocketClient closed"));
    if (this.socket && !this.socket.destroyed) {
      this.socket.end();
      this.socket.destroy();
    }
    this.socket = null;
  }
}

// src/apiCall.ts
var API_CALL_SITE = Symbol.for("playright.apiCallSite");
function state() {
  const g = globalThis;
  if (!g.__playrightApiCalls) {
    g.__playrightApiCalls = {
      calls: new AsyncLocalStorage,
      scopes: new AsyncLocalStorage,
      current: null,
      observers: new Set,
      nextCallSeq: 1
    };
  } else {
    const existing = g.__playrightApiCalls;
    if (!existing.observers)
      existing.observers = new Set;
    if (typeof existing.nextCallSeq !== "number")
      existing.nextCallSeq = 1;
  }
  return g.__playrightApiCalls;
}
function addApiCallObserver(observer) {
  state().observers.add(observer);
}
function removeApiCallObserver(observer) {
  state().observers.delete(observer);
}
function runInApiCallScope(fn) {
  const st = state();
  const scope = { pending: new Set };
  st.current = scope;
  return st.scopes.run(scope, fn);
}
function isThenable(v) {
  return (typeof v === "object" || typeof v === "function") && v !== null && typeof v.then === "function";
}
function trackApiCall(name, describeLocator, fn, target, args) {
  const st = state();
  const scope = st.scopes.getStore();
  const hasObservers = st.observers.size > 0;
  if (!scope && !hasObservers || st.calls.getStore())
    return fn();
  const call = { name, stack: "" };
  const startTime = performance.now();
  let callEvent = null;
  if (hasObservers) {
    let locatorDesc;
    try {
      locatorDesc = describeLocator?.();
    } catch {}
    callEvent = {
      callId: `call@${st.nextCallSeq++}`,
      name,
      locator: locatorDesc,
      args,
      stack: new Error().stack ?? "",
      target,
      startTime
    };
  }
  const out = st.calls.run(call, fn);
  if (!isThenable(out))
    return out;
  call.stack = callEvent ? callEvent.stack : new Error().stack ?? "";
  if (callEvent) {
    call.locator = callEvent.locator;
  } else {
    try {
      call.locator = describeLocator?.();
    } catch {}
  }
  if (scope)
    scope.pending.add(call);
  if (callEvent && st.observers.size > 0) {
    for (const obs of st.observers) {
      try {
        obs.onBefore?.(callEvent);
      } catch {}
    }
  }
  const tracked = (async () => {
    let caughtError = undefined;
    let hadError = false;
    try {
      return await out;
    } catch (err) {
      hadError = true;
      caughtError = err;
      if (err instanceof Error && !isTestAbortedError(err) && Object.isExtensible(err) && !Object.prototype.hasOwnProperty.call(err, API_CALL_SITE)) {
        Object.defineProperty(err, API_CALL_SITE, { value: call.stack, configurable: true });
      }
      throw err;
    } finally {
      if (scope)
        scope.pending.delete(call);
      if (callEvent && st.observers.size > 0) {
        const endTime = performance.now();
        for (const obs of st.observers) {
          try {
            obs.onAfter?.(callEvent, endTime, hadError ? caughtError : undefined);
          } catch {}
        }
      }
    }
  })();
  return tracked;
}
function instrumentApi(proto, prefix, describe, skip = []) {
  for (const key of Object.getOwnPropertyNames(proto)) {
    if (key === "constructor" || skip.includes(key))
      continue;
    const desc = Object.getOwnPropertyDescriptor(proto, key);
    if (!desc || typeof desc.value !== "function")
      continue;
    const original = desc.value;
    const name = `${prefix}.${key}`;
    Object.defineProperty(proto, key, {
      ...desc,
      value: function(...args) {
        return trackApiCall(name, describe ? () => describe(this) : undefined, () => original.apply(this, args), this, args);
      }
    });
  }
}
function pendingApiCall() {
  let last;
  for (const call of state().current?.pending ?? [])
    last = call;
  return last;
}

// src/audits/redact.ts
var SENSITIVE_PARAM_RE = /^(?:password|passwd|pwd|secret|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|private[_-]?key|token|auth|session[_-]?id|sig|signature)$/i;
function redactUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    if (u.username || u.password) {
      u.username = u.username ? "<redacted>" : "";
      u.password = u.password ? "<redacted>" : "";
    }
    for (const key of Array.from(u.searchParams.keys())) {
      if (SENSITIVE_PARAM_RE.test(key)) {
        u.searchParams.set(key, "<redacted>");
      }
    }
    if (u.hash && u.hash.length > 1) {
      const hashBody = u.hash.slice(1);
      if (hashBody.includes("=")) {
        const hashParams = new URLSearchParams(hashBody);
        let changed = false;
        for (const key of Array.from(hashParams.keys())) {
          if (SENSITIVE_PARAM_RE.test(key)) {
            hashParams.set(key, "<redacted>");
            changed = true;
          }
        }
        if (changed) {
          u.hash = "#" + hashParams.toString();
        }
      }
    }
    return u.toString();
  } catch {
    return rawUrl.split("?")[0].split("#")[0];
  }
}

// src/audits/a11y.ts
var IMPACT_RANK = {
  minor: 1,
  moderate: 2,
  serious: 3,
  critical: 4
};
var STANDARD_LEVELS = {
  wcag2a: new Set(["A"]),
  wcag2aa: new Set(["A", "AA"]),
  wcag21a: new Set(["A"]),
  wcag21aa: new Set(["A", "AA"]),
  wcag21aaa: new Set(["A", "AA", "AAA"])
};
async function runAccessibilityAudit(target, options = {}) {
  const standard = options.standard ?? "wcag21aa";
  const minImpact = options.minImpact ?? "moderate";
  const maxViolations = options.maxViolations ?? 0;
  const disableRules = new Set(options.disableRules ?? []);
  const include = options.include ?? [];
  const exclude = options.exclude ?? [];
  const isPageTarget = typeof target.goto === "function";
  const isAAA = standard === "wcag21aaa";
  const evalFn = (firstArg, maybeCfg) => {
    const isElement = firstArg !== null && typeof firstArg === "object" && "nodeType" in firstArg && firstArg.nodeType === 1;
    const rootEl = isElement ? firstArg : null;
    const cfg = isElement ? maybeCfg : firstArg;
    const disabled = new Set(cfg.disabled);
    const violations = [];
    const VALID_ROLES = new Set([
      "alert",
      "alertdialog",
      "application",
      "article",
      "banner",
      "blockquote",
      "button",
      "caption",
      "cell",
      "checkbox",
      "code",
      "columnheader",
      "combobox",
      "command",
      "complementary",
      "composite",
      "contentinfo",
      "definition",
      "deletion",
      "dialog",
      "directory",
      "document",
      "emphasis",
      "feed",
      "figure",
      "form",
      "generic",
      "grid",
      "gridcell",
      "group",
      "heading",
      "img",
      "input",
      "insertion",
      "landmark",
      "link",
      "list",
      "listbox",
      "listitem",
      "log",
      "main",
      "mark",
      "marquee",
      "math",
      "menu",
      "menubar",
      "menuitem",
      "menuitemcheckbox",
      "menuitemradio",
      "meter",
      "navigation",
      "none",
      "note",
      "option",
      "paragraph",
      "presentation",
      "progressbar",
      "radio",
      "radiogroup",
      "range",
      "region",
      "roletype",
      "row",
      "rowgroup",
      "rowheader",
      "scrollbar",
      "search",
      "searchbox",
      "section",
      "sectionhead",
      "select",
      "separator",
      "slider",
      "spinbutton",
      "status",
      "strong",
      "structure",
      "subscript",
      "superscript",
      "switch",
      "tab",
      "table",
      "tablist",
      "tabpanel",
      "term",
      "textbox",
      "time",
      "timer",
      "toolbar",
      "tooltip",
      "tree",
      "treegrid",
      "treeitem",
      "widget",
      "window"
    ]);
    const VALID_ARIA_ATTRS = new Set([
      "aria-activedescendant",
      "aria-atomic",
      "aria-autocomplete",
      "aria-braillelabel",
      "aria-brailleroledescription",
      "aria-busy",
      "aria-checked",
      "aria-colcount",
      "aria-colindex",
      "aria-colindextext",
      "aria-colspan",
      "aria-controls",
      "aria-current",
      "aria-describedby",
      "aria-description",
      "aria-details",
      "aria-disabled",
      "aria-dropeffect",
      "aria-errormessage",
      "aria-expanded",
      "aria-flowto",
      "aria-grabbed",
      "aria-haspopup",
      "aria-hidden",
      "aria-invalid",
      "aria-keyshortcuts",
      "aria-label",
      "aria-labelledby",
      "aria-level",
      "aria-live",
      "aria-modal",
      "aria-multiline",
      "aria-multiselectable",
      "aria-orientation",
      "aria-owns",
      "aria-placeholder",
      "aria-posinset",
      "aria-pressed",
      "aria-readonly",
      "aria-relevant",
      "aria-required",
      "aria-roledescription",
      "aria-rowcount",
      "aria-rowindex",
      "aria-rowindextext",
      "aria-rowspan",
      "aria-selected",
      "aria-setsize",
      "aria-sort",
      "aria-valuemax",
      "aria-valuemin",
      "aria-valuenow",
      "aria-valuetext"
    ]);
    const cssEsc = (v) => typeof CSS !== "undefined" && typeof CSS.escape === "function" ? CSS.escape(v) : v.replace(/([^\w-])/g, "\\$1");
    const parentOrHost = (el) => {
      if (el.parentElement)
        return el.parentElement;
      const rn = el.getRootNode();
      if (typeof ShadowRoot !== "undefined" && rn instanceof ShadowRoot) {
        return rn.host;
      }
      return null;
    };
    const scopeRootOf = (el) => {
      const rn = el.getRootNode();
      if (typeof ShadowRoot !== "undefined" && rn instanceof ShadowRoot)
        return rn;
      return document;
    };
    const styleCache = new WeakMap;
    const getStyle = (el) => {
      let s = styleCache.get(el);
      if (!s) {
        s = window.getComputedStyle(el);
        styleCache.set(el, s);
      }
      return s;
    };
    const hiddenCache = new WeakMap;
    const isHidden = (el) => {
      const cached = hiddenCache.get(el);
      if (cached !== undefined)
        return cached;
      let result = false;
      if (el.hasAttribute("hidden")) {
        result = true;
      } else {
        const s = getStyle(el);
        if (s.display === "none" || s.visibility === "hidden") {
          result = true;
        } else {
          const parent = parentOrHost(el);
          result = parent ? isHidden(parent) : false;
        }
      }
      hiddenCache.set(el, result);
      return result;
    };
    const ariaHiddenCache = new WeakMap;
    const isAriaHidden = (el) => {
      const cached = ariaHiddenCache.get(el);
      if (cached !== undefined)
        return cached;
      let result = el.getAttribute("aria-hidden") === "true";
      if (!result) {
        const parent = parentOrHost(el);
        result = parent ? isAriaHidden(parent) : false;
      }
      ariaHiddenCache.set(el, result);
      return result;
    };
    const selectorFor = (el) => {
      if (el.id)
        return `#${cssEsc(el.id)}`;
      const testId = el.getAttribute("data-testid");
      if (testId)
        return `[data-testid="${testId.replace(/\\/g, "\\\\").replace(/"/g, "\\\"")}"]`;
      const parts = [];
      let cur = el;
      for (let depth = 0;cur && depth < 4 && cur !== document.documentElement; depth++) {
        let seg = cur.tagName.toLowerCase();
        if (cur.id) {
          parts.unshift(`#${cssEsc(cur.id)}`);
          break;
        }
        const cls = (cur.getAttribute("class") ?? "").trim().split(/\s+/).filter(Boolean).slice(0, 2).map(cssEsc);
        if (cls.length)
          seg += "." + cls.join(".");
        parts.unshift(seg);
        cur = parentOrHost(cur);
      }
      return parts.join(" > ") || el.tagName.toLowerCase();
    };
    const htmlSnippet = (el) => {
      const raw = el.outerHTML || `<${el.tagName.toLowerCase()}>`;
      const single = raw.replace(/\s+/g, " ").trim();
      return single.length > 160 ? single.slice(0, 157) + "..." : single;
    };
    const visibleTextOf = (node) => {
      if (node.nodeType === Node.TEXT_NODE) {
        return node.textContent ?? "";
      }
      if (node.nodeType !== Node.ELEMENT_NODE)
        return "";
      const el = node;
      const tag = el.tagName.toLowerCase();
      if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template")
        return "";
      if (el.getAttribute("aria-hidden") === "true" || isHidden(el))
        return "";
      if (tag === "img")
        return (el.getAttribute("alt") ?? "").trim();
      let out = "";
      for (const child of Array.from(el.childNodes)) {
        out += visibleTextOf(child);
      }
      return out;
    };
    const resolveLabelledBy = (el) => {
      const ids = (el.getAttribute("aria-labelledby") ?? "").trim().split(/\s+/).filter(Boolean);
      const scope = scopeRootOf(el);
      const texts = [];
      for (const id of ids) {
        const ref = typeof scope.getElementById === "function" ? scope.getElementById(id) : scope.querySelector(`#${cssEsc(id)}`);
        if (ref) {
          const t = (ref.textContent ?? "").replace(/\s+/g, " ").trim();
          if (t)
            texts.push(t);
        }
      }
      return texts.join(" ").trim();
    };
    const accessibleName = (el) => {
      const ariaLabel = (el.getAttribute("aria-label") ?? "").trim();
      if (ariaLabel)
        return ariaLabel;
      const labelledBy = resolveLabelledBy(el);
      if (labelledBy)
        return labelledBy;
      const tag = el.tagName.toLowerCase();
      if (tag === "input") {
        const type = (el.getAttribute("type") ?? "text").toLowerCase();
        if (type === "image") {
          const alt = (el.getAttribute("alt") ?? "").trim();
          if (alt)
            return alt;
        }
        if (type === "button" || type === "submit" || type === "reset") {
          const val = (el.getAttribute("value") ?? "").trim();
          if (val)
            return val;
          if (type === "submit")
            return "Submit";
          if (type === "reset")
            return "Reset";
        }
      }
      const visText = visibleTextOf(el).replace(/\s+/g, " ").trim();
      if (visText)
        return visText;
      const svgTitle = el.querySelector("svg title");
      if (svgTitle && (svgTitle.textContent ?? "").trim())
        return (svgTitle.textContent ?? "").trim();
      const title = (el.getAttribute("title") ?? "").trim();
      if (title)
        return title;
      return "";
    };
    let colorCtx = null;
    try {
      const c = document.createElement("canvas");
      c.width = 1;
      c.height = 1;
      colorCtx = c.getContext("2d", { willReadFrequently: true });
    } catch {
      colorCtx = null;
    }
    const parseRgba = (str) => {
      const m = str.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)(?:[,/\s]+([\d.]+))?\s*\)/i);
      if (m) {
        return [
          Number(m[1]),
          Number(m[2]),
          Number(m[3]),
          m[4] !== undefined ? Number(m[4]) : 1
        ];
      }
      if (!colorCtx || !str || str === "transparent")
        return [0, 0, 0, 0];
      try {
        colorCtx.clearRect(0, 0, 1, 1);
        colorCtx.fillStyle = "#000000";
        colorCtx.fillStyle = str;
        colorCtx.fillRect(0, 0, 1, 1);
        const d = colorCtx.getImageData(0, 0, 1, 1).data;
        return [d[0], d[1], d[2], d[3] / 255];
      } catch {
        return null;
      }
    };
    const blendOver = (fg, bg) => {
      const a = Math.max(0, Math.min(1, fg[3]));
      return [
        fg[0] * a + bg[0] * (1 - a),
        fg[1] * a + bg[1] * (1 - a),
        fg[2] * a + bg[2] * (1 - a)
      ];
    };
    const effectiveOpacity = (el) => {
      let op = 1;
      let cur = el;
      while (cur) {
        const s = getStyle(cur);
        const o = parseFloat(s.opacity);
        if (!Number.isNaN(o))
          op *= Math.max(0, Math.min(1, o));
        if (op <= 0)
          return 0;
        cur = parentOrHost(cur);
      }
      return op;
    };
    const effectiveBackground = (el) => {
      const layers = [];
      let cur = el;
      while (cur) {
        const s = getStyle(cur);
        if (s.backgroundImage && s.backgroundImage !== "none") {
          return null;
        }
        const bg = parseRgba(s.backgroundColor);
        if (bg && bg[3] > 0) {
          layers.push(bg);
          if (bg[3] >= 0.999)
            break;
        }
        cur = parentOrHost(cur);
      }
      let result = [255, 255, 255];
      for (let i = layers.length - 1;i >= 0; i--) {
        result = blendOver(layers[i], result);
      }
      return result;
    };
    const relLuminance = ([r, g, b]) => {
      const toLinear = (c) => {
        const s = c / 255;
        return s <= 0.04045 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
      };
      return 0.2126 * toLinear(r) + 0.7152 * toLinear(g) + 0.0722 * toLinear(b);
    };
    const contrastRatio = (c1, c2) => {
      const l1 = relLuminance(c1);
      const l2 = relLuminance(c2);
      const lighter = Math.max(l1, l2);
      const darker = Math.min(l1, l2);
      return (lighter + 0.05) / (darker + 0.05);
    };
    const push = (ruleId, level, impact, wcag, message, el, help) => {
      if (disabled.has(ruleId))
        return;
      violations.push({
        ruleId,
        level,
        impact,
        wcag,
        message,
        selector: selectorFor(el),
        html: htmlSnippet(el),
        help
      });
    };
    const safeQueryAll = (scope, sel, label) => {
      try {
        return Array.from(scope.querySelectorAll(sel));
      } catch {
        throw new Error(`Invalid CSS selector in accessibility audit ${label}: "${sel}"`);
      }
    };
    let roots = [];
    if (rootEl) {
      if (cfg.include.length > 0) {
        for (const sel of cfg.include) {
          roots.push(...safeQueryAll(rootEl, sel, "include"));
        }
      } else {
        roots = [rootEl];
      }
    } else if (cfg.include.length > 0) {
      for (const sel of cfg.include) {
        roots.push(...safeQueryAll(document, sel, "include"));
      }
    } else if (document.documentElement) {
      roots = [document.documentElement];
    }
    const excludedSet = new Set;
    const excludeScope = rootEl ?? document;
    for (const sel of cfg.exclude) {
      for (const el of safeQueryAll(excludeScope, sel, "exclude"))
        excludedSet.add(el);
    }
    const isExcluded = (el) => {
      let cur = el;
      while (cur) {
        if (excludedSet.has(cur))
          return true;
        cur = parentOrHost(cur);
      }
      return false;
    };
    if (cfg.isPage && cfg.include.length === 0 && document.documentElement) {
      const lang = (document.documentElement.getAttribute("lang") ?? "").trim();
      if (!lang || !/^[a-zA-Z]{2,3}(?:-[a-zA-Z0-9]{1,8})*$/.test(lang)) {
        push("html-has-lang", "A", "serious", "3.1.1", "<html> element must have a valid non-empty lang attribute", document.documentElement, 'Add a valid BCP 47 language tag, e.g. <html lang="en">');
      }
      const titleText = (document.title ?? "").trim();
      if (!titleText) {
        push("document-title", "A", "serious", "2.4.2", "Document must have a non-empty <title> element", document.head || document.documentElement, "Add a descriptive <title> inside <head>");
      }
      const metaViewport = document.querySelector('meta[name="viewport" i]');
      if (metaViewport) {
        const content = (metaViewport.getAttribute("content") ?? "").toLowerCase();
        const noZoom = /user-scalable\s*=\s*(no|0)/i.test(content);
        const maxScaleMatch = content.match(/maximum-scale\s*=\s*([\d.]+)/i);
        const maxScaleTooLow = maxScaleMatch ? parseFloat(maxScaleMatch[1]) < 2 : false;
        if (noZoom || maxScaleTooLow) {
          push("meta-viewport-scalable", "AA", "critical", "1.4.4", '<meta name="viewport"> disables pinch-to-zoom', metaViewport, "Remove user-scalable=no and ensure maximum-scale is >= 2 (or omitted)");
        }
      }
    }
    const allElements = [];
    const visit = (node) => {
      if (isExcluded(node))
        return;
      allElements.push(node);
      const sr = node.shadowRoot;
      if (sr) {
        for (const child of Array.from(sr.children))
          visit(child);
      }
      for (const child of Array.from(node.children))
        visit(child);
    };
    for (const r of roots)
      visit(r);
    const activeIdsByRoot = new Map;
    let lastHeadingLevel = 0;
    let hasVisibleMainLandmark = false;
    for (const el of allElements) {
      const tag = el.tagName.toLowerCase();
      if (tag === "script" || tag === "style" || tag === "noscript" || tag === "template")
        continue;
      const id = el.getAttribute("id");
      if (id) {
        const rn = scopeRootOf(el);
        let rootMap = activeIdsByRoot.get(rn);
        if (!rootMap) {
          rootMap = new Map;
          activeIdsByRoot.set(rn, rootMap);
        }
        const arr = rootMap.get(id) ?? [];
        arr.push(el);
        rootMap.set(id, arr);
      }
      for (const attr of Array.from(el.attributes)) {
        if (attr.name.startsWith("aria-") && !VALID_ARIA_ATTRS.has(attr.name)) {
          push("aria-valid-attr", "A", "critical", "4.1.2", `Invalid ARIA attribute "${attr.name}"`, el, "Use a valid WAI-ARIA 1.2 attribute name");
        }
      }
      const roleAttr = (el.getAttribute("role") ?? "").trim();
      if (roleAttr) {
        const roles = roleAttr.split(/\s+/);
        for (const r of roles) {
          if (!VALID_ROLES.has(r)) {
            push("aria-valid-role", "A", "critical", "4.1.2", `Invalid ARIA role "${r}"`, el, "Use a valid WAI-ARIA 1.2 role value");
          }
        }
      }
      if (isHidden(el))
        continue;
      if (tag === "main" || roleAttr.split(/\s+/).includes("main")) {
        hasVisibleMainLandmark = true;
      }
      const tabIndexAttr = el.getAttribute("tabindex");
      if (tabIndexAttr !== null) {
        const ti = parseInt(tabIndexAttr, 10);
        if (!Number.isNaN(ti) && ti > 0) {
          push("tabindex-positive", "AA", "serious", "2.4.3", `Element has positive tabindex="${ti}"`, el, 'Use tabindex="0" or native DOM order instead of positive tabindex values');
        }
      }
      if (isAriaHidden(el)) {
        const isFocusableTag = tag === "button" || tag === "input" || tag === "select" || tag === "textarea" || tag === "a" && el.hasAttribute("href");
        const isDisabled = el.hasAttribute("disabled");
        const ti = tabIndexAttr !== null ? parseInt(tabIndexAttr, 10) : null;
        if (!isDisabled && isFocusableTag && ti !== -1 || ti !== null && ti >= 0) {
          push("aria-hidden-focus", "A", "serious", "4.1.2", 'Focusable element is inside an aria-hidden="true" subtree', el, 'Remove aria-hidden="true" or set tabindex="-1" on focusable descendants');
        }
        continue;
      }
      if (tag === "img" || tag === "input" && (el.getAttribute("type") ?? "").toLowerCase() === "image") {
        const isDecorative = tag === "img" && (roleAttr === "presentation" || roleAttr === "none" || el.getAttribute("alt") === "");
        const altAttr = el.getAttribute("alt");
        const hasValidAlt = altAttr !== null && altAttr.trim().length > 0;
        const hasAriaName = Boolean((el.getAttribute("aria-label") ?? "").trim()) || Boolean(resolveLabelledBy(el));
        if (!isDecorative && !hasValidAlt && !hasAriaName) {
          push("image-alt", "A", "critical", "1.1.1", `<${tag}> element is missing a non-empty alt attribute`, el, 'Add a descriptive alt="..." attribute, or alt="" if the image is purely decorative');
        }
      }
      const isInputButton = tag === "input" && ["button", "submit", "reset"].includes((el.getAttribute("type") ?? "").toLowerCase());
      if (tag === "button" || roleAttr === "button" || isInputButton) {
        if (!accessibleName(el)) {
          push("button-name", "A", "critical", "4.1.2", "Button element has no accessible name", el, "Add visible text, aria-label, or aria-labelledby to the button");
        }
      }
      if (tag === "a" && el.hasAttribute("href") || roleAttr === "link") {
        if (!accessibleName(el)) {
          push("link-name", "A", "serious", "2.4.4", "Link element has no accessible name", el, "Add descriptive link text, aria-label, or aria-labelledby");
        }
      }
      if (tag === "input" || tag === "select" || tag === "textarea") {
        const inputType = (el.getAttribute("type") ?? "text").toLowerCase();
        const skipTypes = new Set(["hidden", "submit", "reset", "button", "image"]);
        if (!(tag === "input" && skipTypes.has(inputType))) {
          const hasAriaOrTitle = Boolean((el.getAttribute("aria-label") ?? "").trim()) || Boolean(resolveLabelledBy(el)) || Boolean((el.getAttribute("title") ?? "").trim());
          const wrappingLabel = el.closest("label");
          const hasWrappingLabel = Boolean(wrappingLabel && visibleTextOf(wrappingLabel).replace(/\s+/g, " ").trim().length > 0);
          const scope = scopeRootOf(el);
          const forLabel = id ? scope.querySelector(`label[for="${cssEsc(id)}"]`) : null;
          const hasForLabel = Boolean(forLabel && visibleTextOf(forLabel).replace(/\s+/g, " ").trim().length > 0);
          if (!hasAriaOrTitle && !hasWrappingLabel && !hasForLabel) {
            push("label", "A", "critical", "1.3.1", `Form control <${tag}> has no associated label`, el, 'Associate a non-empty <label for="...">, wrap in <label>, or add aria-label');
          }
        }
      }
      if (tag === "iframe") {
        if (!accessibleName(el)) {
          push("frame-title", "A", "serious", "4.1.2", "<iframe> element is missing a title attribute", el, 'Add a concise title="..." attribute describing the iframe content');
        }
      }
      let headingLevel = null;
      const hMatch = tag.match(/^h([1-6])$/);
      if (hMatch) {
        headingLevel = parseInt(hMatch[1], 10);
      } else if (roleAttr === "heading") {
        const ariaLvl = parseInt(el.getAttribute("aria-level") ?? "2", 10);
        if (!Number.isNaN(ariaLvl) && ariaLvl >= 1 && ariaLvl <= 6)
          headingLevel = ariaLvl;
      }
      if (headingLevel !== null) {
        if (lastHeadingLevel > 0 && headingLevel > lastHeadingLevel + 1) {
          push("heading-order", "AA", "moderate", "1.3.1", `Heading level skipped from level ${lastHeadingLevel} to level ${headingLevel}`, el, `Use heading level ${lastHeadingLevel + 1} to preserve sequential heading hierarchy`);
        }
        lastHeadingLevel = headingLevel;
      }
      if (!disabled.has("color-contrast")) {
        let hasDirectText = false;
        for (const child of Array.from(el.childNodes)) {
          if (child.nodeType === Node.TEXT_NODE && (child.textContent ?? "").trim().length > 0) {
            hasDirectText = true;
            break;
          }
        }
        if (hasDirectText) {
          const rect = el.getBoundingClientRect();
          const op = effectiveOpacity(el);
          if (rect.width > 0 && rect.height > 0 && op > 0) {
            const style = getStyle(el);
            const fgRgba = parseRgba(style.color);
            const bgRgb = effectiveBackground(el);
            if (fgRgba && fgRgba[3] > 0 && bgRgb) {
              const fgWithOp = [
                fgRgba[0],
                fgRgba[1],
                fgRgba[2],
                fgRgba[3] * op
              ];
              const fgRgb = blendOver(fgWithOp, bgRgb);
              const ratio = contrastRatio(fgRgb, bgRgb);
              const fontSize = parseFloat(style.fontSize) || 16;
              const rawWeight = style.fontWeight;
              const fontWeight = rawWeight === "bold" || rawWeight === "bolder" ? 700 : parseInt(rawWeight, 10) || 400;
              const isLargeText = fontSize >= 24 || fontSize >= 18.66 && fontWeight >= 700;
              const required = cfg.isAAA ? isLargeText ? 4.5 : 7 : isLargeText ? 3 : 4.5;
              if (ratio < required) {
                push("color-contrast", cfg.isAAA ? "AAA" : "AA", "serious", cfg.isAAA ? "1.4.6" : "1.4.3", `Insufficient color contrast ${ratio.toFixed(2)}:1 (requires >= ${required.toFixed(1)}:1)`, el, "Increase foreground/background luminance contrast to meet WCAG threshold");
              }
            }
          }
        }
      }
    }
    if (cfg.isPage && cfg.include.length === 0 && document.body && !hasVisibleMainLandmark) {
      push("landmark-one-main", "AA", "moderate", "1.3.1", 'Document does not contain a visible <main> or [role="main"] landmark', document.body, "Wrap primary page content in a visible <main> element");
    }
    for (const [rn, rootMap] of activeIdsByRoot.entries()) {
      const scope = rn;
      for (const [idVal, els] of rootMap.entries()) {
        if (els.length > 1) {
          const esc = cssEsc(idVal);
          const hasInteractive = els.some((e) => {
            const t = e.tagName.toLowerCase();
            return t === "button" || t === "input" || t === "select" || t === "textarea" || t === "a" || e.hasAttribute("tabindex") || Boolean(scope.querySelector(`[aria-labelledby~="${esc}"], [aria-describedby~="${esc}"], label[for="${esc}"]`));
          });
          if (hasInteractive) {
            push("duplicate-id-active", "A", "serious", "4.1.1", `Duplicate active id="${idVal}" found (${els.length} elements in same root)`, els[1], "Ensure interactive and ARIA-referenced id attributes are unique within their root");
          }
        }
      }
    }
    return {
      violations,
      checkedNodes: allElements.length,
      url: window.location.href
    };
  };
  const evalCfg = {
    isPage: isPageTarget,
    include,
    exclude,
    disabled: Array.from(disableRules),
    isAAA
  };
  let raw;
  if (isPageTarget) {
    raw = await target.evaluate(evalFn, evalCfg);
  } else {
    raw = await target.evaluate(evalFn, evalCfg);
  }
  const allowedLevels = STANDARD_LEVELS[standard];
  const minRank = IMPACT_RANK[minImpact];
  const filtered = raw.violations.filter((v) => allowedLevels.has(v.level) && IMPACT_RANK[v.impact] >= minRank).map(({ level: _level, ...rest }) => rest);
  return {
    passed: filtered.length <= maxViolations,
    standard,
    checkedNodes: raw.checkedNodes,
    url: redactUrl(raw.url),
    violations: filtered
  };
}
function formatAccessibilityFailure(result, maxViolations = 0) {
  const lines = [
    `Accessibility audit (${result.standard}) failed with ${result.violations.length} violation(s) (max allowed: ${maxViolations}) on ${result.url}:`
  ];
  for (const v of result.violations.slice(0, 15)) {
    lines.push(`  [${v.impact.toUpperCase()}] ${v.ruleId} (WCAG ${v.wcag}) — ${v.message}`);
    lines.push(`    Selector: ${v.selector}`);
    lines.push(`    Element:  ${v.html}`);
    lines.push(`    Fix:      ${v.help}`);
  }
  if (result.violations.length > 15) {
    lines.push(`  ... and ${result.violations.length - 15} more violation(s)`);
  }
  return lines.join(`
`);
}

// src/audits/perf.ts
async function runPerformanceBudget(page, budget) {
  const rawMetrics = await page.evaluate(async () => {
    const nav = performance.getEntriesByType("navigation")[0];
    const paints = performance.getEntriesByType("paint");
    const fcpEntry = paints.find((p) => p.name === "first-contentful-paint");
    const resources = performance.getEntriesByType("resource");
    let totalTransferBytes = nav && typeof nav.transferSize === "number" ? nav.transferSize : 0;
    let scriptBytes = 0;
    for (const r of resources) {
      const sz = typeof r.transferSize === "number" && r.transferSize > 0 ? r.transferSize : typeof r.encodedBodySize === "number" ? r.encodedBodySize : 0;
      totalTransferBytes += sz;
      if (r.initiatorType === "script" || /\.m?js(?:\?|$)/i.test(r.name)) {
        scriptBytes += sz;
      }
    }
    const supportedTypes = typeof PerformanceObserver !== "undefined" && Array.isArray(PerformanceObserver.supportedEntryTypes) ? PerformanceObserver.supportedEntryTypes : [];
    const collectBuffered = (type) => new Promise((resolve) => {
      if (typeof PerformanceObserver === "undefined" || !supportedTypes.includes(type)) {
        resolve(null);
        return;
      }
      const entries = [];
      try {
        const obs = new PerformanceObserver((list) => {
          entries.push(...list.getEntries());
        });
        obs.observe({ type, buffered: true });
        setTimeout(() => {
          try {
            obs.disconnect();
          } catch {}
          resolve(entries);
        }, 30);
      } catch {
        resolve(null);
      }
    });
    const [lcpEntries, clsEntries] = await Promise.all([
      collectBuffered("largest-contentful-paint"),
      collectBuffered("layout-shift")
    ]);
    const lcpMs = lcpEntries && lcpEntries.length > 0 ? Math.round(lcpEntries[lcpEntries.length - 1].startTime) : null;
    let cls = null;
    if (clsEntries !== null) {
      let maxSession = 0;
      let curSession = 0;
      let sessionStart = 0;
      let prevTime = 0;
      for (const entry of clsEntries) {
        if (entry.hadRecentInput || typeof entry.value !== "number")
          continue;
        if (curSession === 0 || entry.startTime - prevTime > 1000 || entry.startTime - sessionStart > 5000) {
          curSession = entry.value;
          sessionStart = entry.startTime;
        } else {
          curSession += entry.value;
        }
        prevTime = entry.startTime;
        if (curSession > maxSession)
          maxSession = curSession;
      }
      cls = Number(maxSession.toFixed(4));
    }
    const trackedLongTasks = window.__playrightLongTasks;
    const longTaskCount = typeof trackedLongTasks === "number" ? trackedLongTasks : null;
    const mem = performance.memory;
    const jsHeapBytes = mem && typeof mem.usedJSHeapSize === "number" ? Math.round(mem.usedJSHeapSize) : null;
    const ttfbMs = nav && typeof nav.responseStart === "number" && nav.responseStart > 0 ? Math.max(0, Math.round(nav.responseStart)) : null;
    const domContentLoadedMs = nav && typeof nav.domContentLoadedEventEnd === "number" && nav.domContentLoadedEventEnd > 0 ? Math.max(0, Math.round(nav.domContentLoadedEventEnd)) : null;
    const loadMs = nav && typeof nav.loadEventEnd === "number" && nav.loadEventEnd > 0 ? Math.max(0, Math.round(nav.loadEventEnd)) : null;
    return {
      url: window.location.href,
      ttfbMs,
      fcpMs: fcpEntry ? Math.round(fcpEntry.startTime) : null,
      lcpMs,
      cls,
      domContentLoadedMs,
      loadMs,
      totalTransferBytes: Math.round(totalTransferBytes),
      scriptBytes: Math.round(scriptBytes),
      requestCount: resources.length + (nav ? 1 : 0),
      longTaskCount,
      jsHeapBytes
    };
  });
  const metrics = {
    ...rawMetrics,
    url: redactUrl(rawMetrics.url)
  };
  const breaches = [];
  const check = (metric, actual, limit, unit) => {
    if (limit === undefined || actual === null)
      return;
    if (actual > limit) {
      breaches.push({ metric, actual, budget: limit, unit });
    }
  };
  check("lcpMs", metrics.lcpMs, budget.lcpMs, "ms");
  check("cls", metrics.cls, budget.cls, "");
  check("fcpMs", metrics.fcpMs, budget.fcpMs, "ms");
  check("ttfbMs", metrics.ttfbMs, budget.ttfbMs, "ms");
  check("domContentLoadedMs", metrics.domContentLoadedMs, budget.domContentLoadedMs, "ms");
  check("loadMs", metrics.loadMs, budget.loadMs, "ms");
  check("totalTransferBytes", metrics.totalTransferBytes, budget.totalTransferBytes, "B");
  check("scriptBytes", metrics.scriptBytes, budget.scriptBytes, "B");
  check("requestCount", metrics.requestCount, budget.requestCount, "");
  check("longTaskCount", metrics.longTaskCount, budget.longTaskCount, "");
  check("jsHeapBytes", metrics.jsHeapBytes, budget.jsHeapBytes, "B");
  return {
    passed: breaches.length === 0,
    metrics,
    breaches
  };
}
function formatPerformanceFailure(result) {
  const lines = [
    `Performance budget exceeded (${result.breaches.length} metric(s)) on ${result.metrics.url}:`
  ];
  for (const b of result.breaches) {
    lines.push(`  - ${b.metric}: ${b.actual}${b.unit} (budget: <= ${b.budget}${b.unit})`);
  }
  return lines.join(`
`);
}

// src/audits/security.ts
var SEVERITY_RANK = {
  low: 1,
  medium: 2,
  high: 3,
  critical: 4
};
async function runSecurityAudit(page, options = {}) {
  const failOnSeverity = options.failOnSeverity ?? "high";
  const allowHttpLocalhost = options.allowHttpLocalhost ?? true;
  const allowedThirdPartyHosts = (options.allowedThirdPartyHosts ?? []).map((h) => h.toLowerCase());
  const disableChecks = new Set(options.disableChecks ?? []);
  const domScan = await page.evaluate((cfg) => {
    const disabled = new Set(cfg.disabled);
    const findings = [];
    const href = window.location.href;
    const proto = window.location.protocol;
    const host = window.location.hostname.toLowerCase();
    const isLocalhost = host === "localhost" || host === "127.0.0.1" || host === "::1" || host.endsWith(".localhost");
    const stripQuery = (raw) => raw.split("?")[0].split("#")[0].slice(0, 120);
    const add = (ruleId, severity, message, location, help) => {
      if (disabled.has(ruleId))
        return;
      findings.push({ ruleId, severity, message, location, help });
    };
    const SECRET_PATTERNS = [
      { name: "Stripe live key", re: /\bsk_live_[A-Za-z0-9]{16,}\b/ },
      { name: "GitHub token", re: /\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b/ },
      { name: "AWS access key", re: /\bAKIA[0-9A-Z]{16}\b/ },
      { name: "Private key block", re: /-----BEGIN [A-Z ]*PRIVATE KEY-----/ },
      { name: "Slack token", re: /\bxox[baprs]-[A-Za-z0-9-]{10,}\b/ }
    ];
    const scanStorage = (getter, label) => {
      try {
        const store = getter();
        if (!store)
          return;
        for (let i = 0;i < store.length; i++) {
          const k = store.key(i);
          if (!k)
            continue;
          const v = store.getItem(k) ?? "";
          for (const pat of SECRET_PATTERNS) {
            if (pat.re.test(v)) {
              add("secret-in-storage", "critical", `Potential ${pat.name} stored in ${label}["${k}"]`, `${label}.${k}`, "Never persist long-lived secret keys in browser storage; keep secrets server-side or in HttpOnly cookies");
              break;
            }
          }
        }
      } catch {}
    };
    scanStorage(() => window.localStorage, "localStorage");
    scanStorage(() => window.sessionStorage, "sessionStorage");
    try {
      const u = new URL(href);
      const sensitiveKeys = new Set([
        "password",
        "passwd",
        "pwd",
        "secret",
        "api_key",
        "apikey",
        "access_token",
        "refresh_token",
        "id_token",
        "private_key",
        "token"
      ]);
      for (const [k, v] of u.searchParams.entries()) {
        if (sensitiveKeys.has(k.toLowerCase()) && v.trim().length > 0) {
          add("secret-in-url", "high", `Sensitive query parameter "${k}" exposed in URL`, `${u.origin}${u.pathname}?${k}=<redacted>`, "Move credentials and tokens out of URL query parameters into Authorization headers or POST bodies");
        }
      }
      if (u.hash && u.hash.includes("=")) {
        const hashParams = new URLSearchParams(u.hash.slice(1));
        for (const [k, v] of hashParams.entries()) {
          if (sensitiveKeys.has(k.toLowerCase()) && v.trim().length > 0) {
            add("secret-in-url", "high", `Sensitive hash parameter "${k}" exposed in URL fragment`, `${u.origin}${u.pathname}#${k}=<redacted>`, "Use Authorization Code + PKCE instead of returning tokens in URL fragments");
          }
        }
      }
    } catch {}
    if (proto === "https:") {
      const seenMixed = new Set;
      const subresources = document.querySelectorAll('script[src], iframe[src], img[src], video[src], audio[src], source[src], link[rel~="stylesheet"][href], link[rel~="preload"][href]');
      subresources.forEach((el) => {
        const attr = el.hasAttribute("src") ? "src" : "href";
        const val = (el.getAttribute(attr) ?? "").trim();
        if (/^http:\/\//i.test(val)) {
          const loc = stripQuery(val);
          if (!seenMixed.has(loc)) {
            seenMixed.add(loc);
            add("mixed-content", "high", `Insecure http:// subresource loaded on HTTPS page (<${el.tagName.toLowerCase()} ${attr}>)`, loc, "Serve all subresources over https://");
          }
        }
      });
      const perfRes = performance.getEntriesByType("resource");
      for (const r of perfRes) {
        if (/^http:\/\//i.test(r.name)) {
          const loc = stripQuery(r.name);
          if (!seenMixed.has(loc)) {
            seenMixed.add(loc);
            add("mixed-content", "high", `Insecure http:// network resource (${r.initiatorType || "resource"}) loaded on HTTPS page`, loc, "Serve all XHR, fetch, and subresource URLs over https://");
          }
        }
      }
    }
    document.querySelectorAll("a[target][href]").forEach((a) => {
      if ((a.getAttribute("target") ?? "").toLowerCase() !== "_blank")
        return;
      const hrefAttr = (a.getAttribute("href") ?? "").trim();
      let isCrossOrigin = false;
      try {
        const parsed = new URL(hrefAttr, href);
        isCrossOrigin = parsed.origin !== window.location.origin;
      } catch {
        isCrossOrigin = false;
      }
      if (isCrossOrigin) {
        const rel = (a.getAttribute("rel") ?? "").toLowerCase().split(/\s+/);
        if (!rel.includes("noopener") && !rel.includes("noreferrer")) {
          add("unsafe-target-blank", "medium", 'Cross-origin link with target="_blank" is missing rel="noopener" or rel="noreferrer"', stripQuery(hrefAttr), 'Add rel="noopener noreferrer" to cross-origin target="_blank" links');
        }
      }
    });
    if (!disabled.has("inline-event-handlers")) {
      let inlineCount = 0;
      let firstTag = "";
      const all = document.querySelectorAll("*");
      for (const el of Array.from(all)) {
        for (const attr of Array.from(el.attributes)) {
          if (attr.name.length > 2 && attr.name.startsWith("on")) {
            inlineCount++;
            if (!firstTag)
              firstTag = `${el.tagName.toLowerCase()}[${attr.name}]`;
          }
        }
      }
      if (inlineCount > 0) {
        add("inline-event-handlers", "low", `Found ${inlineCount} inline DOM event handler attribute(s) (blocks strict CSP)`, firstTag, "Replace inline on* attributes with addEventListener() so script-src can drop unsafe-inline");
      }
    }
    const pwdInputs = document.querySelectorAll('input[type="password"]');
    if (pwdInputs.length > 0 && proto === "http:" && !(cfg.allowHttpLocalhost && isLocalhost)) {
      add("password-over-http", "high", "Password input rendered on an unencrypted http:// page", stripQuery(href), "Serve pages with password inputs over HTTPS");
    }
    if (cfg.allowedThirdPartyHosts.length > 0) {
      const allowed = new Set(cfg.allowedThirdPartyHosts);
      const seen = new Set;
      const resources = performance.getEntriesByType("resource");
      for (const r of resources) {
        try {
          const u = new URL(r.name);
          const rHost = u.hostname.toLowerCase();
          if (rHost && rHost !== host && !allowed.has(rHost) && !seen.has(rHost)) {
            seen.add(rHost);
            add("unapproved-third-party", "medium", `Request sent to unapproved third-party host "${rHost}"`, stripQuery(r.name), "Add trusted hosts to allowedThirdPartyHosts or remove the third-party request");
          }
        } catch {}
      }
    }
    return { findings, url: href, proto, isLocalhost };
  }, {
    allowHttpLocalhost,
    allowedThirdPartyHosts,
    disabled: Array.from(disableChecks)
  });
  const findings = [...domScan.findings];
  if (!disableChecks.has("insecure-cookie") && (domScan.proto === "http:" || domScan.proto === "https:")) {
    try {
      const cookies = await page.context().cookies([domScan.url]);
      const authCookieRe = /(?:session|sid|token|auth|jwt)/i;
      const csrfCookieRe = /(?:csrf|xsrf)/i;
      for (const c of cookies) {
        const isCsrf = csrfCookieRe.test(c.name);
        if (!authCookieRe.test(c.name) && !isCsrf)
          continue;
        const missing = [];
        if (!isCsrf && !c.httpOnly)
          missing.push("HttpOnly");
        if (domScan.proto === "https:" && !c.secure)
          missing.push("Secure");
        if (!c.sameSite || c.sameSite === "None") {
          if (domScan.proto === "https:" || !allowHttpLocalhost || !domScan.isLocalhost) {
            missing.push("SameSite=Lax|Strict");
          }
        }
        if (missing.length > 0) {
          const sev = !isCsrf && !c.httpOnly ? "high" : "medium";
          findings.push({
            ruleId: "insecure-cookie",
            severity: sev,
            message: `Auth-like cookie "${c.name}" is missing ${missing.join(", ")}`,
            location: `cookie:${c.name}`,
            help: "Set HttpOnly (for session cookies), Secure (on HTTPS), and SameSite=Lax or Strict"
          });
        }
      }
    } catch {}
  }
  const threshold = SEVERITY_RANK[failOnSeverity];
  const failing = findings.filter((f) => SEVERITY_RANK[f.severity] >= threshold);
  return {
    passed: failing.length === 0,
    url: redactUrl(domScan.url),
    findings
  };
}
function formatSecurityFailure(result, failOnSeverity = "high") {
  const threshold = SEVERITY_RANK[failOnSeverity];
  const failing = result.findings.filter((f) => SEVERITY_RANK[f.severity] >= threshold);
  const lines = [
    `Security audit failed with ${failing.length} finding(s) at severity >= ${failOnSeverity} on ${result.url}:`
  ];
  for (const f of failing.slice(0, 15)) {
    lines.push(`  [${f.severity.toUpperCase()}] ${f.ruleId} — ${f.message}`);
    lines.push(`    Location: ${f.location}`);
    lines.push(`    Fix:      ${f.help}`);
  }
  return lines.join(`
`);
}

// src/audits/index.ts
var VALID_AUDIT_TOKENS = new Set([
  "all",
  "a11y",
  "accessibility",
  "perf",
  "performance",
  "security",
  "sec"
]);
var DEFAULT_PERF_BUDGET = {
  lcpMs: 2500,
  cls: 0.1,
  fcpMs: 1800,
  totalTransferBytes: 3000000
};
function resolveAuditConfig(useAudit, envAudit) {
  const tokens = (envAudit ?? "").split(",").map((s) => s.trim().toLowerCase()).filter(Boolean);
  for (const tok of tokens) {
    if (!VALID_AUDIT_TOKENS.has(tok)) {
      throw new Error(`Unknown --audit gate "${tok}". Valid gates: a11y, perf, security, all`);
    }
  }
  if (!useAudit && tokens.length === 0)
    return;
  const merged = { ...useAudit ?? {} };
  const enableAll = tokens.includes("all");
  if (enableAll || tokens.includes("a11y") || tokens.includes("accessibility")) {
    if (!merged.a11y)
      merged.a11y = {};
  }
  if (enableAll || tokens.includes("perf") || tokens.includes("performance")) {
    if (!merged.perf || Object.keys(merged.perf).length === 0) {
      merged.perf = { ...DEFAULT_PERF_BUDGET };
    }
  }
  if (enableAll || tokens.includes("security") || tokens.includes("sec")) {
    if (!merged.security)
      merged.security = {};
  }
  if (!merged.a11y && !merged.perf && !merged.security)
    return;
  return merged;
}
async function runConfiguredAudits(page, config) {
  const mode = config.mode ?? "fail";
  const failures = [];
  let a11y;
  let perf;
  let security;
  if (config.a11y) {
    const opts = config.a11y === true ? {} : config.a11y;
    a11y = await runAccessibilityAudit(page, opts);
    if (!a11y.passed) {
      failures.push(formatAccessibilityFailure(a11y, opts.maxViolations ?? 0));
    }
  }
  if (config.perf) {
    const budget = config.perf;
    perf = await runPerformanceBudget(page, budget);
    if (!perf.passed) {
      failures.push(formatPerformanceFailure(perf));
    }
  }
  if (config.security) {
    const opts = config.security === true ? {} : config.security;
    security = await runSecurityAudit(page, opts);
    if (!security.passed) {
      failures.push(formatSecurityFailure(security, opts.failOnSeverity ?? "high"));
    }
  }
  return {
    passed: failures.length === 0,
    mode,
    a11y,
    perf,
    security,
    failures
  };
}

// src/mock-vault.ts
import { createHash, randomUUID } from "node:crypto";
import fsSync from "node:fs";
import fs2 from "node:fs/promises";
import path from "node:path";
var DEFAULT_VOLATILE_QUERY_PARAMS = new Set([
  "_",
  "t",
  "ts",
  "timestamp",
  "nonce",
  "state",
  "cb",
  "cachebust",
  "cache_bust",
  "requestid",
  "request_id",
  "correlationid",
  "correlation_id",
  "traceid",
  "trace_id",
  "x-request-id"
]);
var DEFAULT_VOLATILE_BODY_FIELDS = new Set([
  "timestamp",
  "createdat",
  "updatedat",
  "created_at",
  "updated_at",
  "nonce",
  "requestid",
  "request_id",
  "correlationid",
  "correlation_id",
  "idempotencykey",
  "idempotency_key",
  "clienttimestamp",
  "client_timestamp"
]);
var SENSITIVE_HEADERS = new Set([
  "authorization",
  "proxy-authorization",
  "cookie",
  "set-cookie",
  "x-api-key",
  "x-auth-token",
  "x-csrf-token",
  "x-xsrf-token",
  "x-session-token",
  "x-access-token",
  "api-key"
]);
var SENSITIVE_BODY_KEYS = new Set([
  "password",
  "passwd",
  "pwd",
  "secret",
  "token",
  "access_token",
  "accesstoken",
  "refresh_token",
  "refreshtoken",
  "id_token",
  "idtoken",
  "api_key",
  "apikey",
  "private_key",
  "privatekey",
  "client_secret",
  "clientsecret",
  "credit_card",
  "creditcard",
  "card_number",
  "cardnumber",
  "cvv",
  "ssn"
]);
var UUID_RE = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
var ISO_TS_RE = /\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})\b/g;
var EPOCH_MS_RE = /\b1[5-9]\d{11}\b/g;
var INLINE_SECRET_PATTERNS = [
  /eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}/g,
  /\b(?:sk_live_|sk_test_|rk_live_)[A-Za-z0-9_]{8,}\b/g,
  /\b(?:ghp_|gho_|github_pat_)[A-Za-z0-9_]{12,}\b/g,
  /\bAIza[0-9A-Za-z_-]{20,}\b/g,
  /\bxox[baprs]-[0-9A-Za-z-]{10,}\b/g,
  /-----BEGIN(?: RSA)? PRIVATE KEY-----[\s\S]*?-----END(?: RSA)? PRIVATE KEY-----/g
];
var BEARER_RE = /\bBearer\s+(?!<redacted>)[A-Za-z0-9._~+/=-]{8,}/g;
var STRIP_RESPONSE_HEADERS = new Set([
  "content-encoding",
  "content-length",
  "transfer-encoding",
  "connection"
]);
function resolveMockConfig(useMock, envMode, envDir) {
  const base = typeof useMock === "string" ? { mode: useMock } : useMock && typeof useMock === "object" ? { ...useMock } : {};
  const rawMode = (envMode?.trim() || base.mode || "").toLowerCase();
  if (!rawMode || rawMode === "off") {
    return;
  }
  if (rawMode !== "record" && rawMode !== "replay" && rawMode !== "auto") {
    throw new Error(`Invalid mock mode "${rawMode}". Expected one of: record, replay, auto, off`);
  }
  const dir = (envDir?.trim() || base.dir?.trim() || ".playright/mocks").trim();
  return {
    mode: rawMode,
    dir,
    url: base.url,
    filter: base.filter === "all" ? "all" : "api",
    strict: base.strict ?? true,
    ignoreQueryParams: Array.isArray(base.ignoreQueryParams) ? base.ignoreQueryParams : [],
    ignoreBodyFields: Array.isArray(base.ignoreBodyFields) ? base.ignoreBodyFields : []
  };
}
function normalizeVolatileString(value) {
  return value.replace(UUID_RE, "<uuid>").replace(ISO_TS_RE, "<timestamp>").replace(EPOCH_MS_RE, "<epoch>");
}
function canonicalizeUrl(rawUrl, extraIgnoreParams = []) {
  const ignore = new Set(DEFAULT_VOLATILE_QUERY_PARAMS);
  for (const p of extraIgnoreParams) {
    ignore.add(p.toLowerCase());
  }
  const safeUrl = redactUrl(rawUrl);
  let parsed;
  try {
    parsed = new URL(safeUrl);
  } catch {
    return redactInlineSecrets(normalizeVolatileString(safeUrl));
  }
  const host = parsed.hostname === "localhost" || parsed.hostname === "127.0.0.1" || parsed.hostname === "[::1]" ? "localhost" : parsed.host.toLowerCase();
  const pathname = redactInlineSecrets(normalizeVolatileString(parsed.pathname));
  const keptParams = [];
  for (const [k, v] of parsed.searchParams.entries()) {
    if (ignore.has(k.toLowerCase()))
      continue;
    keptParams.push([k, redactInlineSecrets(normalizeVolatileString(v))]);
  }
  keptParams.sort((a, b) => a[0] === b[0] ? a[1].localeCompare(b[1]) : a[0].localeCompare(b[0]));
  const qs = keptParams.length > 0 ? `?${keptParams.map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`).join("&")}` : "";
  return `${host}${pathname}${qs}`;
}
function canonicalizeJsonValue(val, ignoreFields) {
  if (val === null || val === undefined)
    return val;
  if (typeof val === "string")
    return normalizeVolatileString(val);
  if (typeof val !== "object")
    return val;
  if (Array.isArray(val)) {
    return val.map((item) => canonicalizeJsonValue(item, ignoreFields));
  }
  const obj = val;
  const sorted = {};
  for (const key of Object.keys(obj).sort()) {
    if (ignoreFields.has(key.toLowerCase())) {
      sorted[key] = "<volatile>";
    } else {
      sorted[key] = canonicalizeJsonValue(obj[key], ignoreFields);
    }
  }
  return sorted;
}
function canonicalizeBody(rawBody, extraIgnoreFields = []) {
  if (!rawBody)
    return;
  const ignore = new Set(DEFAULT_VOLATILE_BODY_FIELDS);
  for (const f of extraIgnoreFields) {
    ignore.add(f.toLowerCase());
  }
  let canonicalText;
  try {
    const parsed = JSON.parse(rawBody);
    canonicalText = JSON.stringify(canonicalizeJsonValue(parsed, ignore));
  } catch {
    canonicalText = normalizeVolatileString(rawBody);
  }
  const hash = createHash("sha256").update(canonicalText).digest("hex").slice(0, 16);
  return { hash, canonicalText };
}
function buildMockKey(method, rawUrl, rawBody, options) {
  const m = method.toUpperCase();
  const canonicalUrl = canonicalizeUrl(rawUrl, options?.ignoreQueryParams);
  const body = canonicalizeBody(rawBody, options?.ignoreBodyFields);
  const key = body ? `${m} ${canonicalUrl}#${body.hash}` : `${m} ${canonicalUrl}`;
  return { key, canonicalUrl, bodyHash: body?.hash };
}
function redactHeaders(headers) {
  const out = {};
  for (const key of Object.keys(headers).sort((a, b) => a.toLowerCase().localeCompare(b.toLowerCase()))) {
    const kl = key.toLowerCase();
    if (SENSITIVE_HEADERS.has(kl)) {
      out[kl] = "<redacted>";
    } else {
      out[kl] = redactInlineSecrets(headers[key]);
    }
  }
  return out;
}
var INLINE_JSON_SECRET_KV_RE = /("(?:password|passwd|pwd|secret|token|api_key|apiKey|access_token|accessToken|refresh_token|refreshToken|cvv|ssn|credit_card|creditCard|card_number|cardNumber|authorization|private_key|privateKey|client_secret|clientSecret|cookie)"\s*:\s*")((?:\\.|[^"\\])*)(")/gi;
var INLINE_JSON_SECRET_NUM_RE = /("(?:cvv|ssn|credit_card|creditCard|card_number|cardNumber|pin)"\s*:\s*)(-?\d+(?:\.\d+)?)/gi;
function redactInlineSecrets(text) {
  let out = text.replace(BEARER_RE, "Bearer <redacted>");
  for (const re of INLINE_SECRET_PATTERNS) {
    out = out.replace(re, "<redacted>");
  }
  out = out.replace(INLINE_JSON_SECRET_KV_RE, "$1<redacted>$3");
  out = out.replace(INLINE_JSON_SECRET_NUM_RE, '$1"<redacted>"');
  return out;
}
function redactJsonValue(val) {
  if (val === null || val === undefined)
    return val;
  if (typeof val === "string")
    return redactInlineSecrets(val);
  if (typeof val !== "object")
    return val;
  if (Array.isArray(val))
    return val.map(redactJsonValue);
  const obj = val;
  const out = {};
  for (const key of Object.keys(obj)) {
    if (SENSITIVE_BODY_KEYS.has(key.toLowerCase())) {
      out[key] = "<redacted>";
    } else {
      out[key] = redactJsonValue(obj[key]);
    }
  }
  return out;
}
function redactBodyText(text, contentType) {
  if (!text)
    return text;
  const ct = (contentType || "").toLowerCase();
  const trimmed = text.trimStart();
  if (ct.includes("json") || trimmed.startsWith("{") || trimmed.startsWith("[")) {
    try {
      const parsed = JSON.parse(text);
      return JSON.stringify(redactJsonValue(parsed));
    } catch {}
  }
  if (ct.includes("form-urlencoded")) {
    const params = new URLSearchParams(text);
    const out = new URLSearchParams;
    for (const [k, v] of params.entries()) {
      if (SENSITIVE_BODY_KEYS.has(k.toLowerCase())) {
        out.append(k, "<redacted>");
      } else {
        out.append(k, redactInlineSecrets(v));
      }
    }
    return out.toString();
  }
  return redactInlineSecrets(text);
}
function vaultFileNameForTest(testId) {
  const hash = createHash("sha256").update(testId).digest("hex").slice(0, 8);
  const slug = testId.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 64) || "test";
  return `${slug}-${hash}.mock.json`;
}
function isTextContentType(ct) {
  const lower = ct.toLowerCase();
  return !lower || lower.startsWith("text/") || lower.includes("json") || lower.includes("xml") || lower.includes("javascript") || lower.includes("ecmascript") || lower.includes("form-urlencoded") || lower.includes("graphql");
}

class MockVaultSession {
  vaultPath;
  effectiveMode;
  testId;
  config;
  recordedEntries = [];
  replayIndex = new Map;
  replayCursor = new Map;
  flushed = false;
  misses = [];
  constructor(vaultPath, effectiveMode, testId, config, loaded) {
    this.vaultPath = vaultPath;
    this.effectiveMode = effectiveMode;
    this.testId = testId;
    this.config = config;
    if (loaded) {
      for (const entry of loaded.entries) {
        const list = this.replayIndex.get(entry.key) ?? [];
        list.push(entry);
        this.replayIndex.set(entry.key, list);
      }
    }
  }
  static async attach(context, testId, cwd, config) {
    const dir = path.isAbsolute(config.dir) ? config.dir : path.resolve(cwd, config.dir);
    const vaultPath = path.join(dir, vaultFileNameForTest(testId));
    let effectiveMode;
    let loaded;
    const loadVaultFile = async () => {
      const st = await fs2.lstat(vaultPath);
      if (st.isSymbolicLink() || !st.isFile()) {
        throw new Error(`Refusing to load non-regular or symlinked mock vault at ${vaultPath}`);
      }
      const raw = await fs2.readFile(vaultPath, "utf8");
      try {
        return JSON.parse(raw);
      } catch (err) {
        throw new Error(`Failed to parse PlayRight Mock Vault at ${vaultPath}: ${err instanceof Error ? err.message : String(err)}`);
      }
    };
    if (config.mode === "record") {
      effectiveMode = "record";
    } else if (config.mode === "replay") {
      effectiveMode = "replay";
      if (fsSync.existsSync(vaultPath)) {
        loaded = await loadVaultFile();
      } else if (config.strict) {
        throw new Error(`PlayRight Mock Vault not found for "${testId}" at ${vaultPath}. Record it first with --mock=record or --mock=auto.`);
      }
    } else {
      if (fsSync.existsSync(vaultPath)) {
        effectiveMode = "replay";
        loaded = await loadVaultFile();
      } else {
        effectiveMode = "record";
      }
    }
    const session = new MockVaultSession(vaultPath, effectiveMode, testId, config, loaded);
    const pattern = config.url ?? "**/*";
    await context.route(pattern, (route, request) => session.handleRoute(route, request));
    return session;
  }
  shouldIntercept(request) {
    if (this.config.filter === "all")
      return true;
    const rt = request.resourceType();
    return rt === "fetch" || rt === "xhr";
  }
  async handleRoute(route, request) {
    if (!this.shouldIntercept(request)) {
      await route.continue();
      return;
    }
    const method = request.method();
    const rawUrl = request.url();
    const rawBody = request.postData();
    const { key, canonicalUrl, bodyHash } = buildMockKey(method, rawUrl, rawBody, {
      ignoreQueryParams: this.config.ignoreQueryParams,
      ignoreBodyFields: this.config.ignoreBodyFields
    });
    if (this.effectiveMode === "replay") {
      const bucket = this.replayIndex.get(key);
      if (bucket && bucket.length > 0) {
        const cursor = this.replayCursor.get(key) ?? 0;
        const entry = bucket[Math.min(cursor, bucket.length - 1)];
        this.replayCursor.set(key, cursor + 1);
        const bodyBuf = entry.response.bodyEncoding === "base64" ? Buffer.from(entry.response.body, "base64") : Buffer.from(entry.response.body, "utf8");
        const replayHeaders = {};
        for (const [hk, hv] of Object.entries(entry.response.headers)) {
          if (hv === "<redacted>")
            continue;
          if (!STRIP_RESPONSE_HEADERS.has(hk.toLowerCase())) {
            replayHeaders[hk] = hv;
          }
        }
        await route.fulfill({
          status: entry.response.status,
          headers: replayHeaders,
          body: bodyBuf
        });
        return;
      }
      this.misses.push(key);
      if (this.config.strict) {
        await route.fulfill({
          status: 502,
          contentType: "application/json",
          body: JSON.stringify({
            error: "PlayRight Mock Vault miss",
            key,
            vault: this.vaultPath
          })
        });
      } else {
        await route.continue();
      }
      return;
    }
    let liveStatus;
    let liveHeaders;
    let liveBodyBuf;
    try {
      const apiResponse = await route.fetch();
      liveStatus = apiResponse.status();
      liveHeaders = apiResponse.headers();
      liveBodyBuf = await apiResponse.body();
    } catch {
      await route.abort().catch(() => {});
      return;
    }
    const contentType = liveHeaders["content-type"] || liveHeaders["Content-Type"] || "";
    let storedBody;
    let bodyEncoding;
    if (isTextContentType(contentType)) {
      storedBody = redactBodyText(liveBodyBuf.toString("utf8"), contentType);
      bodyEncoding = "utf8";
    } else {
      storedBody = liveBodyBuf.toString("base64");
      bodyEncoding = "base64";
    }
    const reqHeaders = await request.allHeaders().catch(() => request.headers());
    const redactedPreview = rawBody ? redactBodyText(rawBody, reqHeaders["content-type"]).slice(0, 2048) : undefined;
    this.recordedEntries.push({
      key,
      request: {
        method: method.toUpperCase(),
        url: redactUrl(rawUrl),
        canonicalUrl,
        headers: redactHeaders(reqHeaders),
        ...bodyHash ? { bodyHash } : {},
        ...redactedPreview ? { bodyPreview: redactedPreview } : {}
      },
      response: {
        status: liveStatus,
        headers: redactHeaders(liveHeaders),
        body: storedBody,
        bodyEncoding
      }
    });
    const fulfillHeaders = {};
    for (const [hk, hv] of Object.entries(liveHeaders)) {
      if (!STRIP_RESPONSE_HEADERS.has(hk.toLowerCase())) {
        fulfillHeaders[hk] = hv;
      }
    }
    await route.fulfill({
      status: liveStatus,
      headers: fulfillHeaders,
      body: liveBodyBuf
    });
  }
  async flush() {
    if (this.flushed || this.effectiveMode !== "record")
      return;
    this.flushed = true;
    const dir = path.dirname(this.vaultPath);
    await fs2.mkdir(dir, { recursive: true });
    const payload = {
      version: 1,
      testId: this.testId,
      recordedAt: new Date().toISOString(),
      entries: this.recordedEntries
    };
    const json = JSON.stringify(payload, null, 2);
    const tmp = `${this.vaultPath}.tmp.${process.pid}.${randomUUID()}`;
    try {
      await fs2.writeFile(tmp, json, { encoding: "utf8", mode: 384, flag: "wx" });
      await fs2.chmod(tmp, 384).catch(() => {});
      await fs2.rename(tmp, this.vaultPath);
    } catch (err) {
      await fs2.unlink(tmp).catch(() => {});
      throw err;
    }
  }
}

// src/expect.ts
import assert from "node:assert/strict";
import fs9 from "node:fs";
import { STATUS_CODES } from "node:http";
import path8 from "node:path";

// src/ariaTemplate.ts
function unshiftAriaTemplate(snapshot) {
  const lines = snapshot.split(/\r\n|\n|\r/);
  let start = 0;
  while (start < lines.length && !lines[start].trim())
    start++;
  let end = lines.length;
  while (end > start && !lines[end - 1].trim())
    end--;
  const trimmed = lines.slice(start, end);
  if (!trimmed.length)
    return "";
  let prefix = Infinity;
  for (const line of trimmed) {
    if (!line.trim())
      continue;
    const m = line.match(/^(\s*)/);
    if (m && m[1].length < prefix)
      prefix = m[1].length;
  }
  if (!Number.isFinite(prefix))
    prefix = 0;
  return trimmed.map((line) => line.trim() ? line.substring(prefix) : "").join(`
`);
}
function normalizeWhitespace(text) {
  return text.replace(/[\u200b\u00ad]/g, "").replace(/[\r\n\s\t]+/g, " ").trim();
}
function textValue(value) {
  return { raw: value, normalized: normalizeWhitespace(value) };
}

class YamlError extends Error {
}
function resolvePlain(raw) {
  if (raw === "" || raw === "~" || /^(null|Null|NULL)$/.test(raw))
    return null;
  if (/^(true|True|TRUE)$/.test(raw))
    return true;
  if (/^(false|False|FALSE)$/.test(raw))
    return false;
  if (/^[-+]?(0|[1-9][0-9]*)$/.test(raw))
    return Number(raw);
  if (/^0o[0-7]+$/.test(raw))
    return parseInt(raw.slice(2), 8);
  if (/^0x[0-9a-fA-F]+$/.test(raw))
    return parseInt(raw.slice(2), 16);
  if (/^[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?$/.test(raw))
    return Number(raw);
  if (/^[-+]?\.(inf|Inf|INF)$/.test(raw))
    return raw.startsWith("-") ? -Infinity : Infinity;
  if (/^\.(nan|NaN|NAN)$/.test(raw))
    return NaN;
  return raw;
}
function applyTagToPlain(raw, tag) {
  if (tag === "!!str" || tag === "!" || tag === "tag:yaml.org,2002:str" || tag === "!<tag:yaml.org,2002:str>") {
    return raw;
  }
  if (tag === "!!null" || tag === "tag:yaml.org,2002:null" || tag === "!<tag:yaml.org,2002:null>") {
    return null;
  }
  if (tag === "!!bool" || tag === "tag:yaml.org,2002:bool" || tag === "!<tag:yaml.org,2002:bool>") {
    if (/^(true|True|TRUE)$/.test(raw))
      return true;
    if (/^(false|False|FALSE)$/.test(raw))
      return false;
  }
  return resolvePlain(raw);
}
var DQ_ESCAPES = {
  "0": "\x00",
  a: "\x07",
  b: "\b",
  t: "\t",
  "\t": "\t",
  n: `
`,
  v: "\v",
  f: "\f",
  r: "\r",
  e: "\x1B",
  " ": " ",
  '"': '"',
  "/": "/",
  "\\": "\\",
  N: "",
  _: " ",
  L: "\u2028",
  P: "\u2029"
};
function skipSpaces(text, pos) {
  while (pos < text.length && (text[pos] === " " || text[pos] === "\t"))
    pos++;
  return pos;
}
function atLineEnd(text, pos) {
  const p = skipSpaces(text, pos);
  return p >= text.length || text[p] === "#";
}
function isSeqLine(text) {
  return text === "-" || text.startsWith("- ") || text.startsWith("-\t");
}
function isDocStart(raw) {
  return raw === "---" || /^---[\s\t]/.test(raw);
}
function isDocEnd(raw) {
  return raw === "..." || /^\.\.\.[\s\t]/.test(raw);
}
function leadingSpaces(raw) {
  let n = 0;
  while (n < raw.length && raw[n] === " ")
    n++;
  return n;
}
function readProps(text, pos, lineNo) {
  let anchor;
  let tag;
  let p = skipSpaces(text, pos);
  while (p < text.length) {
    const ch = text[p];
    if (ch === "&") {
      if (anchor !== undefined)
        throw new YamlError(`Duplicate anchor at line ${lineNo}`);
      const start = p + 1;
      let end = start;
      while (end < text.length && !/[\s\[\]{},]/.test(text[end]))
        end++;
      if (end === start)
        throw new YamlError(`Empty anchor name at line ${lineNo}`);
      anchor = text.slice(start, end);
      p = skipSpaces(text, end);
      continue;
    }
    if (ch === "!") {
      if (tag !== undefined)
        throw new YamlError(`Duplicate tag at line ${lineNo}`);
      let end = p + 1;
      if (text[end] === "<") {
        end++;
        while (end < text.length && text[end] !== ">")
          end++;
        if (end >= text.length)
          throw new YamlError(`Unterminated verbatim tag at line ${lineNo}`);
        end++;
      } else {
        while (end < text.length && !/[\s\[\]{},]/.test(text[end]))
          end++;
      }
      tag = text.slice(p, end);
      p = skipSpaces(text, end);
      continue;
    }
    break;
  }
  return { anchor, tag, pos: p };
}
function readAliasName(text, pos, lineNo) {
  const start = pos + 1;
  let end = start;
  while (end < text.length && !/[\s\[\]{},]/.test(text[end]))
    end++;
  if (end === start)
    throw new YamlError(`Empty alias name at line ${lineNo}`);
  return { name: text.slice(start, end), end };
}
function finalizeMapEntries(rawEntries, lineNo) {
  const hasMerge = rawEntries.some((e) => !e.key.quoted && e.key.value === "<<");
  if (!hasMerge)
    return rawEntries;
  const explicitKeys = new Set;
  for (const e of rawEntries) {
    if (!e.key.quoted && e.key.value === "<<")
      continue;
    explicitKeys.add(String(e.key.value));
  }
  const out = [];
  const mergedKeys = new Set;
  const addFromMap = (m) => {
    for (const entry of m.entries) {
      const k = String(entry.key.value);
      if (!explicitKeys.has(k) && !mergedKeys.has(k)) {
        mergedKeys.add(k);
        out.push(entry);
      }
    }
  };
  for (const e of rawEntries) {
    if (!e.key.quoted && e.key.value === "<<") {
      if (e.value.kind === "map") {
        addFromMap(e.value);
      } else if (e.value.kind === "seq") {
        for (const item of e.value.items) {
          if (item.kind !== "map") {
            throw new YamlError(`Merge key "<<" sequence must contain only mappings (line ${lineNo})`);
          }
          addFromMap(item);
        }
      } else {
        throw new YamlError(`Merge key "<<" value must be a mapping or sequence of mappings (line ${lineNo})`);
      }
      continue;
    }
    out.push(e);
  }
  return out;
}
function lineHasMappingColon(trimmed) {
  if (!trimmed || trimmed.startsWith("#") || isSeqLine(trimmed))
    return false;
  let i = 0;
  const ch = trimmed[0];
  if (ch === '"') {
    i++;
    while (i < trimmed.length) {
      if (trimmed[i] === "\\") {
        i += 2;
        continue;
      }
      if (trimmed[i] === '"') {
        i++;
        break;
      }
      i++;
    }
    i = skipSpaces(trimmed, i);
    return trimmed[i] === ":" && (i + 1 === trimmed.length || /\s/.test(trimmed[i + 1]));
  }
  if (ch === "'") {
    i++;
    while (i < trimmed.length) {
      if (trimmed[i] === "'") {
        if (trimmed[i + 1] === "'") {
          i += 2;
          continue;
        }
        i++;
        break;
      }
      i++;
    }
    i = skipSpaces(trimmed, i);
    return trimmed[i] === ":" && (i + 1 === trimmed.length || /\s/.test(trimmed[i + 1]));
  }
  while (i < trimmed.length) {
    if (trimmed[i] === "#" && i > 0 && /\s/.test(trimmed[i - 1]))
      return false;
    if (trimmed[i] === ":" && (i + 1 === trimmed.length || /\s/.test(trimmed[i + 1])))
      return true;
    i++;
  }
  return false;
}

class YamlReader {
  rawLines;
  lineIdx = 0;
  overlay = null;
  anchors = new Map;
  constructor(source) {
    this.rawLines = source.split(/\r\n|\n|\r/);
  }
  advanceLine(toIdx) {
    this.lineIdx = toIdx ?? this.lineIdx + 1;
    this.overlay = null;
  }
  skipBlankAndComments() {
    if (this.overlay && this.overlay.lineIdx === this.lineIdx)
      return;
    while (this.lineIdx < this.rawLines.length) {
      const raw = this.rawLines[this.lineIdx];
      const trimmed = raw.trim();
      if (!trimmed || trimmed.startsWith("#")) {
        this.lineIdx++;
        continue;
      }
      break;
    }
  }
  peekLine() {
    if (this.overlay && this.overlay.lineIdx === this.lineIdx) {
      return {
        indent: this.overlay.indent,
        text: this.overlay.text,
        no: this.lineIdx + 1,
        rawCol: this.overlay.rawCol
      };
    }
    this.skipBlankAndComments();
    if (this.lineIdx >= this.rawLines.length)
      return null;
    const raw = this.rawLines[this.lineIdx];
    const leadMatch = raw.match(/^\s*/);
    if (/\t/.test(leadMatch[0])) {
      throw new YamlError(`Tabs are not allowed as indentation (line ${this.lineIdx + 1})`);
    }
    const text = raw.trimEnd();
    const trimmed = text.trimStart();
    const indent = text.length - trimmed.length;
    return { indent, text: trimmed, no: this.lineIdx + 1, rawCol: indent };
  }
  resolveAlias(name, lineNo) {
    const target = this.anchors.get(name);
    if (!target)
      throw new YamlError(`Undefined alias *${name} at line ${lineNo}`);
    return target;
  }
  registerAnchor(anchor, node) {
    if (anchor !== undefined)
      this.anchors.set(anchor, node);
    return node;
  }
  parseDocument() {
    this.skipBlankAndComments();
    if (this.lineIdx >= this.rawLines.length)
      return null;
    const firstRaw = this.rawLines[this.lineIdx];
    if (isDocStart(firstRaw)) {
      const rest = firstRaw.slice(3).trim();
      if (!rest || rest.startsWith("#")) {
        this.advanceLine();
        this.skipBlankAndComments();
        if (this.lineIdx >= this.rawLines.length)
          return null;
      } else {
        const startCol = firstRaw.indexOf(rest, 3);
        this.overlay = { lineIdx: this.lineIdx, indent: 0, text: rest, rawCol: startCol };
      }
    }
    const first = this.peekLine();
    if (!first || first.indent === 0 && isDocEnd(first.text))
      return null;
    const node = this.parseBlockNodeAt(first, -1);
    const trailing = this.peekLine();
    if (trailing && trailing.indent === 0 && isDocEnd(trailing.text)) {
      return node;
    }
    if (trailing) {
      throw new YamlError(`Unexpected content at line ${trailing.no}: ${trailing.text}`);
    }
    return node;
  }
  parseSeq(indent) {
    const startLine = this.peekLine();
    const seq = { kind: "seq", items: [], line: startLine.no };
    for (;; ) {
      const l = this.peekLine();
      if (!l)
        break;
      if (l.indent === 0 && (isDocStart(l.text) || isDocEnd(l.text)))
        break;
      if (l.indent < indent)
        break;
      if (l.indent > indent)
        throw new YamlError(`Bad indentation of a sequence entry (line ${l.no})`);
      if (!isSeqLine(l.text))
        break;
      const rest = l.text.slice(1);
      const contentOffset = rest.length - rest.trimStart().length + 1;
      const content = l.text.slice(contentOffset);
      const itemCol = indent + contentOffset;
      const itemRawCol = l.rawCol + contentOffset;
      if (!content || content.startsWith("#")) {
        this.advanceLine();
        const next = this.peekLine();
        if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
          seq.items.push(this.parseBlockNodeAt(next, indent));
        } else {
          seq.items.push({ kind: "scalar", value: null, line: l.no });
        }
        continue;
      }
      if (isSeqLine(content)) {
        this.overlay = { lineIdx: this.lineIdx, indent: itemCol, text: content, rawCol: itemRawCol };
        seq.items.push(this.parseSeq(itemCol));
        continue;
      }
      if (content[0] === "&" || content[0] === "!") {
        const props = readProps(content, 0, l.no);
        if (atLineEnd(content, props.pos)) {
          this.advanceLine();
          const next = this.peekLine();
          let itemNode;
          if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
            itemNode = this.parseBlockNodeAt(next, indent, props.tag);
          } else {
            itemNode = { kind: "scalar", value: applyTagToPlain("", props.tag), line: l.no };
          }
          seq.items.push(this.registerAnchor(props.anchor, itemNode));
          continue;
        }
        const afterProps = content.slice(props.pos);
        const afterRawCol = itemRawCol + props.pos;
        if (afterProps[0] === "[" || afterProps[0] === "{") {
          const flowNode = this.parseFlowFrom(this.lineIdx, afterRawCol);
          seq.items.push(this.registerAnchor(props.anchor, flowNode));
          continue;
        }
        if (afterProps[0] === "|" || afterProps[0] === ">") {
          const blockNode = this.parseBlockScalar(afterProps, 0, indent, l.no);
          seq.items.push(this.registerAnchor(props.anchor, blockNode));
          continue;
        }
        if (afterProps[0] === "*") {
          const { name, end } = readAliasName(afterProps, 0, l.no);
          if (!atLineEnd(afterProps, end))
            throw new YamlError(`Unexpected content after alias at line ${l.no}`);
          this.advanceLine();
          seq.items.push(this.registerAnchor(props.anchor, this.resolveAlias(name, l.no)));
          continue;
        }
        if (isSeqLine(afterProps)) {
          this.overlay = { lineIdx: this.lineIdx, indent: itemCol + props.pos, text: afterProps, rawCol: afterRawCol };
          seq.items.push(this.registerAnchor(props.anchor, this.parseSeq(itemCol + props.pos)));
          continue;
        }
        this.overlay = { lineIdx: this.lineIdx, indent: itemCol, text: afterProps, rawCol: afterRawCol };
        const node = this.parseMapOrScalar(itemCol, indent, props.tag);
        seq.items.push(this.registerAnchor(props.anchor, node));
        continue;
      }
      if (content[0] === "*") {
        const { name, end } = readAliasName(content, 0, l.no);
        if (!atLineEnd(content, end)) {
          throw new YamlError(`Unexpected content after alias at line ${l.no}`);
        }
        this.advanceLine();
        seq.items.push(this.resolveAlias(name, l.no));
        continue;
      }
      if (content[0] === "[" || content[0] === "{") {
        seq.items.push(this.parseFlowFrom(this.lineIdx, itemRawCol));
        continue;
      }
      if (content[0] === "|" || content[0] === ">") {
        seq.items.push(this.parseBlockScalar(content, 0, indent, l.no));
        continue;
      }
      this.overlay = { lineIdx: this.lineIdx, indent: itemCol, text: content, rawCol: itemRawCol };
      seq.items.push(this.parseMapOrScalar(itemCol, indent));
    }
    return seq;
  }
  parseBlockNodeAt(next, parentIndent, tag) {
    if (isSeqLine(next.text))
      return this.parseSeq(next.indent);
    if (next.text[0] === "[" || next.text[0] === "{")
      return this.parseFlowFrom(this.lineIdx, next.rawCol);
    if (next.text[0] === "|" || next.text[0] === ">")
      return this.parseBlockScalar(next.text, 0, parentIndent, next.no);
    if (next.text[0] === "&" || next.text[0] === "!") {
      const props = readProps(next.text, 0, next.no);
      const effTag = props.tag ?? tag;
      if (atLineEnd(next.text, props.pos)) {
        this.advanceLine();
        const deeper = this.peekLine();
        const inner = deeper && deeper.indent > parentIndent ? this.parseBlockNodeAt(deeper, parentIndent, effTag) : { kind: "scalar", value: applyTagToPlain("", effTag), line: next.no };
        return this.registerAnchor(props.anchor, inner);
      }
      const after = next.text.slice(props.pos);
      const afterRawCol = next.rawCol + props.pos;
      if (after[0] === "[" || after[0] === "{") {
        return this.registerAnchor(props.anchor, this.parseFlowFrom(this.lineIdx, afterRawCol));
      }
      if (after[0] === "|" || after[0] === ">") {
        return this.registerAnchor(props.anchor, this.parseBlockScalar(after, 0, parentIndent, next.no));
      }
      if (after[0] === "*") {
        const { name, end } = readAliasName(after, 0, next.no);
        if (!atLineEnd(after, end))
          throw new YamlError(`Unexpected content after alias at line ${next.no}`);
        this.advanceLine();
        return this.registerAnchor(props.anchor, this.resolveAlias(name, next.no));
      }
      this.overlay = { lineIdx: this.lineIdx, indent: next.indent, text: after, rawCol: afterRawCol };
      return this.registerAnchor(props.anchor, this.parseMapOrScalar(next.indent, parentIndent, effTag));
    }
    if (next.text[0] === "*") {
      const { name, end } = readAliasName(next.text, 0, next.no);
      if (!atLineEnd(next.text, end))
        throw new YamlError(`Unexpected content after alias at line ${next.no}`);
      this.advanceLine();
      return this.resolveAlias(name, next.no);
    }
    return this.parseMapOrScalar(next.indent, parentIndent, tag);
  }
  readQuotedScalar(startLineIdx, startCol, quote) {
    const startLineNo = startLineIdx + 1;
    let out = "";
    let li = startLineIdx;
    let col = startCol + 1;
    const isDouble = quote === '"';
    for (;; ) {
      if (li >= this.rawLines.length) {
        throw new YamlError(`Missing closing ${quote}quote at line ${startLineNo}`);
      }
      const line = this.rawLines[li];
      if (col >= line.length) {
        out = out.replace(/[ \t]+$/, "");
        let emptyCount = 0;
        li++;
        while (li < this.rawLines.length && this.rawLines[li].trim() === "") {
          emptyCount++;
          li++;
        }
        if (li >= this.rawLines.length) {
          throw new YamlError(`Missing closing ${quote}quote at line ${startLineNo}`);
        }
        out += emptyCount === 0 ? " " : `
`.repeat(emptyCount);
        col = skipSpaces(this.rawLines[li], 0);
        continue;
      }
      const ch = line[col];
      if (isDouble) {
        if (ch === '"') {
          return {
            value: { kind: "scalar", value: out, line: startLineNo, quoted: true },
            endLineIdx: li,
            endCol: col + 1
          };
        }
        if (ch === "\\") {
          const n = line[col + 1];
          if (n === undefined) {
            li++;
            if (li >= this.rawLines.length) {
              throw new YamlError(`Missing closing "quote at line ${startLineNo}`);
            }
            col = skipSpaces(this.rawLines[li], 0);
            continue;
          }
          if (n === "x" || n === "u" || n === "U") {
            const len = n === "x" ? 2 : n === "u" ? 4 : 8;
            const hex = line.slice(col + 2, col + 2 + len);
            if (!/^[0-9a-fA-F]+$/.test(hex) || hex.length !== len) {
              throw new YamlError(`Invalid escape sequence at line ${li + 1}`);
            }
            out += String.fromCodePoint(parseInt(hex, 16));
            col += 2 + len;
            continue;
          }
          if (!(n in DQ_ESCAPES)) {
            throw new YamlError(`Invalid escape sequence \\${n} at line ${li + 1}`);
          }
          out += DQ_ESCAPES[n];
          col += 2;
          continue;
        }
        out += ch;
        col++;
      } else {
        if (ch === "'") {
          if (line[col + 1] === "'") {
            out += "'";
            col += 2;
            continue;
          }
          return {
            value: { kind: "scalar", value: out, line: startLineNo, quoted: true },
            endLineIdx: li,
            endCol: col + 1
          };
        }
        out += ch;
        col++;
      }
    }
  }
  readPlainSegment(text, pos, lineNo, asKey) {
    let i = pos;
    while (i < text.length) {
      if (text[i] === "#" && i > pos && /\s/.test(text[i - 1]))
        break;
      if (text[i] === ":" && (i + 1 === text.length || /\s/.test(text[i + 1]))) {
        if (asKey)
          break;
        throw new YamlError(`Nested mappings are not allowed in compact mappings (line ${lineNo})`);
      }
      i++;
    }
    const raw = text.slice(pos, i).trimEnd();
    return { raw, end: pos + raw.length };
  }
  readPlainContinuations(firstRaw, minIndent, tag) {
    let acc = firstRaw;
    for (;; ) {
      let scan = this.lineIdx;
      let emptyCount = 0;
      while (scan < this.rawLines.length && this.rawLines[scan].trim() === "") {
        emptyCount++;
        scan++;
      }
      if (scan >= this.rawLines.length)
        break;
      const raw = this.rawLines[scan];
      const lead = raw.match(/^\s*/)[0];
      if (/\t/.test(lead))
        break;
      const trimmed = raw.trimEnd().trimStart();
      if (!trimmed || trimmed.startsWith("#"))
        break;
      const ind = raw.trimEnd().length - trimmed.length;
      if (ind < minIndent)
        break;
      if (ind === 0 && (isDocStart(trimmed) || isDocEnd(trimmed)))
        break;
      if (isSeqLine(trimmed) || lineHasMappingColon(trimmed))
        break;
      let end = trimmed.length;
      for (let i = 1;i < trimmed.length; i++) {
        if (trimmed[i] === "#" && /\s/.test(trimmed[i - 1])) {
          end = i;
          break;
        }
      }
      const part = trimmed.slice(0, end).trimEnd();
      acc += (emptyCount === 0 ? " " : `
`.repeat(emptyCount)) + part;
      this.advanceLine(scan + 1);
    }
    return applyTagToPlain(acc, tag);
  }
  parseBlockScalar(headerLine, pos, parentIndent, lineNo) {
    const style = headerLine[pos];
    let p = pos + 1;
    let chomp = "clip";
    let explicitIndent = 0;
    while (p < headerLine.length && headerLine[p] !== " " && headerLine[p] !== "\t" && headerLine[p] !== "#") {
      const ch = headerLine[p];
      if (ch === "-" && chomp === "clip") {
        chomp = "strip";
        p++;
      } else if (ch === "+" && chomp === "clip") {
        chomp = "keep";
        p++;
      } else if (ch >= "1" && ch <= "9" && explicitIndent === 0) {
        explicitIndent = Number(ch);
        p++;
      } else {
        throw new YamlError(`Invalid block scalar header at line ${lineNo}`);
      }
    }
    if (!atLineEnd(headerLine, p)) {
      throw new YamlError(`Invalid block scalar header at line ${lineNo}`);
    }
    this.advanceLine();
    let contentIndent;
    if (explicitIndent > 0) {
      contentIndent = (parentIndent < 0 ? 0 : parentIndent) + explicitIndent;
    } else {
      let scan = this.lineIdx;
      let maxEmptySpaces = 0;
      contentIndent = -1;
      while (scan < this.rawLines.length) {
        const raw = this.rawLines[scan];
        if (raw.trim() === "") {
          const sp = leadingSpaces(raw);
          if (sp > maxEmptySpaces)
            maxEmptySpaces = sp;
          scan++;
          continue;
        }
        const ind = leadingSpaces(raw);
        if (ind === 0 && (isDocStart(raw) || isDocEnd(raw)))
          break;
        if (ind > parentIndent) {
          contentIndent = ind;
        }
        break;
      }
      if (contentIndent === -1) {
        contentIndent = Math.max(parentIndent + 1, maxEmptySpaces);
      }
    }
    const collected = [];
    while (this.lineIdx < this.rawLines.length) {
      const raw = this.rawLines[this.lineIdx];
      if (raw.trim() === "") {
        collected.push({ empty: true, text: raw.length > contentIndent ? raw.slice(contentIndent) : "" });
        this.lineIdx++;
        continue;
      }
      const ind = leadingSpaces(raw);
      if (ind < contentIndent)
        break;
      if (ind === 0 && (isDocStart(raw) || isDocEnd(raw)))
        break;
      collected.push({ empty: false, text: raw.slice(contentIndent) });
      this.lineIdx++;
    }
    this.overlay = null;
    const endedAtEofTrailingEmpty = this.lineIdx === this.rawLines.length && this.rawLines.length > 0 && this.rawLines[this.rawLines.length - 1] === "";
    let trailingEmpty = 0;
    while (collected.length > 0 && collected[collected.length - 1].empty) {
      collected.pop();
      trailingEmpty++;
    }
    if (endedAtEofTrailingEmpty && trailingEmpty > 0) {
      trailingEmpty--;
    }
    if (collected.length === 0) {
      const val = chomp === "keep" ? `
`.repeat(trailingEmpty) : "";
      return { kind: "scalar", value: val, line: lineNo, quoted: true };
    }
    let body = "";
    if (style === "|") {
      body = collected.map((c) => c.empty ? c.text : c.text).join(`
`);
    } else {
      let idx = 0;
      let prevMoreIndented = false;
      let hadContent = false;
      while (idx < collected.length) {
        if (collected[idx].empty) {
          let emptyRun = 0;
          while (idx < collected.length && collected[idx].empty) {
            emptyRun++;
            idx++;
          }
          if (!hadContent) {
            body += `
`.repeat(emptyRun);
          } else if (idx < collected.length) {
            const nextMore = collected[idx].text.startsWith(" ") || collected[idx].text.startsWith("\t");
            body += `
`.repeat(prevMoreIndented || nextMore ? emptyRun + 1 : emptyRun);
          }
          continue;
        }
        const curText = collected[idx].text;
        const curMore = curText.startsWith(" ") || curText.startsWith("\t");
        if (hadContent && !collected[idx - 1].empty) {
          body += prevMoreIndented || curMore ? `
` : " ";
        }
        body += curText;
        hadContent = true;
        prevMoreIndented = curMore;
        idx++;
      }
    }
    if (chomp === "clip")
      body += `
`;
    else if (chomp === "keep")
      body += `
`.repeat(1 + trailingEmpty);
    return { kind: "scalar", value: body, line: lineNo, quoted: true };
  }
  parseFlowFrom(startLineIdx, startCol) {
    const cursor = { line: startLineIdx, col: startCol };
    const peek = () => {
      if (cursor.line >= this.rawLines.length)
        return "";
      const ln = this.rawLines[cursor.line];
      return cursor.col < ln.length ? ln[cursor.col] : `
`;
    };
    const advance = () => {
      if (cursor.line >= this.rawLines.length)
        return;
      const ln = this.rawLines[cursor.line];
      if (cursor.col < ln.length) {
        cursor.col++;
      } else {
        cursor.line++;
        cursor.col = 0;
      }
    };
    const skipWsAndComments = () => {
      while (cursor.line < this.rawLines.length) {
        const ln = this.rawLines[cursor.line];
        if (cursor.col >= ln.length) {
          cursor.line++;
          cursor.col = 0;
          continue;
        }
        const ch = ln[cursor.col];
        if (ch === " " || ch === "\t") {
          cursor.col++;
          continue;
        }
        if (ch === "#") {
          cursor.line++;
          cursor.col = 0;
          continue;
        }
        break;
      }
    };
    const isFlowIndicator = (ch) => ch === "," || ch === "[" || ch === "]" || ch === "{" || ch === "}";
    const readFlowQuoted = (quote) => {
      const res = this.readQuotedScalar(cursor.line, cursor.col, quote);
      cursor.line = res.endLineIdx;
      cursor.col = res.endCol;
      return res.value;
    };
    const readFlowPlain = (tag) => {
      const startLineNo = cursor.line + 1;
      let acc = "";
      let firstSegment = true;
      for (;; ) {
        const ln = this.rawLines[cursor.line];
        let segStart = cursor.col;
        let i = segStart;
        let hitStop = false;
        while (i < ln.length) {
          const ch = ln[i];
          if (isFlowIndicator(ch)) {
            hitStop = true;
            break;
          }
          if (ch === "#" && i > segStart && /\s/.test(ln[i - 1])) {
            hitStop = true;
            break;
          }
          if (ch === ":") {
            const next = ln[i + 1];
            if (next === undefined || /\s/.test(next) || isFlowIndicator(next)) {
              hitStop = true;
              break;
            }
          }
          i++;
        }
        const seg = ln.slice(segStart, i).trimEnd();
        if (firstSegment) {
          acc = seg;
          firstSegment = false;
        } else {
          acc += seg;
        }
        cursor.col = i;
        if (hitStop || cursor.col < ln.length)
          break;
        let scanLine = cursor.line + 1;
        let emptyCount = 0;
        while (scanLine < this.rawLines.length && this.rawLines[scanLine].trim() === "") {
          emptyCount++;
          scanLine++;
        }
        if (scanLine >= this.rawLines.length)
          break;
        const nextLn = this.rawLines[scanLine];
        const nextCol = skipSpaces(nextLn, 0);
        const nextCh = nextLn[nextCol];
        if (!nextCh || nextCh === "#" || isFlowIndicator(nextCh))
          break;
        if (nextCh === ":" && (nextCol + 1 >= nextLn.length || /\s/.test(nextLn[nextCol + 1]) || isFlowIndicator(nextLn[nextCol + 1])))
          break;
        acc += emptyCount === 0 ? " " : `
`.repeat(emptyCount);
        cursor.line = scanLine;
        cursor.col = nextCol;
      }
      return { kind: "scalar", value: applyTagToPlain(acc, tag), line: startLineNo };
    };
    const readFlowNode = () => {
      skipWsAndComments();
      const lineNo = cursor.line + 1;
      let anchor;
      let tag;
      while (cursor.line < this.rawLines.length) {
        const ch = peek();
        if (ch === "&") {
          const ln = this.rawLines[cursor.line];
          const p = readProps(ln, cursor.col, lineNo);
          if (p.anchor !== undefined)
            anchor = p.anchor;
          if (p.tag !== undefined)
            tag = p.tag;
          cursor.col = p.pos;
          skipWsAndComments();
          continue;
        }
        if (ch === "!") {
          const ln = this.rawLines[cursor.line];
          const p = readProps(ln, cursor.col, lineNo);
          if (p.anchor !== undefined)
            anchor = p.anchor;
          if (p.tag !== undefined)
            tag = p.tag;
          cursor.col = p.pos;
          skipWsAndComments();
          continue;
        }
        break;
      }
      const ch = peek();
      if (ch === "*") {
        const ln = this.rawLines[cursor.line];
        const { name, end } = readAliasName(ln, cursor.col, cursor.line + 1);
        cursor.col = end;
        return this.registerAnchor(anchor, this.resolveAlias(name, cursor.line + 1));
      }
      if (ch === "[") {
        return this.registerAnchor(anchor, readFlowSeq());
      }
      if (ch === "{") {
        return this.registerAnchor(anchor, readFlowMap());
      }
      if (ch === '"' || ch === "'") {
        return this.registerAnchor(anchor, readFlowQuoted(ch));
      }
      return this.registerAnchor(anchor, readFlowPlain(tag));
    };
    const readFlowSeq = () => {
      const seqLine = cursor.line + 1;
      advance();
      const items = [];
      for (;; ) {
        skipWsAndComments();
        if (cursor.line >= this.rawLines.length) {
          throw new YamlError(`Unterminated flow sequence starting at line ${seqLine}`);
        }
        if (peek() === "]") {
          advance();
          break;
        }
        const itemLine = cursor.line + 1;
        const node = readFlowNode();
        skipWsAndComments();
        if (peek() === ":") {
          const ln = this.rawLines[cursor.line];
          const nextCh = ln[cursor.col + 1];
          if (nextCh === undefined || /\s/.test(nextCh) || isFlowIndicator(nextCh)) {
            if (node.kind !== "scalar") {
              throw new YamlError(`Complex flow mapping keys are not supported (line ${itemLine})`);
            }
            advance();
            skipWsAndComments();
            let val;
            if (peek() === "," || peek() === "]") {
              val = { kind: "scalar", value: null, line: cursor.line + 1 };
            } else {
              val = readFlowNode();
            }
            items.push({ kind: "map", entries: [{ key: node, value: val }], line: itemLine });
          } else {
            items.push(node);
          }
        } else {
          items.push(node);
        }
        skipWsAndComments();
        const sep = peek();
        if (sep === ",") {
          advance();
          continue;
        }
        if (sep === "]") {
          advance();
          break;
        }
        throw new YamlError(`Expected "," or "]" in flow sequence at line ${cursor.line + 1}`);
      }
      return { kind: "seq", items, line: seqLine };
    };
    const readFlowMap = () => {
      const mapLine = cursor.line + 1;
      advance();
      const rawEntries = [];
      for (;; ) {
        skipWsAndComments();
        if (cursor.line >= this.rawLines.length) {
          throw new YamlError(`Unterminated flow mapping starting at line ${mapLine}`);
        }
        if (peek() === "}") {
          advance();
          break;
        }
        const entryLine = cursor.line + 1;
        const keyNode = readFlowNode();
        if (keyNode.kind !== "scalar") {
          throw new YamlError(`Complex flow mapping keys are not supported (line ${entryLine})`);
        }
        skipWsAndComments();
        let value;
        if (peek() === ":") {
          advance();
          skipWsAndComments();
          if (peek() === "," || peek() === "}") {
            value = { kind: "scalar", value: null, line: cursor.line + 1 };
          } else {
            value = readFlowNode();
          }
        } else if (peek() === "," || peek() === "}") {
          value = { kind: "scalar", value: null, line: entryLine };
        } else {
          throw new YamlError(`Expected ":" in flow mapping at line ${cursor.line + 1}`);
        }
        rawEntries.push({ key: keyNode, value });
        skipWsAndComments();
        const sep = peek();
        if (sep === ",") {
          advance();
          continue;
        }
        if (sep === "}") {
          advance();
          break;
        }
        throw new YamlError(`Expected "," or "}" in flow mapping at line ${cursor.line + 1}`);
      }
      return { kind: "map", entries: finalizeMapEntries(rawEntries, mapLine), line: mapLine };
    };
    const result = readFlowNode();
    if (cursor.line < this.rawLines.length) {
      if (!atLineEnd(this.rawLines[cursor.line], cursor.col)) {
        throw new YamlError(`Unexpected content after flow collection at line ${cursor.line + 1}`);
      }
      this.advanceLine(cursor.line + 1);
    } else {
      this.advanceLine(cursor.line);
    }
    return result;
  }
  readLineLeadingScalar(l, asKey, tag) {
    const ch = l.text[0];
    if (ch === '"' || ch === "'") {
      const res = this.readQuotedScalar(this.lineIdx, l.rawCol, ch);
      return { value: res.value, endLineIdx: res.endLineIdx, endCol: res.endCol, isQuoted: true };
    }
    const seg = this.readPlainSegment(l.text, 0, l.no, asKey);
    return {
      value: { kind: "scalar", value: applyTagToPlain(seg.raw, tag), line: l.no },
      endLineIdx: this.lineIdx,
      endCol: l.rawCol + seg.end,
      isQuoted: false
    };
  }
  parseMapOrScalar(indent, parentIndent, tag) {
    const l = this.peekLine();
    const firstRead = this.readLineLeadingScalar(l, true, tag);
    const endRawLine = this.rawLines[firstRead.endLineIdx];
    const afterKey = skipSpaces(endRawLine, firstRead.endCol);
    const hasColon = endRawLine[afterKey] === ":" && (afterKey + 1 === endRawLine.length || /\s/.test(endRawLine[afterKey + 1]));
    if (!hasColon) {
      if (!atLineEnd(endRawLine, firstRead.endCol)) {
        throw new YamlError(`Unexpected content at line ${firstRead.endLineIdx + 1}: ${l.text}`);
      }
      this.advanceLine(firstRead.endLineIdx + 1);
      if (!firstRead.isQuoted) {
        const rawFirst = this.readPlainSegment(l.text, 0, l.no, true).raw;
        const minContIndent = parentIndent < 0 ? indent + 1 : Math.min(indent, parentIndent + 1);
        const combined = this.readPlainContinuations(rawFirst, minContIndent, tag);
        return { kind: "scalar", value: combined, line: l.no };
      }
      return firstRead.value;
    }
    const mapLine = l.no;
    const rawEntries = [];
    for (;; ) {
      const cur = this.peekLine();
      const keyRead = this.readLineLeadingScalar(cur, true);
      const keyEndRaw = this.rawLines[keyRead.endLineIdx];
      const colon = skipSpaces(keyEndRaw, keyRead.endCol);
      if (keyEndRaw[colon] !== ":") {
        throw new YamlError(`Implicit map keys need to be followed by map values (line ${cur.no})`);
      }
      const valueStart = skipSpaces(keyEndRaw, colon + 1);
      const valueLineIdx = keyRead.endLineIdx;
      const valueLineNo = valueLineIdx + 1;
      let value;
      if (valueStart < keyEndRaw.length && keyEndRaw[valueStart] !== "#") {
        const props = readProps(keyEndRaw, valueStart, valueLineNo);
        if (atLineEnd(keyEndRaw, props.pos)) {
          this.advanceLine(valueLineIdx + 1);
          const next = this.peekLine();
          let blockVal;
          if (next && isSeqLine(next.text) && next.indent >= indent) {
            blockVal = this.parseSeq(next.indent);
          } else if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
            blockVal = this.parseBlockNodeAt(next, indent, props.tag);
          } else {
            blockVal = { kind: "scalar", value: applyTagToPlain("", props.tag), line: valueLineNo };
          }
          value = this.registerAnchor(props.anchor, blockVal);
        } else {
          const valCh = keyEndRaw[props.pos];
          if (valCh === "[" || valCh === "{") {
            value = this.registerAnchor(props.anchor, this.parseFlowFrom(valueLineIdx, props.pos));
          } else if (valCh === "|" || valCh === ">") {
            this.lineIdx = valueLineIdx;
            this.overlay = null;
            value = this.registerAnchor(props.anchor, this.parseBlockScalar(keyEndRaw, props.pos, indent, valueLineNo));
          } else if (valCh === "*") {
            const { name, end } = readAliasName(keyEndRaw, props.pos, valueLineNo);
            if (!atLineEnd(keyEndRaw, end)) {
              throw new YamlError(`Unexpected content after alias at line ${valueLineNo}`);
            }
            this.advanceLine(valueLineIdx + 1);
            value = this.registerAnchor(props.anchor, this.resolveAlias(name, valueLineNo));
          } else if (valCh === '"' || valCh === "'") {
            const q = this.readQuotedScalar(valueLineIdx, props.pos, valCh);
            if (!atLineEnd(this.rawLines[q.endLineIdx], q.endCol)) {
              throw new YamlError(`Unexpected content at line ${q.endLineIdx + 1}`);
            }
            this.advanceLine(q.endLineIdx + 1);
            value = this.registerAnchor(props.anchor, q.value);
          } else {
            const seg = this.readPlainSegment(keyEndRaw, props.pos, valueLineNo, false);
            if (!atLineEnd(keyEndRaw, seg.end)) {
              throw new YamlError(`Unexpected content at line ${valueLineNo}: ${cur.text}`);
            }
            this.advanceLine(valueLineIdx + 1);
            const combined = this.readPlainContinuations(seg.raw, indent + 1, props.tag);
            value = this.registerAnchor(props.anchor, { kind: "scalar", value: combined, line: valueLineNo });
          }
        }
      } else {
        this.advanceLine(valueLineIdx + 1);
        const next = this.peekLine();
        if (next && isSeqLine(next.text) && next.indent >= indent) {
          value = this.parseSeq(next.indent);
        } else if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
          value = this.parseBlockNodeAt(next, indent);
        } else {
          value = { kind: "scalar", value: null, line: cur.no };
        }
      }
      rawEntries.push({ key: keyRead.value, value });
      const after = this.peekLine();
      if (!after || after.indent !== indent || isSeqLine(after.text) || after.indent === 0 && (isDocStart(after.text) || isDocEnd(after.text))) {
        break;
      }
    }
    return { kind: "map", entries: finalizeMapEntries(rawEntries, mapLine), line: mapLine };
  }
}
class ParserError extends Error {
  pos;
  constructor(message, pos) {
    super(message);
    this.pos = pos;
  }
}

class KeyParser {
  input;
  pos = 0;
  length;
  static parse(text) {
    try {
      return new KeyParser(text).parseKey();
    } catch (e) {
      if (e instanceof ParserError)
        throw new Error(e.message + `:

` + text + `
` + " ".repeat(e.pos) + `^
`);
      throw e;
    }
  }
  constructor(input) {
    this.input = input;
    this.length = input.length;
  }
  peek() {
    return this.input[this.pos] || "";
  }
  next() {
    return this.pos < this.length ? this.input[this.pos++] : null;
  }
  eof() {
    return this.pos >= this.length;
  }
  isWhitespace() {
    return !this.eof() && /\s/.test(this.peek());
  }
  skipWhitespace() {
    while (this.isWhitespace())
      this.pos++;
  }
  readIdentifier(type) {
    if (this.eof())
      this.throwError(`Unexpected end of input when expecting ${type}`);
    const start = this.pos;
    while (!this.eof() && /[a-zA-Z]/.test(this.peek()))
      this.pos++;
    return this.input.slice(start, this.pos);
  }
  readString() {
    let result = "";
    let escaped = false;
    while (!this.eof()) {
      const ch = this.next();
      if (escaped) {
        result += ch;
        escaped = false;
      } else if (ch === "\\")
        escaped = true;
      else if (ch === '"')
        return result;
      else
        result += ch;
    }
    this.throwError("Unterminated string");
  }
  throwError(message, offset = 0) {
    throw new ParserError(message, offset || this.pos);
  }
  readRegex() {
    let result = "";
    let escaped = false;
    let insideClass = false;
    while (!this.eof()) {
      const ch = this.next();
      if (escaped) {
        result += ch;
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
        result += ch;
      } else if (ch === "/" && !insideClass) {
        try {
          new RegExp(result);
        } catch (e) {
          this.throwError(`Invalid regular expression /${result}/: ${e.message}`);
        }
        return { pattern: result };
      } else if (ch === "[") {
        insideClass = true;
        result += ch;
      } else if (ch === "]" && insideClass) {
        result += ch;
        insideClass = false;
      } else
        result += ch;
    }
    this.throwError("Unterminated regex");
  }
  readStringOrRegex() {
    const ch = this.peek();
    if (ch === '"') {
      this.next();
      return normalizeWhitespace(this.readString());
    }
    if (ch === "/") {
      this.next();
      return this.readRegex();
    }
    return null;
  }
  readAttributes(result) {
    let errorPos = this.pos;
    for (;; ) {
      this.skipWhitespace();
      if (this.peek() !== "[")
        break;
      this.next();
      this.skipWhitespace();
      errorPos = this.pos;
      const flagName = this.readIdentifier("attribute");
      this.skipWhitespace();
      let flagValue = "";
      if (this.peek() === "=") {
        this.next();
        this.skipWhitespace();
        errorPos = this.pos;
        while (this.peek() !== "]" && !this.isWhitespace() && !this.eof())
          flagValue += this.next();
      }
      this.skipWhitespace();
      if (this.peek() !== "]")
        this.throwError("Expected ]");
      this.next();
      this.applyAttribute(result, flagName, flagValue || "true", errorPos);
    }
  }
  parseKey() {
    this.skipWhitespace();
    const role = this.readIdentifier("role");
    this.skipWhitespace();
    const name = this.readStringOrRegex() || "";
    const result = { kind: "role", role, name };
    this.readAttributes(result);
    this.skipWhitespace();
    if (!this.eof())
      this.throwError("Unexpected input");
    return result;
  }
  applyAttribute(node, key, value, errorPos) {
    const check = (ok, message) => {
      if (!ok)
        this.throwError(message, errorPos);
    };
    switch (key) {
      case "checked":
        check(value === "true" || value === "false" || value === "mixed", 'Value of "checked" attribute must be a boolean or "mixed"');
        node.checked = value === "true" ? true : value === "false" ? false : "mixed";
        return;
      case "disabled":
        check(value === "true" || value === "false", 'Value of "disabled" attribute must be a boolean');
        node.disabled = value === "true";
        return;
      case "expanded":
        check(value === "true" || value === "false", 'Value of "expanded" attribute must be a boolean');
        node.expanded = value === "true";
        return;
      case "active":
        check(value === "true" || value === "false", 'Value of "active" attribute must be a boolean');
        node.active = value === "true";
        return;
      case "invalid":
        check(value === "true" || value === "false" || value === "grammar" || value === "spelling", 'Value of "invalid" attribute must be a boolean, "grammar" or "spelling"');
        node.invalid = value === "true" ? true : value === "false" ? false : value;
        return;
      case "level":
        check(!isNaN(Number(value)), 'Value of "level" attribute must be a number');
        node.level = Number(value);
        return;
      case "pressed":
        check(value === "true" || value === "false" || value === "mixed", 'Value of "pressed" attribute must be a boolean or "mixed"');
        node.pressed = value === "true" ? true : value === "false" ? false : "mixed";
        return;
      case "selected":
        check(value === "true" || value === "false", 'Value of "selected" attribute must be a boolean');
        node.selected = value === "true";
        return;
    }
    check(false, `Unsupported attribute [${key}]`);
  }
}
function parseAriaTemplate(text) {
  let doc;
  try {
    doc = new YamlReader(text).parseDocument();
  } catch (e) {
    if (e instanceof YamlError)
      throw new Error(e.message);
    throw e;
  }
  if (!doc || doc.kind !== "seq")
    throw new Error('Aria snapshot must be a YAML sequence, elements starting with " -"');
  const convertSeq = (container, seq) => {
    for (const item of seq.items) {
      if (item.kind === "scalar" && typeof item.value === "string") {
        container.children = container.children || [];
        container.children.push(KeyParser.parse(item.value));
        continue;
      }
      if (item.kind === "map") {
        convertMap(container, item);
        continue;
      }
      throw new Error("Sequence items should be strings or maps");
    }
  };
  const convertMap = (container, map) => {
    for (const { key, value } of map.entries) {
      container.children = container.children || [];
      if (typeof key.value !== "string")
        throw new Error("Only string keys are supported");
      if (key.value === "text") {
        if (value.kind !== "scalar" || typeof value.value !== "string")
          throw new Error("Text value should be a string");
        container.children.push({ kind: "text", text: textValue(value.value) });
        continue;
      }
      if (key.value === "/children") {
        if (value.kind !== "scalar" || value.value !== "contain" && value.value !== "equal" && value.value !== "deep-equal") {
          throw new Error('Strict value should be "contain", "equal" or "deep-equal"');
        }
        container.containerMode = value.value;
        continue;
      }
      if (key.value.startsWith("/")) {
        if (value.kind !== "scalar" || typeof value.value !== "string")
          throw new Error("Property value should be a string");
        container.props = container.props ?? {};
        container.props[key.value.slice(1)] = textValue(value.value);
        continue;
      }
      const childNode = KeyParser.parse(key.value);
      if (value.kind === "scalar") {
        const type = typeof value.value;
        if (value.value === null || type !== "string" && type !== "number" && type !== "boolean") {
          throw new Error("Node value should be a string or a sequence");
        }
        container.children.push({ ...childNode, children: [{ kind: "text", text: textValue(String(value.value)) }] });
        continue;
      }
      if (value.kind === "seq") {
        container.children.push(childNode);
        convertSeq(childNode, value);
        continue;
      }
      throw new Error("Map values should be strings or sequences");
    }
  };
  const fragment = { kind: "role", role: "fragment" };
  convertSeq(fragment, doc);
  if (fragment.children?.length === 1 && (!fragment.containerMode || fragment.containerMode === "contain")) {
    return fragment.children[0];
  }
  return fragment;
}

// src/locator.ts
import fs4 from "node:fs/promises";
import path3 from "node:path";

// src/selectors.ts
var TEST_ID_ATTR_KEY = Symbol.for("playright.testIdAttribute");
function getTestIdAttribute() {
  const val = globalThis[TEST_ID_ATTR_KEY];
  return typeof val === "string" && val.length > 0 ? val : "data-testid";
}
var selectors = {
  setTestIdAttribute(attributeName) {
    if (!attributeName || typeof attributeName !== "string") {
      throw new Error("selectors.setTestIdAttribute: attributeName must be a non-empty string");
    }
    globalThis[TEST_ID_ATTR_KEY] = attributeName;
  }
};

// src/handles.ts
import fs3 from "node:fs/promises";
import path2 from "node:path";

// src/serializeArg.ts
function jsString(value) {
  return JSON.stringify(value).replace(/\u2028/g, "\\u2028").replace(/\u2029/g, "\\u2029").replace(/<\//g, "<\\/");
}
function serializeEvaluateArg(value, seen = new Set) {
  if (value === undefined)
    return "undefined";
  if (value === null)
    return "null";
  const t = typeof value;
  if (t === "boolean")
    return value ? "true" : "false";
  if (t === "string")
    return jsString(value);
  if (t === "bigint")
    return `${value}n`;
  if (t === "number") {
    const n = value;
    if (Object.is(n, -0))
      return "-0";
    if (Number.isNaN(n))
      return "NaN";
    if (n === Infinity)
      return "Infinity";
    if (n === -Infinity)
      return "-Infinity";
    return String(n);
  }
  if (t !== "object") {
    return "undefined";
  }
  const obj = value;
  if (obj instanceof String)
    return jsString(obj.valueOf());
  if (obj instanceof Number)
    return serializeEvaluateArg(obj.valueOf(), seen);
  if (obj instanceof Boolean)
    return obj.valueOf() ? "true" : "false";
  if (obj instanceof RegExp) {
    return `new RegExp(${jsString(obj.source)},${jsString(obj.flags)})`;
  }
  if (obj instanceof Date) {
    const ms = obj.getTime();
    return `new Date(${typeof ms === "number" && Number.isFinite(ms) ? ms : "NaN"})`;
  }
  if (obj instanceof URL) {
    return `new URL(${jsString(obj.href)})`;
  }
  if (obj instanceof Uint8Array) {
    return `new Uint8Array([${Array.from(obj).join(",")}])`;
  }
  if (obj instanceof Error) {
    return `(() => { const e = new Error(${jsString(obj.message)}); e.name = ${jsString(obj.name)}; return e; })()`;
  }
  if (seen.has(obj)) {
    return "undefined";
  }
  seen.add(obj);
  try {
    if (obj instanceof Map) {
      const pairs = [];
      for (const [k, v] of obj.entries()) {
        pairs.push(`[${serializeEvaluateArg(k, seen)},${serializeEvaluateArg(v, seen)}]`);
      }
      return `new Map([${pairs.join(",")}])`;
    }
    if (obj instanceof Set) {
      const items = [];
      for (const v of obj.values()) {
        items.push(serializeEvaluateArg(v, seen));
      }
      return `new Set([${items.join(",")}])`;
    }
    if (Array.isArray(obj)) {
      const items = [];
      for (let i = 0;i < obj.length; i++) {
        items.push(serializeEvaluateArg(obj[i], seen));
      }
      return `[${items.join(",")}]`;
    }
    const entries = [];
    for (const [k, v] of Object.entries(obj)) {
      const keyLit = k === "__proto__" ? '["__proto__"]' : jsString(k);
      entries.push(`${keyLit}:${serializeEvaluateArg(v, seen)}`);
    }
    return `{${entries.join(",")}}`;
  } finally {
    seen.delete(obj);
  }
}

// src/handles.ts
var HANDLE_BRAND = Symbol.for("playright.JSHandleImpl");
function normalizeFnSource(src) {
  const trimmed = src.trim();
  if (trimmed.startsWith("function") || trimmed.startsWith("async function") || trimmed.startsWith("(") || trimmed.startsWith("async (") || /^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed)) {
    return trimmed;
  }
  if (trimmed.startsWith("async ")) {
    return `async function ${trimmed.slice(6)}`;
  }
  return `function ${trimmed}`;
}
function isJSHandleLike(val) {
  return val instanceof RemoteJSHandleImpl || typeof val === "object" && val !== null && val[HANDLE_BRAND] === true;
}
function containsJSHandle(val, seen = new Set) {
  if (isJSHandleLike(val))
    return true;
  if (!val || typeof val !== "object")
    return false;
  if (seen.has(val))
    return false;
  seen.add(val);
  if (Array.isArray(val)) {
    return val.some((item) => containsJSHandle(item, seen));
  }
  const proto = Object.getPrototypeOf(val);
  if (proto === Object.prototype || proto === null) {
    for (const v of Object.values(val)) {
      if (containsJSHandle(v, seen))
        return true;
    }
  }
  return false;
}
function decodeUnserializable(raw) {
  switch (raw) {
    case "NaN":
      return Number.NaN;
    case "Infinity":
      return Number.POSITIVE_INFINITY;
    case "-Infinity":
      return Number.NEGATIVE_INFINITY;
    case "-0":
      return -0;
    default:
      if (raw.endsWith("n")) {
        try {
          return BigInt(raw.slice(0, -1));
        } catch {
          return raw;
        }
      }
      return raw;
  }
}
function unwrapReturnByValue(payload) {
  if (payload && typeof payload === "object") {
    const rec = payload;
    if (rec.undefined) {
      return;
    }
    if (typeof rec.unserializable_value === "string") {
      return decodeUnserializable(rec.unserializable_value);
    }
    if ("value" in rec) {
      return rec.value;
    }
  }
  return payload;
}
function marshalSingleArg(arg) {
  if (arg === undefined) {
    return { wireArgs: [], needsHydration: false };
  }
  if (isJSHandleLike(arg)) {
    arg.assertNotDisposed();
    if (arg.handleId !== null) {
      return {
        wireArgs: [{ kind: "handle", handle_id: arg.handleId }],
        needsHydration: false
      };
    }
    return {
      wireArgs: arg.localValue === undefined ? [{ kind: "undefined" }] : [{ kind: "value", value: arg.localValue }],
      needsHydration: false
    };
  }
  if (!containsJSHandle(arg)) {
    return {
      wireArgs: [{ kind: "value", value: arg }],
      needsHydration: false
    };
  }
  const handleArgs = [];
  const walk = (v) => {
    if (isJSHandleLike(v)) {
      v.assertNotDisposed();
      if (v.handleId !== null) {
        const idx = handleArgs.length;
        handleArgs.push({ kind: "handle", handle_id: v.handleId });
        return { __pr_href: idx };
      }
      return v.localValue;
    }
    if (Array.isArray(v)) {
      return v.map(walk);
    }
    if (v && typeof v === "object") {
      const proto = Object.getPrototypeOf(v);
      if (proto === Object.prototype || proto === null) {
        const out = {};
        for (const [k, item] of Object.entries(v)) {
          out[k] = walk(item);
        }
        return out;
      }
    }
    return v;
  };
  const tree = walk(arg);
  return {
    wireArgs: [{ kind: "value", value: tree }, ...handleArgs],
    needsHydration: true,
    tree
  };
}
var HYDRATE_HELPER_SRC = `const __prHydrate = (v, handles) => {
  if (!v || typeof v !== 'object') return v;
  if ('__pr_href' in v && Object.keys(v).length === 1) return handles[v.__pr_href];
  if (Array.isArray(v)) return v.map((x) => __prHydrate(x, handles));
  const out = {};
  for (const [k, val] of Object.entries(v)) out[k] = __prHydrate(val, handles);
  return out;
};`;
function buildFnSource(fn) {
  return typeof fn === "function" ? normalizeFnSource(fn.toString()) : fn;
}
var MIME_BY_EXT = {
  txt: "text/plain",
  html: "text/html",
  htm: "text/html",
  css: "text/css",
  csv: "text/csv",
  js: "text/javascript",
  mjs: "text/javascript",
  json: "application/json",
  xml: "application/xml",
  pdf: "application/pdf",
  zip: "application/zip",
  gz: "application/gzip",
  md: "text/markdown",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  svg: "image/svg+xml",
  ico: "image/vnd.microsoft.icon",
  bmp: "image/bmp",
  avif: "image/avif"
};
function guessMimeType(name) {
  const ext = name.includes(".") ? name.split(".").pop().toLowerCase() : "";
  return MIME_BY_EXT[ext] ?? "application/octet-stream";
}
var ELEMENT_VISIBILITY_FN = `function() {
  if (!this || !this.isConnected) return false;
  const style = window.getComputedStyle(this);
  if (!style || style.visibility === 'hidden' || style.visibility === 'collapse' || style.display === 'none') {
    return false;
  }
  const rect = this.getBoundingClientRect();
  return rect.width > 0 && rect.height > 0;
}`;
var ELEMENT_ENABLED_FN = `function() {
  if (!this || !this.isConnected) return false;
  if (this.disabled === true) return false;
  if (this.getAttribute && this.getAttribute('aria-disabled') === 'true') return false;
  let parent = this.parentElement;
  while (parent) {
    if (parent.tagName === 'FIELDSET' && parent.disabled) {
      const legend = parent.querySelector(':scope > legend');
      if (!legend || !legend.contains(this)) return false;
    }
    parent = parent.parentElement;
  }
  return true;
}`;
var ELEMENT_EDITABLE_FN = `function() {
  if (!this || !this.isConnected) return false;
  const tag = this.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA') {
    if (this.disabled || this.readOnly) return false;
    if (tag === 'INPUT') {
      const t = (this.type || 'text').toLowerCase();
      if (['button', 'submit', 'reset', 'image', 'checkbox', 'radio', 'file', 'hidden'].includes(t)) {
        return false;
      }
    }
    return true;
  }
  if (this.isContentEditable) return true;
  return false;
}`;
var ELEMENT_CHECKED_FN = `function() {
  if (!this || !this.isConnected) throw new Error('Element is not attached to the DOM');
  if (this.tagName === 'INPUT' && (this.type === 'checkbox' || this.type === 'radio')) {
    return Boolean(this.checked);
  }
  const role = (this.getAttribute && this.getAttribute('role')) || '';
  if (role === 'checkbox' || role === 'radio' || role === 'switch') {
    return this.getAttribute('aria-checked') === 'true';
  }
  throw new Error('Not a checkbox or radio button');
}`;
var ELEMENT_FILL_FN = `function(value) {
  if (!this || !this.isConnected) throw new Error('Element is not attached to the DOM');
  const tag = this.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA') {
    if (this.disabled) throw new Error('Element is disabled');
    if (this.readOnly) throw new Error('Element is readonly');
    this.focus();
    const proto = tag === 'INPUT' ? window.HTMLInputElement.prototype : window.HTMLTextAreaElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
    if (setter) setter.call(this, value);
    else this.value = value;
    this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    this.dispatchEvent(new Event('change', { bubbles: true }));
    return;
  }
  if (this.isContentEditable) {
    this.focus();
    this.textContent = value;
    this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    return;
  }
  throw new Error('Element is not an <input>, <textarea> or [contenteditable] element');
}`;
var ELEMENT_SELECT_OPTION_FN = `function(specs, values) {
  if (!this || !this.isConnected) throw new Error('Element is not attached to the DOM');
  if (this.tagName !== 'SELECT') throw new Error('Element is not a <select> element');
  const options = Array.from(this.options || []);
  const selected = [];
  const toMatch = [];
  for (const v of values) toMatch.push({ value: v });
  for (const s of specs) toMatch.push(s);
  const matched = new Set();
  for (const spec of toMatch) {
    let found = null;
    if (spec.index !== undefined && spec.index !== null) {
      found = options[spec.index] || null;
    } else if (spec.value !== undefined && spec.value !== null) {
      found = options.find((o) => o.value === spec.value) || null;
    } else if (spec.label !== undefined && spec.label !== null) {
      found = options.find((o) => o.label === spec.label || (o.textContent || '').trim() === spec.label) || null;
    }
    if (found) matched.add(found);
  }
  let picked = false;
  for (const opt of options) {
    if (this.multiple) {
      opt.selected = matched.has(opt);
    } else if (matched.has(opt) && !picked) {
      opt.selected = true;
      picked = true;
    } else {
      opt.selected = false;
    }
  }
  for (const opt of options) {
    if (opt.selected) selected.push(opt.value);
  }
  this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  this.dispatchEvent(new Event('change', { bubbles: true }));
  return selected;
}`;
var ELEMENT_SET_INPUT_FILES_FN = `function(payloads) {
  let input = this;
  if (!input || !input.isConnected) return 'Element is not attached to the DOM';
  if (input.nodeName !== 'INPUT') {
    const label = input.closest && input.closest('label');
    if (label && label.control) input = label.control;
  }
  if (input.nodeName !== 'INPUT') return 'Node is not an HTMLInputElement';
  if ((input.getAttribute('type') || '').toLowerCase() !== 'file') return 'Not an input[type=file] element';
  if (!input.multiple && payloads.length > 1) return 'Non-multiple file input can only accept single file';
  const dt = new DataTransfer();
  for (const p of payloads) {
    const bytes = Uint8Array.from(atob(p.buffer), (c) => c.charCodeAt(0));
    dt.items.add(new File([bytes], p.name, { type: p.mimeType }));
  }
  input.files = dt.files;
  input.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  input.dispatchEvent(new Event('change', { bubbles: true }));
  return null;
}`;

class RemoteJSHandleImpl {
  [HANDLE_BRAND] = true;
  host;
  fallbackPage;
  handleId;
  frameId;
  localValue;
  localUnserializable;
  unserializableValue;
  preview;
  disposed = false;
  constructor(opts) {
    this.host = opts.host ?? null;
    this.fallbackPage = opts.fallbackPage ?? null;
    this.handleId = opts.handleId ?? null;
    this.frameId = opts.frameId ?? null;
    this.localValue = opts.localValue;
    this.localUnserializable = !!opts.localUnserializable;
    this.unserializableValue = opts.unserializableValue ?? null;
    this.preview = opts.preview ?? (this.localUnserializable ? "JSHandle@object" : `JSHandle@${String(this.localValue)}`);
  }
  assertNotDisposed() {
    if (this.disposed) {
      throw new Error("JSHandle is disposed!");
    }
  }
  async jsonValue() {
    this.assertNotDisposed();
    if (this.unserializableValue !== null) {
      return decodeUnserializable(this.unserializableValue);
    }
    if (this.handleId === null) {
      if (this.localUnserializable) {
        throw new Error("JSHandle.jsonValue: value is not JSON-serializable");
      }
      return this.localValue;
    }
    if (!this.host) {
      throw new Error("JSHandle.jsonValue: missing handle host");
    }
    const resp = await this.host.client.send(this.host.sessionId, "call_on_handle", {
      handle_id: this.handleId,
      function_declaration: "function() { return this; }",
      args: [],
      return_by_value: true,
      await_promise: false
    });
    return unwrapReturnByValue(resp.data?.payload);
  }
  async dispose() {
    if (this.disposed)
      return;
    this.disposed = true;
    if (this.handleId !== null && this.host) {
      await this.host.client.send(this.host.sessionId, "release_handle", { handle_id: this.handleId }).catch(() => {});
    }
  }
  async evaluate(fn, arg) {
    this.assertNotDisposed();
    const fnSrc = buildFnSource(fn);
    if (this.handleId !== null && this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const functionDeclaration = needsHydration ? `function(__tree, ...__handles) { ${HYDRATE_HELPER_SRC} return (${fnSrc})(this, __prHydrate(__tree, __handles)); }` : wireArgs.length > 0 ? `function(__arg) { return (${fnSrc})(this, __arg); }` : `function() { return (${fnSrc})(this); }`;
      const resp = await this.host.client.send(this.host.sessionId, "call_on_handle", {
        handle_id: this.handleId,
        function_declaration: functionDeclaration,
        args: wireArgs,
        return_by_value: true,
        await_promise: true
      });
      await this.host.syncUrlBestEffort();
      return unwrapReturnByValue(resp.data?.payload);
    }
    if (this.localUnserializable) {
      throw new Error("JSHandle.evaluate: value is not JSON-serializable");
    }
    if (this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const selfArg = this.localValue === undefined ? { kind: "undefined" } : { kind: "value", value: this.localValue };
      const expression = needsHydration ? `(__self, __tree, ...__handles) => { ${HYDRATE_HELPER_SRC} return (${fnSrc})(__self, __prHydrate(__tree, __handles)); }` : wireArgs.length > 0 ? `(__self, __arg) => (${fnSrc})(__self, __arg)` : `(__self) => (${fnSrc})(__self)`;
      const resp = await this.host.client.send(this.host.sessionId, "eval_handle", {
        expression,
        args: [selfArg, ...wireArgs],
        return_by_value: true,
        await_promise: true,
        frame_id: this.frameId ?? undefined
      });
      return unwrapReturnByValue(resp.data?.payload);
    }
    if (this.fallbackPage) {
      const selfLit = serializeEvaluateArg(this.localValue);
      const serializedArgs = arg !== undefined ? `${selfLit}, ${serializeEvaluateArg(arg)}` : selfLit;
      return this.fallbackPage.evaluate(`((${fnSrc})(${serializedArgs}))`);
    }
    throw new Error("JSHandle.evaluate: handle has no page host");
  }
  async evaluateHandle(fn, arg) {
    this.assertNotDisposed();
    const fnSrc = buildFnSource(fn);
    if (this.handleId !== null && this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const functionDeclaration = needsHydration ? `function(__tree, ...__handles) { ${HYDRATE_HELPER_SRC} return (${fnSrc})(this, __prHydrate(__tree, __handles)); }` : wireArgs.length > 0 ? `function(__arg) { return (${fnSrc})(this, __arg); }` : `function() { return (${fnSrc})(this); }`;
      const resp = await this.host.client.send(this.host.sessionId, "call_on_handle", {
        handle_id: this.handleId,
        function_declaration: functionDeclaration,
        args: wireArgs,
        return_by_value: false,
        await_promise: true
      });
      return createHandleFromDescriptor(this.host, resp.data?.payload);
    }
    if (this.localUnserializable) {
      throw new Error("JSHandle.evaluateHandle: value is not JSON-serializable");
    }
    if (this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const selfArg = this.localValue === undefined ? { kind: "undefined" } : { kind: "value", value: this.localValue };
      const expression = needsHydration ? `(__self, __tree, ...__handles) => { ${HYDRATE_HELPER_SRC} return (${fnSrc})(__self, __prHydrate(__tree, __handles)); }` : wireArgs.length > 0 ? `(__self, __arg) => (${fnSrc})(__self, __arg)` : `(__self) => (${fnSrc})(__self)`;
      const resp = await this.host.client.send(this.host.sessionId, "eval_handle", {
        expression,
        args: [selfArg, ...wireArgs],
        return_by_value: false,
        await_promise: true,
        frame_id: this.frameId ?? undefined
      });
      return createHandleFromDescriptor(this.host, resp.data?.payload);
    }
    const val = await this.evaluate(fn, arg);
    return new RemoteJSHandleImpl({
      fallbackPage: this.fallbackPage,
      localValue: val
    });
  }
  async getProperty(propertyName) {
    this.assertNotDisposed();
    if (this.handleId !== null && this.host) {
      const resp = await this.host.client.send(this.host.sessionId, "call_on_handle", {
        handle_id: this.handleId,
        function_declaration: "function(k) { return this == null ? undefined : this[k]; }",
        args: [{ kind: "value", value: propertyName }],
        return_by_value: false,
        await_promise: false
      });
      return createHandleFromDescriptor(this.host, resp.data?.payload);
    }
    if (this.localUnserializable) {
      throw new Error("JSHandle.getProperty: value is not JSON-serializable");
    }
    const propVal = this.localValue !== null && this.localValue !== undefined ? this.localValue[propertyName] : undefined;
    return new RemoteJSHandleImpl({
      host: this.host,
      fallbackPage: this.fallbackPage,
      localValue: propVal
    });
  }
  async getProperties() {
    this.assertNotDisposed();
    if (this.handleId !== null && this.host) {
      const resp = await this.host.client.send(this.host.sessionId, "get_handle_properties", {
        handle_id: this.handleId
      });
      const entries = resp.data?.payload ?? [];
      const map = new Map;
      for (const entry of entries) {
        map.set(entry.name, createHandleFromDescriptor(this.host, entry.descriptor));
      }
      return map;
    }
    if (this.localUnserializable) {
      throw new Error("JSHandle.getProperties: value is not JSON-serializable");
    }
    const map = new Map;
    if (this.localValue !== null && typeof this.localValue === "object") {
      for (const [k, v] of Object.entries(this.localValue)) {
        map.set(k, new RemoteJSHandleImpl({
          host: this.host,
          fallbackPage: this.fallbackPage,
          localValue: v
        }));
      }
    }
    return map;
  }
  asElement() {
    return null;
  }
  toString() {
    if (this.disposed)
      return "JSHandle@disposed";
    return this.preview;
  }
}

class ElementHandleImpl extends RemoteJSHandleImpl {
  requireHost(method) {
    this.assertNotDisposed();
    if (!this.host || !this.handleId) {
      throw new Error(`elementHandle.${method}: ElementHandle is not bound to a remote element`);
    }
    return { host: this.host, handleId: this.handleId };
  }
  asElement() {
    return this;
  }
  async callSelf(fnDecl, args = [], awaitPromise = false) {
    const { host, handleId } = this.requireHost("call");
    const resp = await host.client.send(host.sessionId, "call_on_handle", {
      handle_id: handleId,
      function_declaration: fnDecl,
      args,
      return_by_value: true,
      await_promise: awaitPromise
    });
    return unwrapReturnByValue(resp.data?.payload);
  }
  async $(selector) {
    const { host, handleId } = this.requireHost("$");
    return queryHandleOnHost(host, selector, { parentHandleId: handleId });
  }
  async $$(selector) {
    const { host, handleId } = this.requireHost("$$");
    return queryHandlesOnHost(host, selector, { parentHandleId: handleId });
  }
  async $eval(selector, pageFunction, arg) {
    const { host, handleId } = this.requireHost("$eval");
    return dollarEvalOnHost(host, selector, pageFunction, arg, {
      parentHandleId: handleId,
      frameId: this.frameId ?? undefined
    });
  }
  async $$eval(selector, pageFunction, arg) {
    const { host, handleId } = this.requireHost("$$eval");
    return doubleDollarEvalOnHost(host, selector, pageFunction, arg, {
      parentHandleId: handleId,
      frameId: this.frameId ?? undefined
    });
  }
  async waitForSelector(selector, options) {
    const { host, handleId } = this.requireHost("waitForSelector");
    return waitForSelectorOnHost(host, selector, options, {
      parentHandleId: handleId,
      frameId: this.frameId ?? undefined
    });
  }
  async scrollIntoViewIfNeeded(_options) {
    this.requireHost("scrollIntoViewIfNeeded");
    await this.callSelf(`function() {
        if (!this.isConnected) throw new Error('Element is not attached to the DOM');
        const r = this.getBoundingClientRect();
        const inView = r.top >= 0 && r.left >= 0 && r.bottom <= window.innerHeight && r.right <= window.innerWidth;
        if (!inView) this.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      }`);
  }
  async ancestorFrameOffset() {
    if (!this.frameId || this.frameId === "main") {
      return { x: 0, y: 0 };
    }
    const owner = await this.ownerFrame();
    if (!owner || !owner.parentFrame()) {
      return { x: 0, y: 0 };
    }
    let ox = 0;
    let oy = 0;
    let cur = owner;
    while (cur && cur.parentFrame()) {
      const parent = cur.parentFrame();
      const fname = cur.name();
      const furl = cur.url();
      let found = null;
      try {
        const iframes = await parent.$$("iframe, frame");
        try {
          for (const el of iframes) {
            const matches = await el.evaluate((node, spec) => {
              const n = node.getAttribute("name") || "";
              const id = node.id || "";
              const src = node.getAttribute("src") || "";
              if (spec.name && (n === spec.name || id === spec.name))
                return true;
              if (spec.url && src && (spec.url === src || spec.url.endsWith(src)))
                return true;
              try {
                if (spec.url && node.contentWindow?.location?.href === spec.url)
                  return true;
              } catch {}
              return false;
            }, { name: fname, url: furl });
            if (matches) {
              const r = await el.evaluate((node) => {
                const rect = node.getBoundingClientRect();
                const cs = window.getComputedStyle(node);
                const bl = parseFloat(cs.borderLeftWidth) || 0;
                const bt = parseFloat(cs.borderTopWidth) || 0;
                const pl = parseFloat(cs.paddingLeft) || 0;
                const pt = parseFloat(cs.paddingTop) || 0;
                return { x: rect.x + bl + pl, y: rect.y + bt + pt };
              });
              found = r;
              break;
            }
          }
        } finally {
          await Promise.all(iframes.map((el) => el.dispose().catch(() => {})));
        }
      } catch {}
      if (found) {
        ox += found.x;
        oy += found.y;
      }
      cur = parent;
    }
    return { x: ox, y: oy };
  }
  async boundingBox() {
    this.requireHost("boundingBox");
    const local = await this.callSelf(`function() {
        if (!this.isConnected) return null;
        const r = this.getBoundingClientRect();
        if (r.width === 0 && r.height === 0) return null;
        let ox = 0;
        let oy = 0;
        let reachedTop = true;
        try {
          let win = this.ownerDocument && this.ownerDocument.defaultView ? this.ownerDocument.defaultView : window;
          while (win && win !== win.top) {
            const fe = win.frameElement;
            if (!fe) { reachedTop = false; break; }
            const fr = fe.getBoundingClientRect();
            const cs = win.parent.getComputedStyle(fe);
            ox += fr.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
            oy += fr.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
            win = win.parent;
          }
        } catch {
          reachedTop = false;
        }
        return { x: r.x + ox, y: r.y + oy, width: r.width, height: r.height, reachedTop };
      }`);
    if (!local)
      return null;
    if (!local.reachedTop) {
      const extra = await this.ancestorFrameOffset();
      return {
        x: local.x + extra.x,
        y: local.y + extra.y,
        width: local.width,
        height: local.height
      };
    }
    return { x: local.x, y: local.y, width: local.width, height: local.height };
  }
  async clickPoint(method, options) {
    const { host } = this.requireHost(method);
    const timeout = options?.timeout ?? host.defaultTimeout();
    const deadline = timeout === 0 ? Infinity : Date.now() + timeout;
    while (true) {
      if (!options?.force) {
        const visible = await this.isVisible();
        const enabled = await this.isEnabled();
        if (visible && enabled) {
          await this.scrollIntoViewIfNeeded();
          const box = await this.boundingBox();
          if (box && box.width > 0 && box.height > 0) {
            return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
          }
        }
      } else {
        await this.scrollIntoViewIfNeeded();
        const box = await this.boundingBox();
        if (box) {
          return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
        }
      }
      if (Date.now() >= deadline) {
        throw new Error(`elementHandle.${method}: Timeout ${timeout}ms exceeded`);
      }
      await new Promise((r) => setTimeout(r, 25));
    }
  }
  async withModifiers(modifiers, fn) {
    const page = this.host.page();
    const mods = modifiers ?? [];
    for (const m of mods) {
      await page.keyboard.down(m);
    }
    try {
      await fn();
    } finally {
      for (let i = mods.length - 1;i >= 0; i--) {
        await page.keyboard.up(mods[i]);
      }
    }
  }
  async click(options) {
    const { host } = this.requireHost("click");
    const pt = await this.clickPoint("click", options);
    await this.withModifiers(options?.modifiers, async () => {
      await host.page().mouse.click(pt.x, pt.y, {
        button: options?.button ?? "left",
        clickCount: options?.clickCount ?? 1
      });
    });
    await host.syncUrlBestEffort();
  }
  async dblclick(options) {
    const { host } = this.requireHost("dblclick");
    const pt = await this.clickPoint("dblclick", options);
    await this.withModifiers(options?.modifiers, async () => {
      await host.page().mouse.dblclick(pt.x, pt.y, {
        button: options?.button ?? "left"
      });
    });
    await host.syncUrlBestEffort();
  }
  async hover(options) {
    const { host } = this.requireHost("hover");
    const pt = await this.clickPoint("hover", options);
    await this.withModifiers(options?.modifiers, async () => {
      await host.page().mouse.move(pt.x, pt.y);
    });
  }
  async fill(value, _options) {
    this.requireHost("fill");
    await this.callSelf(ELEMENT_FILL_FN, [{ kind: "value", value }]);
  }
  async focus() {
    this.requireHost("focus");
    await this.callSelf(`function() {
      if (!this.isConnected) throw new Error('Element is not attached to the DOM');
      this.focus();
    }`);
  }
  async blur() {
    this.requireHost("blur");
    await this.callSelf(`function() {
      if (!this.isConnected) throw new Error('Element is not attached to the DOM');
      this.blur();
    }`);
  }
  async type(text, options) {
    const { host } = this.requireHost("type");
    await this.focus();
    await host.page().keyboard.type(text, { delay: options?.delay });
  }
  async press(key, options) {
    const { host } = this.requireHost("press");
    await this.focus();
    await host.page().keyboard.press(key);
    if (!options?.noWaitAfter) {
      await host.syncUrlBestEffort();
    }
  }
  async check(options) {
    this.requireHost("check");
    if (await this.isChecked())
      return;
    await this.click({ force: options?.force, timeout: options?.timeout });
    if (!await this.isChecked()) {
      await this.callSelf(`function() {
        if (this.tagName === 'INPUT') {
          this.checked = true;
          this.dispatchEvent(new Event('input', { bubbles: true }));
          this.dispatchEvent(new Event('change', { bubbles: true }));
        }
      }`);
    }
  }
  async uncheck(options) {
    this.requireHost("uncheck");
    if (!await this.isChecked())
      return;
    await this.click({ force: options?.force, timeout: options?.timeout });
    if (await this.isChecked()) {
      await this.callSelf(`function() {
        if (this.tagName === 'INPUT') {
          this.checked = false;
          this.dispatchEvent(new Event('input', { bubbles: true }));
          this.dispatchEvent(new Event('change', { bubbles: true }));
        }
      }`);
    }
  }
  async selectOption(values, _options) {
    this.requireHost("selectOption");
    const rawArr = Array.isArray(values) ? values : [values];
    const stringValues = [];
    const specs = [];
    for (const item of rawArr) {
      if (typeof item === "string") {
        stringValues.push(item);
      } else if (isJSHandleLike(item)) {
        const val = await item.getAttribute("value");
        if (val !== null)
          stringValues.push(val);
      } else if (item && typeof item === "object") {
        specs.push({ value: item.value, label: item.label, index: item.index });
      }
    }
    return this.callSelf(ELEMENT_SELECT_OPTION_FN, [
      { kind: "value", value: specs },
      { kind: "value", value: stringValues }
    ]);
  }
  async setInputFiles(files, _options) {
    this.requireHost("setInputFiles");
    const list = Array.isArray(files) ? files : [files];
    const payloads = [];
    for (const item of list) {
      if (typeof item === "string") {
        const resolved = path2.resolve(item);
        const bytes = await fs3.readFile(resolved);
        const name = path2.basename(resolved);
        payloads.push({
          name,
          mimeType: guessMimeType(name),
          buffer: bytes.toString("base64")
        });
      } else if (item && typeof item === "object" && typeof item.name === "string") {
        payloads.push({
          name: item.name,
          mimeType: item.mimeType || guessMimeType(item.name),
          buffer: Buffer.from(item.buffer).toString("base64")
        });
      } else {
        throw new Error("elementHandle.setInputFiles expects file path(s) or FilePayload(s)");
      }
    }
    const errMsg = await this.callSelf(ELEMENT_SET_INPUT_FILES_FN, [
      { kind: "value", value: payloads }
    ]);
    if (errMsg) {
      throw new Error(`elementHandle.setInputFiles: ${errMsg}`);
    }
  }
  async screenshot(options) {
    const { host } = this.requireHost("screenshot");
    await this.scrollIntoViewIfNeeded();
    const box = await this.boundingBox();
    if (!box || box.width <= 0 || box.height <= 0) {
      throw new Error("elementHandle.screenshot: Element is not visible");
    }
    return host.page().screenshot({
      ...options,
      clip: box
    });
  }
  async textContent() {
    this.requireHost("textContent");
    return this.callSelf("function() { return this.textContent; }");
  }
  async innerText() {
    this.requireHost("innerText");
    return this.callSelf('function() { return this.innerText ?? ""; }');
  }
  async innerHTML() {
    this.requireHost("innerHTML");
    return this.callSelf('function() { return this.innerHTML ?? ""; }');
  }
  async getAttribute(name) {
    this.requireHost("getAttribute");
    return this.callSelf("function(n) { return this.getAttribute(n); }", [
      { kind: "value", value: name }
    ]);
  }
  async inputValue(_options) {
    this.requireHost("inputValue");
    return this.callSelf(`function() {
      const tag = this.tagName;
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') {
        throw new Error('Node is not an <input>, <textarea> or <select> element');
      }
      return String(this.value ?? '');
    }`);
  }
  async isVisible() {
    this.requireHost("isVisible");
    return Boolean(await this.callSelf(ELEMENT_VISIBILITY_FN));
  }
  async isHidden() {
    return !await this.isVisible();
  }
  async isEnabled() {
    this.requireHost("isEnabled");
    return Boolean(await this.callSelf(ELEMENT_ENABLED_FN));
  }
  async isDisabled() {
    return !await this.isEnabled();
  }
  async isChecked() {
    this.requireHost("isChecked");
    return Boolean(await this.callSelf(ELEMENT_CHECKED_FN));
  }
  async isEditable() {
    this.requireHost("isEditable");
    return Boolean(await this.callSelf(ELEMENT_EDITABLE_FN));
  }
  async waitForElementState(state, options) {
    const { host } = this.requireHost("waitForElementState");
    const timeout = options?.timeout ?? host.defaultTimeout();
    const deadline = timeout === 0 ? Infinity : Date.now() + timeout;
    let lastBox = null;
    while (true) {
      let satisfied = false;
      try {
        switch (state) {
          case "visible":
            satisfied = await this.isVisible();
            break;
          case "hidden":
            satisfied = await this.isHidden();
            break;
          case "enabled":
            satisfied = await this.isEnabled();
            break;
          case "disabled":
            satisfied = await this.isDisabled();
            break;
          case "editable":
            satisfied = await this.isEditable();
            break;
          case "stable": {
            const box = await this.boundingBox();
            if (box && lastBox && Math.abs(box.x - lastBox.x) < 0.5 && Math.abs(box.y - lastBox.y) < 0.5 && Math.abs(box.width - lastBox.width) < 0.5 && Math.abs(box.height - lastBox.height) < 0.5) {
              satisfied = true;
            }
            lastBox = box;
            break;
          }
          default:
            throw new Error(`elementHandle.waitForElementState: unknown state ${JSON.stringify(state)}`);
        }
      } catch (err) {
        if (isTestAbortedError(err))
          throw err;
        if (state === "hidden")
          return;
        throw err;
      }
      if (satisfied)
        return;
      if (Date.now() >= deadline) {
        throw new Error(`elementHandle.waitForElementState: Timeout ${timeout}ms exceeded waiting for element to be ${state}`);
      }
      await new Promise((r) => setTimeout(r, 25));
    }
  }
  async contentFrame() {
    const { host } = this.requireHost("contentFrame");
    const info = await this.callSelf(`function() {
        if (!this || !this.isConnected) return null;
        if (this.tagName !== 'IFRAME' && this.tagName !== 'FRAME') return null;
        let src = this.getAttribute('src') || '';
        try {
          if (this.contentWindow && this.contentWindow.location && this.contentWindow.location.href) {
            src = this.contentWindow.location.href;
          }
        } catch {}
        return { name: this.getAttribute('name') || '', id: this.id || '', src };
      }`);
    if (!info)
      return null;
    return host.resolveContentFrame(info);
  }
  async ownerFrame() {
    const { host } = this.requireHost("ownerFrame");
    return host.resolveFrameById(this.frameId);
  }
}
function createHandleFromDescriptor(host, desc) {
  if (!desc) {
    return new RemoteJSHandleImpl({
      host,
      handleId: null,
      localValue: undefined,
      preview: "JSHandle@undefined"
    });
  }
  if (desc.is_element && desc.handle_id) {
    return new ElementHandleImpl({
      host,
      handleId: desc.handle_id,
      frameId: desc.frame_id ?? null,
      preview: desc.preview
    });
  }
  return new RemoteJSHandleImpl({
    host,
    handleId: desc.handle_id ?? null,
    frameId: desc.frame_id ?? null,
    localValue: desc.value,
    unserializableValue: desc.unserializable_value ?? null,
    preview: desc.preview
  });
}
async function evalWithHandlesOnHost(host, fn, arg, frameId) {
  await host.waitDialogReady();
  const fnSrc = buildFnSource(fn);
  const { wireArgs, needsHydration } = marshalSingleArg(arg);
  let expression;
  let args;
  if (typeof fn === "string" && arg === undefined) {
    expression = fn;
    args = [];
  } else if (needsHydration) {
    expression = `(__tree, ...__handles) => { ${HYDRATE_HELPER_SRC} return (${fnSrc})(__prHydrate(__tree, __handles)); }`;
    args = wireArgs;
  } else if (wireArgs.length > 0) {
    expression = fnSrc;
    args = wireArgs;
  } else {
    expression = `(${fnSrc})()`;
    args = [];
  }
  const resp = await host.client.send(host.sessionId, "eval_handle", {
    expression,
    args,
    return_by_value: true,
    await_promise: true,
    frame_id: frameId || undefined,
    timeout_ms: host.defaultTimeout() || undefined
  });
  await host.syncUrlBestEffort();
  return unwrapReturnByValue(resp.data?.payload);
}
async function evalHandleOnHost(host, fn, arg, frameId) {
  await host.waitDialogReady();
  const fnSrc = buildFnSource(fn);
  const { wireArgs, needsHydration } = marshalSingleArg(arg);
  let expression;
  let args;
  if (typeof fn === "string" && arg === undefined) {
    expression = fn;
    args = [];
  } else if (needsHydration) {
    expression = `(__tree, ...__handles) => { ${HYDRATE_HELPER_SRC} return (${fnSrc})(__prHydrate(__tree, __handles)); }`;
    args = wireArgs;
  } else if (wireArgs.length > 0) {
    expression = fnSrc;
    args = wireArgs;
  } else {
    expression = `(${fnSrc})()`;
    args = [];
  }
  const resp = await host.client.send(host.sessionId, "eval_handle", {
    expression,
    args,
    return_by_value: false,
    await_promise: true,
    frame_id: frameId || undefined,
    timeout_ms: host.defaultTimeout() || undefined
  });
  return createHandleFromDescriptor(host, resp.data?.payload);
}
async function queryHandleOnHost(host, selector, opts) {
  const effectiveLocator = opts?.locator ?? (!opts?.parentHandleId && selector ? { steps: selectorToSteps(selector) } : undefined);
  const resp = await host.client.send(host.sessionId, "query_handle", {
    selector,
    parent_handle_id: opts?.parentHandleId,
    frame_id: opts?.frameId || undefined,
    locator: effectiveLocator
  });
  const desc = resp.data?.payload;
  if (!desc || !desc.handle_id || !desc.is_element) {
    return null;
  }
  return createHandleFromDescriptor(host, desc).asElement();
}
async function queryHandlesOnHost(host, selector, opts) {
  const effectiveLocator = opts?.locator ?? (!opts?.parentHandleId && selector ? { steps: selectorToSteps(selector) } : undefined);
  const resp = await host.client.send(host.sessionId, "query_handles", {
    selector,
    parent_handle_id: opts?.parentHandleId,
    frame_id: opts?.frameId || undefined,
    locator: effectiveLocator
  });
  const list = resp.data?.payload ?? [];
  const out = [];
  for (const desc of list) {
    if (desc && desc.handle_id && desc.is_element) {
      const el = createHandleFromDescriptor(host, desc).asElement();
      if (el)
        out.push(el);
    }
  }
  return out;
}
async function dollarEvalOnHost(host, selector, pageFunction, arg, opts) {
  const handle = await queryHandleOnHost(host, selector, opts);
  if (!handle) {
    throw new Error(`Failed to find element matching selector "${selector}"`);
  }
  try {
    return await handle.evaluate(pageFunction, arg);
  } finally {
    await handle.dispose();
  }
}
async function doubleDollarEvalOnHost(host, selector, pageFunction, arg, opts) {
  const handles = await queryHandlesOnHost(host, selector, opts);
  try {
    const fnSrc = buildFnSource(pageFunction);
    const { wireArgs: extraArgs, needsHydration } = marshalSingleArg(arg);
    const elemArgs = handles.map((h) => ({
      kind: "handle",
      handle_id: h.handleId
    }));
    const count = elemArgs.length;
    let expression;
    let args;
    if (needsHydration) {
      expression = `(...__all) => { ${HYDRATE_HELPER_SRC} const __els = __all.slice(0, ${count}); const __tree = __all[${count}]; const __hs = __all.slice(${count + 1}); return (${fnSrc})(__els, __prHydrate(__tree, __hs)); }`;
      args = [...elemArgs, ...extraArgs];
    } else if (extraArgs.length > 0) {
      expression = `(...__all) => { const __els = __all.slice(0, ${count}); return (${fnSrc})(__els, __all[${count}]); }`;
      args = [...elemArgs, ...extraArgs];
    } else if (elemArgs.length === 0) {
      expression = `(${fnSrc})([])`;
      args = [];
    } else {
      expression = `(...__els) => (${fnSrc})(__els)`;
      args = elemArgs;
    }
    const resp = await host.client.send(host.sessionId, "eval_handle", {
      expression,
      args,
      return_by_value: true,
      await_promise: true,
      frame_id: opts?.frameId || undefined,
      timeout_ms: host.defaultTimeout() || undefined
    });
    return unwrapReturnByValue(resp.data?.payload);
  } finally {
    await Promise.all(handles.map((h) => h.dispose().catch(() => {})));
  }
}
async function waitForSelectorOnHost(host, selector, options, opts) {
  const state = options?.state ?? "visible";
  if (state !== "attached" && state !== "detached" && state !== "visible" && state !== "hidden") {
    throw new Error(`waitForSelector: state must be one of "attached", "detached", "visible", "hidden"; got ${JSON.stringify(state)}`);
  }
  const rawTimeout = options?.timeout ?? host.defaultTimeout();
  const timeout = rawTimeout === 0 ? 300000 : rawTimeout;
  const deadline = rawTimeout === 0 ? Infinity : Date.now() + timeout;
  while (true) {
    try {
      const handle = await queryHandleOnHost(host, selector, opts);
      if (state === "detached") {
        if (!handle)
          return null;
        await handle.dispose();
      } else if (state === "hidden") {
        if (!handle)
          return null;
        const hidden = await handle.isHidden();
        await handle.dispose();
        if (hidden)
          return null;
      } else if (state === "attached") {
        if (handle)
          return handle;
      } else {
        if (handle) {
          if (await handle.isVisible())
            return handle;
          await handle.dispose();
        }
      }
    } catch (err) {
      if (isTestAbortedError(err))
        throw err;
    }
    if (Date.now() >= deadline) {
      throw new Error(`waitForSelector: Timeout ${timeout}ms exceeded waiting for selector ${JSON.stringify(selector)} to be ${state}`);
    }
    await new Promise((r) => setTimeout(r, 25));
  }
}

// src/locator.ts
function buildScreenshotQuery(options) {
  let type = options?.type ?? "png";
  if (!options?.type && options?.path) {
    const ext = path3.extname(options.path).toLowerCase();
    if (ext === ".jpg" || ext === ".jpeg") {
      type = "jpeg";
    }
  }
  if (options?.quality !== undefined) {
    if (type !== "jpeg") {
      throw new Error("quality is unsupported for the png screenshots");
    }
    if (typeof options.quality !== "number" || !Number.isFinite(options.quality) || options.quality < 0 || options.quality > 100) {
      throw new Error("quality must be between 0 and 100");
    }
  }
  if (options?.clip !== undefined) {
    const { x, y, width, height } = options.clip;
    if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
      throw new Error("Clipped area is either empty or outside the resulting image");
    }
  }
  const maskChains = (options?.mask ?? []).filter((m) => isLocatorLike(m)).map((m) => m.chain);
  const query = {
    query: "screenshot",
    full_page: !!options?.fullPage,
    type
  };
  if (options?.clip !== undefined) {
    query.clip = {
      x: options.clip.x,
      y: options.clip.y,
      width: options.clip.width,
      height: options.clip.height
    };
  }
  if (options?.quality !== undefined) {
    query.quality = Math.round(options.quality);
  }
  if (options?.omitBackground !== undefined) {
    query.omit_background = !!options.omitBackground;
  }
  if (maskChains.length > 0) {
    query.mask = maskChains;
  }
  if (options?.maskColor !== undefined) {
    query.mask_color = options.maskColor;
  }
  if (options?.animations !== undefined) {
    query.animations = options.animations;
  }
  if (options?.caret !== undefined) {
    query.caret = options.caret;
  }
  if (options?.scale !== undefined) {
    query.scale = options.scale;
  }
  return query;
}
function toStringMatcher(input, exact) {
  if (input instanceof RegExp) {
    return {
      match_kind: "regex",
      source: input.source,
      flags: input.flags.replace(/g/g, "")
    };
  }
  return exact ? { match_kind: "exact", value: input } : { match_kind: "substring", value: input };
}
var SET_INPUT_FILES_FN = `(input, payloads) => {
  // retarget(node, 'follow-label'): a <label> stands for its control.
  if (!input.matches('input, textarea, select') && !input.isContentEditable) {
    input = input.closest('button, [role=button], [role=checkbox], [role=radio]') || input;
  }
  if (!input.matches('a, input, textarea, button, select, option, optgroup, [role=link], [role=button], [role=checkbox], [role=radio]')
      && !input.isContentEditable) {
    const label = input.closest('label');
    if (label && label.control) input = label.control;
  }
  if (input.nodeName !== 'INPUT') return 'Node is not an HTMLInputElement';
  if ((input.getAttribute('type') || '').toLowerCase() !== 'file') return 'Not an input[type=file] element';
  if (!input.multiple && payloads.length > 1) return 'Non-multiple file input can only accept single file';
  const dt = new DataTransfer();
  for (const p of payloads) {
    const bytes = Uint8Array.from(atob(p.buffer), (c) => c.charCodeAt(0));
    dt.items.add(new File([bytes], p.name, { type: p.mimeType }));
  }
  input.files = dt.files;
  input.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  input.dispatchEvent(new Event('change', { bubbles: true }));
  return null;
}`;
var MIME_BY_EXT2 = {
  txt: "text/plain",
  html: "text/html",
  htm: "text/html",
  css: "text/css",
  csv: "text/csv",
  js: "text/javascript",
  mjs: "text/javascript",
  json: "application/json",
  xml: "application/xml",
  pdf: "application/pdf",
  zip: "application/zip",
  gz: "application/gzip",
  md: "text/markdown",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  svg: "image/svg+xml",
  ico: "image/vnd.microsoft.icon",
  bmp: "image/bmp",
  avif: "image/avif",
  mp3: "audio/mpeg",
  wav: "audio/wav",
  ogg: "audio/ogg",
  mp4: "video/mp4",
  webm: "video/webm",
  wasm: "application/wasm",
  doc: "application/msword",
  docx: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  xls: "application/vnd.ms-excel",
  xlsx: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
};
function guessMimeType2(name) {
  const ext = name.includes(".") ? name.split(".").pop().toLowerCase() : "";
  return MIME_BY_EXT2[ext] ?? "application/octet-stream";
}
var LOCATOR_BRAND = Symbol.for("playright.LocatorImpl");
function isLocatorLike(val) {
  return val instanceof LocatorImpl || typeof val === "object" && val !== null && val[LOCATOR_BRAND] === true;
}
var RETRYABLE_ACTION_CODES = new Set([
  "ELEMENT_NOT_FOUND",
  "ELEMENT_NOT_VISIBLE",
  "ELEMENT_DISABLED",
  "ELEMENT_OBSCURED",
  "ELEMENT_NOT_STABLE",
  "STALE_REF"
]);
function isRetryableActionError(err) {
  if (isTestAbortedError(err))
    return false;
  return err instanceof PlayRightRpcError && RETRYABLE_ACTION_CODES.has(err.code);
}
function splitChainedSelector(selector) {
  const parts = [];
  let br = 0;
  let pr = 0;
  let q = "";
  let start = 0;
  for (let i = 0;i < selector.length; i++) {
    const c = selector[i];
    if (q) {
      if (c === "\\")
        i++;
      else if (c === q)
        q = "";
      continue;
    }
    if (c === "\\") {
      i++;
      continue;
    }
    if (c === '"' || c === "'") {
      q = c;
      continue;
    }
    if (c === "[") {
      br++;
      continue;
    }
    if (c === "]") {
      if (br > 0)
        br--;
      continue;
    }
    if (c === "(") {
      pr++;
      continue;
    }
    if (c === ")") {
      if (pr > 0)
        pr--;
      continue;
    }
    if (br === 0 && pr === 0 && c === ">" && selector[i + 1] === ">") {
      const part = selector.slice(start, i).trim();
      if (part)
        parts.push(part);
      i++;
      start = i + 1;
    }
  }
  const tail = selector.slice(start).trim();
  if (tail)
    parts.push(tail);
  return parts;
}
function parseSelectorRegex(raw) {
  const s = raw.trim();
  const m = s.match(/^\/((?:\\.|[^\\/])+)\/([gimsuyd]*)$/);
  if (!m)
    return null;
  try {
    return new RegExp(m[1], m[2]);
  } catch {
    return null;
  }
}
function hasTopLevelCombinator(rest) {
  let br = 0;
  let pr = 0;
  let q = "";
  for (let i = 0;i < rest.length; i++) {
    const c = rest[i];
    if (q) {
      if (c === "\\")
        i++;
      else if (c === q)
        q = "";
      continue;
    }
    if (c === "\\") {
      i++;
      continue;
    }
    if (c === '"' || c === "'")
      q = c;
    else if (c === "[")
      br++;
    else if (c === "]" && br > 0)
      br--;
    else if (c === "(")
      pr++;
    else if (c === ")" && pr > 0)
      pr--;
    else if (br === 0 && pr === 0 && (/\s/.test(c) || c === ">" || c === "+" || c === "~" || c === ",")) {
      return true;
    }
  }
  return false;
}
function unquoteSelectorText(raw) {
  const s = raw.trim();
  if (s.length >= 2 && (s[0] === '"' && s[s.length - 1] === '"' || s[0] === "'" && s[s.length - 1] === "'")) {
    const quote = s[0];
    let out = "";
    for (let i = 1;i < s.length - 1; i++) {
      if (s[i] === "\\" && i + 1 < s.length - 1) {
        const next = s[++i];
        out += next === "n" ? `
` : next === "t" ? "\t" : next === "r" ? "\r" : next === quote ? quote : next;
      } else {
        out += s[i];
      }
    }
    return { value: out, quoted: true };
  }
  return { value: s, quoted: false };
}
function extractTextPseudos(segment) {
  {
    let br = 0;
    let pr = 0;
    let q = "";
    for (let i = 0;i < segment.length; i++) {
      const c = segment[i];
      if (q) {
        if (c === "\\")
          i++;
        else if (c === q)
          q = "";
        continue;
      }
      if (c === "\\") {
        i++;
        continue;
      }
      if (c === '"' || c === "'")
        q = c;
      else if (c === "[")
        br++;
      else if (c === "]" && br > 0)
        br--;
      else if (c === "(")
        pr++;
      else if (c === ")" && pr > 0)
        pr--;
      else if (br === 0 && pr === 0 && c === ",") {
        return { css: segment.trim(), pseudos: [] };
      }
    }
  }
  const pseudos = [];
  let out = "";
  let br = 0;
  let pr = 0;
  let q = "";
  let i = 0;
  while (i < segment.length) {
    const c = segment[i];
    if (q) {
      out += c;
      if (c === "\\" && i + 1 < segment.length) {
        out += segment[++i];
      } else if (c === q) {
        q = "";
      }
      i++;
      continue;
    }
    if (c === "\\" && i + 1 < segment.length) {
      out += c + segment[++i];
      i++;
      continue;
    }
    if (c === '"' || c === "'") {
      q = c;
      out += c;
      i++;
      continue;
    }
    if (c === "[") {
      br++;
      out += c;
      i++;
      continue;
    }
    if (c === "]") {
      if (br > 0)
        br--;
      out += c;
      i++;
      continue;
    }
    if (c === "(") {
      pr++;
      out += c;
      i++;
      continue;
    }
    if (c === ")") {
      if (pr > 0)
        pr--;
      out += c;
      i++;
      continue;
    }
    if (br === 0 && pr === 0 && c === ":") {
      let matched = null;
      let prefixLen = 0;
      if (segment.startsWith(":has-text(", i)) {
        matched = "has-text";
        prefixLen = ":has-text(".length;
      } else if (segment.startsWith(":text-is(", i)) {
        matched = "text-is";
        prefixLen = ":text-is(".length;
      } else if (segment.startsWith(":text(", i)) {
        matched = "text";
        prefixLen = ":text(".length;
      }
      if (matched) {
        let j = i + prefixLen;
        let depth = 1;
        let pq = "";
        while (j < segment.length && depth > 0) {
          const pc = segment[j];
          if (pq) {
            if (pc === "\\")
              j++;
            else if (pc === pq)
              pq = "";
          } else if (pc === '"' || pc === "'") {
            pq = pc;
          } else if (pc === "(") {
            depth++;
          } else if (pc === ")") {
            depth--;
            if (depth === 0)
              break;
          }
          j++;
        }
        if (depth === 0) {
          const rest = segment.slice(j + 1).trim();
          if (!hasTopLevelCombinator(rest)) {
            const inner = segment.slice(i + prefixLen, j);
            const { value, quoted } = unquoteSelectorText(inner);
            const regexVal = !quoted && matched !== "text-is" ? parseSelectorRegex(inner) : null;
            pseudos.push({ kind: matched, value: regexVal ?? value });
            i = j + 1;
            continue;
          }
        }
      }
    }
    out += c;
    i++;
  }
  return { css: out.trim(), pseudos };
}
function parseNthMatchSegment(segment) {
  if (!segment.startsWith(":nth-match(") || !segment.endsWith(")"))
    return null;
  let depth = 0;
  let br = 0;
  let q = "";
  let commaIdx = -1;
  for (let i = ":nth-match(".length - 1;i < segment.length; i++) {
    const c = segment[i];
    if (q) {
      if (c === "\\")
        i++;
      else if (c === q)
        q = "";
      continue;
    }
    if (c === '"' || c === "'") {
      q = c;
      continue;
    }
    if (c === "[")
      br++;
    else if (c === "]" && br > 0)
      br--;
    else if (c === "(")
      depth++;
    else if (c === ")") {
      depth--;
      if (depth === 0 && i !== segment.length - 1)
        return null;
    } else if (depth === 1 && br === 0 && c === ",") {
      commaIdx = i;
    }
  }
  if (depth !== 0 || commaIdx < 0)
    return null;
  const subSel = segment.slice(":nth-match(".length, commaIdx).trim();
  const idxOneBased = Number(segment.slice(commaIdx + 1, -1).trim());
  if (!subSel || !Number.isInteger(idxOneBased) || idxOneBased < 1)
    return null;
  return { subSel, index: idxOneBased - 1 };
}
function selectorToSteps(rawSelector) {
  const trimmed = rawSelector.trim();
  const parts = splitChainedSelector(trimmed);
  if (parts.length === 0) {
    return [{ kind: "css", selector: rawSelector }];
  }
  const steps = [];
  for (const part of parts) {
    const nthMatch = parseNthMatchSegment(part);
    if (nthMatch) {
      steps.push(...selectorToSteps(nthMatch.subSel), { kind: "nth", index: nthMatch.index });
      continue;
    }
    if (part.startsWith("xpath=") || part.startsWith("//") || part.startsWith("..")) {
      steps.push({
        kind: "x_path",
        expression: part.startsWith("xpath=") ? part.slice(6) : part
      });
      continue;
    }
    if (part.startsWith("nth=")) {
      const rawIdx = part.slice(4).trim();
      const idx = Math.trunc(Number(rawIdx));
      if (rawIdx !== "" && Number.isFinite(idx)) {
        steps.push({ kind: "nth", index: idx });
        continue;
      }
    }
    const attrEngineMatch = part.match(/^(id|data-testid|data-test-id|data-test)=(.*)$/s);
    if (attrEngineMatch) {
      const attrName = attrEngineMatch[1];
      const { value } = unquoteSelectorText(attrEngineMatch[2]);
      steps.push({ kind: "test_id", attribute: attrName, matcher: toStringMatcher(value, true) });
      continue;
    }
    if (part.startsWith("text=")) {
      const body = part.slice(5);
      const { value, quoted } = unquoteSelectorText(body);
      const regexVal = !quoted ? parseSelectorRegex(body) : null;
      steps.push({
        kind: "text",
        matcher: toStringMatcher(regexVal ?? value, quoted),
        exact: quoted
      });
      continue;
    }
    const cssPart = part.startsWith("css=") ? part.slice(4).trim() : part;
    const { css, pseudos } = extractTextPseudos(cssPart);
    if (pseudos.length === 0) {
      steps.push({ kind: "css", selector: cssPart });
      continue;
    }
    const pseudoFilterMatcher = (p) => {
      if (p.kind === "text-is" && typeof p.value === "string") {
        const escaped = p.value.trim().split(/\s+/).filter(Boolean).map((tok) => tok.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")).join("\\s+");
        return toStringMatcher(new RegExp(`^\\s*${escaped}\\s*$`), true);
      }
      return toStringMatcher(p.value, false);
    };
    if (css) {
      steps.push({ kind: "css", selector: css });
      for (const p of pseudos) {
        steps.push({ kind: "filter", has_text: pseudoFilterMatcher(p) });
      }
    } else {
      const first = pseudos[0];
      const exact = first.kind === "text-is";
      steps.push({
        kind: "text",
        matcher: toStringMatcher(first.value, exact),
        exact
      });
      for (const p of pseudos.slice(1)) {
        steps.push({ kind: "filter", has_text: pseudoFilterMatcher(p) });
      }
    }
  }
  return steps;
}

class LocatorImpl {
  [LOCATOR_BRAND] = true;
  chain;
  client;
  sessionId;
  defaultTimeoutProvider;
  settleMode;
  beforeAction;
  onUrlUpdate;
  handlerHooks;
  handleHost;
  ownerPage;
  hasExplicitTimeout;
  get defaultTimeout() {
    return typeof this.defaultTimeoutProvider === "function" ? this.defaultTimeoutProvider() : this.defaultTimeoutProvider;
  }
  constructor(client, sessionId, steps, defaultTimeout = 5000, settleMode = "navigation", beforeAction, onUrlUpdate, handlerHooks, handleHost, ownerPage, hasExplicitTimeout) {
    this.client = client;
    this.sessionId = sessionId;
    this.chain = { steps };
    this.defaultTimeoutProvider = defaultTimeout;
    this.settleMode = settleMode;
    this.beforeAction = beforeAction;
    this.onUrlUpdate = onUrlUpdate;
    this.handlerHooks = handlerHooks;
    this.handleHost = handleHost;
    this.ownerPage = ownerPage;
    this.hasExplicitTimeout = hasExplicitTimeout;
  }
  append(step) {
    return new LocatorImpl(this.client, this.sessionId, [...this.chain.steps, step], this.defaultTimeoutProvider, this.settleMode, this.beforeAction, this.onUrlUpdate, this.handlerHooks, this.handleHost, this.ownerPage, this.hasExplicitTimeout);
  }
  page() {
    if (!this.ownerPage) {
      throw new Error("locator.page(): locator is not associated with a Page");
    }
    return this.ownerPage;
  }
  locator(selector, options) {
    let next = this;
    for (const step of selectorToSteps(selector)) {
      next = next.append(step);
    }
    if (options) {
      next = next.filter(options);
    }
    return next;
  }
  getByRole(role, options) {
    return this.append({
      kind: "role",
      role,
      name: options?.name !== undefined ? toStringMatcher(options.name, !!options?.exact) : undefined,
      exact: options?.exact,
      checked: options?.checked,
      disabled: options?.disabled,
      level: options?.level,
      pressed: options?.pressed,
      expanded: options?.expanded,
      selected: options?.selected,
      include_hidden: options?.includeHidden || undefined
    });
  }
  getByText(text, options) {
    const exact = !!options?.exact;
    return this.append({
      kind: "text",
      matcher: toStringMatcher(text, exact),
      exact
    });
  }
  getByLabel(text, options) {
    const exact = !!options?.exact;
    return this.append({
      kind: "label",
      matcher: toStringMatcher(text, exact),
      exact
    });
  }
  getByPlaceholder(text, options) {
    const exact = !!options?.exact;
    return this.append({
      kind: "placeholder",
      matcher: toStringMatcher(text, exact),
      exact
    });
  }
  getByAltText(text, options) {
    const exact = !!options?.exact;
    return this.append({
      kind: "alt_text",
      matcher: toStringMatcher(text, exact),
      exact
    });
  }
  getByTitle(text, options) {
    const exact = !!options?.exact;
    return this.append({
      kind: "title",
      matcher: toStringMatcher(text, exact),
      exact
    });
  }
  getByTestId(testId) {
    const attr = getTestIdAttribute();
    return this.append({
      kind: "test_id",
      matcher: toStringMatcher(testId, true),
      ...attr !== "data-testid" ? { attribute: attr } : {}
    });
  }
  relativeChainIfSharedFrame(sub) {
    let lastEnterIdx = -1;
    for (let i = 0;i < this.chain.steps.length; i++) {
      if (this.chain.steps[i].kind === "enter_frame") {
        lastEnterIdx = i;
      }
    }
    if (lastEnterIdx >= 0 && sub.chain.steps.length > lastEnterIdx + 1) {
      const parentPrefix = JSON.stringify(this.chain.steps.slice(0, lastEnterIdx + 1));
      const subPrefix = JSON.stringify(sub.chain.steps.slice(0, lastEnterIdx + 1));
      if (parentPrefix === subPrefix) {
        return { steps: sub.chain.steps.slice(lastEnterIdx + 1) };
      }
    }
    return sub.chain;
  }
  filter(options) {
    return this.append({
      kind: "filter",
      has_text: options.hasText !== undefined ? toStringMatcher(options.hasText, false) : undefined,
      has_not_text: options.hasNotText !== undefined ? toStringMatcher(options.hasNotText, false) : undefined,
      has: isLocatorLike(options.has) ? this.relativeChainIfSharedFrame(options.has) : undefined,
      has_not: isLocatorLike(options.hasNot) ? this.relativeChainIfSharedFrame(options.hasNot) : undefined
    });
  }
  and(other) {
    if (!isLocatorLike(other)) {
      throw new Error("and() requires a PlayRight Locator");
    }
    return this.append({ kind: "and", other: other.chain });
  }
  or(other) {
    if (!isLocatorLike(other)) {
      throw new Error("or() requires a PlayRight Locator");
    }
    return this.append({ kind: "or", other: other.chain });
  }
  first() {
    return this.append({ kind: "nth", index: 0 });
  }
  last() {
    return this.append({ kind: "nth", index: -1 });
  }
  nth(index) {
    const n = Math.trunc(Number(index));
    if (!Number.isFinite(n)) {
      throw new TypeError(`locator.nth: expected a finite integer index, received ${String(index)}`);
    }
    return this.append({ kind: "nth", index: n });
  }
  noteFailure(err) {
    const ctx = globalThis.__playrightExpectContext;
    if (ctx && err instanceof PlayRightRpcError) {
      ctx.lastFailedLocator = this.describe();
      if (err.nearMatches)
        ctx.lastNearMatches = err.nearMatches;
    }
    throw err;
  }
  async sendLocatorAction(action, timeoutMs, noWaitAfter) {
    const resp = await this.client.send(this.sessionId, "locator_action", {
      locator: this.chain,
      action,
      timeout_ms: timeoutMs,
      settle_mode: noWaitAfter ? "none" : this.settleMode
    });
    const payload = resp.data?.payload;
    if (payload && typeof payload.message === "string" && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(payload.message)) {
      this.onUrlUpdate?.(payload.message);
    }
    return resp.data?.payload;
  }
  async runAction(action, timeout, noWaitAfter) {
    if (this.beforeAction) {
      await this.beforeAction();
    }
    const rawTimeout = timeout ?? this.defaultTimeout;
    const timeoutMs = rawTimeout === 0 ? 300000 : rawTimeout;
    const force = typeof action === "object" && action !== null && action.force === true;
    const hooks = this.handlerHooks;
    const useHandlers = !force && !!hooks && hooks.hasLocatorHandlers() && !hooks.isRunningLocatorHandler();
    if (!useHandlers) {
      return await this.sendLocatorAction(action, timeoutMs, noWaitAfter).catch((err) => this.noteFailure(err));
    }
    const deadline = Date.now() + timeoutMs;
    const ranNoWaitAfter = new Set;
    await hooks.runLocatorHandlers(deadline, ranNoWaitAfter);
    const SLICE_MS = 300;
    while (true) {
      const remaining = Math.max(1, deadline - Date.now());
      const handlersActive = hooks.hasLocatorHandlers();
      const attemptTimeout = handlersActive ? Math.min(remaining, SLICE_MS) : remaining;
      try {
        return await this.sendLocatorAction(action, attemptTimeout, noWaitAfter);
      } catch (err) {
        if (!handlersActive || !isRetryableActionError(err) || Date.now() >= deadline) {
          this.noteFailure(err);
        }
        await hooks.runLocatorHandlers(deadline, ranNoWaitAfter);
        if (Date.now() >= deadline) {
          this.noteFailure(err);
        }
      }
    }
  }
  async runQuery(query, timeout, allowZero = false) {
    const rawTimeout = timeout ?? this.defaultTimeout;
    const timeoutMs = allowZero && rawTimeout === 0 ? 0 : rawTimeout === 0 ? 300000 : rawTimeout;
    const resp = await this.client.send(this.sessionId, "locator_query", {
      locator: this.chain,
      query,
      timeout_ms: timeoutMs
    }).catch((err) => this.noteFailure(err));
    return resp.data?.payload;
  }
  async runEvaluate(kind, fn, arg, timeout, allowZero = false) {
    const boxed = await this.runQuery({
      query: kind,
      expression: typeof fn === "function" ? fn.toString() : fn,
      arg: arg === undefined ? null : arg
    }, timeout, allowZero || kind === "evaluate_all");
    if (boxed && typeof boxed === "object") {
      if (typeof boxed.__pr_eval_error === "string") {
        throw new Error(`${this.describe()}.${kind === "evaluate" ? "evaluate" : "evaluateAll"}: ${boxed.__pr_eval_error}`);
      }
      if ("__pr_val" in boxed)
        return boxed.__pr_val;
    }
    return;
  }
  async evaluateImmediate(fn, arg) {
    return this.runEvaluate("evaluate", fn, arg, 0, true);
  }
  async evaluate(fn, arg, options) {
    if (arg !== undefined && containsJSHandle(arg) && this.handleHost) {
      const handle = await this.elementHandle(options);
      if (!handle) {
        throw new Error(`${this.describe()}.evaluate: Element not found`);
      }
      try {
        return await handle.evaluate(fn, arg);
      } finally {
        await handle.dispose();
      }
    }
    return this.runEvaluate("evaluate", fn, arg, options?.timeout);
  }
  async evaluateAll(fn, arg) {
    return this.runEvaluate("evaluate_all", fn, arg, 0);
  }
  async evaluateHandle(fn, arg, options) {
    const handle = await this.elementHandle(options);
    if (!handle) {
      throw new Error(`${this.describe()}.evaluateHandle: Element not found`);
    }
    try {
      return await handle.evaluateHandle(fn, arg);
    } finally {
      await handle.dispose();
    }
  }
  async resolveFrameChainForHandle() {
    if (!this.handleHost)
      return null;
    const steps = this.chain.steps;
    const hasEnterFrame = steps.some((s) => s.kind === "enter_frame");
    if (!hasEnterFrame) {
      return { frameId: undefined, locator: this.chain };
    }
    let currentFrameId;
    let segment = [];
    for (const step of steps) {
      if (step.kind === "enter_frame") {
        const iframeEl = await queryHandleOnHost(this.handleHost, "", {
          frameId: currentFrameId,
          locator: { steps: segment }
        });
        if (!iframeEl)
          return null;
        try {
          const cf = await iframeEl.contentFrame();
          const fid = cf?.frameId;
          if (!fid)
            return null;
          currentFrameId = fid;
        } finally {
          await iframeEl.dispose().catch(() => {});
        }
        segment = [];
      } else {
        segment.push(step);
      }
    }
    return { frameId: currentFrameId, locator: { steps: segment } };
  }
  async elementHandle(options) {
    if (!this.handleHost) {
      throw new Error("locator.elementHandle: missing handle host");
    }
    const hasEnterFrame = this.chain.steps.some((s) => s.kind === "enter_frame");
    if (!hasEnterFrame) {
      await this.waitFor({ state: "attached", timeout: options?.timeout });
      return queryHandleOnHost(this.handleHost, "", { locator: this.chain });
    }
    const rawTimeout = options?.timeout ?? this.defaultTimeout;
    const timeoutMs = rawTimeout === 0 ? 300000 : rawTimeout;
    const deadline = rawTimeout === 0 ? Infinity : Date.now() + timeoutMs;
    while (true) {
      const resolved = await this.resolveFrameChainForHandle();
      if (resolved) {
        const el = await queryHandleOnHost(this.handleHost, "", {
          frameId: resolved.frameId,
          locator: resolved.locator
        });
        if (el)
          return el;
      }
      if (Date.now() >= deadline) {
        throw new Error(`locator.elementHandle: Timeout ${timeoutMs}ms exceeded waiting for ${this.describe()}`);
      }
      await new Promise((r) => setTimeout(r, 25));
    }
  }
  async elementHandles() {
    if (!this.handleHost) {
      throw new Error("locator.elementHandles: missing handle host");
    }
    const resolved = await this.resolveFrameChainForHandle();
    if (!resolved)
      return [];
    return queryHandlesOnHost(this.handleHost, "", {
      frameId: resolved.frameId,
      locator: resolved.locator
    });
  }
  async click(options) {
    await this.runAction({
      action: "click",
      button: options?.button ?? "left",
      click_count: options?.clickCount ?? 1,
      force: !!options?.force,
      modifiers: options?.modifiers ?? []
    }, options?.timeout, options?.noWaitAfter);
  }
  async dblclick(options) {
    await this.runAction({
      action: "click",
      button: options?.button ?? "left",
      click_count: 2,
      force: !!options?.force,
      modifiers: options?.modifiers ?? []
    }, options?.timeout, this.settleMode === "navigation");
  }
  async fill(value, options) {
    await this.runAction({ action: "fill", value }, options?.timeout);
  }
  async clear(options) {
    await this.runAction({ action: "clear" }, options?.timeout);
  }
  async press(key, options) {
    await this.runAction({ action: "press", key }, options?.timeout, options?.noWaitAfter);
  }
  async pressSequentially(text, options) {
    await this.runAction({ action: "press_sequentially", text, delay_ms: options?.delay ?? 0 }, options?.timeout);
  }
  async type(text, options) {
    await this.pressSequentially(text, {
      delay: options?.delay,
      timeout: options?.timeout
    });
  }
  async dispatchEvent(type, eventInit, options) {
    await this.evaluate((el, arg) => {
      const { type: evType, eventInit: rawInit } = arg;
      const win = el.ownerDocument?.defaultView || window;
      const init = {
        bubbles: true,
        cancelable: true,
        composed: true,
        ...rawInit && typeof rawInit === "object" ? rawInit : {}
      };
      const lower = evType.toLowerCase();
      let ev;
      if (lower === "click" || lower === "dblclick" || lower === "mousedown" || lower === "mouseup" || lower === "mousemove" || lower === "mouseover" || lower === "mouseout" || lower === "mouseenter" || lower === "mouseleave" || lower === "contextmenu" || lower === "auxclick") {
        ev = new win.MouseEvent(evType, init);
      } else if (lower.startsWith("pointer") || lower === "gotpointercapture" || lower === "lostpointercapture") {
        ev = typeof win.PointerEvent === "function" ? new win.PointerEvent(evType, init) : new win.MouseEvent(evType, init);
      } else if (lower === "wheel") {
        ev = typeof win.WheelEvent === "function" ? new win.WheelEvent(evType, init) : new win.MouseEvent(evType, init);
      } else if (lower === "keydown" || lower === "keyup" || lower === "keypress") {
        ev = new win.KeyboardEvent(evType, init);
      } else if (lower === "focus" || lower === "blur" || lower === "focusin" || lower === "focusout") {
        ev = new win.FocusEvent(evType, init);
      } else if (lower === "input" || lower === "beforeinput") {
        ev = typeof win.InputEvent === "function" ? new win.InputEvent(evType, init) : new win.Event(evType, init);
      } else if (lower.startsWith("touch")) {
        ev = typeof win.TouchEvent === "function" ? new win.TouchEvent(evType, init) : new win.Event(evType, init);
      } else if (lower.startsWith("drag") || lower === "drop") {
        ev = typeof win.DragEvent === "function" ? new win.DragEvent(evType, init) : new win.Event(evType, init);
      } else if (lower === "copy" || lower === "cut" || lower === "paste") {
        ev = typeof win.ClipboardEvent === "function" ? new win.ClipboardEvent(evType, init) : new win.Event(evType, init);
      } else if (lower.startsWith("composition")) {
        ev = typeof win.CompositionEvent === "function" ? new win.CompositionEvent(evType, init) : new win.Event(evType, init);
      } else if ("detail" in init) {
        ev = new win.CustomEvent(evType, init);
      } else {
        ev = new win.Event(evType, init);
      }
      el.dispatchEvent(ev);
    }, { type, eventInit }, options);
  }
  async selectOption(values, options) {
    const rawArr = Array.isArray(values) ? values : [values];
    const stringValues = [];
    const specs = [];
    for (const item of rawArr) {
      if (typeof item === "string") {
        stringValues.push(item);
      } else if (item && typeof item === "object") {
        specs.push({
          value: item.value,
          label: item.label,
          index: item.index
        });
      }
    }
    const payload = await this.runAction({ action: "select_option", values: stringValues, specs }, options?.timeout);
    if (Array.isArray(payload)) {
      return payload.map((x) => String(x));
    }
    return stringValues;
  }
  async check(options) {
    await this.runAction({ action: "check", force: !!options?.force }, options?.timeout);
  }
  async uncheck(options) {
    await this.runAction({ action: "uncheck", force: !!options?.force }, options?.timeout);
  }
  async setChecked(checked, options) {
    if (checked)
      await this.check(options);
    else
      await this.uncheck(options);
  }
  async hover(options) {
    await this.runAction({ action: "hover", force: !!options?.force, modifiers: options?.modifiers ?? [] }, options?.timeout);
  }
  async focus(options) {
    await this.runAction({ action: "focus" }, options?.timeout);
  }
  async blur(options) {
    await this.runAction({ action: "blur" }, options?.timeout);
  }
  async tap(options) {
    await this.runAction({
      action: "tap",
      force: !!options?.force,
      modifiers: options?.modifiers ?? [],
      trial: !!options?.trial
    }, options?.timeout, options?.noWaitAfter);
  }
  async selectText(options) {
    await this.runAction({ action: "select_text", force: !!options?.force }, options?.timeout);
  }
  async highlight() {
    await this.runAction({ action: "highlight" });
  }
  async scrollIntoViewIfNeeded(options) {
    await this.runAction({ action: "scroll_into_view" }, options?.timeout);
  }
  async setInputFiles(files, options) {
    const list = Array.isArray(files) ? files : [files];
    const hasPaths = list.some((f) => typeof f === "string");
    if (hasPaths && !list.every((f) => typeof f === "string")) {
      throw new Error("File paths cannot be mixed with buffers");
    }
    if (!hasPaths) {
      const payloads = list.map((f) => {
        if (!f || typeof f !== "object" || typeof f.name !== "string" || f.buffer === undefined) {
          throw new Error("setInputFiles expects file paths or { name, mimeType, buffer } objects");
        }
        return {
          name: f.name,
          mimeType: f.mimeType || guessMimeType2(f.name),
          buffer: Buffer.from(f.buffer).toString("base64")
        };
      });
      if (this.beforeAction)
        await this.beforeAction();
      const rawTimeout = options?.timeout ?? this.defaultTimeout;
      const timeoutMs = rawTimeout === 0 ? 300000 : rawTimeout;
      const hooks = this.handlerHooks;
      if (hooks && hooks.hasLocatorHandlers() && !hooks.isRunningLocatorHandler()) {
        await hooks.runLocatorHandlers(Date.now() + timeoutMs, new Set);
      }
      const error = await this.evaluate(SET_INPUT_FILES_FN, payloads, { timeout: rawTimeout });
      if (error)
        throw new Error(`${this.describe()}.setInputFiles: ${error}`);
      return;
    }
    const arr = list.map((f) => {
      if (typeof f !== "string" || !f.trim()) {
        throw new Error("setInputFiles requires non-empty file path string(s)");
      }
      return path3.resolve(f);
    });
    await this.runAction({ action: "set_input_files", files: arr }, options?.timeout);
  }
  async textContent(options) {
    return this.runQuery({ query: "text_content" }, options?.timeout);
  }
  async allTextContents() {
    return this.runEvaluate("evaluate_all", '(els) => els.map((e) => e.textContent ?? "")', undefined, 0);
  }
  async ariaSnapshot(options) {
    return this.runQuery({ query: "aria_snapshot" }, options?.timeout);
  }
  async innerText(options) {
    return this.runQuery({ query: "inner_text" }, options?.timeout);
  }
  async allInnerTexts() {
    return this.runEvaluate("evaluate_all", '(els) => els.map((e) => e.innerText ?? "")', undefined, 0);
  }
  async innerHTML(options) {
    return this.runEvaluate("evaluate", "(el) => el.innerHTML", undefined, options?.timeout);
  }
  async inputValue(options) {
    return this.runQuery({ query: "input_value" }, options?.timeout);
  }
  async getAttribute(name, options) {
    return this.runQuery({ query: "get_attribute", name }, options?.timeout);
  }
  async isVisible(options) {
    return this.runQuery({ query: "is_visible" }, options?.timeout);
  }
  async isHidden(options) {
    return !await this.runQuery({ query: "is_visible" }, options?.timeout);
  }
  async isEnabled(options) {
    return this.runQuery({ query: "is_enabled" }, options?.timeout);
  }
  async isDisabled(options) {
    return !await this.runQuery({ query: "is_enabled" }, options?.timeout);
  }
  async isEditable(options) {
    const res = await this.runQuery({ query: "is_editable" }, options?.timeout);
    if (res && typeof res === "object" && typeof res.__pr_query_error === "string") {
      throw new Error(`${this.describe()}.isEditable: ${res.__pr_query_error}`);
    }
    return Boolean(res);
  }
  async isChecked(options) {
    return this.runQuery({ query: "is_checked" }, options?.timeout);
  }
  async waitFor(options) {
    const state = options?.state ?? "visible";
    let assertion;
    switch (state) {
      case "visible":
        assertion = { assert: "to_be_visible" };
        break;
      case "hidden":
        assertion = { assert: "to_be_hidden" };
        break;
      case "attached":
        assertion = { assert: "to_be_attached", attached: true };
        break;
      case "detached":
        assertion = { assert: "to_be_attached", attached: false };
        break;
      default:
        throw new Error(`locator.waitFor: state must be one of "attached", "detached", "visible", "hidden"; got ${JSON.stringify(state)}`);
    }
    let rawTimeout = options?.timeout;
    if (rawTimeout === undefined) {
      if (this.hasExplicitTimeout?.()) {
        rawTimeout = this.defaultTimeout;
      } else {
        const activeInfo = globalThis.__playrightActiveTestInfo;
        rawTimeout = typeof activeInfo?.timeout === "number" && activeInfo.timeout > 0 ? Math.max(this.defaultTimeout, activeInfo.timeout) : this.defaultTimeout;
      }
    }
    const timeout = rawTimeout === 0 ? 300000 : rawTimeout;
    await this.client.send(this.sessionId, "assert_locator", {
      locator: this.chain,
      assertion,
      negate: false,
      timeout_ms: timeout
    }).catch((err) => {
      if (err instanceof PlayRightRpcError && err.code === "ASSERTION_FAILED") {
        err.message = `locator.waitFor: Timeout ${timeout}ms exceeded waiting for ${this.describe()} to be ${state}`;
      }
      return this.noteFailure(err);
    });
  }
  async count() {
    return this.runQuery({ query: "count" });
  }
  async all() {
    const total = await this.count();
    const out = [];
    for (let i = 0;i < total; i++) {
      out.push(this.nth(i));
    }
    return out;
  }
  async boundingBox(options) {
    return this.runQuery({ query: "bounding_box" }, options?.timeout);
  }
  async screenshot(options) {
    const res = await this.runQuery(buildScreenshotQuery(options), options?.timeout);
    const buf = Buffer.from(res.base64, "base64");
    if (options?.path) {
      await fs4.mkdir(path3.dirname(options.path), { recursive: true });
      await fs4.writeFile(options.path, buf);
    }
    return buf;
  }
  async dragTo(target, options) {
    if (!isLocatorLike(target)) {
      throw new Error("dragTo() requires a PlayRight Locator");
    }
    if (target.sessionId !== this.sessionId) {
      throw new Error("dragTo() target locator must belong to the same Page");
    }
    await this.runAction({
      action: "drag_to",
      target: target.chain,
      force: !!options?.force
    }, options?.timeout);
  }
  contentFrame() {
    return new FrameLocatorImpl(this);
  }
  describe() {
    return this.chain.steps.map((s) => {
      switch (s.kind) {
        case "css":
          return `locator(${JSON.stringify(s.selector)})`;
        case "x_path":
          return `locator(${JSON.stringify("xpath=" + s.expression)})`;
        case "role":
          return s.name ? `getByRole(${JSON.stringify(s.role)}, { name: ${fmtMatcher(s.name)} })` : `getByRole(${JSON.stringify(s.role)})`;
        case "text":
          return `getByText(${fmtMatcher(s.matcher)})`;
        case "label":
          return `getByLabel(${fmtMatcher(s.matcher)})`;
        case "placeholder":
          return `getByPlaceholder(${fmtMatcher(s.matcher)})`;
        case "alt_text":
          return `getByAltText(${fmtMatcher(s.matcher)})`;
        case "title":
          return `getByTitle(${fmtMatcher(s.matcher)})`;
        case "test_id":
          return `getByTestId(${fmtMatcher(s.matcher)})`;
        case "filter":
          return "filter(...)";
        case "and":
          return "and(...)";
        case "or":
          return "or(...)";
        case "nth":
          return s.index === 0 ? "first()" : s.index === -1 ? "last()" : `nth(${s.index})`;
        case "enter_frame":
          return "contentFrame()";
      }
    }).join(".");
  }
}

class FrameLocatorImpl {
  frameOwner;
  constructor(frameOwner) {
    this.frameOwner = frameOwner;
  }
  entered() {
    return new LocatorImpl(this.frameOwner.client, this.frameOwner.sessionId, [...this.frameOwner.chain.steps, { kind: "enter_frame" }], this.frameOwner.defaultTimeoutProvider, this.frameOwner.settleMode, this.frameOwner.beforeAction, this.frameOwner.onUrlUpdate, this.frameOwner.handlerHooks, this.frameOwner.handleHost, this.frameOwner.ownerPage, this.frameOwner.hasExplicitTimeout);
  }
  locator(selector, options) {
    return this.entered().locator(selector, options);
  }
  frameLocator(selector) {
    return new FrameLocatorImpl(this.entered().locator(selector));
  }
  getByRole(role, options) {
    return this.entered().getByRole(role, options);
  }
  getByText(text, options) {
    return this.entered().getByText(text, options);
  }
  getByLabel(text, options) {
    return this.entered().getByLabel(text, options);
  }
  getByPlaceholder(text, options) {
    return this.entered().getByPlaceholder(text, options);
  }
  getByAltText(text, options) {
    return this.entered().getByAltText(text, options);
  }
  getByTitle(text, options) {
    return this.entered().getByTitle(text, options);
  }
  getByTestId(testId) {
    return this.entered().getByTestId(testId);
  }
  owner() {
    return this.frameOwner;
  }
  first() {
    return new FrameLocatorImpl(this.frameOwner.first());
  }
  last() {
    return new FrameLocatorImpl(this.frameOwner.last());
  }
  nth(index) {
    return new FrameLocatorImpl(this.frameOwner.nth(index));
  }
}
function fmtMatcher(m) {
  if (m.match_kind === "regex")
    return `/${m.source}/${m.flags}`;
  return JSON.stringify(m.value);
}
instrumentApi(LocatorImpl.prototype, "locator", (l) => l.describe(), [
  "describe",
  "runAction",
  "runQuery",
  "runEvaluate"
]);

// src/page.ts
import fsSync2 from "node:fs";
import fs8 from "node:fs/promises";
import https from "node:https";
import path7 from "node:path";
import zlib2 from "node:zlib";

// src/cdpSession.ts
var POLL_WAIT_MS = 500;

class CDPSessionImpl {
  host;
  id;
  hookKey;
  loopClient;
  drainClient;
  listeners = new Map;
  delivered = 0;
  detached = false;
  static async attach(host) {
    const resp = await host.client.send(host.sessionId, "cdp_session_attach");
    const id = resp.data?.payload?.cdp_session_id;
    if (!id)
      throw new Error("newCDPSession: playrightd returned no CDP session id");
    return new CDPSessionImpl(host, id);
  }
  constructor(host, id) {
    this.host = host;
    this.id = id;
    this.hookKey = `cdp:${id}`;
    this.loopClient = new DaemonSocketClient(host.socketPath);
    this.drainClient = new DaemonSocketClient(host.socketPath);
    host.client.setSessionHook(host.sessionId, { before: async () => {}, after: () => this.read(this.drainClient, 0) }, this.hookKey);
    this.runLoop();
  }
  async send(method, params) {
    if (this.detached) {
      throw new Error(`CDPSession.send(${method}): the CDP session is detached`);
    }
    const resp = await this.host.client.send(this.host.sessionId, "cdp_session_send", {
      cdp_session_id: this.id,
      method,
      params: params ?? {}
    });
    return resp.data?.payload ?? {};
  }
  on(event, listener) {
    return this.add(event, listener, false);
  }
  addListener(event, listener) {
    return this.add(event, listener, false);
  }
  once(event, listener) {
    return this.add(event, listener, true);
  }
  off(event, listener) {
    const list = this.listeners.get(event);
    if (!list)
      return this;
    const i = list.findIndex((l) => l.fn === listener);
    if (i >= 0)
      list.splice(i, 1);
    if (list.length === 0)
      this.listeners.delete(event);
    return this;
  }
  removeListener(event, listener) {
    return this.off(event, listener);
  }
  removeAllListeners(event) {
    if (event === undefined)
      this.listeners.clear();
    else
      this.listeners.delete(event);
    return this;
  }
  async detach() {
    if (this.detached)
      return;
    this.stop();
    await this.host.client.send(this.host.sessionId, "cdp_session_detach", {
      cdp_session_id: this.id
    });
  }
  add(event, fn, once) {
    let list = this.listeners.get(event);
    if (!list)
      this.listeners.set(event, list = []);
    list.push({ fn, once });
    return this;
  }
  async runLoop() {
    while (!this.detached) {
      try {
        await this.read(this.loopClient, POLL_WAIT_MS);
      } catch {
        break;
      }
    }
    this.stop();
  }
  async read(client, timeoutMs) {
    if (this.detached)
      return;
    const resp = await client.send(this.host.sessionId, "cdp_session_poll", {
      cdp_session_id: this.id,
      after_seq: this.delivered,
      timeout_ms: timeoutMs
    });
    const payload = resp.data?.payload;
    for (const ev of payload?.events ?? []) {
      if (this.detached)
        return;
      if (ev.seq <= this.delivered)
        continue;
      this.delivered = ev.seq;
      this.emit(ev.method, ev.params);
    }
    if (payload?.detached)
      this.stop();
  }
  emit(event, params) {
    const list = this.listeners.get(event);
    if (!list)
      return;
    for (const l of [...list]) {
      if (l.once)
        this.off(event, l.fn);
      try {
        l.fn(params);
      } catch {}
    }
  }
  stop() {
    if (this.detached)
      return;
    this.detached = true;
    this.host.client.setSessionHook(this.host.sessionId, null, this.hookKey);
    this.loopClient.close();
    this.drainClient.close();
  }
}

class BrowserCDPSessionImpl {
  host;
  id;
  loopClient;
  drainClient;
  listeners = new Map;
  delivered = 0;
  detached = false;
  static async attach(host) {
    const resp = await host.client.send("default", "browser_cdp_session_attach", {
      engine: host.engine
    });
    const id = resp.data?.payload?.cdp_session_id;
    if (!id)
      throw new Error("newBrowserCDPSession: playrightd returned no CDP session id");
    return new BrowserCDPSessionImpl(host, id);
  }
  constructor(host, id) {
    this.host = host;
    this.id = id;
    this.loopClient = new DaemonSocketClient(host.socketPath);
    this.drainClient = new DaemonSocketClient(host.socketPath);
    this.runLoop();
  }
  async send(method, params) {
    if (this.detached) {
      throw new Error(`CDPSession.send(${method}): the CDP session is detached`);
    }
    const resp = await this.host.client.send("default", "browser_cdp_session_send", {
      engine: this.host.engine,
      cdp_session_id: this.id,
      method,
      params: params ?? {}
    });
    await this.read(this.drainClient, 0).catch(() => {
      return;
    });
    return resp.data?.payload ?? {};
  }
  on(event, listener) {
    return this.add(event, listener, false);
  }
  addListener(event, listener) {
    return this.add(event, listener, false);
  }
  once(event, listener) {
    return this.add(event, listener, true);
  }
  off(event, listener) {
    const list = this.listeners.get(event);
    if (!list)
      return this;
    const i = list.findIndex((l) => l.fn === listener);
    if (i >= 0)
      list.splice(i, 1);
    if (list.length === 0)
      this.listeners.delete(event);
    return this;
  }
  removeListener(event, listener) {
    return this.off(event, listener);
  }
  removeAllListeners(event) {
    if (event === undefined)
      this.listeners.clear();
    else
      this.listeners.delete(event);
    return this;
  }
  async detach() {
    if (this.detached)
      return;
    this.stop();
    await this.host.client.send("default", "browser_cdp_session_detach", {
      engine: this.host.engine,
      cdp_session_id: this.id
    }, { privileged: true });
  }
  add(event, fn, once) {
    let list = this.listeners.get(event);
    if (!list)
      this.listeners.set(event, list = []);
    list.push({ fn, once });
    return this;
  }
  async runLoop() {
    while (!this.detached) {
      try {
        await this.read(this.loopClient, POLL_WAIT_MS);
      } catch {
        break;
      }
    }
    this.stop();
  }
  async read(client, timeoutMs) {
    if (this.detached)
      return;
    const resp = await client.send("default", "browser_cdp_session_poll", {
      engine: this.host.engine,
      cdp_session_id: this.id,
      after_seq: this.delivered,
      timeout_ms: timeoutMs
    });
    const payload = resp.data?.payload;
    for (const ev of payload?.events ?? []) {
      if (this.detached)
        return;
      if (ev.seq <= this.delivered)
        continue;
      this.delivered = ev.seq;
      this.emit(ev.method, ev.params);
    }
    if (payload?.detached)
      this.stop();
  }
  emit(event, params) {
    const list = this.listeners.get(event);
    if (!list)
      return;
    for (const l of [...list]) {
      if (l.once)
        this.off(event, l.fn);
      try {
        l.fn(params);
      } catch {}
    }
  }
  stop() {
    if (this.detached)
      return;
    this.detached = true;
    this.loopClient.close();
    this.drainClient.close();
  }
}

// src/clockSource.ts
var CLOCK_SOURCE = `var __defProp = Object.defineProperty;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __hasOwnProp = Object.prototype.hasOwnProperty;
function __accessProp(key) {
  return this[key];
}
var __toCommonJS = (from) => {
  var entry = (__moduleCache ??= new WeakMap).get(from), desc;
  if (entry)
    return entry;
  entry = __defProp({}, "__esModule", { value: true });
  if (from && typeof from === "object" || typeof from === "function") {
    for (var key of __getOwnPropNames(from))
      if (!__hasOwnProp.call(entry, key))
        __defProp(entry, key, {
          get: __accessProp.bind(from, key),
          enumerable: !(desc = __getOwnPropDesc(from, key)) || desc.enumerable
        });
  }
  __moduleCache.set(from, entry);
  return entry;
};
var __moduleCache;
var __returnValue = (v) => v;
function __exportSetter(name, newValue) {
  this[name] = __returnValue.bind(null, newValue);
}
var __export = (target, all) => {
  for (var name in all)
    __defProp(target, name, {
      get: all[name],
      enumerable: true,
      configurable: true,
      set: __exportSetter.bind(all, name)
    });
};

// playwright/packages/injected/src/clock.ts
var exports_clock = {};
__export(exports_clock, {
  install: () => install,
  inject: () => inject,
  createClock: () => createClock,
  ClockController: () => ClockController
});
module.exports = __toCommonJS(exports_clock);
class ClockController {
  _now;
  _duringTick = false;
  _timers;
  _uniqueTimerId = idCounterStart;
  _embedder;
  disposables = [];
  _log = [];
  _realTime;
  _currentRealTimeTimer;
  constructor(embedder) {
    this._timers = new Map;
    this._now = { time: asWallTime(0), isFixedTime: false, ticks: 0, origin: asWallTime(-1) };
    this._embedder = embedder;
  }
  uninstall() {
    this.disposables.forEach((dispose) => dispose());
    this.disposables.length = 0;
  }
  now() {
    this._replayLogOnce();
    this._syncRealTime();
    return this._now.time;
  }
  install(time) {
    this._replayLogOnce();
    this._innerInstall(asWallTime(time));
  }
  setSystemTime(time) {
    this._replayLogOnce();
    this._innerSetTime(asWallTime(time));
  }
  setFixedTime(time) {
    this._replayLogOnce();
    this._innerSetFixedTime(asWallTime(time));
  }
  performanceNow() {
    this._replayLogOnce();
    this._syncRealTime();
    return this._now.ticks;
  }
  _syncRealTime() {
    if (!this._realTime)
      return;
    const now = this._embedder.performanceNow();
    const sinceLastSync = now - this._realTime.lastSyncTicks;
    if (sinceLastSync > 0) {
      this._advanceNow(shiftTicks(this._now.ticks, sinceLastSync));
      this._realTime.lastSyncTicks = now;
    }
  }
  _innerSetTime(time) {
    this._now.time = time;
    this._now.isFixedTime = false;
    if (this._now.origin < 0)
      this._now.origin = this._now.time;
  }
  _innerInstall(time) {
    if (this._now.origin < 0)
      this._now.ticks = 0;
    this._innerSetTime(time);
  }
  _innerSetFixedTime(time) {
    this._innerSetTime(time);
    this._now.isFixedTime = true;
  }
  _advanceNow(to) {
    if (this._now.ticks > to) {
      return;
    }
    if (!this._now.isFixedTime)
      this._now.time = asWallTime(this._now.time + to - this._now.ticks);
    this._now.ticks = to;
  }
  async log(type, time, param) {
    this._log.push({ type, time, param });
  }
  async runFor(ticks) {
    this._replayLogOnce();
    if (ticks < 0)
      throw new TypeError("Negative ticks are not supported");
    await this._runWithDisabledRealTimeSync(async () => {
      await this._runTo(shiftTicks(this._now.ticks, ticks));
    });
  }
  async _runTo(to) {
    to = Math.ceil(to);
    if (this._now.ticks > to)
      return;
    let firstException;
    while (true) {
      const result = await this._callFirstTimer(to);
      if (!result.timerFound)
        break;
      firstException = firstException || result.error;
    }
    this._advanceNow(to);
    if (firstException)
      throw firstException;
  }
  async pauseAt(time) {
    this._replayLogOnce();
    await this._innerPause();
    const toConsume = time - this._now.time;
    await this._innerFastForwardTo(shiftTicks(this._now.ticks, toConsume));
    return toConsume;
  }
  async _innerPause() {
    this._realTime = undefined;
    await this._currentRealTimeTimer?.dispose();
    this._currentRealTimeTimer = undefined;
  }
  resume() {
    this._replayLogOnce();
    this._innerResume();
  }
  _innerResume() {
    const now = this._embedder.performanceNow();
    this._realTime = { startTicks: now, lastSyncTicks: now };
    this._updateRealTimeTimer();
  }
  _updateRealTimeTimer() {
    if (this._currentRealTimeTimer?.promise) {
      return;
    }
    const firstTimer = this._firstTimer();
    const nextTick = Math.min(firstTimer ? firstTimer.callAt : this._now.ticks + maxTimeout, this._now.ticks + 100);
    const callAt = this._currentRealTimeTimer ? Math.min(this._currentRealTimeTimer.callAt, nextTick) : nextTick;
    if (this._currentRealTimeTimer) {
      this._currentRealTimeTimer.cancel();
      this._currentRealTimeTimer = undefined;
    }
    const realTimeTimer = {
      callAt,
      promise: undefined,
      cancel: this._embedder.setTimeout(() => {
        this._replayLogOnce();
        if (this._currentRealTimeTimer !== realTimeTimer)
          return;
        this._syncRealTime();
        realTimeTimer.promise = this._runTo(this._now.ticks).catch((e) => console.error(e));
        realTimeTimer.promise.then(() => {
          if (this._currentRealTimeTimer !== realTimeTimer)
            return;
          this._currentRealTimeTimer = undefined;
          if (this._realTime)
            this._updateRealTimeTimer();
        });
      }, callAt - this._now.ticks),
      dispose: async () => {
        realTimeTimer.cancel();
        await realTimeTimer.promise;
      }
    };
    this._currentRealTimeTimer = realTimeTimer;
  }
  async _runWithDisabledRealTimeSync(fn) {
    if (!this._realTime) {
      await fn();
      return;
    }
    await this._innerPause();
    try {
      await fn();
    } finally {
      this._innerResume();
    }
  }
  async fastForward(ticks) {
    this._replayLogOnce();
    await this._runWithDisabledRealTimeSync(async () => {
      await this._innerFastForwardTo(shiftTicks(this._now.ticks, Math.trunc(ticks)));
    });
  }
  async _innerFastForwardTo(to) {
    if (to < this._now.ticks)
      throw new Error("Cannot fast-forward to the past");
    for (const timer of this._timers.values()) {
      if (to > timer.callAt)
        timer.callAt = to;
    }
    await this._runTo(to);
  }
  addTimer(options) {
    this._replayLogOnce();
    if (options.type === "AnimationFrame" /* AnimationFrame */ && !options.func)
      throw new Error("Callback must be provided to requestAnimationFrame calls");
    if (options.type === "IdleCallback" /* IdleCallback */ && !options.func)
      throw new Error("Callback must be provided to requestIdleCallback calls");
    if (["Timeout" /* Timeout */, "Interval" /* Interval */].includes(options.type) && !options.func && options.delay === undefined)
      throw new Error("Callback must be provided to timer calls");
    let delay = options.delay ? +options.delay : 0;
    if (!Number.isFinite(delay))
      delay = 0;
    delay = delay > maxTimeout ? 1 : delay;
    delay = Math.max(0, delay);
    const timer = {
      type: options.type,
      func: options.func,
      args: options.args || [],
      delay,
      callAt: shiftTicks(this._now.ticks, delay || (this._duringTick ? 1 : 0)),
      createdAt: this._now.ticks,
      id: this._uniqueTimerId++,
      error: new Error
    };
    this._timers.set(timer.id, timer);
    if (this._realTime)
      this._updateRealTimeTimer();
    return timer.id;
  }
  countTimers() {
    return this._timers.size;
  }
  _firstTimer(beforeTick) {
    let firstTimer = null;
    for (const timer of this._timers.values()) {
      const isInRange = beforeTick === undefined || timer.callAt <= beforeTick;
      if (isInRange && (!firstTimer || compareTimers(firstTimer, timer) === 1))
        firstTimer = timer;
    }
    return firstTimer;
  }
  _takeFirstTimer(beforeTick) {
    const timer = this._firstTimer(beforeTick);
    if (!timer)
      return null;
    this._advanceNow(timer.callAt);
    if (timer.type === "Interval" /* Interval */)
      timer.callAt = shiftTicks(timer.callAt, timer.delay);
    else
      this._timers.delete(timer.id);
    return timer;
  }
  async _callFirstTimer(beforeTick) {
    const timer = this._takeFirstTimer(beforeTick);
    if (!timer)
      return { timerFound: false };
    this._duringTick = true;
    try {
      if (typeof timer.func !== "function") {
        let error2;
        try {
          (() => {
            globalThis.eval(timer.func);
          })();
        } catch (e) {
          error2 = e;
        }
        await new Promise((f) => this._embedder.postTask(f));
        return { timerFound: true, error: error2 };
      }
      let args = timer.args;
      if (timer.type === "AnimationFrame" /* AnimationFrame */)
        args = [this._now.ticks];
      else if (timer.type === "IdleCallback" /* IdleCallback */)
        args = [{ didTimeout: false, timeRemaining: () => 0 }];
      let error;
      try {
        timer.func.apply(null, args);
      } catch (e) {
        error = e;
      }
      await new Promise((f) => this._embedder.postTask(f));
      return { timerFound: true, error };
    } finally {
      this._duringTick = false;
    }
  }
  getTimeToNextFrame() {
    this._replayLogOnce();
    return 16 - this._now.ticks % 16;
  }
  clearTimer(timerId, type) {
    this._replayLogOnce();
    if (!timerId) {
      return;
    }
    const id = Number(timerId);
    if (Number.isNaN(id) || id < idCounterStart) {
      const handlerName = getClearHandler(type);
      new Error(\`Clock: \${handlerName} was invoked to clear a native timer instead of one created by the clock library.\`);
    }
    const timer = this._timers.get(id);
    if (timer) {
      if (timer.type === type || timer.type === "Timeout" && type === "Interval" || timer.type === "Interval" && type === "Timeout") {
        this._timers.delete(id);
      } else {
        const clear = getClearHandler(type);
        const schedule = getScheduleHandler(timer.type);
        throw new Error(\`Cannot clear timer: timer created with \${schedule}() but cleared with \${clear}()\`);
      }
    }
  }
  _replayLogOnce() {
    if (!this._log.length)
      return;
    let lastLogTime = -1;
    let isPaused = !this._realTime;
    for (const { type, time, param } of this._log) {
      if (!isPaused && lastLogTime !== -1)
        this._advanceNow(shiftTicks(this._now.ticks, time - lastLogTime));
      lastLogTime = time;
      if (type === "install") {
        this._innerInstall(asWallTime(param));
      } else if (type === "fastForward" || type === "runFor") {
        this._advanceNow(shiftTicks(this._now.ticks, param));
      } else if (type === "pauseAt") {
        isPaused = true;
        this._innerSetTime(asWallTime(param));
      } else if (type === "resume") {
        isPaused = false;
      } else if (type === "setFixedTime") {
        this._innerSetFixedTime(asWallTime(param));
      } else if (type === "setSystemTime") {
        this._innerSetTime(asWallTime(param));
      }
    }
    if (!isPaused) {
      if (lastLogTime > 0)
        this._advanceNow(shiftTicks(this._now.ticks, this._embedder.dateNow() - lastLogTime));
      this._innerResume();
    } else {
      this._realTime = undefined;
      if (!this._currentRealTimeTimer?.promise) {
        this._currentRealTimeTimer?.cancel();
        this._currentRealTimeTimer = undefined;
      }
    }
    this._log.length = 0;
  }
}
function mirrorDateProperties(target, source) {
  for (const prop in source) {
    if (source.hasOwnProperty(prop))
      target[prop] = source[prop];
  }
  target.toString = () => source.toString();
  target.prototype = source.prototype;
  target.parse = source.parse;
  target.UTC = source.UTC;
  target.prototype.toUTCString = source.prototype.toUTCString;
  target.isFake = true;
  return target;
}
function createDate(clock, NativeDate) {
  function ClockDate(year, month, date, hour, minute, second, ms) {
    if (!(this instanceof ClockDate))
      return new NativeDate(clock.now()).toString();
    switch (arguments.length) {
      case 0:
        return new NativeDate(clock.now());
      case 1:
        return new NativeDate(year);
      case 2:
        return new NativeDate(year, month);
      case 3:
        return new NativeDate(year, month, date);
      case 4:
        return new NativeDate(year, month, date, hour);
      case 5:
        return new NativeDate(year, month, date, hour, minute);
      case 6:
        return new NativeDate(year, month, date, hour, minute, second);
      default:
        return new NativeDate(year, month, date, hour, minute, second, ms);
    }
  }
  ClockDate.now = () => clock.now();
  return mirrorDateProperties(ClockDate, NativeDate);
}
function createIntl(clock, NativeIntl) {
  const ClockIntl = {};
  for (const key of Object.getOwnPropertyNames(NativeIntl))
    ClockIntl[key] = NativeIntl[key];
  const nativePrototype = NativeIntl.DateTimeFormat.prototype;
  const nativeFormat = Object.getOwnPropertyDescriptor(nativePrototype, "format").get;
  const nativeFormatToParts = nativePrototype.formatToParts;
  ClockIntl.DateTimeFormat = function(...args) {
    return Reflect.construct(NativeIntl.DateTimeFormat, args, new.target ?? ClockIntl.DateTimeFormat);
  };
  ClockIntl.DateTimeFormat.prototype = Object.create(nativePrototype, {
    ...Object.getOwnPropertyDescriptors(nativePrototype),
    constructor: { value: ClockIntl.DateTimeFormat, writable: true, configurable: true },
    format: {
      get() {
        const format = nativeFormat.call(this);
        return (date) => format(date === undefined ? clock.now() : date);
      },
      configurable: true
    },
    formatToParts: {
      value(date) {
        return nativeFormatToParts.call(this, date === undefined ? clock.now() : date);
      },
      writable: true,
      configurable: true
    }
  });
  ClockIntl.DateTimeFormat.supportedLocalesOf = NativeIntl.DateTimeFormat.supportedLocalesOf;
  return ClockIntl;
}
function createTemporal(clock, NativeTemporal) {
  const NativeNow = NativeTemporal.Now;
  const instant = () => NativeTemporal.Instant.fromEpochMilliseconds(Math.trunc(clock.now()));
  const zonedDateTimeISO = (timeZone) => instant().toZonedDateTimeISO(timeZone ?? NativeNow.timeZoneId());
  const overrides = {
    instant,
    zonedDateTimeISO,
    plainDateTimeISO: (timeZone) => zonedDateTimeISO(timeZone).toPlainDateTime(),
    plainDateISO: (timeZone) => zonedDateTimeISO(timeZone).toPlainDate(),
    plainTimeISO: (timeZone) => zonedDateTimeISO(timeZone).toPlainTime()
  };
  const ClockNow = Object.create(Object.getPrototypeOf(NativeNow), Object.getOwnPropertyDescriptors(NativeNow));
  for (const [key, value] of Object.entries(overrides))
    Object.defineProperty(ClockNow, key, { value, writable: true, enumerable: false, configurable: true });
  const ClockTemporal = Object.create(Object.getPrototypeOf(NativeTemporal), Object.getOwnPropertyDescriptors(NativeTemporal));
  Object.defineProperty(ClockTemporal, "Now", { value: ClockNow, writable: true, enumerable: false, configurable: true });
  return ClockTemporal;
}
function compareTimers(a, b) {
  if (a.callAt < b.callAt)
    return -1;
  if (a.callAt > b.callAt)
    return 1;
  if (a.type === "Immediate" /* Immediate */ && b.type !== "Immediate" /* Immediate */)
    return -1;
  if (a.type !== "Immediate" /* Immediate */ && b.type === "Immediate" /* Immediate */)
    return 1;
  if (a.createdAt < b.createdAt)
    return -1;
  if (a.createdAt > b.createdAt)
    return 1;
  if (a.id < b.id)
    return -1;
  if (a.id > b.id)
    return 1;
}
var maxTimeout = Math.pow(2, 31) - 1;
var idCounterStart = 1000000000000;
function platformOriginals(globalObject) {
  const raw = {
    setTimeout: globalObject.setTimeout,
    clearTimeout: globalObject.clearTimeout,
    setInterval: globalObject.setInterval,
    clearInterval: globalObject.clearInterval,
    requestAnimationFrame: globalObject.requestAnimationFrame ? globalObject.requestAnimationFrame : undefined,
    cancelAnimationFrame: globalObject.cancelAnimationFrame ? globalObject.cancelAnimationFrame : undefined,
    requestIdleCallback: globalObject.requestIdleCallback ? globalObject.requestIdleCallback : undefined,
    cancelIdleCallback: globalObject.cancelIdleCallback ? globalObject.cancelIdleCallback : undefined,
    Date: globalObject.Date,
    performance: globalObject.performance,
    Intl: globalObject.Intl,
    AbortSignal: globalObject.AbortSignal,
    Temporal: globalObject.Temporal
  };
  const bound = { ...raw };
  for (const key of Object.keys(bound)) {
    if (key !== "Date" && key !== "AbortSignal" && typeof bound[key] === "function")
      bound[key] = bound[key].bind(globalObject);
  }
  return { raw, bound };
}
function getScheduleHandler(type) {
  if (type === "IdleCallback" || type === "AnimationFrame")
    return \`request\${type}\`;
  return \`set\${type}\`;
}
function createApi(clock, originals, browserName) {
  return {
    setTimeout: (func, timeout, ...args) => {
      const delay = timeout ? +timeout : timeout;
      return clock.addTimer({
        type: "Timeout" /* Timeout */,
        func,
        args,
        delay
      });
    },
    clearTimeout: (timerId) => {
      if (timerId)
        clock.clearTimer(timerId, "Timeout" /* Timeout */);
    },
    setInterval: (func, timeout, ...args) => {
      const delay = timeout ? +timeout : timeout;
      return clock.addTimer({
        type: "Interval" /* Interval */,
        func,
        args,
        delay
      });
    },
    clearInterval: (timerId) => {
      if (timerId)
        return clock.clearTimer(timerId, "Interval" /* Interval */);
    },
    requestAnimationFrame: (callback) => {
      return clock.addTimer({
        type: "AnimationFrame" /* AnimationFrame */,
        func: callback,
        delay: clock.getTimeToNextFrame()
      });
    },
    cancelAnimationFrame: (timerId) => {
      if (timerId)
        return clock.clearTimer(timerId, "AnimationFrame" /* AnimationFrame */);
    },
    requestIdleCallback: (callback, options) => {
      let timeToNextIdlePeriod = 0;
      if (clock.countTimers() > 0)
        timeToNextIdlePeriod = 50;
      return clock.addTimer({
        type: "IdleCallback" /* IdleCallback */,
        func: callback,
        delay: options?.timeout ? Math.min(options?.timeout, timeToNextIdlePeriod) : timeToNextIdlePeriod
      });
    },
    cancelIdleCallback: (timerId) => {
      if (timerId)
        return clock.clearTimer(timerId, "IdleCallback" /* IdleCallback */);
    },
    Intl: originals.Intl ? createIntl(clock, originals.Intl) : undefined,
    Date: createDate(clock, originals.Date),
    performance: originals.performance ? fakePerformance(clock, originals.performance) : undefined,
    AbortSignal: originals.AbortSignal ? fakeAbortSignal(clock, originals.AbortSignal, browserName) : undefined,
    Temporal: originals.Temporal ? createTemporal(clock, originals.Temporal) : undefined
  };
}
function getClearHandler(type) {
  if (type === "IdleCallback" || type === "AnimationFrame")
    return \`cancel\${type}\`;
  return \`clear\${type}\`;
}

class FakePerformanceEntry {
  name;
  entryType;
  startTime;
  duration;
  constructor(name, entryType, startTime, duration) {
    this.name = name;
    this.entryType = entryType;
    this.startTime = startTime;
    this.duration = duration;
  }
  toJSON() {
    return JSON.stringify({ ...this });
  }
}
function fakePerformance(clock, performance) {
  const result = {
    now: () => clock.performanceNow()
  };
  result.__defineGetter__("timeOrigin", () => clock._now.origin || 0);
  for (const key of Object.keys(performance.__proto__)) {
    if (key === "now" || key === "timeOrigin")
      continue;
    if (key === "getEntries" || key === "getEntriesByName" || key === "getEntriesByType")
      result[key] = () => [];
    else if (key === "mark")
      result[key] = (name) => new FakePerformanceEntry(name, "mark", 0, 0);
    else if (key === "measure")
      result[key] = (name) => new FakePerformanceEntry(name, "measure", 0, 50);
    else
      result[key] = () => {};
  }
  return result;
}
function fakeAbortSignal(clock, abortSignal, browserName) {
  Object.defineProperty(abortSignal, "timeout", {
    value(ms) {
      const controller = new AbortController;
      clock.addTimer({
        delay: ms,
        type: "Timeout" /* Timeout */,
        func: () => controller.abort(new DOMException(browserName === "chromium" ? "signal timed out" : "The operation timed out.", "TimeoutError"))
      });
      return controller.signal;
    }
  });
  return abortSignal;
}
function createClock(globalObject, config = {}) {
  const originals = platformOriginals(globalObject);
  const tasks = [];
  let channel;
  const embedder = {
    dateNow: () => originals.raw.Date.now(),
    performanceNow: () => Math.ceil(originals.raw.performance.now()),
    setTimeout: (task, timeout) => {
      const timerId = originals.bound.setTimeout(task, timeout);
      return () => originals.bound.clearTimeout(timerId);
    },
    setInterval: (task, delay) => {
      const intervalId = originals.bound.setInterval(task, delay);
      return () => originals.bound.clearInterval(intervalId);
    },
    postTask: (task) => {
      if (!channel) {
        channel = new globalObject.MessageChannel;
        channel.port1.onmessage = () => tasks.shift()();
      }
      tasks.push(task);
      channel.port2.postMessage(undefined);
    }
  };
  const clock = new ClockController(embedder);
  const api = createApi(clock, originals.bound, config.browserName);
  return { clock, api, originals: originals.raw };
}
function install(globalObject, config = {}) {
  if (globalObject.Date?.isFake) {
    throw new TypeError(\`Can't install fake timers twice on the same global object.\`);
  }
  const { clock, api, originals } = createClock(globalObject, config);
  const toFake = config.toFake?.length ? config.toFake : Object.keys(originals);
  for (const method of toFake) {
    if (method === "Temporal" && !api.Temporal)
      continue;
    if (method === "Date") {
      globalObject.Date = mirrorDateProperties(api.Date, globalObject.Date);
    } else if (method === "Intl") {
      globalObject.Intl = api[method];
    } else if (method === "AbortSignal") {
      globalObject.AbortSignal = api[method];
    } else if (method === "Temporal") {
      globalObject.Temporal = api[method];
    } else if (method === "performance") {
      globalObject.performance = api[method];
      const kEventTimeStamp = Symbol("playwrightEventTimeStamp");
      Object.defineProperty(Event.prototype, "timeStamp", {
        get() {
          if (!this[kEventTimeStamp])
            this[kEventTimeStamp] = api.performance?.now();
          return this[kEventTimeStamp];
        }
      });
    } else {
      globalObject[method] = (...args) => {
        return api[method].apply(api, args);
      };
    }
    clock.disposables.push(() => {
      globalObject[method] = originals[method];
    });
  }
  return { clock, api, originals };
}
function inject(globalObject, browserName) {
  const builtins = platformOriginals(globalObject).bound;
  const { clock: controller } = install(globalObject, { browserName });
  controller.resume();
  return {
    controller,
    builtins
  };
}
function asWallTime(n) {
  return n;
}
function shiftTicks(ticks, ms) {
  return ticks + ms;
}
`;

// src/clock.ts
class ClockImpl {
  installed = false;
  host;
  constructor(host) {
    this.host = host;
  }
  async install(options = {}) {
    await this.installIfNeeded();
    const time = options.time !== undefined ? parseTime(options.time) : Date.now();
    await this.record("install", time);
  }
  async fastForward(ticks) {
    await this.installIfNeeded();
    await this.record("fastForward", parseTicks(ticks));
  }
  async pauseAt(time) {
    await this.installIfNeeded();
    await this.record("pauseAt", parseTime(time));
  }
  async resume() {
    await this.installIfNeeded();
    await this.record("resume");
  }
  async runFor(ticks) {
    await this.installIfNeeded();
    await this.record("runFor", parseTicks(ticks));
  }
  async setFixedTime(time) {
    await this.installIfNeeded();
    await this.record("setFixedTime", parseTime(time));
  }
  async setSystemTime(time) {
    await this.installIfNeeded();
    await this.record("setSystemTime", parseTime(time));
  }
  async record(method, param) {
    const arg = param === undefined ? "" : `, ${param}`;
    await this.host.addInitScript(`globalThis.__prClock && globalThis.__prClock.controller.log(${JSON.stringify(method)}, ${Date.now()}${arg})`);
    const call = method === "resume" ? "resume()" : `${method}(${param})`;
    await this.evaluateInPages(`(async () => { await globalThis.__prClock.controller.${call}; })()`);
  }
  async installIfNeeded() {
    if (this.installed)
      return;
    const script = `(() => {
      const module = {};
      ${CLOCK_SOURCE}
      if (!globalThis.__prClock)
        globalThis.__prClock = module.exports.inject(globalThis, ${JSON.stringify(this.host.browserName())});
    })();`;
    await this.host.addInitScript(script);
    await this.evaluateInPages(script);
    this.installed = true;
  }
  async evaluateInPages(script) {
    for (const page of this.host.pages()) {
      await page.evaluate(script);
    }
  }
}
function parseTicks(value) {
  if (typeof value === "number") {
    if (!Number.isFinite(value))
      throw new Error(`Invalid ticks: ${value}`);
    return value;
  }
  if (!value)
    return 0;
  const parts = value.split(":");
  if (parts.length > 3 || !/^(\d\d:){0,2}\d\d?$/.test(value)) {
    throw new Error(`Clock only understands numbers, 'mm:ss' and 'hh:mm:ss'`);
  }
  let ms = 0;
  for (let i = parts.length - 1;i >= 0; i--) {
    const n = parseInt(parts[i], 10);
    if (n >= 60)
      throw new Error(`Invalid time ${value}`);
    ms += n * Math.pow(60, parts.length - i - 1);
  }
  return ms * 1000;
}
function parseTime(time) {
  if (typeof time === "number")
    return time;
  const date = typeof time === "string" ? new Date(time) : time;
  if (!Number.isFinite(date.getTime()))
    throw new Error(`Invalid date: ${time}`);
  return date.getTime();
}

// src/download.ts
import fs5 from "node:fs/promises";
import { createReadStream } from "node:fs";
import path4 from "node:path";
async function readDownloadEvents(client, sessionId) {
  const resp = await client.send(sessionId, "get_downloads", { since_seq: 0 }, { privileged: true });
  const list = resp.data?.payload ?? [];
  return [...list].sort((a, b) => a.seq - b.seq);
}
function safeDownloadName(raw) {
  const parts = String(raw ?? "").split(/[\\/\u2044\u2215\u29f8\uff0f\uff3c]/).filter((p) => p.length > 0);
  let name = (parts[parts.length - 1] ?? "").replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, "").trim();
  while (Buffer.byteLength(name, "utf8") > 255)
    name = Array.from(name).slice(0, -1).join("");
  name = name.replace(/^\.+/, (dots) => "_".repeat(dots.length)).replace(/[. ]+$/, "");
  if (/^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i.test(name))
    name = `_${name}`;
  if (name === "" || /^_+$/.test(name))
    return "download";
  return name;
}

class DownloadImpl {
  final = null;
  socketPath;
  sessionId;
  owner;
  id;
  sourceUrl;
  constructor(socketPath, sessionId, owner, id, sourceUrl, filename) {
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.owner = owner;
    this.id = id;
    this.sourceUrl = sourceUrl;
    this.filename = safeDownloadName(filename);
  }
  filename;
  url() {
    return this.sourceUrl;
  }
  suggestedFilename() {
    return this.filename;
  }
  page() {
    return this.owner;
  }
  async finished() {
    if (this.final)
      return this.final;
    const client = new DaemonSocketClient(this.socketPath);
    try {
      for (;; ) {
        const events = await readDownloadEvents(client, this.sessionId);
        for (const ev of events) {
          if (ev.kind.download_id !== this.id)
            continue;
          const state = ev.kind.state ?? "";
          if (state === "completed" || state === "canceled" || state === "failed") {
            this.final = { state, path: ev.kind.path ?? null, error: ev.kind.error ?? null };
            return this.final;
          }
        }
        if (this.owner.isClosed()) {
          throw new Error("Target page, context or browser has been closed");
        }
        await abortableDelay(40);
      }
    } finally {
      client.close();
    }
  }
  async path() {
    const f = await this.finished();
    if (f.state !== "completed" || !f.path) {
      throw new Error(f.error ?? `download ${f.state}`);
    }
    return f.path;
  }
  async saveAs(destination) {
    const source = await this.path();
    await fs5.mkdir(path4.dirname(path4.resolve(destination)), { recursive: true });
    await fs5.copyFile(source, destination);
  }
  async failure() {
    const f = await this.finished();
    return f.state === "completed" ? null : f.error ?? f.state;
  }
  async createReadStream() {
    const f = await this.finished();
    if (f.state !== "completed" || !f.path)
      return null;
    return createReadStream(f.path);
  }
  async delete() {
    const f = await this.finished();
    if (f.path)
      await fs5.rm(f.path, { force: true });
  }
  async cancel() {
    if (this.final)
      return;
    const client = new DaemonSocketClient(this.socketPath);
    try {
      await client.send(this.sessionId, "cancel_download", { download_id: this.id });
    } catch {} finally {
      client.close();
    }
  }
}

class DownloadFeed {
  client;
  timer = null;
  seen = new Set;
  busy = false;
  registeredAt = Date.now();
  socketPath;
  sessionId;
  owner;
  onDownload;
  constructor(socketPath, sessionId, owner, onDownload) {
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.owner = owner;
    this.onDownload = onDownload;
    this.client = new DaemonSocketClient(socketPath);
    this.timer = setInterval(() => void this.poll(), 50);
    this.timer.unref?.();
    this.poll();
  }
  async poll() {
    const client = this.client;
    if (!client || this.busy)
      return;
    this.busy = true;
    try {
      const events = await readDownloadEvents(client, this.sessionId);
      const first = new Map;
      for (const ev of events) {
        const id = ev.kind.download_id;
        if (id && !first.has(id))
          first.set(id, ev);
      }
      for (const [id, ev] of first) {
        if (this.seen.has(id))
          continue;
        this.seen.add(id);
        if (ev.timestamp_ms < this.registeredAt)
          continue;
        this.onDownload(new DownloadImpl(this.socketPath, this.sessionId, this.owner, id, ev.kind.url ?? "", ev.kind.suggested_filename ?? "download"));
      }
    } catch {} finally {
      this.busy = false;
    }
  }
  stop() {
    if (this.timer)
      clearInterval(this.timer);
    this.timer = null;
    const client = this.client;
    this.client = null;
    client?.close();
  }
}

// src/cookieJar.ts
function domainMatches(host, cookieDomain) {
  const d = cookieDomain.replace(/^\./, "").toLowerCase();
  const h = host.toLowerCase();
  if (h === d)
    return true;
  return cookieDomain.startsWith(".") && h.endsWith("." + d);
}
function pathMatches(requestPath, cookiePath) {
  if (requestPath === cookiePath)
    return true;
  if (!requestPath.startsWith(cookiePath))
    return false;
  return cookiePath.endsWith("/") || requestPath[cookiePath.length] === "/";
}
function defaultPath(url) {
  const p = url.pathname;
  if (!p.startsWith("/") || p.lastIndexOf("/") === 0)
    return "/";
  return p.slice(0, p.lastIndexOf("/"));
}
function isLocalHost(host) {
  return host === "localhost" || host.endsWith(".localhost") || host === "[::1]" || /^127\.\d+\.\d+\.\d+$/.test(host);
}

class CookieJar {
  cookies = [];
  add(cookies) {
    for (const c of cookies ?? []) {
      let domain = c.domain;
      let path = c.path;
      let secure = c.secure;
      if (c.url) {
        const u = new URL(c.url);
        domain = domain ?? u.hostname;
        path = path ?? "/";
        secure = secure ?? u.protocol === "https:";
      }
      if (!domain)
        continue;
      this.upsert({
        name: c.name,
        value: c.value,
        domain: domain.toLowerCase(),
        path: path ?? "/",
        expires: c.expires ?? -1,
        httpOnly: !!c.httpOnly,
        secure: !!secure,
        sameSite: c.sameSite ?? "Lax"
      });
    }
  }
  upsert(cookie) {
    this.cookies = this.cookies.filter((c) => !(c.name === cookie.name && c.domain === cookie.domain && c.path === cookie.path));
    const expired = cookie.expires !== -1 && cookie.expires * 1000 <= Date.now();
    if (!expired)
      this.cookies.push(cookie);
  }
  storeFromResponse(url, setCookies) {
    for (const cookie of CookieJar.parseSetCookies(url, setCookies))
      this.upsert(cookie);
  }
  static parseSetCookies(url, setCookies) {
    const u = new URL(url);
    const host = u.hostname.toLowerCase();
    const out = [];
    for (const raw of setCookies) {
      const parts = raw.split(";");
      const first = parts.shift() ?? "";
      const eq = first.indexOf("=");
      if (eq <= 0)
        continue;
      const cookie = {
        name: first.slice(0, eq).trim(),
        value: first.slice(eq + 1).trim(),
        domain: host,
        path: defaultPath(u),
        expires: -1,
        httpOnly: false,
        secure: false,
        sameSite: "Lax"
      };
      let maxAgeSeen = false;
      for (const attr of parts) {
        const [k, ...v] = attr.split("=");
        const key = k.trim().toLowerCase();
        const val = v.join("=").trim();
        if (key === "domain" && val)
          cookie.domain = "." + val.replace(/^\./, "").toLowerCase();
        else if (key === "path" && val.startsWith("/"))
          cookie.path = val;
        else if (key === "max-age") {
          const n = Number(val);
          if (Number.isFinite(n)) {
            cookie.expires = n <= 0 ? 0 : Math.floor(Date.now() / 1000) + n;
            maxAgeSeen = true;
          }
        } else if (key === "expires" && !maxAgeSeen) {
          const t = Date.parse(val);
          if (!Number.isNaN(t))
            cookie.expires = Math.floor(t / 1000);
        } else if (key === "httponly")
          cookie.httpOnly = true;
        else if (key === "secure")
          cookie.secure = true;
        else if (key === "samesite") {
          const s = val.toLowerCase();
          cookie.sameSite = s === "strict" ? "Strict" : s === "none" ? "None" : "Lax";
        }
      }
      if (cookie.domain.startsWith(".")) {
        const bare = cookie.domain.slice(1);
        if (bare === host)
          cookie.domain = host === "localhost" || !bare.includes(".") ? host : cookie.domain;
        else if (!bare.includes(".") || !domainMatches(host, cookie.domain))
          continue;
      }
      out.push(cookie);
    }
    return out;
  }
  headerFor(url) {
    const u = new URL(url);
    const now = Date.now() / 1000;
    const matching = this.cookies.filter((c) => (c.expires === -1 || c.expires > now) && domainMatches(u.hostname, c.domain) && pathMatches(u.pathname || "/", c.path) && (!c.secure || u.protocol === "https:" || isLocalHost(u.hostname)));
    if (matching.length === 0)
      return;
    matching.sort((a, b) => b.path.length - a.path.length);
    return matching.map((c) => `${c.name}=${c.value}`).join("; ");
  }
  all() {
    const now = Date.now() / 1000;
    return this.cookies.filter((c) => c.expires === -1 || c.expires > now).map((c) => ({ ...c }));
  }
}

// src/har.ts
import { createHash as createHash2, randomUUID as randomUUID2 } from "node:crypto";
import fs6 from "node:fs/promises";
import path5 from "node:path";
import zlib from "node:zlib";
var CRC32_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0;i < 256; i++) {
    let c = i;
    for (let k = 0;k < 8; k++) {
      c = (c & 1) !== 0 ? 3988292384 ^ c >>> 1 : c >>> 1;
    }
    table[i] = c >>> 0;
  }
  return table;
})();
function crc32(data) {
  let c = 4294967295;
  for (let i = 0;i < data.length; i++) {
    c = CRC32_TABLE[(c ^ data[i]) & 255] ^ c >>> 8;
  }
  return (c ^ 4294967295) >>> 0;
}
function validateZipEntryName(rawName) {
  if (!rawName || rawName.includes("\x00")) {
    throw new Error(`Invalid ZIP entry path: ${JSON.stringify(rawName)}`);
  }
  const normalized = rawName.replace(/\\/g, "/");
  if (normalized.startsWith("/") || /^[A-Za-z]:/.test(normalized)) {
    throw new Error(`Invalid ZIP entry path (absolute): ${rawName}`);
  }
  const segments = normalized.split("/");
  const clean = [];
  for (const seg of segments) {
    if (seg === "..") {
      throw new Error(`Invalid ZIP entry path (traversal): ${rawName}`);
    }
    if (seg === "" || seg === ".")
      continue;
    clean.push(seg);
  }
  if (clean.length === 0) {
    throw new Error(`Invalid ZIP entry path (empty): ${rawName}`);
  }
  return clean.join("/");
}
function dosDateTime(date) {
  const year = Math.max(1980, date.getFullYear());
  const dosDate = year - 1980 << 9 | date.getMonth() + 1 << 5 | date.getDate();
  const time = date.getHours() << 11 | date.getMinutes() << 5 | date.getSeconds() >> 1;
  return { time, dosDate };
}
function createZipArchive(files) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;
  const { time, dosDate } = dosDateTime(new Date);
  for (const file of files) {
    const safeName = validateZipEntryName(file.name);
    const nameBuf = Buffer.from(safeName, "utf8");
    const raw = file.data;
    const checksum = crc32(raw);
    let method = 0;
    let payload = raw;
    if (raw.length > 0) {
      const deflated = zlib.deflateRawSync(raw);
      if (deflated.length < raw.length) {
        method = 8;
        payload = deflated;
      }
    }
    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(67324752, 0);
    lfh.writeUInt16LE(20, 4);
    lfh.writeUInt16LE(2048, 6);
    lfh.writeUInt16LE(method, 8);
    lfh.writeUInt16LE(time, 10);
    lfh.writeUInt16LE(dosDate, 12);
    lfh.writeUInt32LE(checksum, 14);
    lfh.writeUInt32LE(payload.length, 18);
    lfh.writeUInt32LE(raw.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28);
    localParts.push(lfh, nameBuf, payload);
    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(33639248, 0);
    cdh.writeUInt16LE(20, 4);
    cdh.writeUInt16LE(20, 6);
    cdh.writeUInt16LE(2048, 8);
    cdh.writeUInt16LE(method, 10);
    cdh.writeUInt16LE(time, 12);
    cdh.writeUInt16LE(dosDate, 14);
    cdh.writeUInt32LE(checksum, 16);
    cdh.writeUInt32LE(payload.length, 20);
    cdh.writeUInt32LE(raw.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30);
    cdh.writeUInt16LE(0, 32);
    cdh.writeUInt16LE(0, 34);
    cdh.writeUInt16LE(0, 36);
    cdh.writeUInt32LE(0, 38);
    cdh.writeUInt32LE(offset, 42);
    centralParts.push(cdh, nameBuf);
    offset += lfh.length + nameBuf.length + payload.length;
  }
  const centralDir = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(101010256, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(files.length, 8);
  eocd.writeUInt16LE(files.length, 10);
  eocd.writeUInt32LE(centralDir.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);
  return Buffer.concat([...localParts, centralDir, eocd]);
}
var MAX_ZIP_ENTRY_BYTES = 64 * 1024 * 1024;
var MAX_ZIP_TOTAL_BYTES = 256 * 1024 * 1024;
function readZipArchive(buf) {
  if (buf.length < 22) {
    throw new Error("Invalid ZIP archive: file too short");
  }
  const minPos = Math.max(0, buf.length - 65557);
  let eocdOffset = -1;
  for (let pos = buf.length - 22;pos >= minPos; pos--) {
    if (buf.readUInt32LE(pos) === 101010256) {
      const commentLen = buf.readUInt16LE(pos + 20);
      if (pos + 22 + commentLen === buf.length) {
        eocdOffset = pos;
        break;
      }
    }
  }
  if (eocdOffset < 0) {
    throw new Error("Invalid ZIP archive: End of Central Directory not found");
  }
  const totalEntries = buf.readUInt16LE(eocdOffset + 10);
  const cdSize = buf.readUInt32LE(eocdOffset + 12);
  const cdOffset = buf.readUInt32LE(eocdOffset + 16);
  if (totalEntries === 65535 || cdSize === 4294967295 || cdOffset === 4294967295) {
    throw new Error("Unsupported ZIP64 archive");
  }
  const cdEnd = cdOffset + cdSize;
  if (cdEnd > buf.length) {
    throw new Error("Invalid ZIP archive: Central Directory out of bounds");
  }
  const result = new Map;
  let totalDecompressed = 0;
  let pos = cdOffset;
  for (let i = 0;i < totalEntries; i++) {
    if (pos + 46 > cdEnd || buf.readUInt32LE(pos) !== 33639248) {
      throw new Error(`Invalid ZIP archive: bad Central Directory header at offset ${pos}`);
    }
    const method = buf.readUInt16LE(pos + 10);
    const expectedCrc = buf.readUInt32LE(pos + 16);
    const compSize = buf.readUInt32LE(pos + 20);
    const uncompSize = buf.readUInt32LE(pos + 24);
    const nameLen = buf.readUInt16LE(pos + 28);
    const extraLen = buf.readUInt16LE(pos + 30);
    const commentLen = buf.readUInt16LE(pos + 32);
    const localOffset = buf.readUInt32LE(pos + 42);
    if (compSize === 4294967295 || uncompSize === 4294967295 || localOffset === 4294967295) {
      throw new Error("Unsupported ZIP64 entry");
    }
    const nameEnd = pos + 46 + nameLen;
    const nextPos = nameEnd + extraLen + commentLen;
    if (nameEnd > cdEnd || nextPos > cdEnd) {
      throw new Error("Invalid ZIP archive: Central Directory entry out of bounds");
    }
    const rawName = buf.subarray(pos + 46, nameEnd).toString("utf8");
    pos = nextPos;
    if (rawName.endsWith("/"))
      continue;
    const safeName = validateZipEntryName(rawName);
    if (uncompSize > MAX_ZIP_ENTRY_BYTES) {
      throw new Error(`ZIP entry "${safeName}" exceeds max size (${MAX_ZIP_ENTRY_BYTES} bytes)`);
    }
    if (totalDecompressed + uncompSize > MAX_ZIP_TOTAL_BYTES) {
      throw new Error(`ZIP archive exceeds max total decompressed size (${MAX_ZIP_TOTAL_BYTES} bytes)`);
    }
    if (localOffset + 30 > buf.length || buf.readUInt32LE(localOffset) !== 67324752) {
      throw new Error(`Invalid ZIP archive: bad Local File Header for "${safeName}"`);
    }
    const lfhNameLen = buf.readUInt16LE(localOffset + 26);
    const lfhExtraLen = buf.readUInt16LE(localOffset + 28);
    const dataStart = localOffset + 30 + lfhNameLen + lfhExtraLen;
    if (dataStart + compSize > buf.length) {
      throw new Error(`Invalid ZIP archive: entry "${safeName}" data out of bounds`);
    }
    const compSlice = buf.subarray(dataStart, dataStart + compSize);
    let raw;
    if (method === 0) {
      raw = Buffer.from(compSlice);
    } else if (method === 8) {
      raw = zlib.inflateRawSync(compSlice, { maxOutputLength: MAX_ZIP_ENTRY_BYTES });
    } else {
      throw new Error(`Unsupported ZIP compression method ${method} for "${safeName}"`);
    }
    if (raw.length !== uncompSize) {
      throw new Error(`Invalid ZIP archive: entry "${safeName}" size mismatch (expected ${uncompSize}, got ${raw.length})`);
    }
    totalDecompressed += raw.length;
    if (totalDecompressed > MAX_ZIP_TOTAL_BYTES) {
      throw new Error(`ZIP archive exceeds max total decompressed size (${MAX_ZIP_TOTAL_BYTES} bytes)`);
    }
    if ((expectedCrc !== 0 || raw.length > 0) && crc32(raw) !== expectedCrc) {
      throw new Error(`ZIP CRC32 mismatch for "${safeName}"`);
    }
    result.set(safeName, raw);
  }
  return result;
}
function globToRegex(glob) {
  let out = "";
  for (let i = 0;i < glob.length; i++) {
    const ch = glob[i];
    if (ch === "*" && glob[i + 1] === "*") {
      if (glob[i + 2] === "/") {
        out += "(?:.*/)?";
        i += 2;
      } else {
        out += ".*";
        i++;
      }
    } else if (ch === "*") {
      out += "[^/]*";
    } else if (ch === "?") {
      out += ".";
    } else if ("/.+^$()[]{}|\\".includes(ch)) {
      out += "\\" + ch;
    } else {
      out += ch;
    }
  }
  return new RegExp(`^${out}$`);
}
function matchesHarUrl(url, pattern) {
  if (pattern instanceof RegExp) {
    pattern.lastIndex = 0;
    return pattern.test(url);
  }
  if (!pattern.includes("*") && !pattern.includes("?")) {
    return url.includes(pattern);
  }
  const rx = globToRegex(pattern);
  if (rx.test(url))
    return true;
  if (pattern.startsWith("/")) {
    try {
      const parsed = new URL(url);
      return rx.test(`${parsed.pathname}${parsed.search}`);
    } catch {
      return false;
    }
  }
  return false;
}
function isHttpUrl(url) {
  return /^https?:\/\//i.test(url);
}
var HOP_BY_HOP_HEADERS = new Set([
  "content-encoding",
  "transfer-encoding",
  "content-length",
  "connection",
  "keep-alive",
  "proxy-connection",
  "te",
  "trailer",
  "upgrade"
]);
var REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308]);
function isTextMimeType(mimeType) {
  const lower = mimeType.toLowerCase().split(";")[0].trim();
  if (!lower)
    return true;
  if (lower.startsWith("text/"))
    return true;
  if (lower === "application/json" || lower === "application/javascript" || lower === "application/ecmascript" || lower === "application/xml" || lower === "application/xhtml+xml" || lower === "application/x-www-form-urlencoded" || lower === "image/svg+xml") {
    return true;
  }
  if (lower.endsWith("+json") || lower.endsWith("+xml"))
    return true;
  return false;
}
function mimeToExt(mimeType) {
  const lower = mimeType.toLowerCase().split(";")[0].trim();
  switch (lower) {
    case "text/html":
      return "html";
    case "text/css":
      return "css";
    case "text/plain":
      return "txt";
    case "text/javascript":
    case "application/javascript":
      return "js";
    case "application/json":
      return "json";
    case "application/xml":
    case "text/xml":
      return "xml";
    case "image/png":
      return "png";
    case "image/jpeg":
      return "jpg";
    case "image/gif":
      return "gif";
    case "image/webp":
      return "webp";
    case "image/svg+xml":
      return "svg";
    case "application/pdf":
      return "pdf";
    case "font/woff2":
      return "woff2";
    case "font/woff":
      return "woff";
    default:
      if (lower.endsWith("+json"))
        return "json";
      if (lower.endsWith("+xml"))
        return "xml";
      return "bin";
  }
}
function parseQueryString(url) {
  try {
    const u = new URL(url);
    const params = [];
    u.searchParams.forEach((value, name) => {
      params.push({ name, value });
    });
    return params;
  } catch {
    return [];
  }
}
function parseCookieHeader(cookieHeader) {
  if (!cookieHeader)
    return [];
  const out = [];
  for (const part of cookieHeader.split(";")) {
    const idx = part.indexOf("=");
    if (idx < 0)
      continue;
    const name = part.slice(0, idx).trim();
    const value = part.slice(idx + 1).trim();
    if (name)
      out.push({ name, value });
  }
  return out;
}
function parseSetCookieHeaders(headers) {
  const out = [];
  for (const h of headers) {
    if (h.name.toLowerCase() !== "set-cookie")
      continue;
    for (const line of h.value.split(`
`)) {
      const first = line.split(";")[0] ?? "";
      const idx = first.indexOf("=");
      if (idx < 0)
        continue;
      const name = first.slice(0, idx).trim();
      const value = first.slice(idx + 1).trim();
      if (name)
        out.push({ name, value });
    }
  }
  return out;
}
function headersRecordToHar(record) {
  const out = [];
  for (const [name, value] of Object.entries(record)) {
    if (name.toLowerCase() === "set-cookie" && value.includes(`
`)) {
      for (const line of value.split(`
`)) {
        if (line)
          out.push({ name, value: line });
      }
    } else {
      out.push({ name, value: String(value) });
    }
  }
  return out;
}
function getHeaderValue(headers, name) {
  const lower = name.toLowerCase();
  for (const h of headers) {
    if (h.name.toLowerCase() === lower)
      return h.value;
  }
  return;
}
async function atomicWriteFile(targetPath, data) {
  const dir = path5.dirname(targetPath);
  await fs6.mkdir(dir, { recursive: true });
  const tmpPath = path5.join(dir, `${path5.basename(targetPath)}.playright-${process.pid}-${randomUUID2()}.tmp`);
  try {
    await fs6.writeFile(tmpPath, data);
    await fs6.rename(tmpPath, targetPath);
  } catch (err) {
    await fs6.unlink(tmpPath).catch(() => {
      return;
    });
    throw err;
  }
}
function parseUrlForMatch(rawUrl) {
  try {
    const u = new URL(rawUrl);
    u.hash = "";
    const withoutHash = u.toString();
    const base = `${u.origin}${u.pathname}`;
    const pairs = [...u.searchParams.entries()].sort((a, b) => a[0] === b[0] ? a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0 : a[0] < b[0] ? -1 : 1);
    const sortedQuery = pairs.map(([k, v]) => `${k}=${v}`).join("&");
    return { withoutHash, base, sortedQuery };
  } catch {
    const noHash = rawUrl.split("#")[0] ?? rawUrl;
    const [base, qs = ""] = noHash.split("?");
    return { withoutHash: noHash, base, sortedQuery: qs };
  }
}
function postDataMatches(reqPostData, reqContentType, entryPostData) {
  const reqText = reqPostData ?? "";
  const entryText = entryPostData?.text ?? "";
  if (!reqText && !entryText)
    return true;
  if (reqText === entryText)
    return true;
  if (!reqText || !entryText)
    return false;
  const ct = (reqContentType ?? entryPostData?.mimeType ?? "").toLowerCase();
  if (ct.includes("application/x-www-form-urlencoded")) {
    const a = [...new URLSearchParams(reqText).entries()].sort().map((p) => `${p[0]}=${p[1]}`).join("&");
    const b = [...new URLSearchParams(entryText).entries()].sort().map((p) => `${p[0]}=${p[1]}`).join("&");
    if (a === b)
      return true;
  }
  if (ct.includes("application/json")) {
    try {
      if (JSON.stringify(JSON.parse(reqText)) === JSON.stringify(JSON.parse(entryText))) {
        return true;
      }
    } catch {}
  }
  return false;
}
function headerMatchScore(reqHeaders, entryHeaders) {
  const reqLower = new Map;
  for (const [k, v] of Object.entries(reqHeaders)) {
    reqLower.set(k.toLowerCase(), v);
  }
  let score = 0;
  for (const h of entryHeaders) {
    const name = h.name.toLowerCase();
    const val = reqLower.get(name);
    if (val !== undefined && val === h.value) {
      score += 1;
    }
  }
  return score;
}

class HarRouter {
  harPath;
  harDir;
  entries;
  parsedUrls;
  zipFiles;
  notFound;
  usedIndices = new Set;
  constructor(harPath, entries, zipFiles, notFound) {
    this.harPath = harPath;
    this.harDir = path5.dirname(harPath);
    this.entries = entries;
    this.parsedUrls = entries.map((e) => parseUrlForMatch(e.request?.url ?? ""));
    this.zipFiles = zipFiles;
    this.notFound = notFound;
  }
  static async create(harFilePath, options) {
    const resolved = path5.resolve(harFilePath);
    const raw = await fs6.readFile(resolved);
    let zipFiles = null;
    let harJson;
    const isZip = resolved.toLowerCase().endsWith(".zip") || raw.length >= 4 && raw[0] === 80 && raw[1] === 75 && raw[2] === 3 && raw[3] === 4;
    if (isZip) {
      zipFiles = readZipArchive(raw);
      let harBuf = zipFiles.get("har.har");
      if (!harBuf) {
        for (const [name, data] of zipFiles.entries()) {
          if (name.toLowerCase().endsWith(".har")) {
            harBuf = data;
            break;
          }
        }
      }
      if (!harBuf) {
        throw new Error(`No .har file found inside ZIP archive: ${resolved}`);
      }
      harJson = harBuf.toString("utf8");
    } else {
      harJson = raw.toString("utf8");
    }
    let parsed;
    try {
      parsed = JSON.parse(harJson);
    } catch (err) {
      throw new Error(`Failed to parse HAR file "${resolved}": ${err instanceof Error ? err.message : String(err)}`);
    }
    const entries = Array.isArray(parsed?.log?.entries) ? parsed.log.entries : [];
    return new HarRouter(resolved, entries, zipFiles, options?.notFound ?? "abort");
  }
  findMatchingEntryIndex(url, method, headers, postData) {
    const reqUrl = parseUrlForMatch(url);
    const reqMethod = method.toUpperCase();
    const reqContentType = Object.entries(headers).find(([k]) => k.toLowerCase() === "content-type")?.[1];
    const candidates = [];
    for (let i = 0;i < this.entries.length; i++) {
      const entry = this.entries[i];
      if (!entry?.request)
        continue;
      if ((entry.request.method ?? "GET").toUpperCase() !== reqMethod)
        continue;
      const entryUrl = this.parsedUrls[i];
      if (entryUrl.base !== reqUrl.base)
        continue;
      if (entryUrl.sortedQuery !== reqUrl.sortedQuery)
        continue;
      if (reqMethod !== "GET" && reqMethod !== "HEAD") {
        if (!postDataMatches(postData, reqContentType, entry.request.postData))
          continue;
      }
      const exactUrl = entryUrl.withoutHash === reqUrl.withoutHash;
      const hScore = headerMatchScore(headers, entry.request.headers ?? []);
      candidates.push({ index: i, exactUrl, headerScore: hScore });
    }
    if (candidates.length === 0)
      return -1;
    const hasExactUrl = candidates.some((c) => c.exactUrl);
    const urlFiltered = hasExactUrl ? candidates.filter((c) => c.exactUrl) : candidates;
    let bestScore = -1;
    for (const c of urlFiltered) {
      if (c.headerScore > bestScore)
        bestScore = c.headerScore;
    }
    const bestCandidates = urlFiltered.filter((c) => c.headerScore === bestScore);
    for (const c of bestCandidates) {
      if (!this.usedIndices.has(c.index)) {
        this.usedIndices.add(c.index);
        return c.index;
      }
    }
    return bestCandidates[bestCandidates.length - 1].index;
  }
  lookupWithRedirects(url, method, headers, postData) {
    let curUrl = url;
    let curMethod = method.toUpperCase();
    let curPostData = postData;
    let lastEntry = null;
    const visitedUrls = new Set;
    for (let hop = 0;hop < 20; hop++) {
      const visitKey = `${curMethod} ${parseUrlForMatch(curUrl).withoutHash}`;
      if (visitedUrls.has(visitKey)) {
        return lastEntry;
      }
      visitedUrls.add(visitKey);
      const idx = this.findMatchingEntryIndex(curUrl, curMethod, headers, curPostData);
      if (idx < 0) {
        return lastEntry;
      }
      const entry = this.entries[idx];
      lastEntry = entry;
      const status = entry.response?.status ?? 0;
      if (!REDIRECT_STATUSES.has(status)) {
        return entry;
      }
      const location = getHeaderValue(entry.response?.headers ?? [], "location") || entry.response?.redirectURL || "";
      if (!location) {
        return entry;
      }
      let nextUrl;
      try {
        nextUrl = new URL(location, curUrl).toString();
      } catch {
        return entry;
      }
      if ((status === 301 || status === 302) && curMethod === "POST" || status === 303 && curMethod !== "GET" && curMethod !== "HEAD") {
        curMethod = "GET";
        curPostData = null;
      }
      curUrl = nextUrl;
    }
    return lastEntry;
  }
  async resolveResponseBody(content) {
    if (!content)
      return Buffer.alloc(0);
    if (typeof content._file === "string" && content._file.length > 0) {
      const safeFile = validateZipEntryName(content._file);
      if (this.zipFiles) {
        const fromZip = this.zipFiles.get(safeFile);
        if (!fromZip) {
          throw new Error(`HAR ZIP archive "${this.harPath}" is missing attached file "${safeFile}"`);
        }
        return fromZip;
      }
      const diskPath = path5.resolve(this.harDir, safeFile);
      const baseWithSep = this.harDir.endsWith(path5.sep) ? this.harDir : this.harDir + path5.sep;
      if (!diskPath.startsWith(baseWithSep)) {
        throw new Error(`Invalid HAR external file path: ${content._file}`);
      }
      return await fs6.readFile(diskPath);
    }
    if (typeof content.text === "string") {
      if (content.encoding === "base64") {
        return Buffer.from(content.text, "base64");
      }
      return Buffer.from(content.text, "utf8");
    }
    return Buffer.alloc(0);
  }
  async handleRoute(route, request) {
    const url = request.url();
    if (!isHttpUrl(url)) {
      await route.fallback();
      return;
    }
    const entry = this.lookupWithRedirects(url, request.method(), request.headers(), request.postData());
    if (!entry) {
      if (this.notFound === "fallback") {
        await route.fallback();
      } else {
        await route.abort();
      }
      return;
    }
    const res = entry.response;
    if (!res || res._failureText || res.status <= 0) {
      await route.abort();
      return;
    }
    const headers = {};
    for (const h of res.headers ?? []) {
      const lower = h.name.toLowerCase();
      if (HOP_BY_HOP_HEADERS.has(lower))
        continue;
      if (lower in headers) {
        headers[lower] = lower === "set-cookie" ? `${headers[lower]}
${h.value}` : `${headers[lower]}, ${h.value}`;
      } else {
        headers[lower] = h.value;
      }
    }
    const mimeType = res.content?.mimeType;
    if (!("content-type" in headers) && mimeType && mimeType !== "x-unknown") {
      headers["content-type"] = mimeType;
    }
    const body = await this.resolveResponseBody(res.content);
    await route.fulfill({
      status: res.status,
      headers,
      body
    });
  }
}

class HarRecorder {
  targetPath;
  mode;
  contentMode;
  urlFilter;
  browserName;
  items = [];
  pendingCaptures = new Set;
  flushPromise = null;
  constructor(config) {
    this.targetPath = path5.resolve(config.path);
    this.mode = config.mode;
    this.contentMode = config.content;
    this.urlFilter = config.urlFilter;
    this.browserName = config.browserName ?? "chromium";
  }
  static fromRecordHarOptions(options, baseDir, browserName) {
    const resolvedPath = baseDir ? path5.resolve(baseDir, options.path) : path5.resolve(options.path);
    const isZip = resolvedPath.toLowerCase().endsWith(".zip");
    const content = options.omitContent ? "omit" : options.content ?? (isZip ? "attach" : "embed");
    return new HarRecorder({
      path: resolvedPath,
      mode: options.mode ?? "full",
      content,
      urlFilter: options.urlFilter,
      browserName
    });
  }
  static fromRouteUpdateOptions(harPath, options, browserName) {
    const resolvedPath = path5.resolve(harPath);
    const isZip = resolvedPath.toLowerCase().endsWith(".zip");
    const content = options?.updateContent ?? (isZip ? "attach" : "embed");
    return new HarRecorder({
      path: resolvedPath,
      mode: options?.updateMode ?? "minimal",
      content,
      urlFilter: options?.url,
      browserName
    });
  }
  buildEntry(params) {
    const reqHeadersHar = headersRecordToHar(params.requestHeaders);
    const resHeadersHar = headersRecordToHar(params.responseHeaders);
    const reqContentType = getHeaderValue(reqHeadersHar, "content-type") ?? "";
    const resContentType = getHeaderValue(resHeadersHar, "content-type") ?? "application/octet-stream";
    const mimeType = resContentType.split(";")[0].trim() || "application/octet-stream";
    const redirectURL = getHeaderValue(resHeadersHar, "location") ?? "";
    const isMinimal = this.mode === "minimal";
    const bodySize = params.body ? params.body.length : 0;
    const postDataSize = params.postData ? Buffer.byteLength(params.postData, "utf8") : 0;
    const harRequest = {
      method: params.method.toUpperCase(),
      url: params.url,
      httpVersion: "HTTP/1.1",
      cookies: isMinimal ? [] : parseCookieHeader(getHeaderValue(reqHeadersHar, "cookie")),
      headers: reqHeadersHar,
      queryString: parseQueryString(params.url),
      headersSize: -1,
      bodySize: params.postData ? postDataSize : -1
    };
    if (params.postData !== null && params.postData !== undefined && params.postData.length > 0) {
      harRequest.postData = {
        mimeType: reqContentType || "application/octet-stream",
        text: params.postData
      };
    }
    const harResponse = {
      status: params.status,
      statusText: params.statusText,
      httpVersion: "HTTP/1.1",
      cookies: isMinimal ? [] : parseSetCookieHeaders(resHeadersHar),
      headers: resHeadersHar,
      content: {
        size: bodySize,
        mimeType
      },
      redirectURL,
      headersSize: -1,
      bodySize: isMinimal ? -1 : bodySize
    };
    const entry = {
      startedDateTime: params.startedDateTime,
      time: isMinimal ? -1 : params.time,
      request: harRequest,
      response: harResponse,
      cache: {},
      timings: isMinimal ? { send: -1, wait: -1, receive: -1 } : { send: 0, wait: params.time, receive: 0 }
    };
    return { entry, body: params.body, mimeType };
  }
  async handleUpdateRoute(route, request) {
    const url = request.url();
    if (!isHttpUrl(url)) {
      await route.fallback();
      return;
    }
    const startedMs = Date.now();
    const startedDateTime = new Date(startedMs).toISOString();
    let response;
    try {
      response = await route.fetch();
    } catch {
      await route.abort();
      return;
    }
    const body = Buffer.from(await response.body());
    const elapsed = Math.max(0, Date.now() - startedMs);
    const item = this.buildEntry({
      startedDateTime,
      time: elapsed,
      url,
      method: request.method(),
      requestHeaders: request.headers(),
      postData: request.postData(),
      status: response.status(),
      statusText: response.statusText(),
      responseHeaders: response.headers(),
      body
    });
    this.items.push(item);
    await route.fulfill({ response, body });
  }
  recordResponseEvent(response) {
    const url = response.url();
    if (!isHttpUrl(url))
      return;
    if (this.urlFilter && !matchesHarUrl(url, this.urlFilter))
      return;
    const req = response.request();
    const startedDateTime = new Date().toISOString();
    const item = this.buildEntry({
      startedDateTime,
      time: 0,
      url,
      method: req.method(),
      requestHeaders: req.headers(),
      postData: req.postData(),
      status: response.status(),
      statusText: response.statusText(),
      responseHeaders: response.headers()
    });
    this.items.push(item);
    if (this.contentMode !== "omit") {
      const p = response.body().then((raw) => {
        const buf = Buffer.from(raw);
        item.body = buf;
        item.entry.response.content.size = buf.length;
        if (this.mode === "full") {
          item.entry.response.bodySize = buf.length;
        }
      }).catch(() => {}).finally(() => {
        this.pendingCaptures.delete(p);
      });
      this.pendingCaptures.add(p);
    }
  }
  async flush() {
    if (this.flushPromise)
      return this.flushPromise;
    this.flushPromise = this.writeArchive();
    return this.flushPromise;
  }
  async writeArchive() {
    if (this.pendingCaptures.size > 0) {
      await Promise.race([
        Promise.allSettled([...this.pendingCaptures]),
        new Promise((resolve) => setTimeout(resolve, 5000))
      ]);
    }
    const isZip = this.targetPath.toLowerCase().endsWith(".zip");
    const attachedFiles = new Map;
    const entries = [];
    for (const item of this.items) {
      const body = item.body;
      const content = item.entry.response.content;
      if (this.contentMode === "omit" || !body) {
        content.size = body ? body.length : 0;
        delete content.text;
        delete content.encoding;
        delete content._file;
      } else if (this.contentMode === "attach") {
        content.size = body.length;
        if (body.length > 0) {
          const hash = createHash2("sha1").update(body).digest("hex");
          const ext = mimeToExt(item.mimeType);
          const fileName = `${hash}.${ext}`;
          content._file = fileName;
          delete content.text;
          delete content.encoding;
          attachedFiles.set(fileName, body);
        }
      } else {
        content.size = body.length;
        delete content._file;
        const looksText = isTextMimeType(item.mimeType) && !body.includes(0);
        const decoded = looksText ? body.toString("utf8") : null;
        if (decoded !== null && Buffer.from(decoded, "utf8").equals(body)) {
          content.text = decoded;
          delete content.encoding;
        } else {
          content.text = body.toString("base64");
          content.encoding = "base64";
        }
      }
      entries.push(item.entry);
    }
    const log = {
      version: "1.2",
      creator: {
        name: "PlayRight",
        version: "0.3.15"
      },
      ...this.mode === "full" ? { browser: { name: this.browserName, version: "" } } : {},
      entries
    };
    const harJson = JSON.stringify({ log }, null, 2);
    if (isZip) {
      const zipEntries = [
        { name: "har.har", data: Buffer.from(harJson, "utf8") }
      ];
      for (const [name, data] of attachedFiles.entries()) {
        zipEntries.push({ name, data });
      }
      const zipBuf = createZipArchive(zipEntries);
      await atomicWriteFile(this.targetPath, zipBuf);
    } else {
      const dir = path5.dirname(this.targetPath);
      await fs6.mkdir(dir, { recursive: true });
      for (const [name, data] of attachedFiles.entries()) {
        await atomicWriteFile(path5.join(dir, name), data);
      }
      await atomicWriteFile(this.targetPath, harJson);
    }
  }
}

// src/tracing.ts
import { createHash as createHash3, randomUUID as randomUUID3 } from "node:crypto";
import fs7 from "node:fs/promises";
import path6 from "node:path";
var CAPTURE_METHODS = new Set([
  "page.goto",
  "page.reload",
  "page.goBack",
  "page.goForward",
  "page.setContent",
  "page.setViewportSize",
  "page.fill",
  "page.dragAndDrop",
  "locator.click",
  "locator.dblclick",
  "locator.fill",
  "locator.clear",
  "locator.press",
  "locator.pressSequentially",
  "locator.selectOption",
  "locator.check",
  "locator.uncheck",
  "locator.setChecked",
  "locator.hover",
  "locator.tap",
  "locator.dragTo",
  "locator.setInputFiles",
  "frame.goto"
]);
var MAX_SOURCE_FILE_BYTES = 2 * 1024 * 1024;
var MAX_SNAPSHOT_HTML_BYTES = 512 * 1024;
var MAX_DOM_SNIPPET_CHARS = 1024;
var MAX_SNAPSHOT_DOM_PREVIEW_CHARS = 2048;
var MAX_ARIA_SNAPSHOT_CHARS = 2048;
var MAX_TRACE_SCREENSHOTS = 100;
var MAX_TRACE_SNAPSHOTS = 100;
var MAX_TRACE_RESOURCE_BYTES = 64 * 1024 * 1024;
var CAPTURE_THROTTLE_MS = 100;
var CAPTURE_FLUSH_TIMEOUT_MS = 2500;
var LOCATOR_PROBE_TIMEOUT_MS = 400;
var LOCATOR_BRAND2 = Symbol.for("playright.LocatorImpl");
function asLocatorTarget(target) {
  if (typeof target !== "object" || target === null)
    return null;
  const rec = target;
  if (rec[LOCATOR_BRAND2] !== true)
    return null;
  if (typeof rec.sessionId === "string" && rec.chain !== undefined && typeof rec.client === "object" && rec.client !== null && typeof rec.client.send === "function") {
    return target;
  }
  return null;
}
function normalizeBoundingBox(raw) {
  if (typeof raw !== "object" || raw === null)
    return;
  const r = raw;
  if (typeof r.x !== "number" || typeof r.y !== "number" || typeof r.width !== "number" || typeof r.height !== "number") {
    return;
  }
  if (!Number.isFinite(r.x) || !Number.isFinite(r.y) || !Number.isFinite(r.width) || !Number.isFinite(r.height) || r.width <= 0 || r.height <= 0) {
    return;
  }
  return {
    x: Math.round(r.x * 100) / 100,
    y: Math.round(r.y * 100) / 100,
    width: Math.round(r.width * 100) / 100,
    height: Math.round(r.height * 100) / 100
  };
}
var SENSITIVE_HEADER_NAMES = new Set([
  "authorization",
  "cookie",
  "set-cookie",
  "proxy-authorization",
  "x-api-key",
  "x-auth-token",
  "x-csrf-token"
]);
var SENSITIVE_QUERY_KEYS = new Set([
  "token",
  "code",
  "secret",
  "password",
  "passwd",
  "pwd",
  "key",
  "api_key",
  "apikey",
  "access_token",
  "id_token",
  "refresh_token",
  "auth",
  "jwt",
  "session",
  "session_id",
  "client_secret",
  "private_key",
  "signature",
  "sig",
  "x-api-key"
]);
var SENSITIVE_INPUT_RE = /password|passwd|secret|token|otp|pin|passcode|api[_-]?key|cvv|ssn/i;
function isSensitiveParamKey(key) {
  const lower = key.toLowerCase();
  return SENSITIVE_QUERY_KEYS.has(lower) || SENSITIVE_INPUT_RE.test(lower);
}
function redactFragmentParams(hash) {
  if (!hash || hash.length <= 1)
    return hash;
  const body = hash.slice(1);
  if (!body.includes("=")) {
    return redactSecrets(hash);
  }
  const parts = body.split("&");
  let changed = false;
  const redacted = parts.map((part) => {
    const eq = part.indexOf("=");
    if (eq <= 0)
      return part;
    const key = part.slice(0, eq);
    if (isSensitiveParamKey(key)) {
      changed = true;
      return `${key}=REDACTED`;
    }
    return part;
  });
  return changed ? `#${redacted.join("&")}` : hash;
}
function redactUrl2(rawUrl) {
  if (!rawUrl)
    return rawUrl;
  try {
    const u = new URL(rawUrl);
    let changed = false;
    if (u.username || u.password) {
      u.username = "REDACTED";
      u.password = "";
      changed = true;
    }
    for (const key of [...u.searchParams.keys()]) {
      if (isSensitiveParamKey(key)) {
        u.searchParams.set(key, "REDACTED");
        changed = true;
      }
    }
    if (u.hash) {
      const nextHash = redactFragmentParams(u.hash);
      if (nextHash !== u.hash) {
        u.hash = nextHash;
        changed = true;
      }
    }
    return changed ? u.toString() : rawUrl;
  } catch {
    return redactSecrets(rawUrl);
  }
}
function redactSecrets(input) {
  if (!input)
    return input;
  let out = input;
  out = out.replace(/(\bhttps?:\/\/)([^/\s:@]+):([^/\s@]+)@/gi, "$1REDACTED@");
  out = out.replace(/\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b/g, "[REDACTED_JWT]");
  out = out.replace(/\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}/gi, "$1 [REDACTED]");
  out = out.replace(/-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g, "[REDACTED_PRIVATE_KEY]");
  out = out.replace(/\b(?:[spr]k_(?:live|test)_[0-9A-Za-z]{12,}|whsec_[0-9A-Za-z]{12,})\b/g, "[REDACTED_KEY]");
  out = out.replace(/\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b/g, "[REDACTED_KEY]");
  out = out.replace(/\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/g, "[REDACTED_KEY]");
  out = out.replace(/\bAIza[0-9A-Za-z_-]{35}\b/g, "[REDACTED_KEY]");
  out = out.replace(/\bxox[baprs]-[0-9A-Za-z-]{10,}\b/g, "[REDACTED_KEY]");
  out = out.replace(/\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b/g, "[REDACTED_KEY]");
  out = out.replace(/\b(Authorization|Cookie|Set-Cookie|Proxy-Authorization|X-API-Key|X-Auth-Token)\s*:\s*([^\r\n]+)/gi, "$1: [REDACTED]");
  out = out.replace(/([?&#])(token|access_token|id_token|refresh_token|api_key|apikey|secret|password|passwd|pwd|auth|jwt|client_secret|private_key|session_id|key)=([^&#\s"'<>]+)/gi, "$1$2=REDACTED");
  out = out.replace(/("(?:password|passwd|pwd|secret|token|apiKey|api_key|accessToken|access_token|clientSecret|privateKey|authorization|cookie)"\s*:\s*")([^"]*)(")/gi, "$1[REDACTED]$3");
  out = out.replace(/(<input\b[^>]*\btype\s*=\s*["']?password["']?[^>]*\bvalue\s*=\s*)(["'])[^"']*\2/gi, "$1$2[REDACTED]$2");
  out = out.replace(/(<input\b[^>]*\bvalue\s*=\s*)(["'])[^"']*\2([^>]*\btype\s*=\s*["']?password["']?)/gi, "$1$2[REDACTED]$2$3");
  return out;
}
function truncateRedacted(input, maxChars) {
  const redacted = redactSecrets(input);
  return redacted.length > maxChars ? `${redacted.slice(0, maxChars)}…` : redacted;
}
function addChunkResource(chunk, key, data) {
  if (chunk.resources.has(key))
    return true;
  if (chunk.resourceBytes + data.length > MAX_TRACE_RESOURCE_BYTES)
    return false;
  chunk.resources.set(key, data);
  chunk.resourceBytes += data.length;
  return true;
}
var VOID_HTML_TAGS = new Set([
  "AREA",
  "BASE",
  "BR",
  "COL",
  "EMBED",
  "HR",
  "IMG",
  "INPUT",
  "LINK",
  "META",
  "PARAM",
  "SOURCE",
  "TRACK",
  "WBR"
]);
function htmlToSnapshotTuple(html) {
  const root = ["HTML", {}];
  const stack = [root];
  const tagRe = /<!--[\s\S]*?-->|<\/([A-Za-z][A-Za-z0-9:-]*)\s*>|<([A-Za-z][A-Za-z0-9:-]*)((?:\s+[^<>'"=]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))?)*)\s*(\/?)>/g;
  const attrRe = /([^\s=/>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
  const MAX_NODES = 2000;
  let nodes = 0;
  let lastIdx = 0;
  let match;
  let sawHtmlRoot = false;
  while ((match = tagRe.exec(html)) !== null && nodes < MAX_NODES) {
    if (match.index > lastIdx) {
      const text = html.slice(lastIdx, match.index);
      if (text.trim()) {
        stack[stack.length - 1].push(text.length > 2000 ? text.slice(0, 2000) : text);
      }
    }
    lastIdx = tagRe.lastIndex;
    const full = match[0];
    if (full.startsWith("<!--"))
      continue;
    const closeTag = match[1];
    if (closeTag) {
      const upper = closeTag.toUpperCase();
      for (let i = stack.length - 1;i >= 1; i--) {
        if (stack[i][0] === upper) {
          stack.length = i;
          break;
        }
      }
      continue;
    }
    const openTag = match[2]?.toUpperCase();
    if (!openTag)
      continue;
    const rawAttrs = match[3] ?? "";
    const selfClosing = match[4] === "/" || VOID_HTML_TAGS.has(openTag);
    const attrs = {};
    if (rawAttrs) {
      attrRe.lastIndex = 0;
      let am;
      while ((am = attrRe.exec(rawAttrs)) !== null) {
        const k = am[1];
        if (!k || k === "/")
          continue;
        attrs[k] = am[2] ?? am[3] ?? am[4] ?? "";
      }
    }
    if (openTag === "HTML" && !sawHtmlRoot) {
      sawHtmlRoot = true;
      root[1] = attrs;
      continue;
    }
    const node = [openTag, attrs];
    stack[stack.length - 1].push(node);
    nodes++;
    if (!selfClosing && stack.length < 64) {
      stack.push(node);
    }
  }
  if (lastIdx < html.length && nodes < MAX_NODES) {
    const tail = html.slice(lastIdx);
    if (tail.trim()) {
      stack[stack.length - 1].push(tail.length > 2000 ? tail.slice(0, 2000) : tail);
    }
  }
  if (root.length <= 2) {
    return ["HTML", {}, html];
  }
  return root;
}
function sha1Hex(data) {
  return createHash3("sha1").update(data).digest("hex");
}
function detectImageExt(buf) {
  if (buf.length >= 4 && buf[0] === 137 && buf[1] === 80 && buf[2] === 78 && buf[3] === 71) {
    return "png";
  }
  if (buf.length >= 12 && buf[0] === 82 && buf[1] === 73 && buf[2] === 70 && buf[3] === 70 && buf[8] === 87 && buf[9] === 69 && buf[10] === 66 && buf[11] === 80) {
    return "webp";
  }
  return "jpeg";
}
function parseStackFrames(stack) {
  if (!stack)
    return [];
  const frames = [];
  for (const rawLine of stack.split(`
`)) {
    const line = rawLine.trim();
    if (!line.startsWith("at "))
      continue;
    if (line.includes("node:internal/") || line.includes("/packages/test/src/") || line.includes("/packages/test/dist/")) {
      continue;
    }
    let fnName;
    let locPart = line.slice(3).trim();
    const parenIdx = locPart.lastIndexOf("(");
    if (parenIdx >= 0 && locPart.endsWith(")")) {
      fnName = locPart.slice(0, parenIdx).trim() || undefined;
      locPart = locPart.slice(parenIdx + 1, -1).trim();
    }
    if (locPart.startsWith("file://")) {
      try {
        locPart = new URL(locPart).pathname;
      } catch {}
    }
    const m = locPart.match(/^(.*?):(\d+):(\d+)$/);
    if (!m)
      continue;
    const filePath = m[1].split("?")[0];
    if (!filePath || filePath.startsWith("node:"))
      continue;
    frames.push({
      file: filePath,
      line: Number(m[2]),
      column: Number(m[3]),
      ...fnName ? { function: fnName } : {}
    });
    if (frames.length >= 15)
      break;
  }
  return frames;
}
function splitApiName(apiName) {
  const dot = apiName.indexOf(".");
  if (dot < 0)
    return { cls: "Tracing", method: apiName };
  const prefix = apiName.slice(0, dot);
  const method = apiName.slice(dot + 1);
  const cls = prefix.length > 0 ? prefix[0].toUpperCase() + prefix.slice(1) : "Page";
  return { cls, method };
}
function sanitizeParamValue(val, depth = 0) {
  if (val === null || val === undefined)
    return val;
  if (typeof val === "boolean" || typeof val === "number")
    return val;
  if (typeof val === "string") {
    const redacted = redactSecrets(val);
    return redacted.length > 500 ? `${redacted.slice(0, 500)}…` : redacted;
  }
  if (val instanceof RegExp)
    return val.toString();
  if (typeof val === "function")
    return "[Function]";
  if (Buffer.isBuffer(val) || ArrayBuffer.isView(val)) {
    return `[Buffer ${val.byteLength} bytes]`;
  }
  if (depth >= 2)
    return "[Object]";
  if (Array.isArray(val)) {
    return val.slice(0, 10).map((item) => sanitizeParamValue(item, depth + 1));
  }
  if (typeof val === "object") {
    const out = {};
    let count = 0;
    for (const [k, v] of Object.entries(val)) {
      if (count >= 12)
        break;
      if (v === undefined || typeof v === "function")
        continue;
      out[k] = sanitizeParamValue(v, depth + 1);
      count++;
    }
    return out;
  }
  return String(val);
}
function buildActionParams(ev) {
  const params = {};
  if (ev.locator) {
    params.selector = ev.locator;
  }
  const args = ev.args;
  if (!args || args.length === 0)
    return params;
  const { method } = splitApiName(ev.name);
  if (method === "goto" && typeof args[0] === "string") {
    params.url = redactUrl2(args[0]);
    if (args[1] && typeof args[1] === "object") {
      Object.assign(params, sanitizeParamValue(args[1]));
    }
    return params;
  }
  if ((method === "fill" || method === "pressSequentially") && typeof args[0] === "string") {
    if (ev.name === "page.fill" && typeof args[1] === "string") {
      params.selector = args[0];
      params.value = SENSITIVE_INPUT_RE.test(args[0]) ? "[REDACTED]" : sanitizeParamValue(args[1]);
    } else {
      const targetDesc = ev.locator ?? "";
      params.value = SENSITIVE_INPUT_RE.test(targetDesc) ? "[REDACTED]" : sanitizeParamValue(args[0]);
    }
    return params;
  }
  if (method === "press" && typeof args[0] === "string") {
    params.key = args[0];
    return params;
  }
  if (method === "waitForTimeout" && typeof args[0] === "number") {
    params.timeout = args[0];
    return params;
  }
  if (method === "setViewportSize" && args[0] && typeof args[0] === "object") {
    params.viewport = sanitizeParamValue(args[0]);
    return params;
  }
  if (method === "evaluate") {
    params.expression = typeof args[0] === "function" ? sanitizeParamValue(args[0].toString()) : sanitizeParamValue(args[0]);
    return params;
  }
  if (args.length === 1 && typeof args[0] === "object" && args[0] !== null && !Array.isArray(args[0]) && !(args[0] instanceof RegExp)) {
    Object.assign(params, sanitizeParamValue(args[0]));
  } else if (args.length > 0) {
    const cleaned = args.slice(0, 4).map((a) => sanitizeParamValue(a)).filter((a) => a !== undefined);
    if (cleaned.length > 0)
      params.args = cleaned;
  }
  return params;
}
function serializeError(err) {
  if (err instanceof Error) {
    return {
      name: err.name || "Error",
      message: redactSecrets(err.message || String(err)),
      ...err.stack ? { stack: redactSecrets(err.stack) } : {}
    };
  }
  return {
    name: "Error",
    message: redactSecrets(String(err))
  };
}
function headersRecordToArray(record) {
  return Object.entries(record).map(([name, value]) => ({
    name,
    value: SENSITIVE_HEADER_NAMES.has(name.toLowerCase()) ? "[REDACTED]" : String(value)
  }));
}
function parseQueryParams(rawUrl) {
  try {
    const u = new URL(rawUrl);
    const out = [];
    u.searchParams.forEach((value, name) => {
      out.push({
        name,
        value: isSensitiveParamKey(name) ? "[REDACTED]" : value
      });
    });
    return out;
  } catch {
    return [];
  }
}
async function atomicWriteFile2(targetPath, data) {
  const resolved = path6.resolve(targetPath);
  const dir = path6.dirname(resolved);
  await fs7.mkdir(dir, { recursive: true });
  const tmpPath = path6.join(dir, `${path6.basename(resolved)}.playright-${process.pid}-${randomUUID3()}.tmp`);
  try {
    await fs7.writeFile(tmpPath, data, { mode: 384 });
    await fs7.chmod(tmpPath, 384).catch(() => {
      return;
    });
    await fs7.rename(tmpPath, resolved);
  } catch (err) {
    await fs7.unlink(tmpPath).catch(() => {
      return;
    });
    throw err;
  }
}

class TracingImpl {
  host;
  started = false;
  captureScreenshots = false;
  captureSnapshots = false;
  captureSources = false;
  chunk = null;
  groupSeq = 1;
  unsubscribeContextEvents = null;
  pendingCaptures = new Set;
  activeCallIds = new Map;
  apiObserver = {
    onBefore: (ev) => {
      this.handleApiBefore(ev);
    },
    onAfter: (ev, endTime, error) => {
      this.handleApiAfter(ev, endTime, error);
    }
  };
  constructor(host) {
    this.host = host;
  }
  isActive() {
    return this.started;
  }
  async start(options) {
    if (this.started) {
      throw new Error("Tracing has been already started");
    }
    this.started = true;
    this.captureScreenshots = Boolean(options?.screenshots);
    this.captureSnapshots = Boolean(options?.snapshots);
    this.captureSources = Boolean(options?.sources);
    this.subscribeAll();
    this.beginChunk({ name: options?.name, title: options?.title });
  }
  async startChunk(options) {
    if (!this.started) {
      throw new Error("Must start tracing before starting a new chunk");
    }
    this.beginChunk(options);
  }
  async stopChunk(options) {
    if (!this.started) {
      throw new Error("Tracing is not started");
    }
    const chunk = this.chunk;
    if (!chunk) {
      return;
    }
    if (options?.path) {
      await this.flushAndWriteChunk(chunk, options.path);
    }
    this.chunk = null;
    this.activeCallIds.clear();
  }
  async stop(options) {
    if (!this.started) {
      return;
    }
    try {
      if (this.chunk && options?.path) {
        await this.flushAndWriteChunk(this.chunk, options.path);
      }
    } finally {
      this.chunk = null;
      this.activeCallIds.clear();
      this.started = false;
      this.unsubscribeAll();
    }
  }
  async group(name, options) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    const callId = `group@${this.groupSeq++}`;
    const parentId = chunk.groupStack.length > 0 ? chunk.groupStack[chunk.groupStack.length - 1] : undefined;
    const stack = options?.location ? [
      {
        file: options.location.file,
        line: options.location.line ?? 1,
        column: options.location.column ?? 1
      }
    ] : parseStackFrames(new Error().stack);
    if (this.captureSources) {
      for (const f of stack)
        chunk.sourceFiles.add(f.file);
    }
    chunk.groupStack.push(callId);
    chunk.traceEvents.push({
      type: "before",
      callId,
      ...parentId ? { parentId } : {},
      startTime: performance.now(),
      class: "Tracing",
      method: "tracingGroup",
      apiName: name,
      title: name,
      params: {},
      ...stack.length > 0 ? { stack } : {}
    });
  }
  async groupEnd() {
    const chunk = this.chunk;
    if (!this.started || !chunk || chunk.groupStack.length === 0)
      return;
    const callId = chunk.groupStack.pop();
    chunk.traceEvents.push({
      type: "after",
      callId,
      endTime: performance.now()
    });
  }
  dispose() {
    this.chunk = null;
    this.activeCallIds.clear();
    this.started = false;
    this.unsubscribeAll();
  }
  beginChunk(options) {
    const pages = this.host.pagesForTrace();
    const viewport = pages[0]?.viewportSize() ?? { width: 1280, height: 720 };
    const wallTime = Date.now();
    const monotonicTime = performance.now();
    const headerEvent = {
      type: "context-options",
      version: 7,
      origin: "library",
      browserName: this.host.engineName,
      platform: process.platform,
      wallTime,
      monotonicTime,
      sdkLanguage: "javascript",
      ...options?.title ? { title: options.title } : {},
      options: {
        viewport
      }
    };
    this.chunk = {
      name: options?.name,
      title: options?.title,
      wallTime,
      monotonicTime,
      traceEvents: [headerEvent],
      networkEvents: [],
      resources: new Map,
      resourceBytes: 0,
      sourceFiles: new Set,
      groupStack: [],
      screenshotCount: 0,
      snapshotCount: 0,
      lastCaptureAt: 0
    };
    this.activeCallIds.clear();
  }
  subscribeAll() {
    addApiCallObserver(this.apiObserver);
    this.unsubscribeContextEvents = this.host.subscribeTraceEvents({
      onConsole: (msg) => this.recordConsole(msg),
      onPageError: (err) => this.recordPageError(err),
      onResponse: (res) => this.recordResponse(res),
      onRequestFailed: (req) => this.recordRequestFailed(req)
    });
  }
  unsubscribeAll() {
    removeApiCallObserver(this.apiObserver);
    if (this.unsubscribeContextEvents) {
      this.unsubscribeContextEvents();
      this.unsubscribeContextEvents = null;
    }
  }
  handleApiBefore(ev) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    if (ev.target !== undefined && !this.host.ownsTarget(ev.target))
      return;
    const { cls, method } = splitApiName(ev.name);
    const parentId = chunk.groupStack.length > 0 ? chunk.groupStack[chunk.groupStack.length - 1] : undefined;
    const stack = parseStackFrames(ev.stack);
    if (this.captureSources) {
      for (const f of stack)
        chunk.sourceFiles.add(f.file);
    }
    const pageId = this.host.pageIdForTarget(ev.target) ?? this.defaultPageId();
    const params = buildActionParams(ev);
    const page = this.pickPage(pageId);
    const pageUrl = page ? redactUrl2(page.url()) : "";
    const locatorDesc = ev.locator ? redactSecrets(ev.locator) : undefined;
    const selectorStr = typeof params.selector === "string" && params.selector ? redactSecrets(params.selector) : locatorDesc;
    let probe;
    const locatorTarget = CAPTURE_METHODS.has(ev.name) ? asLocatorTarget(ev.target) : null;
    if (locatorTarget && (this.captureScreenshots || this.captureSnapshots)) {
      probe = this.probeLocatorMetadata(locatorTarget);
      const trackedProbe = probe.then(() => {
        return;
      }, () => {
        return;
      });
      this.pendingCaptures.add(trackedProbe);
      trackedProbe.finally(() => {
        this.pendingCaptures.delete(trackedProbe);
      });
    }
    this.activeCallIds.set(ev.callId, { pageId, apiName: ev.name, probe });
    chunk.traceEvents.push({
      type: "before",
      callId: ev.callId,
      ...parentId ? { parentId } : {},
      startTime: ev.startTime,
      class: cls,
      method,
      apiName: ev.name,
      params,
      ...locatorDesc ? { locator: locatorDesc } : {},
      ...selectorStr ? { selector: selectorStr } : {},
      ...pageUrl ? { pageUrl } : {},
      ...pageId ? { pageId } : {},
      ...stack.length > 0 ? { stack } : {}
    });
  }
  handleApiAfter(ev, endTime, error) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    const tracked = this.activeCallIds.get(ev.callId);
    if (!tracked)
      return;
    this.activeCallIds.delete(ev.callId);
    const page = this.pickPage(tracked.pageId);
    const pageUrl = page ? redactUrl2(page.url()) : "";
    const afterEvent = {
      type: "after",
      callId: ev.callId,
      endTime,
      ...pageUrl ? { pageUrl } : {}
    };
    if (error !== undefined) {
      afterEvent.error = serializeError(error);
    }
    chunk.traceEvents.push(afterEvent);
    if (tracked.probe) {
      const attachTask = tracked.probe.then((meta) => {
        if (meta.box)
          afterEvent.box = meta.box;
        if (meta.domSnippet)
          afterEvent.domSnippet = meta.domSnippet;
        if (meta.ariaSnapshot)
          afterEvent.ariaSnapshot = meta.ariaSnapshot;
      }).catch(() => {
        return;
      });
      this.pendingCaptures.add(attachTask);
      attachTask.finally(() => {
        this.pendingCaptures.delete(attachTask);
      });
    }
    const shouldCapture = (this.captureScreenshots || this.captureSnapshots) && (CAPTURE_METHODS.has(ev.name) || error !== undefined);
    if (shouldCapture) {
      const now = performance.now();
      if (error !== undefined || now - chunk.lastCaptureAt >= CAPTURE_THROTTLE_MS) {
        chunk.lastCaptureAt = now;
        this.scheduleCapture(chunk, ev.callId, tracked.pageId, tracked.probe);
      }
    }
  }
  async probeLocatorMetadata(target) {
    const withTimeout = (p) => Promise.race([
      p.catch(() => null),
      new Promise((resolve) => {
        const t = setTimeout(() => resolve(null), LOCATOR_PROBE_TIMEOUT_MS);
        t.unref?.();
      })
    ]);
    const boxPromise = withTimeout(target.client.send(target.sessionId, "locator_query", {
      locator: target.chain,
      query: { query: "bounding_box" },
      timeout_ms: 0
    }).then((resp) => normalizeBoundingBox(resp.data?.payload)));
    const domPromise = this.captureSnapshots ? withTimeout(target.client.send(target.sessionId, "locator_query", {
      locator: target.chain,
      query: {
        query: "evaluate",
        expression: '(el) => (el && typeof el.outerHTML === "string" ? el.outerHTML.slice(0, 1024) : "")',
        arg: null
      },
      timeout_ms: 0
    }).then((resp) => {
      const payload = resp.data?.payload;
      return typeof payload?.__pr_val === "string" && payload.__pr_val ? truncateRedacted(payload.__pr_val, MAX_DOM_SNIPPET_CHARS) : undefined;
    })) : Promise.resolve(null);
    const ariaPromise = this.captureSnapshots ? withTimeout(target.client.send(target.sessionId, "locator_query", {
      locator: target.chain,
      query: { query: "aria_snapshot" },
      timeout_ms: 0
    }).then((resp) => typeof resp.data?.payload === "string" && resp.data.payload ? truncateRedacted(resp.data.payload, MAX_ARIA_SNAPSHOT_CHARS) : undefined)) : Promise.resolve(null);
    const [box, domSnippet, ariaSnapshot] = await Promise.all([
      boxPromise,
      domPromise,
      ariaPromise
    ]);
    const result = {};
    if (box)
      result.box = box;
    if (domSnippet)
      result.domSnippet = domSnippet;
    if (ariaSnapshot)
      result.ariaSnapshot = ariaSnapshot;
    return result;
  }
  defaultPageId() {
    const pages = this.host.pagesForTrace();
    return pages.length > 0 ? `page@${pages[0].sessionId}` : "page@1";
  }
  pickPage(pageId) {
    const pages = this.host.pagesForTrace().filter((p) => !p.isClosed());
    if (pages.length === 0)
      return null;
    if (pageId) {
      const matched = pages.find((p) => `page@${p.sessionId}` === pageId);
      if (matched)
        return matched;
    }
    return pages[0];
  }
  scheduleCapture(chunk, callId, pageId, probe) {
    const task = this.captureStateForChunk(chunk, callId, pageId, probe).catch(() => {
      return;
    });
    this.pendingCaptures.add(task);
    task.finally(() => {
      this.pendingCaptures.delete(task);
    });
  }
  async captureStateForChunk(chunk, callId, pageId, probe) {
    if (this.chunk !== chunk)
      return;
    const page = this.pickPage(pageId);
    if (!page || page.isClosed())
      return;
    const resolvedPageId = `page@${page.sessionId}`;
    const viewport = page.viewportSize() ?? { width: 1280, height: 720 };
    const probeMeta = probe ? await probe.catch(() => ({})) : undefined;
    if (this.captureScreenshots && chunk.screenshotCount < MAX_TRACE_SCREENSHOTS) {
      const imgBuf = await page.captureTraceScreenshot().catch(() => null);
      if (imgBuf && imgBuf.length > 0 && this.chunk === chunk) {
        const ext = detectImageExt(imgBuf);
        const sha1 = `${sha1Hex(imgBuf)}.${ext}`;
        if (addChunkResource(chunk, `resources/${sha1}`, imgBuf)) {
          chunk.screenshotCount++;
          chunk.traceEvents.push({
            type: "screencast-frame",
            pageId: resolvedPageId,
            callId,
            sha1,
            width: viewport.width,
            height: viewport.height,
            timestamp: performance.now(),
            frameSwapWallTime: Date.now(),
            ...probeMeta?.box ? { box: probeMeta.box } : {}
          });
        }
      }
    }
    if (this.captureSnapshots && chunk.snapshotCount < MAX_TRACE_SNAPSHOTS) {
      const html = await page.captureTraceHtml().catch(() => null);
      if (typeof html === "string" && this.chunk === chunk) {
        const trimmed = html.length > MAX_SNAPSHOT_HTML_BYTES ? html.slice(0, MAX_SNAPSHOT_HTML_BYTES) : html;
        const safeHtml = redactSecrets(trimmed);
        const domSnippet = safeHtml.length > MAX_SNAPSHOT_DOM_PREVIEW_CHARS ? `${safeHtml.slice(0, MAX_SNAPSHOT_DOM_PREVIEW_CHARS)}…` : safeHtml;
        chunk.snapshotCount++;
        chunk.traceEvents.push({
          type: "frame-snapshot",
          snapshot: {
            callId,
            snapshotName: `after@${callId}`,
            pageId: resolvedPageId,
            frameId: `frame@${page.sessionId}`,
            frameUrl: redactUrl2(page.url()),
            doctype: "html",
            html: htmlToSnapshotTuple(safeHtml),
            viewport,
            timestamp: performance.now(),
            resourceOverrides: [],
            ...domSnippet ? { domSnippet } : {},
            ...probeMeta?.ariaSnapshot ? { ariaSnapshot: probeMeta.ariaSnapshot } : {}
          }
        });
      }
    }
  }
  recordConsole(msg) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    const loc = msg.location();
    chunk.traceEvents.push({
      type: "console",
      time: performance.now(),
      messageType: msg.type(),
      text: redactSecrets(msg.text()),
      location: {
        url: redactUrl2(loc?.url ?? ""),
        lineNumber: loc?.lineNumber ?? 0,
        columnNumber: loc?.columnNumber ?? 0
      },
      pageId: this.defaultPageId()
    });
  }
  recordPageError(err) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    chunk.traceEvents.push({
      type: "event",
      time: performance.now(),
      class: "Page",
      method: "pageError",
      params: {
        error: {
          error: serializeError(err)
        }
      },
      pageId: this.defaultPageId()
    });
  }
  recordResponse(res) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    const req = res.request();
    const reqHeaders = headersRecordToArray(req.headers());
    const resHeaders = headersRecordToArray(res.headers());
    const mimeType = resHeaders.find((h) => h.name.toLowerCase() === "content-type")?.value?.split(";")[0]?.trim() || "application/octet-stream";
    const contentLengthHeader = resHeaders.find((h) => h.name.toLowerCase() === "content-length")?.value;
    const size = contentLengthHeader ? Number.parseInt(contentLengthHeader, 10) || 0 : 0;
    chunk.networkEvents.push({
      type: "resource-snapshot",
      snapshot: {
        pageref: this.defaultPageId(),
        startedDateTime: new Date().toISOString(),
        time: 0,
        request: {
          method: req.method(),
          url: redactUrl2(req.url()),
          httpVersion: "HTTP/1.1",
          cookies: [],
          headers: reqHeaders,
          queryString: parseQueryParams(req.url()),
          headersSize: -1,
          bodySize: req.postData() ? Buffer.byteLength(req.postData(), "utf8") : 0
        },
        response: {
          status: res.status(),
          statusText: res.statusText(),
          httpVersion: "HTTP/1.1",
          cookies: [],
          headers: resHeaders,
          content: {
            size,
            mimeType
          },
          redirectURL: redactUrl2(resHeaders.find((h) => h.name.toLowerCase() === "location")?.value ?? ""),
          headersSize: -1,
          bodySize: size
        },
        cache: {},
        timings: { send: 0, wait: 0, receive: 0 },
        _monotonicTime: performance.now()
      }
    });
  }
  recordRequestFailed(req) {
    const chunk = this.chunk;
    if (!this.started || !chunk)
      return;
    const reqHeaders = headersRecordToArray(req.headers());
    const failureText = req.failure()?.errorText ?? "net::ERR_FAILED";
    chunk.networkEvents.push({
      type: "resource-snapshot",
      snapshot: {
        pageref: this.defaultPageId(),
        startedDateTime: new Date().toISOString(),
        time: 0,
        request: {
          method: req.method(),
          url: redactUrl2(req.url()),
          httpVersion: "HTTP/1.1",
          cookies: [],
          headers: reqHeaders,
          queryString: parseQueryParams(req.url()),
          headersSize: -1,
          bodySize: req.postData() ? Buffer.byteLength(req.postData(), "utf8") : 0
        },
        response: {
          status: -1,
          statusText: "",
          httpVersion: "HTTP/1.1",
          cookies: [],
          headers: [],
          content: {
            size: -1,
            mimeType: "x-unknown"
          },
          redirectURL: "",
          headersSize: -1,
          bodySize: -1,
          _failureText: failureText
        },
        cache: {},
        timings: { send: 0, wait: 0, receive: 0 },
        _monotonicTime: performance.now()
      }
    });
  }
  async flushAndWriteChunk(chunk, targetPath) {
    for (const p of this.host.pagesForTrace()) {
      if (!p.isClosed()) {
        await p.flushTelemetryForTrace().catch(() => {
          return;
        });
      }
    }
    if (this.pendingCaptures.size > 0) {
      await Promise.race([
        Promise.allSettled([...this.pendingCaptures]),
        new Promise((r) => setTimeout(r, CAPTURE_FLUSH_TIMEOUT_MS))
      ]);
    }
    const needsFallbackScreenshot = this.captureScreenshots && chunk.screenshotCount === 0;
    const needsFallbackSnapshot = this.captureSnapshots && chunk.snapshotCount === 0;
    if (needsFallbackScreenshot || needsFallbackSnapshot) {
      await Promise.race([
        this.captureStateForChunk(chunk, "final@0", this.defaultPageId()).catch(() => {
          return;
        }),
        new Promise((r) => setTimeout(r, CAPTURE_FLUSH_TIMEOUT_MS))
      ]);
    }
    while (chunk.groupStack.length > 0) {
      const callId = chunk.groupStack.pop();
      chunk.traceEvents.push({
        type: "after",
        callId,
        endTime: performance.now()
      });
    }
    if (this.captureSources && chunk.sourceFiles.size > 0) {
      for (const filePath of chunk.sourceFiles) {
        try {
          const stat = await fs7.stat(filePath);
          if (!stat.isFile() || stat.size > MAX_SOURCE_FILE_BYTES)
            continue;
          const content = await fs7.readFile(filePath);
          const key = `resources/src@${sha1Hex(filePath)}.txt`;
          addChunkResource(chunk, key, content);
        } catch {}
      }
    }
    const traceNdjson = chunk.traceEvents.map((ev) => JSON.stringify(ev)).join(`
`) + `
`;
    const networkNdjson = chunk.networkEvents.length > 0 ? chunk.networkEvents.map((ev) => JSON.stringify(ev)).join(`
`) + `
` : "";
    const files = [
      { name: "trace.trace", data: Buffer.from(traceNdjson, "utf8") },
      { name: "trace.network", data: Buffer.from(networkNdjson, "utf8") }
    ];
    for (const [resName, data] of chunk.resources.entries()) {
      files.push({ name: resName, data });
    }
    const zipBuf = createZipArchive(files);
    await atomicWriteFile2(targetPath, zipBuf);
  }
}

// src/frame.ts
var FRAME_OWNERS = "iframe, frame";
var FRAME_CONTENT_JS = `(() => {
  const dt = document.doctype;
  const prefix = dt ? new XMLSerializer().serializeToString(dt) + '\\n' : '';
  return prefix + (document.documentElement ? document.documentElement.outerHTML : '');
})()`;
function normalizeFnSource2(src) {
  const trimmed = src.trim();
  if (trimmed.startsWith("function") || trimmed.startsWith("async function") || trimmed.startsWith("(") || trimmed.startsWith("async (") || /^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed)) {
    return trimmed;
  }
  if (trimmed.startsWith("async ")) {
    return `async function ${trimmed.slice(6)}`;
  }
  return `function ${trimmed}`;
}

class FrameImpl {
  frameId;
  snapshot;
  detached = false;
  childList = [];
  parent;
  isMain;
  tree;
  constructor(tree, frameId, parent, isMain, snapshot) {
    this.tree = tree;
    this.frameId = frameId;
    this.parent = parent;
    this.isMain = isMain;
    this.snapshot = snapshot;
  }
  update(snapshot) {
    if (snapshot.url !== undefined && (snapshot.url !== "" || this.snapshot.url === "")) {
      this.snapshot.url = snapshot.url;
    }
    if (snapshot.name !== undefined && (snapshot.name !== "" || this.snapshot.name === "")) {
      this.snapshot.name = snapshot.name;
    }
  }
  page() {
    return this.tree.host.page();
  }
  url() {
    return this.snapshot.url;
  }
  name() {
    return this.snapshot.name;
  }
  parentFrame() {
    return this.parent;
  }
  childFrames() {
    return [...this.childList];
  }
  isDetached() {
    return this.detached;
  }
  assertAttached(action) {
    if (this.detached) {
      throw new Error(`frame.${action}: Frame was detached`);
    }
  }
  async title() {
    this.assertAttached("title");
    if (this.isMain)
      return this.page().title();
    const res = await this.evaluate("document.title");
    return typeof res === "string" ? res : "";
  }
  async content() {
    this.assertAttached("content");
    if (this.isMain && !this.frameId)
      return this.page().content();
    const res = await this.evaluate(FRAME_CONTENT_JS);
    return typeof res === "string" ? res : "";
  }
  async evaluate(pageFunction, arg) {
    this.assertAttached("evaluate");
    if (arg !== undefined && containsJSHandle(arg)) {
      return await evalWithHandlesOnHost(this.tree.host.handleHost(), pageFunction, arg, this.isMain ? undefined : this.frameId);
    }
    if (this.isMain && !this.frameId) {
      return await this.page().evaluate(pageFunction, arg);
    }
    const rawExpr = typeof pageFunction === "function" ? `(${normalizeFnSource2(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ""})` : arg !== undefined ? `(${pageFunction})(${serializeEvaluateArg(arg)})` : pageFunction;
    const wrapBox = typeof pageFunction === "function" || arg !== undefined || !/[;{}]/.test(rawExpr);
    const expression = wrapBox ? `(async () => { const __v = await (${rawExpr}); return __v === undefined ? { __pr_undef: true } : { __pr_val: __v }; })()` : rawExpr;
    const rawPayload = await this.tree.host.evalInFrame(this.frameId, expression, true, this.tree.host.defaultTimeout());
    if (wrapBox && rawPayload && typeof rawPayload === "object") {
      if ("__pr_undef" in rawPayload) {
        return;
      }
      if ("__pr_val" in rawPayload) {
        return rawPayload.__pr_val;
      }
    }
    return rawPayload;
  }
  async evaluateHandle(pageFunction, arg) {
    this.assertAttached("evaluateHandle");
    return evalHandleOnHost(this.tree.host.handleHost(), pageFunction, arg, this.isMain ? undefined : this.frameId);
  }
  async $(selector) {
    this.assertAttached("$");
    return queryHandleOnHost(this.tree.host.handleHost(), selector, {
      frameId: this.isMain ? undefined : this.frameId
    });
  }
  async $$(selector) {
    this.assertAttached("$$");
    return queryHandlesOnHost(this.tree.host.handleHost(), selector, {
      frameId: this.isMain ? undefined : this.frameId
    });
  }
  async $eval(selector, pageFunction, arg) {
    this.assertAttached("$eval");
    return dollarEvalOnHost(this.tree.host.handleHost(), selector, pageFunction, arg, {
      frameId: this.isMain ? undefined : this.frameId
    });
  }
  async $$eval(selector, pageFunction, arg) {
    this.assertAttached("$$eval");
    return doubleDollarEvalOnHost(this.tree.host.handleHost(), selector, pageFunction, arg, {
      frameId: this.isMain ? undefined : this.frameId
    });
  }
  async waitForSelector(selector, options) {
    this.assertAttached("waitForSelector");
    return waitForSelectorOnHost(this.tree.host.handleHost(), selector, options, {
      frameId: this.isMain ? undefined : this.frameId
    });
  }
  async goto(url, options) {
    this.assertAttached("goto");
    if (this.isMain) {
      return await this.page().goto(url, options);
    }
    const timeout = options?.timeout ?? this.tree.host.defaultTimeout();
    const res = await this.tree.host.navigateFrame(this.frameId, url, options?.waitUntil, timeout);
    if (res && typeof res.url === "string" && res.url) {
      this.snapshot.url = res.url;
    } else {
      this.snapshot.url = url;
    }
    this.tree.refresh().catch(() => {});
    return null;
  }
  async waitForLoadState(state = "load", options) {
    this.assertAttached("waitForLoadState");
    if (this.isMain && !this.frameId) {
      await this.page().waitForLoadState(state, options);
      return;
    }
    const timeout = options?.timeout ?? this.tree.host.defaultTimeout();
    await this.tree.host.waitForFrameLoadState(this.frameId, state, timeout);
  }
  scope() {
    if (this.isMain || !this.parent) {
      return this.page();
    }
    const parentScope = this.parent.scope();
    if (this.snapshot.name) {
      const escaped = this.snapshot.name.replace(/\\/g, "\\\\").replace(/"/g, "\\\"");
      return parentScope.frameLocator(`iframe[name="${escaped}"], frame[name="${escaped}"], iframe[id="${escaped}"], frame[id="${escaped}"]`).first();
    }
    const idx = Math.max(0, this.parent.childList.indexOf(this));
    return parentScope.frameLocator(FRAME_OWNERS).nth(idx);
  }
  locator(selector, options) {
    return this.scope().locator(selector, options);
  }
  frameLocator(selector) {
    return this.scope().frameLocator(selector);
  }
  getByRole(role, options) {
    return this.scope().getByRole(role, options);
  }
  getByText(text, options) {
    return this.scope().getByText(text, options);
  }
  getByLabel(text, options) {
    return this.scope().getByLabel(text, options);
  }
  getByPlaceholder(text, options) {
    return this.scope().getByPlaceholder(text, options);
  }
  getByAltText(text, options) {
    return this.scope().getByAltText(text, options);
  }
  getByTitle(text, options) {
    return this.scope().getByTitle(text, options);
  }
  getByTestId(testId) {
    return this.scope().getByTestId(testId);
  }
  targetLocator(selector, options) {
    const loc = this.locator(selector);
    return options?.strict ? loc : loc.first();
  }
  async click(selector, options) {
    await this.targetLocator(selector, options).click(options);
  }
  async dblclick(selector, options) {
    await this.targetLocator(selector, options).dblclick(options);
  }
  async fill(selector, value, options) {
    await this.targetLocator(selector, options).fill(value, options);
  }
  async focus(selector, options) {
    await this.targetLocator(selector, options).focus(options);
  }
  async hover(selector, options) {
    await this.targetLocator(selector, options).hover(options);
  }
  async press(selector, key, options) {
    await this.targetLocator(selector, options).press(key, options);
  }
  async check(selector, options) {
    await this.targetLocator(selector, options).check(options);
  }
  async uncheck(selector, options) {
    await this.targetLocator(selector, options).uncheck(options);
  }
  async selectOption(selector, values, options) {
    return this.targetLocator(selector, options).selectOption(values === null ? [] : values, options);
  }
  async setInputFiles(selector, files, options) {
    await this.targetLocator(selector, options).setInputFiles(files, options);
  }
  async textContent(selector, options) {
    return this.targetLocator(selector, options).textContent(options);
  }
  async innerText(selector, options) {
    return this.targetLocator(selector, options).innerText(options);
  }
  async innerHTML(selector, options) {
    return this.targetLocator(selector, options).innerHTML(options);
  }
  async getAttribute(selector, name, options) {
    return this.targetLocator(selector, options).getAttribute(name, options);
  }
  async inputValue(selector, options) {
    return this.targetLocator(selector, options).inputValue(options);
  }
  async isVisible(selector, options) {
    return this.targetLocator(selector, options).isVisible(options);
  }
  async isHidden(selector, options) {
    return this.targetLocator(selector, options).isHidden(options);
  }
  async isEnabled(selector, options) {
    return this.targetLocator(selector, options).isEnabled(options);
  }
  async isDisabled(selector, options) {
    return this.targetLocator(selector, options).isDisabled(options);
  }
  async isChecked(selector, options) {
    return this.targetLocator(selector, options).isChecked(options);
  }
  async isEditable(selector, options) {
    return this.targetLocator(selector, options).isEditable(options);
  }
}

class FrameTree {
  main;
  byId = new Map;
  pending = null;
  host;
  constructor(host) {
    this.host = host;
    this.main = new FrameImpl(this, "", null, true, { url: "", name: "" });
  }
  frames() {
    this.refresh().catch(() => {});
    const all = [];
    const seen = new Set;
    const visit = (f) => {
      if (seen.has(f))
        return;
      seen.add(f);
      all.push(f);
      f.childList.forEach(visit);
    };
    visit(this.main);
    return all;
  }
  frame(selector) {
    const wanted = typeof selector === "string" ? { name: selector } : selector;
    for (const f of this.frames()) {
      if (wanted.name !== undefined && f.name() !== wanted.name)
        continue;
      if (wanted.url !== undefined && !this.host.matchesUrl(f.url(), wanted.url))
        continue;
      return f;
    }
    return null;
  }
  refresh() {
    this.pending ??= (async () => {
      try {
        const snap = await this.host.listFrames();
        if (Array.isArray(snap) && snap.length > 0) {
          this.applySnapshot(snap);
        }
      } finally {
        this.pending = null;
      }
    })();
    return this.pending;
  }
  applyEvent(ev) {
    const id = ev.frame_id;
    if (!id)
      return null;
    if (ev.type === "frame_attached") {
      const existing = this.byId.get(id);
      if (existing) {
        existing.update({ name: ev.name, url: ev.url });
        return null;
      }
      const parent = ev.parent_frame_id && this.byId.has(ev.parent_frame_id) ? this.byId.get(ev.parent_frame_id) : this.main;
      const frame = new FrameImpl(this, id, parent, false, {
        url: ev.url ?? "",
        name: ev.name ?? ""
      });
      this.byId.set(id, frame);
      if (!parent.childList.includes(frame)) {
        parent.childList.push(frame);
      }
      return { event: "frameattached", frame };
    }
    if (ev.type === "frame_navigated") {
      const isMain = !ev.parent_frame_id && (this.main.frameId === "" || this.main.frameId === id);
      if (isMain) {
        this.main.frameId = id;
        this.byId.set(id, this.main);
        this.main.update({ url: ev.url ?? "", name: ev.name ?? "" });
        return { event: "framenavigated", frame: this.main };
      }
      let frame = this.byId.get(id);
      if (!frame) {
        const parent = ev.parent_frame_id && this.byId.has(ev.parent_frame_id) ? this.byId.get(ev.parent_frame_id) : this.main;
        frame = new FrameImpl(this, id, parent, false, {
          url: ev.url ?? "",
          name: ev.name ?? ""
        });
        this.byId.set(id, frame);
        if (!parent.childList.includes(frame)) {
          parent.childList.push(frame);
        }
      } else {
        frame.update({ url: ev.url, name: ev.name });
      }
      return { event: "framenavigated", frame };
    }
    if (ev.type === "frame_detached") {
      const frame = this.byId.get(id);
      if (!frame || frame === this.main)
        return null;
      const detachSubtree = (node) => {
        node.detached = true;
        this.byId.delete(node.frameId);
        const kids = node.childList;
        node.childList = [];
        for (const child of kids) {
          detachSubtree(child);
        }
      };
      detachSubtree(frame);
      if (frame.parent) {
        frame.parent.childList = frame.parent.childList.filter((c) => c !== frame);
      }
      return { event: "framedetached", frame };
    }
    return null;
  }
  applySnapshot(snap) {
    const seen = new Set;
    const mainSnap = snap.find((f) => f.is_main) ?? snap[0];
    if (mainSnap) {
      if (this.main.frameId && this.main.frameId !== mainSnap.frame_id) {
        this.byId.delete(this.main.frameId);
      }
      this.main.frameId = mainSnap.frame_id;
      this.main.update({ url: mainSnap.url, name: mainSnap.name });
      this.byId.set(mainSnap.frame_id, this.main);
      seen.add(mainSnap.frame_id);
    }
    for (const item of snap) {
      if (item.frame_id === this.main.frameId)
        continue;
      seen.add(item.frame_id);
      let frame = this.byId.get(item.frame_id);
      if (!frame) {
        frame = new FrameImpl(this, item.frame_id, this.main, false, {
          url: item.url,
          name: item.name
        });
        this.byId.set(item.frame_id, frame);
      } else {
        frame.detached = false;
        frame.update({ url: item.url, name: item.name });
      }
    }
    for (const [id, frame] of [...this.byId.entries()]) {
      if (frame === this.main)
        continue;
      if (!seen.has(id)) {
        frame.detached = true;
        this.byId.delete(id);
      }
    }
    for (const frame of this.byId.values()) {
      frame.childList = [];
    }
    for (const item of snap) {
      if (item.frame_id === this.main.frameId)
        continue;
      const frame = this.byId.get(item.frame_id);
      if (!frame)
        continue;
      const parent = item.parent_frame_id && this.byId.has(item.parent_frame_id) ? this.byId.get(item.parent_frame_id) : this.main;
      frame.parent = parent;
      parent.childList.push(frame);
    }
  }
}
instrumentApi(FrameImpl.prototype, "frame");

// src/ws_route.ts
import crypto from "node:crypto";
import net2 from "node:net";
import tls from "node:tls";
var WS_ROUTE_BINDING_NAME = "__pr_ws_route_bridge";
var WS_PROTOCOL_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
var MAX_HANDSHAKE_BYTES = 64 * 1024;
var MAX_MESSAGE_BYTES = 64 * 1024 * 1024;
var MAX_CLOSE_REASON_BYTES = 123;
var MAX_PAGE_QUEUE_EVENTS = 4096;
function isValidSendableCloseCode(code) {
  return typeof code === "number" && (code === 1000 || code >= 3000 && code <= 4999);
}
function truncateUtf8(str, maxBytes) {
  const buf = Buffer.from(str, "utf8");
  if (buf.length <= maxBytes)
    return buf;
  let end = maxBytes;
  while (end > 0 && (buf[end] & 192) === 128) {
    end--;
  }
  return buf.subarray(0, end);
}
function createNativeGlobalUpstream(url, protocols, cb) {
  const GlobalWS = globalThis.WebSocket;
  const ws = protocols.length > 0 ? new GlobalWS(url, protocols) : new GlobalWS(url);
  ws.binaryType = "arraybuffer";
  let opened = false;
  let closed = false;
  let pendingClose = null;
  const pendingSends = [];
  const doClose = (code, reason) => {
    if (closed)
      return;
    try {
      if (isValidSendableCloseCode(code)) {
        const safeReason = truncateUtf8(reason ?? "", MAX_CLOSE_REASON_BYTES).toString("utf8");
        ws.close(code, safeReason);
      } else {
        ws.close();
      }
    } catch {
      try {
        ws.close();
      } catch {}
    }
  };
  ws.addEventListener("open", () => {
    opened = true;
    cb.onOpen(ws.protocol || "", ws.extensions || "");
    while (pendingSends.length > 0 && ws.readyState === GlobalWS.OPEN) {
      const next = pendingSends.shift();
      try {
        ws.send(next);
      } catch {
        break;
      }
    }
    if (pendingClose) {
      const pc = pendingClose;
      pendingClose = null;
      doClose(pc.code, pc.reason);
    }
  });
  ws.addEventListener("message", (ev) => {
    const data = ev.data;
    if (typeof data === "string") {
      cb.onMessage(data);
    } else if (data instanceof ArrayBuffer) {
      cb.onMessage(Buffer.from(data));
    } else if (ArrayBuffer.isView(data)) {
      cb.onMessage(Buffer.from(data.buffer, data.byteOffset, data.byteLength));
    } else if (typeof Blob !== "undefined" && data instanceof Blob) {
      data.arrayBuffer().then((buf) => cb.onMessage(Buffer.from(buf))).catch(() => {});
    } else {
      cb.onMessage(String(data));
    }
  });
  ws.addEventListener("error", () => {
    if (!closed)
      cb.onError();
  });
  ws.addEventListener("close", (ev) => {
    if (closed)
      return;
    closed = true;
    cb.onClose(ev.code ?? 1005, ev.reason ?? "", !!ev.wasClean);
  });
  return {
    send(message) {
      if (closed)
        return;
      if (!opened) {
        pendingSends.push(message);
        return;
      }
      if (ws.readyState === GlobalWS.OPEN) {
        try {
          ws.send(message);
        } catch {}
      }
    },
    close(code, reason) {
      if (closed)
        return;
      if (!opened) {
        pendingClose = { code, reason };
        doClose(code, reason);
        return;
      }
      doClose(code, reason);
    },
    terminate() {
      if (closed)
        return;
      closed = true;
      try {
        ws.close();
      } catch {}
    }
  };
}
function createFallbackRfc6455Upstream(rawUrl, protocols, cb, ignoreHTTPSErrors = false) {
  const safeProtocols = protocols.filter((p) => WS_PROTOCOL_TOKEN_RE.test(p));
  const parsed = new URL(rawUrl);
  const isSecure = parsed.protocol === "wss:";
  const port = parsed.port ? Number(parsed.port) : isSecure ? 443 : 80;
  const host = parsed.hostname;
  const pathWithQuery = `${parsed.pathname || "/"}${parsed.search || ""}`;
  const wsKey = crypto.randomBytes(16).toString("base64");
  const expectedAccept = crypto.createHash("sha1").update(wsKey + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64");
  const socket = isSecure ? tls.connect({
    host,
    port,
    rejectUnauthorized: !ignoreHTTPSErrors,
    ...net2.isIP(host) === 0 ? { servername: host } : {}
  }) : net2.connect({ host, port });
  let handshakeDone = false;
  let closed = false;
  let rxBuf = Buffer.alloc(0);
  let fragOpcode = null;
  let fragChunks = [];
  let fragTotalBytes = 0;
  const pendingSends = [];
  let pendingClose = null;
  const finishClose = (code, reason, wasClean) => {
    if (closed)
      return;
    closed = true;
    try {
      socket.destroy();
    } catch {}
    cb.onClose(code, reason, wasClean);
  };
  const writeFrame = (opcode, payload) => {
    if (closed || socket.destroyed)
      return;
    const len = payload.length;
    const maskKey = crypto.randomBytes(4);
    let headerLen = 2 + 4;
    if (len >= 126 && len < 65536)
      headerLen += 2;
    else if (len >= 65536)
      headerLen += 8;
    const frame = Buffer.allocUnsafe(headerLen + len);
    frame[0] = 128 | opcode & 15;
    let offset = 2;
    if (len < 126) {
      frame[1] = 128 | len;
    } else if (len < 65536) {
      frame[1] = 128 | 126;
      frame.writeUInt16BE(len, 2);
      offset = 4;
    } else {
      frame[1] = 128 | 127;
      frame.writeBigUInt64BE(BigInt(len), 2);
      offset = 10;
    }
    maskKey.copy(frame, offset);
    offset += 4;
    for (let i = 0;i < len; i++) {
      frame[offset + i] = payload[i] ^ maskKey[i & 3];
    }
    try {
      socket.write(frame);
    } catch {}
  };
  const sendMessage = (message) => {
    if (typeof message === "string") {
      writeFrame(1, Buffer.from(message, "utf8"));
    } else {
      writeFrame(2, Buffer.from(message));
    }
  };
  const sendCloseFrame = (code, reason) => {
    if (isValidSendableCloseCode(code)) {
      const reasonBuf = truncateUtf8(reason ?? "", MAX_CLOSE_REASON_BYTES);
      const payload = Buffer.allocUnsafe(2 + reasonBuf.length);
      payload.writeUInt16BE(code, 0);
      reasonBuf.copy(payload, 2);
      writeFrame(8, payload);
    } else {
      writeFrame(8, Buffer.alloc(0));
    }
  };
  const processFrames = () => {
    while (!closed) {
      if (rxBuf.length < 2)
        return;
      const b0 = rxBuf[0];
      const b1 = rxBuf[1];
      const fin = (b0 & 128) !== 0;
      const opcode = b0 & 15;
      const masked = (b1 & 128) !== 0;
      let payloadLen = b1 & 127;
      let offset = 2;
      if (payloadLen === 126) {
        if (rxBuf.length < 4)
          return;
        payloadLen = rxBuf.readUInt16BE(2);
        offset = 4;
      } else if (payloadLen === 127) {
        if (rxBuf.length < 10)
          return;
        const bigLen = rxBuf.readBigUInt64BE(2);
        if (bigLen > BigInt(MAX_MESSAGE_BYTES)) {
          cb.onError();
          finishClose(1009, "Message too big", false);
          return;
        }
        payloadLen = Number(bigLen);
        offset = 10;
      }
      if (payloadLen > MAX_MESSAGE_BYTES) {
        cb.onError();
        finishClose(1009, "Message too big", false);
        return;
      }
      const maskLen = masked ? 4 : 0;
      if (rxBuf.length < offset + maskLen + payloadLen)
        return;
      const payload = Buffer.from(rxBuf.subarray(offset + maskLen, offset + maskLen + payloadLen));
      if (masked) {
        const mask = rxBuf.subarray(offset, offset + 4);
        for (let i = 0;i < payload.length; i++) {
          payload[i] ^= mask[i & 3];
        }
      }
      rxBuf = rxBuf.subarray(offset + maskLen + payloadLen);
      if (opcode === 8) {
        let code = 1005;
        let reason = "";
        if (payload.length >= 2) {
          code = payload.readUInt16BE(0);
          reason = payload.subarray(2).toString("utf8");
        }
        sendCloseFrame(code, reason);
        finishClose(code, reason, true);
        return;
      }
      if (opcode === 9) {
        writeFrame(10, payload);
        continue;
      }
      if (opcode === 10) {
        continue;
      }
      if (opcode === 0) {
        if (fragOpcode === null)
          continue;
        fragTotalBytes += payload.length;
        if (fragTotalBytes > MAX_MESSAGE_BYTES) {
          fragOpcode = null;
          fragChunks = [];
          fragTotalBytes = 0;
          cb.onError();
          finishClose(1009, "Message too big", false);
          return;
        }
        fragChunks.push(payload);
        if (fin) {
          const full = Buffer.concat(fragChunks);
          const op = fragOpcode;
          fragOpcode = null;
          fragChunks = [];
          fragTotalBytes = 0;
          cb.onMessage(op === 1 ? full.toString("utf8") : full);
        }
        continue;
      }
      if (opcode === 1 || opcode === 2) {
        if (fin) {
          cb.onMessage(opcode === 1 ? payload.toString("utf8") : payload);
        } else {
          fragOpcode = opcode;
          fragChunks = [payload];
          fragTotalBytes = payload.length;
        }
      }
    }
  };
  socket.on("connect", () => {
    const lines = [
      `GET ${pathWithQuery} HTTP/1.1`,
      `Host: ${parsed.host}`,
      "Upgrade: websocket",
      "Connection: Upgrade",
      `Sec-WebSocket-Key: ${wsKey}`,
      "Sec-WebSocket-Version: 13"
    ];
    if (safeProtocols.length > 0) {
      lines.push(`Sec-WebSocket-Protocol: ${safeProtocols.join(", ")}`);
    }
    lines.push("", "");
    socket.write(lines.join(`\r
`));
  });
  socket.on("data", (chunk) => {
    rxBuf = rxBuf.length === 0 ? chunk : Buffer.concat([rxBuf, chunk]);
    if (!handshakeDone) {
      const idx = rxBuf.indexOf(`\r
\r
`);
      if (idx === -1) {
        if (rxBuf.length > MAX_HANDSHAKE_BYTES) {
          cb.onError();
          finishClose(1006, "WebSocket handshake too large", false);
        }
        return;
      }
      if (idx > MAX_HANDSHAKE_BYTES) {
        cb.onError();
        finishClose(1006, "WebSocket handshake too large", false);
        return;
      }
      const head = rxBuf.subarray(0, idx).toString("utf8");
      rxBuf = rxBuf.subarray(idx + 4);
      const headerLines = head.split(`\r
`);
      const statusLine = headerLines[0] ?? "";
      if (!statusLine.includes(" 101 ")) {
        cb.onError();
        finishClose(1006, "WebSocket handshake failed", false);
        return;
      }
      const headers = new Map;
      for (let i = 1;i < headerLines.length; i++) {
        const sep = headerLines[i].indexOf(":");
        if (sep > 0) {
          headers.set(headerLines[i].slice(0, sep).trim().toLowerCase(), headerLines[i].slice(sep + 1).trim());
        }
      }
      const upgradeHdr = (headers.get("upgrade") ?? "").toLowerCase();
      const connTokens = (headers.get("connection") ?? "").toLowerCase().split(",").map((t) => t.trim());
      if (upgradeHdr !== "websocket" || !connTokens.includes("upgrade")) {
        cb.onError();
        finishClose(1006, "Invalid WebSocket upgrade headers", false);
        return;
      }
      if (headers.get("sec-websocket-accept") !== expectedAccept) {
        cb.onError();
        finishClose(1006, "Invalid Sec-WebSocket-Accept", false);
        return;
      }
      const returnedProto = headers.get("sec-websocket-protocol");
      if (returnedProto !== undefined && !safeProtocols.includes(returnedProto)) {
        cb.onError();
        finishClose(1006, "Unexpected Sec-WebSocket-Protocol", false);
        return;
      }
      handshakeDone = true;
      cb.onOpen(returnedProto ?? "", headers.get("sec-websocket-extensions") ?? "");
      while (pendingSends.length > 0 && !closed) {
        sendMessage(pendingSends.shift());
      }
      if (pendingClose) {
        const pc = pendingClose;
        pendingClose = null;
        sendCloseFrame(pc.code, pc.reason);
        socket.end();
      }
    }
    processFrames();
  });
  socket.on("error", () => {
    if (!closed)
      cb.onError();
  });
  socket.on("close", () => {
    finishClose(1006, "", false);
  });
  return {
    send(message) {
      if (closed)
        return;
      if (!handshakeDone) {
        pendingSends.push(message);
        return;
      }
      sendMessage(message);
    },
    close(code, reason) {
      if (closed)
        return;
      if (!handshakeDone) {
        pendingClose = { code, reason };
        return;
      }
      sendCloseFrame(code, reason);
      socket.end();
    },
    terminate() {
      if (closed)
        return;
      closed = true;
      try {
        socket.destroy();
      } catch {}
    }
  };
}
function createUpstreamWebSocket(url, protocols, cb, ignoreHTTPSErrors = false) {
  const isBun = typeof globalThis.Bun !== "undefined";
  const needsTlsBypass = ignoreHTTPSErrors && url.toLowerCase().startsWith("wss:");
  if (!isBun && !needsTlsBypass && typeof globalThis.WebSocket === "function") {
    return createNativeGlobalUpstream(url, protocols, cb);
  }
  return createFallbackRfc6455Upstream(url, protocols, cb, ignoreHTTPSErrors);
}

class WsConnection {
  id;
  url;
  protocols;
  pageRoute;
  ignoreHTTPSErrors;
  pageQueue = [];
  preOpenPageQueue = [];
  pullWaiter = null;
  pageOpened = false;
  pageClosed = false;
  pageSentClose = false;
  pageMessageHandler = null;
  pageCloseHandler = null;
  serverConnected = false;
  serverClosed = false;
  upstream = null;
  serverMessageHandler = null;
  serverCloseHandler = null;
  disposed = false;
  constructor(id, url, protocols, ignoreHTTPSErrors = false) {
    this.id = id;
    this.url = url;
    this.protocols = protocols;
    this.ignoreHTTPSErrors = ignoreHTTPSErrors;
    this.pageRoute = {
      url: () => this.url,
      send: (message) => {
        this.sendToPage(message);
      },
      close: async (options) => {
        this.closePage(options);
      },
      onMessage: (handler) => {
        this.pageMessageHandler = handler;
      },
      onClose: (handler) => {
        this.pageCloseHandler = handler;
      },
      connectToServer: () => this.connectToServer()
    };
  }
  onHandlerSettled() {
    if (this.disposed || this.serverConnected || this.pageOpened || this.pageClosed)
      return;
    this.emitPageOpen("", "");
  }
  pullEvents() {
    if (this.pageQueue.length > 0) {
      const batch = this.pageQueue;
      this.pageQueue = [];
      return Promise.resolve(batch);
    }
    if (this.disposed || this.pageClosed) {
      return Promise.resolve([]);
    }
    if (this.pullWaiter) {
      clearTimeout(this.pullWaiter.timer);
      this.pullWaiter.resolve([]);
      this.pullWaiter = null;
    }
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        if (this.pullWaiter?.resolve === resolve) {
          this.pullWaiter = null;
          resolve([]);
        }
      }, 15000);
      timer.unref?.();
      this.pullWaiter = { resolve, timer };
    });
  }
  handlePageMessage(kind, data) {
    if (this.disposed)
      return;
    const msg = kind === "binary" ? Buffer.from(data, "base64") : data;
    if (this.pageMessageHandler) {
      Promise.resolve(this.pageMessageHandler(msg)).catch(() => {});
    } else if (this.upstream && !this.serverClosed) {
      this.upstream.send(msg);
    }
  }
  handlePageClose(code, reason) {
    if (this.disposed || this.pageSentClose)
      return;
    this.pageSentClose = true;
    if (this.pageCloseHandler) {
      Promise.resolve(this.pageCloseHandler(code, reason)).catch(() => {}).finally(() => {
        if (!this.pageClosed) {
          this.closePage({ code: code ?? 1000, reason: reason ?? "" });
        }
      });
      return;
    }
    if (this.upstream && !this.serverClosed) {
      this.closeServer({ code, reason });
    } else if (!this.pageClosed) {
      this.closePage({ code: code ?? 1000, reason: reason ?? "" });
    }
  }
  dispose() {
    if (this.disposed)
      return;
    this.disposed = true;
    if (this.upstream) {
      this.upstream.terminate();
      this.upstream = null;
    }
    this.serverClosed = true;
    if (this.pullWaiter) {
      clearTimeout(this.pullWaiter.timer);
      this.pullWaiter.resolve([]);
      this.pullWaiter = null;
    }
    this.pageQueue = [];
    this.preOpenPageQueue = [];
  }
  pushToPage(event) {
    if (this.disposed)
      return;
    if (this.pullWaiter) {
      const { resolve, timer } = this.pullWaiter;
      clearTimeout(timer);
      this.pullWaiter = null;
      if (this.pageQueue.length > 0) {
        const batch = [...this.pageQueue, event];
        this.pageQueue = [];
        resolve(batch);
      } else {
        resolve([event]);
      }
      return;
    }
    if (this.pageQueue.length >= MAX_PAGE_QUEUE_EVENTS) {
      if (event.type === "close") {
        const openEv = this.pageQueue[0]?.type === "open" ? this.pageQueue[0] : null;
        this.pageQueue = openEv ? [openEv, event] : [event];
      } else if (event.type === "message") {
        const dropIdx = this.pageQueue[0]?.type === "open" ? 1 : 0;
        if (dropIdx < this.pageQueue.length) {
          this.pageQueue.splice(dropIdx, 1);
        }
        this.pageQueue.push(event);
      }
      return;
    }
    this.pageQueue.push(event);
  }
  emitPageOpen(protocol, extensions) {
    if (this.pageOpened || this.pageClosed || this.disposed)
      return;
    this.pageOpened = true;
    this.pushToPage({ type: "open", protocol, extensions });
    if (this.preOpenPageQueue.length > 0) {
      const queued = this.preOpenPageQueue;
      this.preOpenPageQueue = [];
      for (const ev of queued) {
        this.pushToPage(ev);
      }
    }
  }
  sendToPage(message) {
    if (this.pageClosed || this.disposed)
      return;
    const ev = typeof message === "string" ? { type: "message", kind: "text", data: message } : { type: "message", kind: "binary", data: Buffer.from(message).toString("base64") };
    if (!this.pageOpened) {
      if (this.serverConnected) {
        if (this.preOpenPageQueue.length >= MAX_PAGE_QUEUE_EVENTS) {
          this.preOpenPageQueue.shift();
        }
        this.preOpenPageQueue.push(ev);
        return;
      }
      this.emitPageOpen("", "");
    }
    this.pushToPage(ev);
  }
  closePage(options) {
    if (this.pageClosed || this.disposed)
      return;
    this.pageClosed = true;
    const code = options?.code ?? 1000;
    const reason = options?.reason ?? "";
    const wasClean = code === 1000 || code >= 3000 && code <= 4999;
    this.pushToPage({ type: "close", code, reason, wasClean });
  }
  closeServer(options) {
    if (this.serverClosed || !this.upstream)
      return;
    this.serverClosed = true;
    this.upstream.close(options?.code, options?.reason);
  }
  connectToServer() {
    if (this.serverConnected) {
      throw new Error("WebSocketRoute.connectToServer: already connected to server");
    }
    this.serverConnected = true;
    this.upstream = createUpstreamWebSocket(this.url, this.protocols, {
      onOpen: (protocol, extensions) => {
        if (this.disposed)
          return;
        this.emitPageOpen(protocol, extensions);
      },
      onMessage: (message) => {
        if (this.disposed)
          return;
        if (this.serverMessageHandler) {
          Promise.resolve(this.serverMessageHandler(message)).catch(() => {});
        } else {
          this.sendToPage(message);
        }
      },
      onError: () => {
        if (this.disposed || this.pageClosed)
          return;
        this.pushToPage({ type: "error" });
      },
      onClose: (code, reason, wasClean) => {
        this.serverClosed = true;
        if (this.disposed)
          return;
        if (this.serverCloseHandler) {
          Promise.resolve(this.serverCloseHandler(code, reason)).catch(() => {});
        } else if (!this.pageClosed) {
          this.pageClosed = true;
          this.pushToPage({ type: "close", code, reason, wasClean });
        }
      }
    }, this.ignoreHTTPSErrors);
    const serverRoute = {
      url: () => this.url,
      send: (message) => {
        if (this.disposed || this.serverClosed || !this.upstream)
          return;
        this.upstream.send(typeof message === "string" ? message : Buffer.from(message));
      },
      close: async (options) => {
        this.closeServer(options);
      },
      onMessage: (handler) => {
        this.serverMessageHandler = handler;
      },
      onClose: (handler) => {
        this.serverCloseHandler = handler;
      },
      connectToServer: () => {
        throw new Error("WebSocketRoute.connectToServer: cannot be called on a server-side WebSocketRoute");
      }
    };
    return serverRoute;
  }
}

class WsRouteManager {
  pageRoutes = [];
  getContextRoutes;
  matchesUrl;
  ignoreHTTPSErrors;
  connections = new Map;
  disposed = false;
  constructor(getContextRoutes, matchesUrl, ignoreHTTPSErrors = false) {
    this.getContextRoutes = getContextRoutes;
    this.matchesUrl = matchesUrl;
    this.ignoreHTTPSErrors = ignoreHTTPSErrors;
  }
  addPageRoute(entry) {
    this.pageRoutes.push(entry);
  }
  findMatch(url) {
    for (let i = this.pageRoutes.length - 1;i >= 0; i--) {
      if (this.matchesUrl(url, this.pageRoutes[i].matcher)) {
        return this.pageRoutes[i];
      }
    }
    const ctxRoutes = this.getContextRoutes();
    for (let i = ctxRoutes.length - 1;i >= 0; i--) {
      if (this.matchesUrl(url, ctxRoutes[i].matcher)) {
        return ctxRoutes[i];
      }
    }
    return null;
  }
  async handleBridgeCall(action, payload) {
    if (this.disposed) {
      if (action === "open")
        return { matched: false };
      if (action === "pull")
        return [];
      return null;
    }
    const id = typeof payload?.id === "string" ? payload.id : "";
    if (action === "open") {
      if (!id) {
        return { matched: false };
      }
      const url = typeof payload?.url === "string" ? payload.url : "";
      const rawProtocols = Array.isArray(payload?.protocols) ? payload.protocols.map((p) => String(p)) : [];
      for (const p of rawProtocols) {
        if (!WS_PROTOCOL_TOKEN_RE.test(p)) {
          return { matched: false };
        }
      }
      const matched = this.findMatch(url);
      if (!matched) {
        return { matched: false };
      }
      const existing = this.connections.get(id);
      if (existing) {
        existing.dispose();
        this.connections.delete(id);
      }
      const conn = new WsConnection(id, url, rawProtocols, this.ignoreHTTPSErrors);
      this.connections.set(id, conn);
      let handlerPromise;
      try {
        handlerPromise = Promise.resolve(matched.handler(conn.pageRoute));
      } catch (err) {
        handlerPromise = Promise.reject(err);
      }
      handlerPromise.then(() => {
        conn.onHandlerSettled();
      }).catch(() => {
        conn.onHandlerSettled();
      });
      return { matched: true };
    }
    const conn = this.connections.get(id);
    if (!conn) {
      return action === "pull" ? [] : null;
    }
    if (action === "pull") {
      const events = await conn.pullEvents();
      if (events.some((e) => e.type === "close")) {
        this.connections.delete(id);
      }
      return events;
    }
    if (action === "send") {
      const kind = payload?.kind === "binary" ? "binary" : "text";
      const data = typeof payload?.data === "string" ? payload.data : "";
      conn.handlePageMessage(kind, data);
      return null;
    }
    if (action === "close") {
      const code = typeof payload?.code === "number" ? payload.code : undefined;
      const reason = typeof payload?.reason === "string" ? payload.reason : undefined;
      conn.handlePageClose(code, reason);
      if (payload?.unload === true) {
        conn.dispose();
        this.connections.delete(id);
      }
      return null;
    }
    return null;
  }
  dispose() {
    if (this.disposed)
      return;
    this.disposed = true;
    for (const conn of this.connections.values()) {
      conn.dispose();
    }
    this.connections.clear();
  }
}
var WS_ROUTE_INIT_SCRIPT = `(() => {
  if (globalThis.__prWsRouteInstalled) return;
  globalThis.__prWsRouteInstalled = true;

  const NativeWebSocket = globalThis.WebSocket;
  if (typeof NativeWebSocket !== 'function') return;

  const BINDING = ${JSON.stringify(WS_ROUTE_BINDING_NAME)};
  const PROTOCOL_TOKEN_RE = /^[!#$%&'*+\\-.^_\`|~0-9A-Za-z]+$/;
  const priv = new WeakMap();
  const activeRoutedIds = new Set();
  let nextId = 1;

  function bytesToBase64(bytes) {
    let bin = '';
    for (let i = 0; i < bytes.length; i += 8192) {
      const slice = bytes.subarray(i, i + 8192);
      bin += String.fromCharCode.apply(null, slice);
    }
    return btoa(bin);
  }

  function base64ToBytes(b64) {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function resolveWsUrl(rawUrl) {
    const base = typeof globalThis.location !== 'undefined' && globalThis.location && globalThis.location.href
      ? globalThis.location.href
      : undefined;
    const parsed = base ? new URL(String(rawUrl), base) : new URL(String(rawUrl));
    if (parsed.protocol === 'http:') parsed.protocol = 'ws:';
    else if (parsed.protocol === 'https:') parsed.protocol = 'wss:';
    if (parsed.protocol !== 'ws:' && parsed.protocol !== 'wss:') {
      throw new DOMException("The URL's scheme must be either 'ws' or 'wss'.", 'SyntaxError');
    }
    return { href: parsed.href, origin: parsed.origin };
  }

  function normalizeProtocols(protocols) {
    if (protocols === undefined) return [];
    const list = typeof protocols === 'string' ? [protocols] : Array.from(protocols, String);
    const seen = new Set();
    for (const p of list) {
      if (!PROTOCOL_TOKEN_RE.test(p)) {
        throw new DOMException("The subprotocol '" + p + "' is invalid.", 'SyntaxError');
      }
      if (seen.has(p)) {
        throw new DOMException("The subprotocol '" + p + "' is duplicated.", 'SyntaxError');
      }
      seen.add(p);
    }
    return list;
  }

  function bridgeCall(action, payload) {
    const fn = globalThis[BINDING];
    if (typeof fn !== 'function') {
      return Promise.resolve(action === 'open' ? { matched: false } : action === 'pull' ? [] : null);
    }
    return Promise.resolve(fn(action, payload));
  }

  function cleanupActiveOnUnload() {
    if (activeRoutedIds.size === 0) return;
    const ids = Array.from(activeRoutedIds);
    activeRoutedIds.clear();
    for (const id of ids) {
      void bridgeCall('close', { id, code: 1001, reason: 'Page navigating', unload: true }).catch(() => {});
    }
  }

  if (typeof globalThis.addEventListener === 'function') {
    globalThis.addEventListener('pagehide', cleanupActiveOnUnload);
    globalThis.addEventListener('beforeunload', cleanupActiveOnUnload);
  }

  class RoutedWebSocket extends EventTarget {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url, protocols) {
      super();
      const resolved = resolveWsUrl(url);
      const protocolList = normalizeProtocols(protocols);

      const st = {
        id: 'ws_' + (nextId++) + '_' + Math.random().toString(36).slice(2, 8),
        rawUrl: url,
        rawProtocols: protocols,
        url: resolved.href,
        origin: resolved.origin,
        readyState: RoutedWebSocket.CONNECTING,
        protocol: '',
        extensions: '',
        binaryType: 'blob',
        bufferedAmount: 0,
        native: null,
        mode: 'pending', // 'pending' | 'intercepted' | 'passthrough'
        pendingClose: null,
        sendChain: Promise.resolve(),
        handlers: { open: null, message: null, error: null, close: null },
        wrappers: { open: null, message: null, error: null, close: null },
      };
      priv.set(this, st);

      void bridgeCall('open', {
        id: st.id,
        url: st.url,
        protocols: protocolList,
      }).then((res) => {
        if (res && res.matched) {
          st.mode = 'intercepted';
          activeRoutedIds.add(st.id);
          if (st.pendingClose) {
            const pc = st.pendingClose;
            st.pendingClose = null;
            sendCloseToNode(st, pc.code, pc.reason);
          }
          void runPullLoop(this, st);
        } else {
          switchToPassthrough(this, st);
        }
      }, () => {
        switchToPassthrough(this, st);
      });
    }

    get url() { const st = priv.get(this); return st.native ? st.native.url : st.url; }
    get readyState() { const st = priv.get(this); return st.native ? st.native.readyState : st.readyState; }
    get protocol() { const st = priv.get(this); return st.native ? st.native.protocol : st.protocol; }
    get extensions() { const st = priv.get(this); return st.native ? st.native.extensions : st.extensions; }
    get bufferedAmount() { const st = priv.get(this); return st.native ? st.native.bufferedAmount : st.bufferedAmount; }

    get binaryType() { const st = priv.get(this); return st.native ? st.native.binaryType : st.binaryType; }
    set binaryType(val) {
      if (val !== 'blob' && val !== 'arraybuffer') return;
      const st = priv.get(this);
      st.binaryType = val;
      if (st.native) st.native.binaryType = val;
    }

    get onopen() { return priv.get(this).handlers.open; }
    set onopen(fn) { setEventHandler(this, priv.get(this), 'open', fn); }
    get onmessage() { return priv.get(this).handlers.message; }
    set onmessage(fn) { setEventHandler(this, priv.get(this), 'message', fn); }
    get onerror() { return priv.get(this).handlers.error; }
    set onerror(fn) { setEventHandler(this, priv.get(this), 'error', fn); }
    get onclose() { return priv.get(this).handlers.close; }
    set onclose(fn) { setEventHandler(this, priv.get(this), 'close', fn); }

    send(data) {
      const st = priv.get(this);
      if (st.native) {
        return st.native.send(data);
      }
      if (st.readyState === RoutedWebSocket.CONNECTING) {
        throw new DOMException(
          "Failed to execute 'send' on 'WebSocket': Still in CONNECTING state.",
          'InvalidStateError'
        );
      }
      if (st.readyState === RoutedWebSocket.CLOSING || st.readyState === RoutedWebSocket.CLOSED) {
        return;
      }

      if (typeof data === 'string') {
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'text', data })
        ).catch(() => {});
      } else if (data instanceof ArrayBuffer) {
        const b64 = bytesToBase64(new Uint8Array(data));
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'binary', data: b64 })
        ).catch(() => {});
      } else if (ArrayBuffer.isView(data)) {
        const b64 = bytesToBase64(new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'binary', data: b64 })
        ).catch(() => {});
      } else if (typeof Blob !== 'undefined' && data instanceof Blob) {
        st.sendChain = st.sendChain.then(async () => {
          const buf = await data.arrayBuffer();
          const b64 = bytesToBase64(new Uint8Array(buf));
          await bridgeCall('send', { id: st.id, kind: 'binary', data: b64 });
        }).catch(() => {});
      } else {
        const str = String(data);
        st.sendChain = st.sendChain.then(() =>
          bridgeCall('send', { id: st.id, kind: 'text', data: str })
        ).catch(() => {});
      }
    }

    close(code, reason) {
      const st = priv.get(this);
      if (st.native) {
        if (code !== undefined) return st.native.close(code, reason);
        return st.native.close();
      }
      if (code !== undefined) {
        if (typeof code !== 'number' || (code !== 1000 && (code < 3000 || code > 4999))) {
          throw new DOMException(
            "Failed to execute 'close' on 'WebSocket': The code must be either 1000, or between 3000 and 4999.",
            'InvalidAccessError'
          );
        }
      }
      if (st.readyState === RoutedWebSocket.CLOSING || st.readyState === RoutedWebSocket.CLOSED) {
        return;
      }
      st.readyState = RoutedWebSocket.CLOSING;
      if (st.mode === 'pending') {
        st.pendingClose = { code, reason };
      } else {
        sendCloseToNode(st, code, reason);
      }
    }
  }

  function setEventHandler(self, st, type, fn) {
    if (st.wrappers[type]) {
      self.removeEventListener(type, st.wrappers[type]);
      st.wrappers[type] = null;
    }
    if (typeof fn === 'function') {
      st.handlers[type] = fn;
      const wrapper = (ev) => fn.call(self, ev);
      st.wrappers[type] = wrapper;
      self.addEventListener(type, wrapper);
    } else {
      st.handlers[type] = null;
    }
  }

  function sendCloseToNode(st, code, reason) {
    st.sendChain = st.sendChain.then(() =>
      bridgeCall('close', {
        id: st.id,
        code: code !== undefined ? code : 1000,
        reason: reason !== undefined ? String(reason) : '',
      })
    ).catch(() => {});
  }

  function switchToPassthrough(self, st) {
    if (st.mode !== 'pending') return;
    st.mode = 'passthrough';
    let native;
    try {
      native = st.rawProtocols !== undefined
        ? new NativeWebSocket(st.rawUrl, st.rawProtocols)
        : new NativeWebSocket(st.rawUrl);
    } catch {
      st.readyState = RoutedWebSocket.CLOSED;
      self.dispatchEvent(new Event('error'));
      self.dispatchEvent(new CloseEvent('close', { code: 1006, reason: '', wasClean: false }));
      return;
    }
    st.native = native;
    native.binaryType = st.binaryType;

    native.addEventListener('open', () => {
      st.readyState = native.readyState;
      st.protocol = native.protocol;
      st.extensions = native.extensions;
      self.dispatchEvent(new Event('open'));
    });
    native.addEventListener('message', (e) => {
      self.dispatchEvent(new MessageEvent('message', {
        data: e.data,
        origin: e.origin,
        lastEventId: e.lastEventId,
      }));
    });
    native.addEventListener('error', () => {
      st.readyState = native.readyState;
      self.dispatchEvent(new Event('error'));
    });
    native.addEventListener('close', (e) => {
      st.readyState = native.readyState;
      self.dispatchEvent(new CloseEvent('close', {
        code: e.code,
        reason: e.reason,
        wasClean: e.wasClean,
      }));
    });

    if (st.pendingClose) {
      const pc = st.pendingClose;
      st.pendingClose = null;
      if (pc.code !== undefined) native.close(pc.code, pc.reason);
      else native.close();
    }
  }

  async function runPullLoop(self, st) {
    try {
      while (st.readyState !== RoutedWebSocket.CLOSED) {
        let events;
        try {
          events = await bridgeCall('pull', { id: st.id });
        } catch {
          break;
        }
        if (!Array.isArray(events)) break;
        for (const ev of events) {
          if (!ev || typeof ev !== 'object') continue;
          if (ev.type === 'open') {
            if (st.readyState === RoutedWebSocket.CONNECTING) {
              st.readyState = RoutedWebSocket.OPEN;
              st.protocol = ev.protocol || '';
              st.extensions = ev.extensions || '';
              self.dispatchEvent(new Event('open'));
            }
          } else if (ev.type === 'message') {
            if (st.readyState === RoutedWebSocket.CLOSED) continue;
            let data;
            if (ev.kind === 'binary') {
              const bytes = base64ToBytes(ev.data || '');
              data = st.binaryType === 'arraybuffer'
                ? bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength)
                : new Blob([bytes]);
            } else {
              data = ev.data ?? '';
            }
            self.dispatchEvent(new MessageEvent('message', { data, origin: st.origin }));
          } else if (ev.type === 'error') {
            self.dispatchEvent(new Event('error'));
          } else if (ev.type === 'close') {
            if (st.readyState !== RoutedWebSocket.CLOSED) {
              st.readyState = RoutedWebSocket.CLOSED;
              self.dispatchEvent(new CloseEvent('close', {
                code: typeof ev.code === 'number' ? ev.code : 1005,
                reason: typeof ev.reason === 'string' ? ev.reason : '',
                wasClean: ev.wasClean !== false,
              }));
            }
            return;
          }
        }
      }
    } finally {
      activeRoutedIds.delete(st.id);
    }
  }

  Object.defineProperty(RoutedWebSocket.prototype, 'CONNECTING', { value: 0 });
  Object.defineProperty(RoutedWebSocket.prototype, 'OPEN', { value: 1 });
  Object.defineProperty(RoutedWebSocket.prototype, 'CLOSING', { value: 2 });
  Object.defineProperty(RoutedWebSocket.prototype, 'CLOSED', { value: 3 });

  globalThis.WebSocket = RoutedWebSocket;
})();`;

// src/page.ts
function headerHelpers(headers) {
  const array = () => {
    const out = [];
    for (const [name, value] of Object.entries(headers())) {
      if (name.toLowerCase() === "set-cookie" && value.includes(`
`)) {
        for (const part of value.split(`
`)) {
          if (part.length > 0)
            out.push({ name, value: part });
        }
      } else {
        out.push({ name, value });
      }
    }
    return out;
  };
  const values = (name) => array().filter((h) => h.name.toLowerCase() === name.toLowerCase()).map((h) => h.value);
  return {
    allHeaders: async () => Object.fromEntries(Object.entries(headers()).map(([k, v]) => [k.toLowerCase(), v])),
    headersArray: async () => array(),
    headerValue: async (name) => {
      const found = values(name);
      if (!found.length)
        return null;
      return found.join(name.toLowerCase() === "set-cookie" ? `
` : ", ");
    },
    headerValues: async (name) => values(name)
  };
}
function headerRecord(raw) {
  if (!raw || typeof raw !== "object")
    return {};
  return Object.fromEntries(Object.entries(raw).map(([k, v]) => [k.toLowerCase(), String(v)]));
}
function makeRequest(parts) {
  return {
    url: parts.url,
    method: parts.method,
    headers: parts.headers,
    ...headerHelpers(parts.headers),
    postData: parts.postData,
    postDataJSON: () => {
      const data = parts.postData();
      if (data === null)
        return null;
      try {
        return JSON.parse(data);
      } catch {
        return Object.fromEntries(new URLSearchParams(data));
      }
    },
    resourceType: parts.resourceType,
    isNavigationRequest: parts.isNavigationRequest ?? (() => parts.resourceType().toLowerCase() === "document"),
    response: parts.response ?? (async () => null),
    failure: parts.failure ?? (() => null)
  };
}
var ABORT_REASONS = {
  aborted: "Aborted",
  accessdenied: "AccessDenied",
  addressunreachable: "AddressUnreachable",
  blockedbyclient: "BlockedByClient",
  blockedbyresponse: "BlockedByResponse",
  connectionaborted: "ConnectionAborted",
  connectionclosed: "ConnectionClosed",
  connectionfailed: "ConnectionFailed",
  connectionrefused: "ConnectionRefused",
  connectionreset: "ConnectionReset",
  internetdisconnected: "InternetDisconnected",
  namenotresolved: "NameNotResolved",
  timedout: "TimedOut",
  failed: "Failed"
};
function abortReason(errorCode) {
  const reason = ABORT_REASONS[(errorCode ?? "failed").toLowerCase()];
  if (!reason)
    throw new Error(`Invalid error code: ${errorCode}`);
  return reason;
}
function globToRegex2(glob) {
  let out = "";
  for (let i = 0;i < glob.length; i++) {
    const ch = glob[i];
    if (ch === "*" && glob[i + 1] === "*") {
      if (glob[i + 2] === "/") {
        out += "(?:.*/)?";
        i += 2;
      } else {
        out += ".*";
        i++;
      }
    } else if (ch === "*") {
      out += "[^/]*";
    } else if (ch === "?") {
      out += ".";
    } else if ("/.+^$()[]{}|\\".includes(ch)) {
      out += "\\" + ch;
    } else {
      out += ch;
    }
  }
  return new RegExp(`^${out}$`);
}
function matchesUrlPattern(url, pattern) {
  if (typeof pattern === "function")
    return safeUrlPredicate(url, pattern);
  if (pattern instanceof RegExp) {
    pattern.lastIndex = 0;
    return pattern.test(url);
  }
  if (!pattern.includes("*") && !pattern.includes("?")) {
    return url.includes(pattern);
  }
  const rx = globToRegex2(pattern);
  if (rx.test(url))
    return true;
  if (pattern.startsWith("/")) {
    try {
      const parsed = new URL(url);
      return rx.test(`${parsed.pathname}${parsed.search}`);
    } catch {
      return false;
    }
  }
  return false;
}
function toCdpFetchPattern(pattern) {
  if (typeof pattern !== "string")
    return "*";
  const normalized = pattern.replace(/\*\*\//g, "*");
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(normalized)) {
    return normalized;
  }
  if (normalized.startsWith("/")) {
    return `*://*${normalized}*`;
  }
  return `*${normalized}*`;
}
function sameUrlMatcher(a, b) {
  if (a instanceof RegExp && b instanceof RegExp)
    return a.source === b.source && a.flags === b.flags;
  return a === b;
}
function normalizeFnSource3(raw) {
  const trimmed = raw.trim();
  if (/^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed) || /^(?:async\s*)?\([^)]*\)\s*=>/.test(trimmed) || /^(?:async\s+)?function\b/.test(trimmed) || /^\(/.test(trimmed)) {
    return trimmed;
  }
  if (/^async\b/.test(trimmed)) {
    const rest = trimmed.slice("async".length).trimStart();
    if (/^[A-Za-z_$][\w$]*\s*\(/.test(rest) || rest.startsWith("(")) {
      return `async function ${rest}`;
    }
  } else if (/^[A-Za-z_$][\w$]*\s*\(/.test(trimmed)) {
    return `function ${trimmed}`;
  }
  return trimmed;
}
async function resolveInitScriptSource(script, arg) {
  if (typeof script === "function") {
    return `(${normalizeFnSource3(script.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ""});`;
  }
  if (arg !== undefined) {
    throw new Error("addInitScript only accepts an argument when script is a function");
  }
  if (typeof script === "string") {
    return script;
  }
  if (script && typeof script === "object") {
    if (typeof script.content === "string") {
      return script.content;
    }
    if (typeof script.path === "string") {
      return await fs8.readFile(path7.resolve(script.path), "utf8");
    }
  }
  throw new Error("addInitScript requires a function, string, or { path | content }");
}
var PAGE_BRAND = Symbol.for("playright.PageImpl");
function isNavInterruptedError(err) {
  if (!(err instanceof Error))
    return false;
  const msg = err.message;
  return msg.includes("Execution context was destroyed") || msg.includes("Cannot find context") || msg.includes("Inspected target navigated or closed") || msg.includes("navigation committed during JS evaluation") || msg.includes("WebContent process terminated");
}

class JSHandleImpl extends RemoteJSHandleImpl {
  constructor(page, value, unserializable = false, preview) {
    super({
      fallbackPage: page,
      handleId: null,
      localValue: value,
      localUnserializable: unserializable,
      preview
    });
  }
}
function isPageLike(val) {
  return val instanceof PageImpl || typeof val === "object" && val !== null && val[PAGE_BRAND] === true;
}

class DialogImpl {
  controlClient;
  sessionId;
  dialogId;
  dialogType;
  dialogMessage;
  defaultVal;
  handled = false;
  pendingOp = null;
  constructor(controlClient, sessionId, payload) {
    this.controlClient = controlClient;
    this.sessionId = sessionId;
    this.dialogId = payload.dialog_id;
    this.dialogType = payload.dialog_type;
    this.dialogMessage = payload.message;
    this.defaultVal = payload.default_value ?? "";
  }
  type() {
    return this.dialogType;
  }
  message() {
    return this.dialogMessage;
  }
  defaultValue() {
    return this.defaultVal;
  }
  isHandled() {
    return this.handled;
  }
  async waitSettled() {
    if (this.pendingOp) {
      try {
        await this.pendingOp;
      } catch {}
    }
  }
  async accept(promptText) {
    if (this.handled) {
      return await this.waitSettled();
    }
    this.handled = true;
    const p = this.controlClient.send(this.sessionId, "resolve_dialog", {
      dialog_id: this.dialogId,
      accept: true,
      prompt_text: promptText
    }).then(() => {
      return;
    });
    this.pendingOp = p;
    await p;
  }
  async dismiss() {
    if (this.handled) {
      return await this.waitSettled();
    }
    this.handled = true;
    const p = this.controlClient.send(this.sessionId, "resolve_dialog", {
      dialog_id: this.dialogId,
      accept: false
    }).then(() => {
      return;
    });
    this.pendingOp = p;
    await p;
  }
}
function guessFileMimeType(name) {
  const ext = path7.extname(name).toLowerCase();
  switch (ext) {
    case ".txt":
      return "text/plain";
    case ".html":
    case ".htm":
      return "text/html";
    case ".css":
      return "text/css";
    case ".js":
    case ".mjs":
      return "application/javascript";
    case ".json":
      return "application/json";
    case ".png":
      return "image/png";
    case ".jpg":
    case ".jpeg":
      return "image/jpeg";
    case ".gif":
      return "image/gif";
    case ".svg":
      return "image/svg+xml";
    case ".pdf":
      return "application/pdf";
    case ".csv":
      return "text/csv";
    case ".xml":
      return "application/xml";
    default:
      return "application/octet-stream";
  }
}

class FileChooserImpl {
  controlClient;
  sessionId;
  pageRef;
  chooserId;
  multiple;
  selector;
  constructor(controlClient, sessionId, pageRef, payload) {
    this.controlClient = controlClient;
    this.sessionId = sessionId;
    this.pageRef = pageRef;
    this.chooserId = payload.chooser_id;
    this.multiple = !!payload.is_multiple;
    this.selector = payload.selector ?? null;
  }
  page() {
    return this.pageRef;
  }
  element() {
    return this.selector ? this.pageRef.locator(this.selector) : this.pageRef.locator('input[type="file"]').first();
  }
  isMultiple() {
    return this.multiple;
  }
  async setFiles(files, _options) {
    const list = Array.isArray(files) ? files : [files];
    if (!this.multiple && list.length > 1) {
      throw new Error("Non-multiple file input can only accept single file");
    }
    const hasPaths = list.some((f) => typeof f === "string");
    if (hasPaths && !list.every((f) => typeof f === "string")) {
      throw new Error("File paths cannot be mixed with buffers");
    }
    if (!hasPaths && list.length > 0) {
      const payloads = list.map((f) => {
        if (!f || typeof f !== "object" || typeof f.name !== "string" || f.buffer === undefined) {
          throw new Error("setFiles expects file paths or { name, mimeType, buffer } objects");
        }
        return {
          name: f.name,
          mime_type: f.mimeType || guessFileMimeType(f.name),
          base64: Buffer.from(f.buffer).toString("base64")
        };
      });
      await this.controlClient.send(this.sessionId, "resolve_file_chooser", {
        chooser_id: this.chooserId,
        files: [],
        payloads
      });
      return;
    }
    const resolvedPaths = list.map((f) => {
      if (typeof f !== "string" || !f.trim()) {
        throw new Error("setFiles requires non-empty file path string(s)");
      }
      return path7.resolve(f);
    });
    await this.controlClient.send(this.sessionId, "resolve_file_chooser", {
      chooser_id: this.chooserId,
      files: resolvedPaths,
      payloads: []
    });
  }
}

class WorkerImpl {
  workerId;
  workerUrl;
  client;
  sessionId;
  defaultTimeout;
  onListen;
  closed = false;
  listeners = new Map;
  onceListeners = new Map;
  constructor(client, sessionId, workerId, url, defaultTimeout, onListen) {
    this.client = client;
    this.sessionId = sessionId;
    this.workerId = workerId;
    this.workerUrl = url;
    this.defaultTimeout = defaultTimeout;
    this.onListen = onListen;
  }
  hasCloseListeners() {
    return !this.closed && ((this.listeners.get("close")?.length ?? 0) > 0 || (this.onceListeners.get("close")?.length ?? 0) > 0);
  }
  url() {
    return this.workerUrl;
  }
  async evaluate(pageFunction, arg) {
    if (this.closed) {
      throw new Error("worker.evaluate: Worker has been closed");
    }
    const wrapBox = typeof pageFunction === "function";
    const rawExpr = typeof pageFunction === "function" ? `(${normalizeFnSource3(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ""})` : arg !== undefined ? `(${pageFunction})(${serializeEvaluateArg(arg)})` : pageFunction;
    const expression = wrapBox ? `(async () => { const __v = await (${rawExpr}); return __v === undefined ? { __pr_undef: true } : { __pr_val: __v }; })()` : rawExpr;
    const resp = await this.client.send(this.sessionId, "eval_in_worker", {
      worker_id: this.workerId,
      expression,
      await_promise: true
    });
    const rawPayload = resp.data?.payload;
    if (wrapBox && rawPayload && typeof rawPayload === "object") {
      if ("__pr_undef" in rawPayload) {
        return;
      }
      if ("__pr_val" in rawPayload) {
        return rawPayload.__pr_val;
      }
    }
    return rawPayload;
  }
  async evaluateHandle(pageFunction, arg) {
    const val = await this.evaluate(pageFunction, arg);
    return new JSHandleImpl(this, val);
  }
  on(event, listener) {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === "close" && !this.closed)
      this.onListen?.();
    return this;
  }
  once(event, listener) {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
    if (event === "close" && !this.closed)
      this.onListen?.();
    return this;
  }
  off(event, listener) {
    const list = this.listeners.get(event);
    if (list) {
      this.listeners.set(event, list.filter((fn) => fn !== listener));
    }
    const onceList = this.onceListeners.get(event);
    if (onceList) {
      this.onceListeners.set(event, onceList.filter((fn) => fn !== listener));
    }
    return this;
  }
  async waitForEvent(event, optionsOrPredicate) {
    if (event === "close" && this.closed) {
      return this;
    }
    const predicate = typeof optionsOrPredicate === "function" ? optionsOrPredicate : optionsOrPredicate?.predicate;
    const rawTimeout = typeof optionsOrPredicate === "function" ? undefined : optionsOrPredicate?.timeout;
    const timeout = rawTimeout ?? this.defaultTimeout();
    return await raceTestAbort(new Promise((resolve, reject) => {
      let settled = false;
      const finish = (val) => {
        if (settled)
          return;
        settled = true;
        if (timer)
          clearTimeout(timer);
        this.off(event, handler);
        resolve(val);
      };
      const fail = (err) => {
        if (settled)
          return;
        settled = true;
        if (timer)
          clearTimeout(timer);
        this.off(event, handler);
        reject(err);
      };
      const handler = (...args) => {
        const val = args.length <= 1 ? args[0] : args;
        if (!predicate) {
          finish(val);
          return;
        }
        Promise.resolve(predicate(val)).then((matched) => {
          if (matched)
            finish(val);
        }).catch((err) => fail(err));
      };
      const timer = timeout === 0 ? null : setTimeout(() => {
        fail(new Error(`worker.waitForEvent('${event}') timed out after ${timeout}ms`));
      }, timeout);
      this.on(event, handler);
    }));
  }
  markClosed() {
    if (this.closed)
      return;
    this.closed = true;
    const onceFns = [...this.onceListeners.get("close") ?? []];
    if (onceFns.length > 0)
      this.onceListeners.delete("close");
    const persistentFns = [...this.listeners.get("close") ?? []];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        fn(this);
      } catch {}
    }
  }
}

class VideoImpl {
  finalizedPath = null;
  deleted = false;
  resolveFinalized;
  rejectFinalized;
  finalizedPromise;
  targetPath;
  constructor(targetPath) {
    this.targetPath = path7.resolve(targetPath);
    this.finalizedPromise = new Promise((resolve, reject) => {
      this.resolveFinalized = resolve;
      this.rejectFinalized = reject;
    });
    this.finalizedPromise.catch(() => {});
  }
  markFinalized(actualPath) {
    if (this.finalizedPath !== null)
      return;
    this.finalizedPath = path7.resolve(actualPath);
    this.resolveFinalized(this.finalizedPath);
  }
  markFailed(err) {
    if (this.finalizedPath !== null)
      return;
    this.rejectFinalized(err);
  }
  isFinalized() {
    return this.finalizedPath !== null;
  }
  async path() {
    return this.finalizedPath ?? this.targetPath;
  }
  async saveAs(targetPath) {
    const src = await this.finalizedPromise;
    const dest = path7.resolve(targetPath);
    await fs8.mkdir(path7.dirname(dest), { recursive: true });
    await fs8.copyFile(src, dest);
  }
  async delete() {
    const src = await this.finalizedPromise;
    if (this.deleted)
      return;
    this.deleted = true;
    try {
      await fs8.unlink(src);
    } catch (err) {
      if (err?.code !== "ENOENT") {
        throw err;
      }
    }
  }
}
function viewportOf(raw) {
  const vp = raw;
  return typeof vp?.width === "number" && typeof vp.height === "number" ? { width: vp.width, height: vp.height } : null;
}
function pageErrorFrom(description) {
  const body = description.replace(/^Uncaught (?:\(in promise\) )?/, "");
  const lines = body.split(`
`);
  const stackStart = lines.findIndex((line, idx) => idx > 0 && /^\s+at\s/.test(line));
  const messageBlock = stackStart > 0 ? lines.slice(0, stackStart).join(`
`) : body;
  const m = /^((?:[A-Za-z_$][\w$]*)?Error): ?([\s\S]*)$/.exec(messageBlock);
  const err = new Error(m ? m[2] : messageBlock);
  if (m)
    err.name = m[1];
  err.stack = body;
  return err;
}
var DEFAULT_ACTION_TIMEOUT_MS = 5000;
var DEFAULT_NAVIGATION_TIMEOUT_MS = 15000;

class PageImpl {
  [PAGE_BRAND] = true;
  client;
  sessionId;
  baseURL;
  initialActionTimeout;
  initialNavigationTimeout;
  defaultTimeoutOverride;
  defaultNavigationTimeoutOverride;
  settleMode;
  socketPath;
  initOptions;
  ownsClient;
  isPrimary;
  currentUrl = "about:blank";
  pageUrlSeq = 0;
  closed = false;
  browserContext;
  routes = [];
  harRecorders = [];
  routeClient = null;
  routeControlClient = null;
  routeLoopActive = false;
  dialogPollClient = null;
  dialogControlClient = null;
  dialogLoopActive = false;
  dialogEnablePromise = null;
  dialogWaiters = [];
  fileChooserPollClient = null;
  fileChooserControlClient = null;
  fileChooserLoopActive = false;
  fileChooserEnablePromise = null;
  fileChooserToggleChain = Promise.resolve();
  fileChooserWaiters = [];
  exposedBindings = new Map;
  bindingPollClient = null;
  bindingControlClient = null;
  wsRouteManager = null;
  wsRouteInstalled = false;
  bindingLoopActive = false;
  workerClient = null;
  knownWorkers = new Map;
  workerTimer = null;
  workerFlushing = false;
  openerPage = null;
  popupClient = null;
  popupLoopActive = false;
  popupWaiters = [];
  listeners = new Map;
  onceListeners = new Map;
  locatorHandlers = [];
  activeLocatorHandlerEntry = null;
  lastWaitResponseSeq = 0;
  lastWaitRequestSeq = 0;
  claimedResponseSeqs = new Set;
  claimedRequestSeqs = new Set;
  viewport = null;
  videoImpl;
  videoStopPromise = null;
  keyboard;
  mouse;
  touchscreen;
  constructor(client, socketPath, sessionId, options) {
    this.client = client;
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.initOptions = {
      baseURL: options.baseURL,
      actionTimeout: options.actionTimeout,
      navigationTimeout: options.navigationTimeout,
      settleMode: options.settleMode,
      slowMo: options.slowMo
    };
    if (options.slowMo && options.slowMo > 0) {
      this.client.setSessionSlowMo(sessionId, options.slowMo);
    }
    this.baseURL = options.baseURL;
    this.initialActionTimeout = options.actionTimeout;
    this.initialNavigationTimeout = options.navigationTimeout;
    this.settleMode = options.settleMode ?? "navigation";
    this.ownsClient = !!options.ownsClient;
    this.isPrimary = options.isPrimary !== false;
    this.openerPage = options.opener ?? null;
    this.viewport = viewportOf(options.viewport);
    this.videoImpl = options.videoPath ? new VideoImpl(options.videoPath) : null;
    onPageUrl(sessionId, {
      listener: (url, seq) => {
        if (seq > this.pageUrlSeq) {
          this.pageUrlSeq = seq;
          this.currentUrl = url;
        }
      },
      refresh: () => this.client.send(this.sessionId, "ping")
    });
    this.keyboard = {
      press: async (key) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, "press", {
          key,
          snap: false,
          strict_settle: false,
          timeout_ms: this.defaultTimeout === 0 ? 300000 : this.defaultTimeout,
          ...this.settleMode === "navigation" ? { settle_mode: "navigation" } : {}
        });
        const cap = resp.data?.payload;
        if (cap?.url) {
          this.currentUrl = cap.url;
        }
      },
      type: async (text, opts) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, "keyboard_type", {
          text,
          delay_ms: opts?.delay ?? 0
        });
        const ack = resp.data?.payload;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
      down: async (key) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, "keyboard_down", { key });
      },
      up: async (key) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, "keyboard_up", { key });
      },
      insertText: async (text) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, "keyboard_insert_text", { text });
      }
    };
    this.mouse = {
      move: async (x, y, opts) => {
        await this.client.send(this.sessionId, "mouse_move", { x, y, steps: opts?.steps ?? 1 });
      },
      down: async (opts) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, "mouse_down", {
          button: opts?.button ?? "left",
          click_count: opts?.clickCount ?? 1
        });
      },
      up: async (opts) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, "mouse_up", {
          button: opts?.button ?? "left",
          click_count: opts?.clickCount ?? 1
        });
      },
      wheel: async (deltaX, deltaY) => {
        await this.waitDialogReady();
        await this.client.send(this.sessionId, "mouse_wheel", { delta_x: deltaX, delta_y: deltaY });
      },
      click: async (x, y, opts) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, "mouse_click_at", {
          x,
          y,
          click_count: opts?.clickCount ?? 1,
          button: opts?.button ?? "left"
        });
        const ack = resp.data?.payload;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      },
      dblclick: async (x, y, opts) => {
        await this.waitDialogReady();
        const button = opts?.button ?? "left";
        const delay = opts?.delay ?? 0;
        if (delay > 0) {
          await this.mouse.move(x, y);
          await this.mouse.down({ button, clickCount: 1 });
          await abortableDelay(delay);
          await this.mouse.up({ button, clickCount: 1 });
          await this.mouse.down({ button, clickCount: 2 });
          await abortableDelay(delay);
          await this.mouse.up({ button, clickCount: 2 });
          return;
        }
        const resp = await this.client.send(this.sessionId, "mouse_click_at", {
          x,
          y,
          click_count: 2,
          button
        });
        const ack = resp.data?.payload;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      }
    };
    this.touchscreen = {
      tap: async (x, y) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, "touchscreen_tap", { x, y });
        const ack = resp.data?.payload;
        if (ack?.message && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(ack.message)) {
          this.currentUrl = ack.message;
        }
      }
    };
  }
  setBrowserContext(ctx) {
    this.browserContext = ctx;
  }
  setKnownUrl(url) {
    this.currentUrl = url;
  }
  context() {
    return this.browserContext;
  }
  get request() {
    return this.browserContext.request;
  }
  get clock() {
    return this.browserContext.clock;
  }
  frameTree = null;
  frameTreeOf() {
    this.frameTree ??= new FrameTree({
      page: () => this,
      listFrames: async () => {
        const resp = await this.client.send(this.sessionId, "list_frames");
        const list = resp.data?.payload;
        return Array.isArray(list) ? list : [];
      },
      evalInFrame: async (frameId, expression, awaitPromise, timeoutMs) => {
        const resp = await this.client.send(this.sessionId, "eval_in_frame", {
          frame_id: frameId,
          expression,
          await_promise: awaitPromise,
          ...timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}
        });
        return resp.data?.payload;
      },
      navigateFrame: async (frameId, url, waitUntil, timeoutMs) => {
        const resp = await this.client.send(this.sessionId, "navigate_frame", {
          frame_id: frameId,
          url,
          ...waitUntil !== undefined ? { wait_until: waitUntil } : {},
          ...timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}
        });
        const payload = resp.data?.payload;
        return { url: typeof payload?.url === "string" ? payload.url : url };
      },
      waitForFrameLoadState: async (frameId, state, timeoutMs) => {
        await this.client.send(this.sessionId, "wait_for_frame_load_state", {
          frame_id: frameId,
          state,
          ...timeoutMs !== undefined ? { timeout_ms: timeoutMs } : {}
        });
      },
      matchesUrl: matchesUrlPattern,
      defaultTimeout: () => this.defaultTimeout,
      handleHost: () => this.handleHost()
    });
    return this.frameTree;
  }
  cachedHandleHost = null;
  handleHost() {
    this.cachedHandleHost ??= {
      client: this.client,
      sessionId: this.sessionId,
      page: () => this,
      defaultTimeout: () => this.defaultTimeout,
      waitDialogReady: () => this.waitDialogReady(),
      syncUrlBestEffort: async () => {
        try {
          const uResp = await this.client.send(this.sessionId, "locator_query", {
            query: { query: "page_url" }
          });
          if (uResp.data?.payload) {
            this.currentUrl = String(uResp.data.payload);
          }
        } catch {}
      },
      resolveFrameById: (frameId) => {
        const tree = this.frameTreeOf();
        if (!frameId || frameId === "main" || frameId === tree.main.frameId) {
          return tree.main;
        }
        return tree.frames().find((f) => f.frameId === frameId) ?? tree.main;
      },
      resolveContentFrame: async (info) => {
        const tree = this.frameTreeOf();
        await tree.refresh().catch(() => {});
        const frames = tree.frames().filter((f) => f !== tree.main);
        if (info.name) {
          const byName = frames.find((f) => f.name() === info.name);
          if (byName)
            return byName;
        }
        if (info.id) {
          const byId = frames.find((f) => f.name() === info.id);
          if (byId)
            return byId;
        }
        if (info.src) {
          const byUrl = frames.find((f) => f.url() === info.src || f.url().endsWith(info.src));
          if (byUrl)
            return byUrl;
        }
        return frames.length === 1 ? frames[0] : null;
      }
    };
    return this.cachedHandleHost;
  }
  async refreshFramesAfterNavigation() {
    const refresh = this.frameTreeOf().refresh().catch(() => {});
    const workers = this.syncWorkers().catch(() => {});
    const sw = this.browserContext?.syncServiceWorkers().catch(() => {}) ?? Promise.resolve();
    await Promise.race([
      Promise.all([refresh, workers, sw]),
      new Promise((r) => setTimeout(r, 300))
    ]);
  }
  mainFrame() {
    return this.frameTreeOf().main;
  }
  frames() {
    return this.frameTreeOf().frames();
  }
  frame(selector) {
    return this.frameTreeOf().frame(selector);
  }
  isClosed() {
    return this.closed;
  }
  async waitDialogReady() {
    if (this.dialogEnablePromise) {
      await this.dialogEnablePromise;
    }
    if (this.fileChooserEnablePromise) {
      await this.fileChooserEnablePromise;
    }
  }
  getOrCreateFileChooserControlClient() {
    if (!this.fileChooserControlClient) {
      this.fileChooserControlClient = new DaemonSocketClient(this.socketPath);
    }
    return this.fileChooserControlClient;
  }
  hasFileChooserConsumers() {
    return (this.listeners.get("filechooser")?.length ?? 0) > 0 || (this.onceListeners.get("filechooser")?.length ?? 0) > 0 || this.fileChooserWaiters.length > 0;
  }
  ensureFileChooserLoop() {
    const ctrl = this.getOrCreateFileChooserControlClient();
    if (!this.fileChooserEnablePromise) {
      const enableOp = this.fileChooserToggleChain.then(() => {
        if (this.closed || !this.hasFileChooserConsumers())
          return;
        return ctrl.send(this.sessionId, "set_file_chooser_interception", { enabled: true }).then(() => {
          return;
        }).catch(() => {
          return;
        });
      });
      this.fileChooserToggleChain = enableOp;
      this.fileChooserEnablePromise = enableOp;
    }
    if (!this.fileChooserLoopActive && !this.closed) {
      this.fileChooserLoopActive = true;
      const pollClient = new DaemonSocketClient(this.socketPath);
      this.fileChooserPollClient = pollClient;
      this.runFileChooserLoop(pollClient);
    }
    return this.fileChooserEnablePromise;
  }
  async runFileChooserLoop(pollClient) {
    try {
      await this.fileChooserEnablePromise;
    } catch {
      this.fileChooserLoopActive = false;
      pollClient.close();
      return;
    }
    while (this.fileChooserLoopActive && !this.closed && this.fileChooserPollClient === pollClient) {
      try {
        const resp = await pollClient.send(this.sessionId, "poll_file_chooser", {
          timeout_ms: 400
        });
        if (!this.fileChooserLoopActive || this.closed || this.fileChooserPollClient !== pollClient) {
          break;
        }
        const payload = resp.data?.payload;
        if (!payload || !payload.chooser_id) {
          if (!this.hasFileChooserConsumers())
            break;
          continue;
        }
        const fileChooser = new FileChooserImpl(this.getOrCreateFileChooserControlClient(), this.sessionId, this, payload);
        const waiters = [...this.fileChooserWaiters];
        for (const waiter of waiters) {
          try {
            await Promise.resolve(waiter(fileChooser));
          } catch {}
        }
        const onceFns = [...this.onceListeners.get("filechooser") ?? []];
        if (onceFns.length > 0) {
          this.onceListeners.delete("filechooser");
        }
        const persistentFns = [...this.listeners.get("filechooser") ?? []];
        for (const fn of [...onceFns, ...persistentFns]) {
          try {
            await Promise.resolve(fn(fileChooser));
          } catch {}
        }
        if (!this.hasFileChooserConsumers()) {
          this.stopFileChooserLoop();
          break;
        }
      } catch {
        break;
      }
    }
    if (this.fileChooserPollClient === pollClient) {
      this.fileChooserLoopActive = false;
      this.fileChooserPollClient = null;
    }
    pollClient.close();
  }
  stopFileChooserLoop() {
    this.fileChooserEnablePromise = null;
    const ctrl = this.fileChooserControlClient;
    if (ctrl) {
      const disableOp = this.fileChooserToggleChain.then(() => {
        if (this.closed || this.hasFileChooserConsumers())
          return;
        return ctrl.send(this.sessionId, "set_file_chooser_interception", { enabled: false }).then(() => {
          return;
        }).catch(() => {
          return;
        });
      });
      this.fileChooserToggleChain = disableOp;
    }
  }
  hasWorkerListeners() {
    if ((this.listeners.get("worker")?.length ?? 0) > 0 || (this.onceListeners.get("worker")?.length ?? 0) > 0) {
      return true;
    }
    for (const w of this.knownWorkers.values()) {
      if (w.hasCloseListeners())
        return true;
    }
    return false;
  }
  ensureWorkerFeed() {
    if (this.workerClient || this.closed)
      return;
    this.workerClient = new DaemonSocketClient(this.socketPath);
    this.syncSessionHook();
    this.workerTimer = setInterval(() => {
      if (!this.workerFlushing)
        this.flushWorkers();
    }, 100);
    this.workerTimer.unref?.();
    this.flushWorkers();
  }
  stopWorkerFeed() {
    if (this.workerTimer) {
      clearInterval(this.workerTimer);
      this.workerTimer = null;
    }
    const c = this.workerClient;
    this.workerClient = null;
    c?.close();
    this.syncSessionHook();
  }
  async syncWorkers() {
    if (this.closed)
      return;
    const sock = this.workerClient ?? new DaemonSocketClient(this.socketPath);
    const ephemeral = sock !== this.workerClient;
    try {
      const resp = await sock.send(this.sessionId, "list_workers");
      this.reconcileWorkers(resp.data?.payload);
    } catch {} finally {
      if (ephemeral)
        sock.close();
    }
  }
  async flushWorkers() {
    const feed = this.workerClient;
    if (!feed || this.closed || this.workerFlushing)
      return;
    this.workerFlushing = true;
    try {
      const resp = await feed.send(this.sessionId, "list_workers");
      this.reconcileWorkers(resp.data?.payload);
    } catch {} finally {
      this.workerFlushing = false;
    }
  }
  reconcileWorkers(raw) {
    if (!Array.isArray(raw))
      return;
    const liveIds = new Set;
    const newlyAdded = [];
    for (const item of raw) {
      if (!item || typeof item.worker_id !== "string" || !item.worker_id)
        continue;
      liveIds.add(item.worker_id);
      if (!this.knownWorkers.has(item.worker_id)) {
        const w = new WorkerImpl(this.client, this.sessionId, item.worker_id, typeof item.url === "string" ? item.url : "", () => this.defaultTimeout, () => this.ensureWorkerFeed());
        this.knownWorkers.set(item.worker_id, w);
        newlyAdded.push(w);
      }
    }
    for (const [id, worker] of [...this.knownWorkers.entries()]) {
      if (!liveIds.has(id)) {
        this.knownWorkers.delete(id);
        worker.markClosed();
      }
    }
    for (const w of newlyAdded) {
      this.emit("worker", w);
    }
  }
  async bringToFront() {
    if (this.closed) {
      throw new Error("page.bringToFront: Target page, context or browser has been closed");
    }
    await this.client.send(this.sessionId, "bring_to_front");
  }
  async opener() {
    if (this.closed || !this.openerPage || this.openerPage.isClosed()) {
      return null;
    }
    try {
      const hasOpener = await this.evaluate("Boolean(window.opener)");
      if (!hasOpener)
        return null;
    } catch {
      if (this.closed)
        return null;
    }
    return this.openerPage.isClosed() ? null : this.openerPage;
  }
  workers() {
    if (!this.closed) {
      this.syncWorkers();
    }
    return [...this.knownWorkers.values()];
  }
  getOrCreateDialogControlClient() {
    if (!this.dialogControlClient) {
      this.dialogControlClient = new DaemonSocketClient(this.socketPath);
    }
    return this.dialogControlClient;
  }
  getOrCreatePopupClient() {
    if (!this.popupClient) {
      this.popupClient = new DaemonSocketClient(this.socketPath);
    }
    return this.popupClient;
  }
  hasPopupConsumers() {
    return (this.listeners.get("popup")?.length ?? 0) > 0 || (this.onceListeners.get("popup")?.length ?? 0) > 0 || this.popupWaiters.length > 0 || this.browserContext.hasPageWaiters();
  }
  ensurePopupLoop() {
    if (this.popupLoopActive || this.closed)
      return;
    this.popupLoopActive = true;
    const pollClient = this.getOrCreatePopupClient();
    this.runPopupLoop(pollClient);
  }
  async runPopupLoop(pollClient) {
    while (this.popupLoopActive && !this.closed && this.popupClient === pollClient) {
      try {
        const resp = await pollClient.send(this.sessionId, "wait_for_popup", {
          timeout_ms: 250
        });
        if (!this.popupLoopActive || this.closed || this.popupClient !== pollClient)
          break;
        const payload = resp.data?.payload;
        if (payload?.session_id) {
          const child = await this.browserContext.attachChildSession(payload.session_id, viewportOf(payload.viewport), this, payload.video_path ?? null);
          const waiters = [...this.popupWaiters];
          this.popupWaiters = [];
          for (const waiter of waiters) {
            waiter(child);
          }
          this.emit("popup", child);
        }
        if (!this.hasPopupConsumers()) {
          break;
        }
      } catch {
        break;
      }
    }
    this.popupLoopActive = false;
    if (this.popupClient === pollClient) {
      this.popupClient = null;
    }
    pollClient.close();
  }
  hasDialogConsumers() {
    return (this.listeners.get("dialog")?.length ?? 0) > 0 || (this.onceListeners.get("dialog")?.length ?? 0) > 0 || this.dialogWaiters.length > 0;
  }
  ensureDialogLoop() {
    const ctrl = this.getOrCreateDialogControlClient();
    if (!this.dialogEnablePromise) {
      this.dialogEnablePromise = ctrl.send(this.sessionId, "set_dialog_interception", { enabled: true }).then(() => {
        return;
      }).catch(() => {
        return;
      });
    }
    if (!this.dialogLoopActive && !this.closed) {
      this.dialogLoopActive = true;
      const pollClient = new DaemonSocketClient(this.socketPath);
      this.dialogPollClient = pollClient;
      this.runDialogLoop(pollClient);
    }
    return this.dialogEnablePromise;
  }
  async runDialogLoop(pollClient) {
    try {
      await this.dialogEnablePromise;
    } catch {
      this.dialogLoopActive = false;
      pollClient.close();
      return;
    }
    while (this.dialogLoopActive && !this.closed && this.dialogPollClient === pollClient) {
      try {
        const resp = await pollClient.send(this.sessionId, "poll_dialog", {
          timeout_ms: 400
        });
        if (!this.dialogLoopActive || this.closed || this.dialogPollClient !== pollClient)
          break;
        const payload = resp.data?.payload;
        if (!payload || !payload.dialog_id)
          continue;
        const dialog = new DialogImpl(this.getOrCreateDialogControlClient(), this.sessionId, payload);
        const waiters = [...this.dialogWaiters];
        this.dialogWaiters = [];
        const hadWaiter = waiters.length > 0;
        for (const waiter of waiters) {
          waiter(dialog);
        }
        const onceFns = [...this.onceListeners.get("dialog") ?? []];
        if (onceFns.length > 0) {
          this.onceListeners.delete("dialog");
        }
        const persistentFns = [...this.listeners.get("dialog") ?? []];
        for (const fn of [...onceFns, ...persistentFns]) {
          try {
            await Promise.resolve(fn(dialog));
          } catch {}
        }
        await dialog.waitSettled();
        if (!hadWaiter && !dialog.isHandled()) {
          try {
            if (dialog.type() === "beforeunload") {
              await dialog.accept();
            } else {
              await dialog.dismiss();
            }
          } catch {}
        }
      } catch {
        break;
      }
    }
    if (this.dialogPollClient === pollClient) {
      this.dialogLoopActive = false;
      this.dialogPollClient = null;
    }
    pollClient.close();
  }
  consoleClient = null;
  consoleSeq = 0;
  consoleReady = Promise.resolve();
  consolePump = Promise.resolve();
  consoleTimer = null;
  consoleFlushing = false;
  networkClient = null;
  networkSeq = 0;
  networkReady = Promise.resolve();
  networkPump = Promise.resolve();
  networkTimer = null;
  networkFlushing = false;
  frameClient = null;
  frameSeq = 0;
  frameReady = Promise.resolve();
  framePump = Promise.resolve();
  frameTimer = null;
  frameFlushing = false;
  downloadFeed = null;
  hasDownloadConsumers() {
    return (this.listeners.get("download")?.length ?? 0) + (this.onceListeners.get("download")?.length ?? 0) > 0;
  }
  ensureDownloadFeed() {
    if (this.downloadFeed || this.closed)
      return;
    this.downloadFeed = new DownloadFeed(this.socketPath, this.sessionId, this, (d) => {
      this.emit("download", d);
      if (!this.hasDownloadConsumers())
        this.stopDownloadFeed();
    });
  }
  stopDownloadFeed() {
    this.downloadFeed?.stop();
    this.downloadFeed = null;
  }
  async readConsole(feed) {
    const resp = await feed.send(this.sessionId, "get_console", { errors_only: false, clear: false, limit: 1000 }, { privileged: true });
    const list = resp.data?.payload ?? [];
    return [...list].sort((a, b) => a.seq - b.seq);
  }
  syncSessionHook() {
    const hasConsole = this.consoleClient !== null;
    const hasNetwork = this.networkClient !== null;
    const hasWorkers = this.workerClient !== null;
    const hasFrames = this.frameClient !== null;
    if (!hasConsole && !hasNetwork && !hasWorkers && !hasFrames) {
      this.client.setSessionHook(this.sessionId, null);
      return;
    }
    this.client.setSessionHook(this.sessionId, {
      before: async () => {
        if (this.consoleClient)
          await this.consoleReady;
        if (this.networkClient)
          await this.networkReady;
        if (this.frameClient)
          await this.frameReady;
      },
      after: async () => {
        if (this.consoleClient)
          await this.flushConsole();
        if (this.networkClient)
          await this.flushNetwork();
        if (this.workerClient)
          await this.flushWorkers();
        if (this.frameClient)
          await this.flushFrames();
      }
    });
  }
  ensureConsoleFeed(fromStart = false) {
    if (this.consoleClient || this.closed)
      return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.consoleClient = feed;
    this.consoleReady = fromStart ? Promise.resolve() : this.readConsole(feed).then((list) => {
      for (const ev of list)
        this.consoleSeq = Math.max(this.consoleSeq, ev.seq);
    }).catch(() => {
      return;
    });
    this.syncSessionHook();
    this.consoleTimer = setInterval(() => {
      if (!this.consoleFlushing)
        this.flushConsole();
    }, 100);
    this.consoleTimer.unref?.();
    if (fromStart) {
      this.flushConsole();
    }
  }
  flushConsole() {
    const run = async () => {
      const feed = this.consoleClient;
      if (!feed || this.closed)
        return;
      this.consoleFlushing = true;
      try {
        await this.consoleReady;
        await this.deliverConsole(feed);
      } finally {
        this.consoleFlushing = false;
      }
    };
    this.consolePump = this.consolePump.then(run, run).catch(() => {
      return;
    });
    return this.consolePump;
  }
  async deliverConsole(feed) {
    {
      const list = await this.readConsole(feed);
      for (const ev of list) {
        if (ev.seq <= this.consoleSeq)
          continue;
        this.consoleSeq = ev.seq;
        const text = ev.kind.message ?? "";
        const type = ev.kind.type === "console_error" ? "error" : ev.kind.type === "console_warn" ? "warning" : ev.kind.type === "console_info" ? ev.kind.level || "log" : null;
        if (type) {
          const rawArgs = Array.isArray(ev.kind.args) ? ev.kind.args : [];
          const argHandles = rawArgs.map((a) => new JSHandleImpl(this, a.value, Boolean(a.unserializable), a.preview));
          const loc = ev.kind.location;
          const location = {
            url: typeof loc?.url === "string" ? loc.url : "",
            lineNumber: typeof loc?.line_number === "number" ? loc.line_number : 0,
            columnNumber: typeof loc?.column_number === "number" ? loc.column_number : 0
          };
          const message = {
            type: () => type,
            text: () => text,
            args: () => argHandles,
            location: () => ({ ...location }),
            page: () => this
          };
          this.emit("console", message);
        } else if (ev.kind.type === "uncaught_error") {
          this.emit("pageerror", pageErrorFrom(text));
        }
      }
    }
  }
  hasConsoleListeners() {
    return ["console", "pageerror"].some((e) => (this.listeners.get(e)?.length ?? 0) > 0 || (this.onceListeners.get(e)?.length ?? 0) > 0);
  }
  stopConsoleFeed() {
    if (this.consoleTimer)
      clearInterval(this.consoleTimer);
    this.consoleTimer = null;
    const feed = this.consoleClient;
    this.consoleClient = null;
    this.syncSessionHook();
    feed?.close();
  }
  async readNetwork(feed, sinceSeq) {
    const resp = await feed.send(this.sessionId, "get_network", {
      errors_only: false,
      clear: false,
      limit: 1000,
      since_seq: sinceSeq,
      include_started: true
    }, { privileged: true });
    const list = resp.data?.payload ?? [];
    return [...list].sort((a, b) => a.seq - b.seq);
  }
  ensureNetworkFeed(fromStart = false) {
    if (this.networkClient || this.closed)
      return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.networkClient = feed;
    this.networkReady = fromStart ? Promise.resolve() : this.readNetwork(feed, this.networkSeq).then((list) => {
      for (const ev of list)
        this.networkSeq = Math.max(this.networkSeq, ev.seq);
    }).catch(() => {
      return;
    });
    this.syncSessionHook();
    this.networkTimer = setInterval(() => {
      if (!this.networkFlushing)
        this.flushNetwork();
    }, 100);
    this.networkTimer.unref?.();
    if (fromStart) {
      this.flushNetwork();
    }
  }
  flushNetwork() {
    const run = async () => {
      const feed = this.networkClient;
      if (!feed || this.closed)
        return;
      this.networkFlushing = true;
      try {
        await this.networkReady;
        await this.deliverNetwork(feed);
      } finally {
        this.networkFlushing = false;
      }
    };
    this.networkPump = this.networkPump.then(run, run).catch(() => {
      return;
    });
    return this.networkPump;
  }
  async deliverNetwork(feed) {
    const list = await this.readNetwork(feed, this.networkSeq);
    for (const ev of list) {
      if (ev.seq <= this.networkSeq)
        continue;
      this.networkSeq = ev.seq;
      const k = ev.kind;
      const reqUrl = String(k.url ?? "");
      if (!reqUrl)
        continue;
      if (k.type === "request_started") {
        const reqObj = this.makeStartedRequest(reqUrl, ev.seq, k);
        this.emit("request", reqObj);
      } else if (k.type === "http_request" || k.type === "http_failure") {
        const status = Number(k.status ?? 0);
        const resObj = this.makeNetworkResponse(reqUrl, status, k);
        const reqObj = resObj.request();
        this.emit("response", resObj);
        this.emit("requestfinished", reqObj);
      } else if (k.type === "request_failed") {
        const method = String(k.method ?? "GET");
        const reqHeaders = headerRecord(k.request_headers);
        const errorText = String(k.error_text ?? "failed");
        const reqObj = makeRequest({
          url: () => reqUrl,
          method: () => method,
          headers: () => reqHeaders,
          postData: () => typeof k.post_data === "string" ? k.post_data : null,
          resourceType: () => "fetch",
          response: async () => null,
          failure: () => ({ errorText })
        });
        this.emit("requestfailed", reqObj);
      }
    }
  }
  hasNetworkListeners() {
    return ["request", "response", "requestfinished", "requestfailed"].some((e) => (this.listeners.get(e)?.length ?? 0) > 0 || (this.onceListeners.get(e)?.length ?? 0) > 0);
  }
  stopNetworkFeed() {
    if (this.networkTimer)
      clearInterval(this.networkTimer);
    this.networkTimer = null;
    const feed = this.networkClient;
    this.networkClient = null;
    this.syncSessionHook();
    feed?.close();
  }
  async readFrameEvents(feed, sinceSeq) {
    const resp = await feed.send(this.sessionId, "get_frame_events", { since_seq: sinceSeq }, { privileged: true });
    const list = resp.data?.payload ?? [];
    return [...list].sort((a, b) => a.seq - b.seq);
  }
  ensureFrameFeed(fromStart = false) {
    if (this.frameClient || this.closed)
      return;
    const feed = new DaemonSocketClient(this.socketPath);
    this.frameClient = feed;
    this.frameReady = fromStart ? Promise.resolve() : this.readFrameEvents(feed, this.frameSeq).then(async (list) => {
      const tree = this.frameTreeOf();
      for (const ev of list) {
        this.frameSeq = Math.max(this.frameSeq, ev.seq);
        tree.applyEvent(ev.kind);
      }
      const snapResp = await feed.send(this.sessionId, "list_frames", {}, { privileged: true }).catch(() => null);
      const snap = snapResp?.data?.payload;
      if (Array.isArray(snap) && snap.length > 0) {
        tree.applySnapshot(snap);
      }
    }).catch(() => {
      return;
    });
    this.syncSessionHook();
    this.frameTimer = setInterval(() => {
      if (!this.frameFlushing)
        this.flushFrames();
    }, 100);
    this.frameTimer.unref?.();
    if (fromStart) {
      this.flushFrames();
    }
  }
  flushFrames() {
    const run = async () => {
      const feed = this.frameClient;
      if (!feed || this.closed)
        return;
      this.frameFlushing = true;
      try {
        await this.frameReady;
        await this.deliverFrames(feed);
      } finally {
        this.frameFlushing = false;
      }
    };
    this.framePump = this.framePump.then(run, run).catch(() => {
      return;
    });
    return this.framePump;
  }
  async deliverFrames(feed) {
    const list = await this.readFrameEvents(feed, this.frameSeq);
    const tree = this.frameTreeOf();
    for (const ev of list) {
      if (ev.seq <= this.frameSeq)
        continue;
      this.frameSeq = ev.seq;
      const emitted = tree.applyEvent(ev.kind);
      if (emitted) {
        this.emit(emitted.event, emitted.frame);
      }
    }
  }
  hasFrameListeners() {
    return ["frameattached", "framenavigated", "framedetached"].some((e) => (this.listeners.get(e)?.length ?? 0) > 0 || (this.onceListeners.get(e)?.length ?? 0) > 0);
  }
  stopFrameFeed() {
    if (this.frameTimer)
      clearInterval(this.frameTimer);
    this.frameTimer = null;
    const feed = this.frameClient;
    this.frameClient = null;
    this.syncSessionHook();
    feed?.close();
  }
  emit(event, ...args) {
    const onceFns = [...this.onceListeners.get(event) ?? []];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
      if ((event === "console" || event === "pageerror") && !this.hasConsoleListeners()) {
        this.stopConsoleFeed();
      }
      if ((event === "request" || event === "response" || event === "requestfinished" || event === "requestfailed") && !this.hasNetworkListeners()) {
        this.stopNetworkFeed();
      }
      if ((event === "frameattached" || event === "framenavigated" || event === "framedetached") && !this.hasFrameListeners()) {
        this.stopFrameFeed();
      }
    }
    const persistentFns = [...this.listeners.get(event) ?? []];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        fn(...args);
      } catch {}
    }
  }
  async syncTelemetryWatermark() {
    try {
      const resp = await this.client.send(this.sessionId, "get_network", {
        errors_only: false,
        clear: false,
        limit: 200
      });
      const list = resp.data?.payload ?? [];
      let maxSeq = 0;
      for (const ev of list) {
        if (typeof ev.seq === "number" && ev.seq > maxSeq) {
          maxSeq = ev.seq;
        }
      }
      this.lastWaitResponseSeq = maxSeq;
      this.lastWaitRequestSeq = maxSeq;
      this.claimedResponseSeqs.clear();
      this.claimedRequestSeqs.clear();
    } catch {}
  }
  get defaultTimeout() {
    return this.resolveActionTimeout();
  }
  get navigationTimeout() {
    return this.resolveNavigationTimeoutRaw();
  }
  setDefaultTimeout(timeout) {
    this.defaultTimeoutOverride = timeout;
  }
  setDefaultNavigationTimeout(timeout) {
    this.defaultNavigationTimeoutOverride = timeout;
  }
  hasExplicitActionTimeout() {
    if (this.defaultTimeoutOverride !== undefined)
      return true;
    if (this.browserContext && this.browserContext.getDefaultTimeoutOverride() !== undefined) {
      return true;
    }
    return this.initialActionTimeout !== undefined;
  }
  resolveActionTimeout(override, fallback = DEFAULT_ACTION_TIMEOUT_MS) {
    if (override !== undefined)
      return override;
    if (this.defaultTimeoutOverride !== undefined)
      return this.defaultTimeoutOverride;
    if (this.browserContext) {
      const ctxTimeout = this.browserContext.getDefaultTimeoutOverride();
      if (ctxTimeout !== undefined)
        return ctxTimeout;
    } else if (this.initialActionTimeout !== undefined) {
      return this.initialActionTimeout;
    }
    return fallback;
  }
  resolveNavigationTimeoutRaw(override) {
    if (override !== undefined)
      return override;
    if (this.defaultNavigationTimeoutOverride !== undefined) {
      return this.defaultNavigationTimeoutOverride;
    }
    if (this.defaultTimeoutOverride !== undefined) {
      return this.defaultTimeoutOverride;
    }
    if (this.browserContext) {
      const ctxNav = this.browserContext.getDefaultNavigationTimeoutOverride();
      if (ctxNav !== undefined)
        return ctxNav;
      const ctxDefault = this.browserContext.getDefaultTimeoutOverride();
      if (ctxDefault !== undefined)
        return ctxDefault;
    } else {
      if (this.initialNavigationTimeout !== undefined)
        return this.initialNavigationTimeout;
      if (this.initialActionTimeout !== undefined)
        return this.initialActionTimeout;
    }
    return DEFAULT_NAVIGATION_TIMEOUT_MS;
  }
  resolveNavTimeout(override) {
    const raw = this.resolveNavigationTimeoutRaw(override);
    return raw === 0 ? 300000 : raw;
  }
  resolveUrl(target) {
    if (!this.baseURL)
      return target;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(target))
      return target;
    return new URL(target, this.baseURL).toString();
  }
  targetLocator(selector, options) {
    const loc = this.locator(selector);
    return options?.strict ? loc : loc.first();
  }
  async fill(selector, value, options) {
    await this.targetLocator(selector, options).fill(value, options);
  }
  async click(selector, options) {
    await this.targetLocator(selector, options).click(options);
  }
  async dblclick(selector, options) {
    await this.targetLocator(selector, options).dblclick(options);
  }
  async focus(selector, options) {
    await this.targetLocator(selector, options).focus(options);
  }
  async hover(selector, options) {
    await this.targetLocator(selector, options).hover(options);
  }
  async press(selector, key, options) {
    await this.targetLocator(selector, options).press(key, options);
  }
  async check(selector, options) {
    await this.targetLocator(selector, options).check(options);
  }
  async uncheck(selector, options) {
    await this.targetLocator(selector, options).uncheck(options);
  }
  async selectOption(selector, values, options) {
    return this.targetLocator(selector, options).selectOption(values === null ? [] : values, options);
  }
  async setInputFiles(selector, files, options) {
    await this.targetLocator(selector, options).setInputFiles(files, options);
  }
  async textContent(selector, options) {
    return this.targetLocator(selector, options).textContent(options);
  }
  async innerText(selector, options) {
    return this.targetLocator(selector, options).innerText(options);
  }
  async innerHTML(selector, options) {
    return this.targetLocator(selector, options).innerHTML(options);
  }
  async getAttribute(selector, name, options) {
    return this.targetLocator(selector, options).getAttribute(name, options);
  }
  async inputValue(selector, options) {
    return this.targetLocator(selector, options).inputValue(options);
  }
  async isVisible(selector, options) {
    return this.targetLocator(selector, options).isVisible(options);
  }
  async isHidden(selector, options) {
    return this.targetLocator(selector, options).isHidden(options);
  }
  async isEnabled(selector, options) {
    return this.targetLocator(selector, options).isEnabled(options);
  }
  async isDisabled(selector, options) {
    return this.targetLocator(selector, options).isDisabled(options);
  }
  async isChecked(selector, options) {
    return this.targetLocator(selector, options).isChecked(options);
  }
  async isEditable(selector, options) {
    return this.targetLocator(selector, options).isEditable(options);
  }
  navigationWaitUntil(waitUntil) {
    const effective = waitUntil ?? (this.settleMode === "navigation" ? "load" : "smart");
    return effective === "load" || effective === "domcontentloaded" || effective === "commit" ? { wait_until: effective } : {};
  }
  async goto(url, options) {
    await this.waitDialogReady();
    await this.syncTelemetryWatermark();
    const resolved = this.resolveUrl(url);
    const resp = await this.client.send(this.sessionId, "open", {
      url: resolved,
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil)
    });
    const cap = resp.data?.payload;
    if (cap?.url) {
      this.currentUrl = cap.url;
    } else {
      this.currentUrl = resolved;
    }
    await this.refreshFramesAfterNavigation();
    return this.makeDocumentResponse(cap?.http_status);
  }
  async reload(options) {
    const resp = await this.client.send(this.sessionId, "navigate_history", {
      direction: "reload",
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil)
    });
    const cap = resp.data?.payload;
    if (cap?.url)
      this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    return this.makeDocumentResponse(cap?.http_status);
  }
  async goBack(options) {
    const resp = await this.client.send(this.sessionId, "navigate_history", {
      direction: "back",
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil()
    });
    const cap = resp.data?.payload;
    if (cap?.url)
      this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    return null;
  }
  async goForward(options) {
    const resp = await this.client.send(this.sessionId, "navigate_history", {
      direction: "forward",
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil()
    });
    const cap = resp.data?.payload;
    if (cap?.url)
      this.currentUrl = cap.url;
    await this.refreshFramesAfterNavigation();
    return null;
  }
  url() {
    return this.currentUrl;
  }
  async title() {
    const resp = await this.client.send(this.sessionId, "locator_query", {
      query: { query: "page_title" }
    });
    return String(resp.data?.payload ?? "");
  }
  async content() {
    const resp = await this.client.send(this.sessionId, "locator_query", {
      query: { query: "page_content" }
    });
    return String(resp.data?.payload ?? "");
  }
  async setContent(html, options) {
    await this.waitDialogReady();
    await this.syncTelemetryWatermark();
    await this.client.send(this.sessionId, "set_content", {
      html,
      timeout_ms: this.resolveNavTimeout(options?.timeout),
      ...this.navigationWaitUntil(options?.waitUntil)
    });
    await this.refreshFramesAfterNavigation();
  }
  async setViewportSize(size) {
    await this.client.send(this.sessionId, "set_viewport", {
      width: size.width,
      height: size.height
    });
    this.viewport = { width: Math.max(1, size.width), height: Math.max(1, size.height) };
  }
  viewportSize() {
    return viewportOf(this.viewport);
  }
  async evaluate(fn, arg) {
    if (arg !== undefined && containsJSHandle(arg)) {
      return await evalWithHandlesOnHost(this.handleHost(), fn, arg);
    }
    await this.waitDialogReady();
    const wrapBox = typeof fn === "function" || arg !== undefined;
    const rawExpr = typeof fn === "function" ? `(${normalizeFnSource3(fn.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ""})` : arg !== undefined ? `(${fn})(${serializeEvaluateArg(arg)})` : fn;
    const expression = wrapBox ? `(async () => { const __v = await (${rawExpr}); return __v === undefined ? { __pr_undef: 1 } : { __pr_val: __v }; })()` : rawExpr;
    const resp = await this.client.send(this.sessionId, "eval", { expression });
    try {
      const uResp = await this.client.send(this.sessionId, "locator_query", {
        query: { query: "page_url" }
      });
      if (uResp.data?.payload) {
        this.currentUrl = String(uResp.data.payload);
      }
    } catch {}
    const rawPayload = resp.data?.payload;
    if (wrapBox && rawPayload && typeof rawPayload === "object") {
      if ("__pr_undef" in rawPayload) {
        return;
      }
      if ("__pr_val" in rawPayload) {
        return rawPayload.__pr_val;
      }
    }
    return rawPayload;
  }
  async evaluateHandle(pageFunction, arg) {
    return evalHandleOnHost(this.handleHost(), pageFunction, arg);
  }
  async $(selector) {
    return queryHandleOnHost(this.handleHost(), selector);
  }
  async $$(selector) {
    return queryHandlesOnHost(this.handleHost(), selector);
  }
  async $eval(selector, pageFunction, arg) {
    return dollarEvalOnHost(this.handleHost(), selector, pageFunction, arg);
  }
  async $$eval(selector, pageFunction, arg) {
    return doubleDollarEvalOnHost(this.handleHost(), selector, pageFunction, arg);
  }
  async waitForSelector(selector, options) {
    return waitForSelectorOnHost(this.handleHost(), selector, options);
  }
  async waitForFunction(pageFunction, arg, options) {
    const polling = options?.polling ?? "raf";
    if (polling !== "raf") {
      if (typeof polling !== "number" || !Number.isFinite(polling) || polling <= 0) {
        throw new Error(typeof polling === "number" ? `Cannot poll with non-positive interval: ${polling}` : `Unknown polling option: ${String(polling)}`);
      }
    }
    const rawTimeout = options?.timeout ?? this.defaultTimeout;
    const hasTimeout = rawTimeout !== 0;
    const timeoutLabel = Math.max(0, rawTimeout);
    const deadline = hasTimeout ? Date.now() + timeoutLabel : Infinity;
    const intervalMs = polling === "raf" ? 16 : polling;
    const rawExpr = typeof pageFunction === "function" ? `(${normalizeFnSource3(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ""})` : arg !== undefined ? `(${pageFunction})(${serializeEvaluateArg(arg)})` : pageFunction;
    const expression = `(async () => {
  const __v = await (
${rawExpr}
  );
  if (!__v) return { __pr_done: false };
  try {
    const __s = JSON.stringify(__v);
    if (__s === undefined) return { __pr_done: true, __pr_unserializable: true };
    return { __pr_done: true, __pr_val: JSON.parse(__s) };
  } catch {
    return { __pr_done: true, __pr_unserializable: true };
  }
})()`;
    await this.waitDialogReady();
    while (true) {
      if (this.closed) {
        throw new Error("page.waitForFunction: Target page, context or browser has been closed");
      }
      const remaining = hasTimeout ? deadline - Date.now() : undefined;
      if (remaining !== undefined && remaining <= 0) {
        break;
      }
      try {
        const resp = await this.client.send(this.sessionId, "eval", {
          expression,
          ...remaining !== undefined ? { timeout_ms: Math.max(1, Math.ceil(remaining)) } : {}
        });
        const payload = resp.data?.payload;
        if (payload && typeof payload === "object" && payload.__pr_done) {
          return new JSHandleImpl(this, payload.__pr_val, !!payload.__pr_unserializable);
        }
      } catch (err) {
        if (this.closed) {
          throw new Error("page.waitForFunction: Target page, context or browser has been closed");
        }
        if (isTestAbortedError(err)) {
          throw err;
        }
        if (hasTimeout && (Date.now() >= deadline || err instanceof Error && err.message.includes("evaluation did not finish within"))) {
          break;
        }
        if (isNavInterruptedError(err)) {
          const left = hasTimeout ? deadline - Date.now() : 25;
          if (hasTimeout && left <= 0)
            break;
          await abortableDelay(Math.min(25, Math.max(1, left)));
          continue;
        }
        throw err;
      }
      const left = hasTimeout ? deadline - Date.now() : intervalMs;
      if (hasTimeout && left <= 0) {
        break;
      }
      await abortableDelay(hasTimeout ? Math.min(intervalMs, left) : intervalMs);
    }
    throw new Error(`page.waitForFunction: Timeout ${timeoutLabel}ms exceeded.`);
  }
  async addInitScript(script, arg) {
    const resolved = await resolveInitScriptSource(script, arg);
    await this.client.send(this.sessionId, "context_add_init_script", {
      script: resolved,
      page_only: true
    });
  }
  hasExposedBinding(name) {
    return this.exposedBindings.has(name);
  }
  async exposeFunction(name, callback) {
    if (typeof callback !== "function") {
      throw new Error("page.exposeFunction: callback must be a function");
    }
    await this.exposeBinding(name, (_source, ...args) => callback(...args));
  }
  async exposeBinding(name, callback, options) {
    if (!name || typeof name !== "string") {
      throw new Error("page.exposeBinding: name must be a non-empty string");
    }
    if (typeof callback !== "function") {
      throw new Error("page.exposeBinding: callback must be a function");
    }
    if (this.exposedBindings.has(name)) {
      throw new Error(`Function "${name}" has been already registered`);
    }
    if (this.browserContext?.hasExposedBinding(name)) {
      throw new Error(`Function "${name}" has been already registered in the browser context`);
    }
    await this.registerExposedBinding(name, callback, !!options?.handle, false);
  }
  async registerExposedBinding(name, callback, needsHandle, fromContext) {
    this.exposedBindings.set(name, { callback, needsHandle, fromContext });
    try {
      await this.client.send(this.sessionId, "expose_binding", { name });
    } catch (err) {
      this.exposedBindings.delete(name);
      throw err;
    }
    this.ensureBindingLoop();
  }
  unregisterExposedBindingLocal(name) {
    this.exposedBindings.delete(name);
  }
  getOrCreateBindingControlClient() {
    if (!this.bindingControlClient) {
      this.bindingControlClient = new DaemonSocketClient(this.socketPath);
    }
    return this.bindingControlClient;
  }
  ensureBindingLoop() {
    if (!this.bindingLoopActive && !this.closed) {
      this.bindingLoopActive = true;
      const pollClient = new DaemonSocketClient(this.socketPath);
      this.bindingPollClient = pollClient;
      this.runBindingLoop(pollClient);
    }
  }
  stopBindingLoop() {
    this.bindingLoopActive = false;
    const bp = this.bindingPollClient;
    this.bindingPollClient = null;
    bp?.close();
    const bc = this.bindingControlClient;
    this.bindingControlClient = null;
    bc?.close();
  }
  async runBindingLoop(pollClient) {
    while (this.bindingLoopActive && !this.closed && this.bindingPollClient === pollClient) {
      try {
        const resp = await pollClient.send(this.sessionId, "poll_exposed_binding", {
          timeout_ms: 400
        });
        if (!this.bindingLoopActive || this.closed || this.bindingPollClient !== pollClient) {
          break;
        }
        const payload = resp.data?.payload;
        if (!payload || !payload.call_id)
          continue;
        this.handleExposedBindingCall(payload);
      } catch (err) {
        if (!this.bindingLoopActive || this.closed || this.bindingPollClient !== pollClient) {
          break;
        }
        const msg = err instanceof Error ? err.message : String(err);
        if (/SessionNotFound|closed|aborted|ECONNREFUSED|ENOENT/i.test(msg)) {
          break;
        }
        await new Promise((r) => setTimeout(r, 50));
      }
    }
    if (this.bindingPollClient === pollClient) {
      this.bindingLoopActive = false;
      this.bindingPollClient = null;
    }
    pollClient.close();
  }
  async resolveBindingFrame(isMainFrame, frameUrl, frameName) {
    if (isMainFrame)
      return this.mainFrame();
    const matchIn = (all) => {
      if (frameName) {
        const byName = all.find((f) => f !== this.mainFrame() && f.name() === frameName);
        if (byName)
          return byName;
      }
      if (frameUrl) {
        const byUrl = all.find((f) => f !== this.mainFrame() && f.url() === frameUrl);
        if (byUrl)
          return byUrl;
      }
      return;
    };
    const cached = matchIn(this.frames());
    if (cached)
      return cached;
    await this.frameTreeOf().refresh().catch(() => {
      return;
    });
    return matchIn(this.frames()) ?? this.mainFrame();
  }
  async handleExposedBindingCall(payload) {
    const ctrl = this.getOrCreateBindingControlClient();
    const entry = this.exposedBindings.get(payload.name);
    if (!entry) {
      await ctrl.send(this.sessionId, "resolve_exposed_binding", {
        call_id: payload.call_id,
        has_result: false,
        error: `Function "${payload.name}" is not registered`
      }).catch(() => {
        return;
      });
      return;
    }
    const rawArgs = Array.isArray(payload.args) ? payload.args : [];
    const decodedArgs = rawArgs.map((v) => {
      if (v !== null && typeof v === "object" && !Array.isArray(v) && v.__pr_undef === true && Object.keys(v).length === 1) {
        return;
      }
      return v;
    });
    const frame = await this.resolveBindingFrame(payload.is_main_frame !== false, payload.frame_url, payload.frame_name);
    const source = {
      context: this.browserContext,
      page: this,
      frame
    };
    try {
      let result;
      if (entry.needsHandle) {
        if (decodedArgs.length > 1) {
          throw new Error(`exposeBindingHandle supports a single argument, ${decodedArgs.length} received`);
        }
        const handle = new JSHandleImpl(this, decodedArgs[0]);
        result = await Promise.resolve(entry.callback(source, handle));
      } else {
        result = await Promise.resolve(entry.callback(source, ...decodedArgs));
      }
      if (result === undefined) {
        await ctrl.send(this.sessionId, "resolve_exposed_binding", {
          call_id: payload.call_id,
          has_result: false
        }).catch(() => {
          return;
        });
      } else {
        await ctrl.send(this.sessionId, "resolve_exposed_binding", {
          call_id: payload.call_id,
          has_result: true,
          result
        });
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      const stack = err instanceof Error ? err.stack : undefined;
      await ctrl.send(this.sessionId, "resolve_exposed_binding", {
        call_id: payload.call_id,
        has_result: false,
        error: message,
        ...stack ? { error_stack: stack } : {}
      }).catch(() => {
        return;
      });
    }
  }
  async addScriptTag(options) {
    if (!options || typeof options.url !== "string" && typeof options.path !== "string" && typeof options.content !== "string") {
      throw new Error("page.addScriptTag: Provide an object with a `url`, `path` or `content` property");
    }
    if (typeof options.url === "string") {
      const result = await this.evaluate(async ({ url, type, id }) => {
        const script = document.createElement("script");
        if (type)
          script.type = type;
        if (id)
          script.id = id;
        script.src = url;
        return await new Promise((resolve) => {
          script.addEventListener("load", () => resolve({ ok: true }), { once: true });
          script.addEventListener("error", () => resolve({ ok: false, error: `Loading script from ${url} failed` }), { once: true });
          (document.head || document.documentElement).appendChild(script);
        });
      }, { url: options.url, type: options.type, id: options.id });
      if (!result.ok) {
        throw new Error(`page.addScriptTag: ${result.error}`);
      }
      return;
    }
    let content = options.content ?? "";
    if (typeof options.path === "string") {
      const absPath = path7.resolve(options.path);
      const raw = await fs8.readFile(absPath, "utf8");
      content = `${raw}
//# sourceURL=${options.path.replace(/\n/g, "")}`;
    }
    await this.evaluate(async ({ content: code, type, id }) => {
      const script = document.createElement("script");
      if (type)
        script.type = type;
      if (id)
        script.id = id;
      script.text = code;
      (document.head || document.documentElement).appendChild(script);
      if (type === "module") {
        await new Promise((resolve) => setTimeout(resolve, 0));
      }
    }, { content, type: options.type, id: options.id });
  }
  async addStyleTag(options) {
    if (!options || typeof options.url !== "string" && typeof options.path !== "string" && typeof options.content !== "string") {
      throw new Error("page.addStyleTag: Provide an object with a `url`, `path` or `content` property");
    }
    if (typeof options.url === "string") {
      const result = await this.evaluate(async ({ url }) => {
        const link = document.createElement("link");
        link.rel = "stylesheet";
        link.href = url;
        return await new Promise((resolve) => {
          link.addEventListener("load", () => resolve({ ok: true }), { once: true });
          link.addEventListener("error", () => resolve({ ok: false, error: `Loading style from ${url} failed` }), { once: true });
          (document.head || document.documentElement).appendChild(link);
        });
      }, { url: options.url });
      if (!result.ok) {
        throw new Error(`page.addStyleTag: ${result.error}`);
      }
      return;
    }
    let content = options.content ?? "";
    if (typeof options.path === "string") {
      const absPath = path7.resolve(options.path);
      const raw = await fs8.readFile(absPath, "utf8");
      content = `${raw}
/*# sourceURL=${options.path.replace(/\n/g, "")} */`;
    }
    const result = await this.evaluate(async ({ content: css }) => {
      const style = document.createElement("style");
      style.type = "text/css";
      style.appendChild(document.createTextNode(css));
      return await new Promise((resolve) => {
        style.addEventListener("load", () => resolve({ ok: true }), { once: true });
        style.addEventListener("error", () => resolve({ ok: false, error: "Failed to load style tag" }), { once: true });
        (document.head || document.documentElement).appendChild(style);
      });
    }, { content });
    if (!result.ok) {
      throw new Error(`page.addStyleTag: ${result.error}`);
    }
  }
  isFatalPollError(err) {
    if (isTestAbortedError(err) || this.closed)
      return true;
    const msg = err instanceof Error ? err.message : String(err);
    return msg.includes("DaemonSocketClient is closed") || msg.includes("SESSION_NOT_FOUND") || msg.includes("Target closed") || msg.includes("Session closed");
  }
  async waitForURL(url, options) {
    const timeout = this.resolveNavTimeout(options?.timeout);
    const matcher = typeof url === "function" ? (cur) => {
      try {
        return Boolean(url(new URL(cur)));
      } catch {
        return false;
      }
    } : url instanceof RegExp ? (() => {
      const re = new RegExp(url.source, url.flags.replace(/g/g, ""));
      return (cur) => re.test(cur);
    })() : (() => {
      const re = globToRegex2(this.resolveUrl(url));
      return (cur) => re.test(cur);
    })();
    const start = Date.now();
    let lastUrl = this.currentUrl;
    while (true) {
      if (this.closed) {
        throw new Error("waitForURL: page was closed");
      }
      const remaining = Math.max(1, timeout - (Date.now() - start));
      try {
        const resp = await this.client.send(this.sessionId, "locator_query", {
          query: { query: "page_url" },
          timeout_ms: Math.min(5000, remaining)
        });
        const cur = String(resp.data?.payload ?? "");
        this.currentUrl = cur;
        lastUrl = cur;
        if (matcher(cur))
          return;
      } catch (err) {
        if (this.isFatalPollError(err))
          throw err;
      }
      const left = timeout - (Date.now() - start);
      if (left <= 0) {
        throw new Error(`waitForURL timed out after ${timeout}ms (last URL: ${lastUrl})`);
      }
      await abortableDelay(Math.min(30, left));
    }
  }
  async waitForNavigation(options) {
    const timeout = this.resolveNavTimeout(options?.timeout);
    const waitUntil = options?.waitUntil ?? "load";
    const start = Date.now();
    const awaitLoadIfNeeded = async () => {
      if (waitUntil !== "commit") {
        const remaining = Math.max(100, timeout - (Date.now() - start));
        await this.waitForLoadState(waitUntil, { timeout: remaining });
      }
    };
    if (options?.url !== undefined) {
      await this.waitForURL(options.url, { timeout });
      await awaitLoadIfNeeded();
      return null;
    }
    let startUrl = this.currentUrl;
    if (!startUrl) {
      try {
        const initResp = await this.client.send(this.sessionId, "locator_query", {
          query: { query: "page_url" },
          timeout_ms: Math.min(5000, timeout)
        });
        if (initResp.data?.payload) {
          startUrl = String(initResp.data.payload);
          this.currentUrl = startUrl;
        }
      } catch (err) {
        if (this.isFatalPollError(err))
          throw err;
      }
    }
    while (true) {
      if (this.closed) {
        throw new Error("waitForNavigation: page was closed");
      }
      const remaining = Math.max(1, timeout - (Date.now() - start));
      try {
        const resp = await this.client.send(this.sessionId, "locator_query", {
          query: { query: "page_url" },
          timeout_ms: Math.min(5000, remaining)
        });
        const cur = String(resp.data?.payload ?? "");
        this.currentUrl = cur;
        if (cur && cur !== startUrl) {
          await awaitLoadIfNeeded();
          return null;
        }
      } catch (err) {
        if (this.isFatalPollError(err))
          throw err;
      }
      const left = timeout - (Date.now() - start);
      if (left <= 0) {
        throw new Error(`waitForNavigation timed out after ${timeout}ms`);
      }
      await abortableDelay(Math.min(30, left));
    }
  }
  async waitForTimeout(timeout) {
    await abortableDelay(timeout);
  }
  async pause() {
    if (this.closed)
      return;
    const pwDebugRaw = process.env.PWDEBUG?.trim();
    const pwDebug = Boolean(pwDebugRaw && pwDebugRaw !== "0" && pwDebugRaw.toLowerCase() !== "false");
    const pauseFile = process.env.PLAYRIGHT_PAUSE_FILE?.trim() || "";
    const isHeaded = process.env.PLAYRIGHT_HEADED === "1";
    const hasTty = Boolean(process.stdin && process.stdin.isTTY);
    const isCi = Boolean(process.env.CI && process.env.CI !== "0" && process.env.CI.toLowerCase() !== "false");
    const shouldPause = pwDebug || Boolean(pauseFile) || isHeaded && hasTty && !isCi;
    if (!shouldPause) {
      process.stderr.write(`[playright] page.pause() skipped in non-interactive headless mode (run with --debug or PWDEBUG=1 to pause)
`);
      return;
    }
    const url = this.url();
    const hints = [];
    if (hasTty)
      hints.push("press ENTER in this terminal");
    if (isHeaded)
      hints.push('click "Resume" in the browser');
    if (pauseFile)
      hints.push(`create "${pauseFile}"`);
    const hintText = hints.length > 0 ? hints.join(", or ") : "press Ctrl+C to abort";
    process.stderr.write(`[playright] Paused at ${url} — ${hintText} to resume.
`);
    if (pauseFile && fsSync2.existsSync(pauseFile)) {
      process.stderr.write(`[playright] Resuming execution (resume signal file present).
`);
      return;
    }
    let bannerInjected = false;
    if (isHeaded || pwDebug) {
      try {
        bannerInjected = await this.evaluate(`(() => {
            window.__playrightPauseResumed = false;
            const existing = document.getElementById('__playright_pause_banner__');
            if (existing) existing.remove();
            if (!document.body) return false;
            const bar = document.createElement('div');
            bar.id = '__playright_pause_banner__';
            bar.setAttribute(
              'style',
              'position:fixed;top:12px;right:12px;z-index:2147483647;display:flex;align-items:center;gap:10px;' +
              'padding:8px 12px;border-radius:999px;background:#0b1120;color:#f8fafc;' +
              'border:1px solid #10b981;box-shadow:0 8px 24px rgba(0,0,0,0.45);' +
              'font:600 12px/1 ui-sans-serif,-apple-system,BlinkMacSystemFont,sans-serif;'
            );
            const label = document.createElement('span');
            label.textContent = 'PlayRight Paused';
            const btn = document.createElement('button');
            btn.type = 'button';
            btn.textContent = 'Resume';
            btn.setAttribute(
              'style',
              'cursor:pointer;border:none;border-radius:999px;padding:5px 12px;' +
              'background:#10b981;color:#042f2e;font:700 12px/1 ui-sans-serif,sans-serif;'
            );
            btn.addEventListener('click', () => {
              window.__playrightPauseResumed = true;
              bar.remove();
            });
            bar.appendChild(label);
            bar.appendChild(btn);
            document.body.appendChild(bar);
            return true;
          })()`);
      } catch {
        bannerInjected = false;
      }
    }
    if (!hasTty && !pauseFile && !bannerInjected) {
      process.stderr.write(`[playright] page.pause() skipped: no interactive resume channel available (no TTY, no PLAYRIGHT_PAUSE_FILE, and browser banner unavailable)
`);
      return;
    }
    let fileTimer = null;
    let bannerTimer = null;
    let onStdinData = null;
    let stdinResumed = false;
    const cleanup = () => {
      if (fileTimer) {
        clearInterval(fileTimer);
        fileTimer = null;
      }
      if (bannerTimer) {
        clearInterval(bannerTimer);
        bannerTimer = null;
      }
      if (onStdinData && process.stdin) {
        process.stdin.off("data", onStdinData);
        onStdinData = null;
      }
      if (stdinResumed && process.stdin) {
        process.stdin.pause();
        stdinResumed = false;
      }
    };
    try {
      await raceTestAbort(new Promise((resolve) => {
        let done = false;
        const finish = () => {
          if (done)
            return;
          done = true;
          cleanup();
          resolve();
        };
        if (pauseFile) {
          fileTimer = setInterval(() => {
            if (this.closed || fsSync2.existsSync(pauseFile)) {
              finish();
            }
          }, 50);
        }
        if (hasTty && process.stdin) {
          onStdinData = (chunk) => {
            const s = typeof chunk === "string" ? chunk : chunk.toString("utf8");
            if (s.includes(`
`) || s.includes("\r")) {
              finish();
            }
          };
          process.stdin.on("data", onStdinData);
          process.stdin.resume();
          stdinResumed = true;
        }
        if (bannerInjected) {
          let checking = false;
          bannerTimer = setInterval(() => {
            if (done || checking)
              return;
            if (this.closed) {
              finish();
              return;
            }
            checking = true;
            this.evaluate("Boolean(window.__playrightPauseResumed)").then((resumed) => {
              if (resumed)
                finish();
            }).catch(() => {
              if (this.closed)
                finish();
            }).finally(() => {
              checking = false;
            });
          }, 250);
        }
      }));
    } finally {
      cleanup();
      if (bannerInjected && !this.closed) {
        await this.evaluate(`(() => { const el = document.getElementById('__playright_pause_banner__'); if (el) el.remove(); })()`).catch(() => {
          return;
        });
      }
      process.stderr.write(`[playright] Resuming execution.
`);
    }
  }
  async waitForLoadState(state = "load", options) {
    await this.waitDialogReady();
    await this.client.send(this.sessionId, "wait_for_load_state", {
      state,
      timeout_ms: this.resolveNavTimeout(options?.timeout)
    });
  }
  async emulateMedia(options = {}) {
    const wire = (v) => v === null ? "null" : v;
    await this.client.send(this.sessionId, "emulate_media", {
      media: wire(options.media),
      color_scheme: wire(options.colorScheme),
      reduced_motion: wire(options.reducedMotion),
      forced_colors: wire(options.forcedColors),
      contrast: wire(options.contrast)
    });
  }
  makeStartedRequest(reqUrl, startedSeq, kind) {
    const method = String(kind.method ?? "GET");
    const reqHeaders = headerRecord(kind.request_headers);
    const requestId = typeof kind.request_id === "string" ? kind.request_id : undefined;
    const resourceType = typeof kind.resource_type === "string" && kind.resource_type ? kind.resource_type : "fetch";
    let responsePromise = null;
    const resolveResponse = () => {
      responsePromise ??= this.waitForRequestOutcome(startedSeq, reqUrl, method, requestId);
      return responsePromise;
    };
    return makeRequest({
      url: () => reqUrl,
      method: () => method,
      headers: () => reqHeaders,
      postData: () => typeof kind.post_data === "string" ? kind.post_data : null,
      resourceType: () => resourceType,
      response: resolveResponse,
      failure: () => null
    });
  }
  async waitForRequestOutcome(startedSeq, reqUrl, method, requestId) {
    const rawTimeout = this.defaultTimeout;
    const deadline = rawTimeout === 0 ? Infinity : Date.now() + rawTimeout;
    let cursor = startedSeq;
    while (!this.closed && Date.now() < deadline) {
      const resp = await this.client.send(this.sessionId, "get_network", {
        errors_only: false,
        clear: false,
        limit: 200,
        since_seq: cursor,
        include_started: false
      }, { privileged: true });
      const list = resp.data?.payload ?? [];
      for (const ev of list) {
        const seq = typeof ev.seq === "number" ? ev.seq : 0;
        if (seq > cursor)
          cursor = seq;
        const k = ev.kind;
        const evReqId = typeof k.request_id === "string" ? k.request_id : undefined;
        const idMatches = requestId !== undefined && evReqId !== undefined && evReqId === requestId;
        const urlMethodMatches = String(k.url ?? "") === reqUrl && String(k.method ?? "GET") === method;
        if (!idMatches && !urlMethodMatches)
          continue;
        if (k.type === "http_request" || k.type === "http_failure") {
          return this.makeNetworkResponse(String(k.url ?? reqUrl), Number(k.status ?? 0), k);
        }
        if (k.type === "request_failed") {
          return null;
        }
      }
      await this.waitForTimeout(30);
    }
    return null;
  }
  makeNetworkResponse(reqUrl, status, kind) {
    const requestId = typeof kind.request_id === "string" ? kind.request_id : undefined;
    const preview = kind.body_preview != null ? String(kind.body_preview) : undefined;
    let cached = null;
    const body = () => {
      cached ??= (async () => {
        if (requestId) {
          const resp = await this.client.send(this.sessionId, "response_body", {
            request_id: requestId
          });
          const payload = resp.data?.payload;
          return Buffer.from(payload?.body ?? "", payload?.base64 ? "base64" : "utf8");
        }
        if (preview !== undefined)
          return Buffer.from(preview, "utf8");
        throw new Error(`Response body for ${reqUrl} is not available on this engine.`);
      })();
      return cached;
    };
    const text = async () => Buffer.from(await body()).toString("utf8");
    const resHeaders = headerRecord(kind.response_headers);
    const method = String(kind.method ?? "GET");
    let resObj;
    const request = makeRequest({
      url: () => reqUrl,
      method: () => method,
      headers: () => headerRecord(kind.request_headers),
      postData: () => typeof kind.post_data === "string" ? kind.post_data : null,
      resourceType: () => "fetch",
      response: async () => resObj
    });
    resObj = {
      url: () => reqUrl,
      status: () => status,
      statusText: () => String(kind.status_text ?? ""),
      ok: () => status === 0 || status >= 200 && status < 300,
      headers: () => ({ ...resHeaders }),
      ...headerHelpers(() => resHeaders),
      request: () => request,
      body,
      text,
      json: async () => JSON.parse(await text())
    };
    return resObj;
  }
  makeDocumentResponse(reported) {
    const url = this.currentUrl;
    if (typeof reported !== "number" && !/^https?:/i.test(url))
      return null;
    const status = typeof reported === "number" ? reported : 200;
    const text = () => this.content();
    let docResponse;
    const request = makeRequest({
      url: () => url,
      method: () => "GET",
      headers: () => ({}),
      postData: () => null,
      resourceType: () => "document",
      response: async () => docResponse
    });
    docResponse = {
      url: () => url,
      status: () => status,
      statusText: () => "",
      ok: () => status >= 200 && status < 300,
      headers: () => ({}),
      ...headerHelpers(() => ({})),
      request: () => request,
      body: async () => Buffer.from(await text(), "utf8"),
      text,
      json: async () => {
        const html = await text();
        try {
          return JSON.parse(html);
        } catch {
          return JSON.parse(await this.evaluate(() => document.documentElement.innerText));
        }
      }
    };
    return docResponse;
  }
  async waitForResponse(predicate, options) {
    const timeout = this.resolveActionTimeout(options?.timeout, 15000);
    const startSeq = this.lastWaitResponseSeq;
    const start = Date.now();
    while (!this.closed && (timeout === 0 || Date.now() - start < timeout)) {
      const resp = await this.client.send(this.sessionId, "get_network", {
        errors_only: false,
        clear: false,
        limit: 200,
        since_seq: startSeq,
        include_started: false
      });
      const list = resp.data?.payload ?? [];
      for (let i = 0;i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === "number" ? ev.seq : 0;
        if (seq <= startSeq || this.claimedResponseSeqs.has(seq))
          continue;
        const k = ev.kind;
        if (k.type !== "http_request" && k.type !== "http_failure")
          continue;
        const reqUrl = String(k.url ?? "");
        if (!reqUrl)
          continue;
        const status = Number(k.status);
        const resObj = this.makeNetworkResponse(reqUrl, status, k);
        const matched = typeof predicate === "function" ? await predicate(resObj) : matchesUrlPattern(reqUrl, predicate);
        if (matched && !this.claimedResponseSeqs.has(seq)) {
          this.claimedResponseSeqs.add(seq);
          if (seq > this.lastWaitResponseSeq) {
            this.lastWaitResponseSeq = seq;
          }
          return resObj;
        }
      }
      await this.waitForTimeout(30);
    }
    throw new Error(`waitForResponse timed out after ${timeout}ms`);
  }
  async waitForRequest(predicate, options) {
    const timeout = this.resolveActionTimeout(options?.timeout, 15000);
    const startSeq = this.lastWaitRequestSeq;
    const start = Date.now();
    while (!this.closed && (timeout === 0 || Date.now() - start < timeout)) {
      const resp = await this.client.send(this.sessionId, "get_network", {
        errors_only: false,
        clear: false,
        limit: 200,
        since_seq: startSeq,
        include_started: true
      });
      const list = resp.data?.payload ?? [];
      for (let i = 0;i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === "number" ? ev.seq : 0;
        if (seq <= startSeq || this.claimedRequestSeqs.has(seq))
          continue;
        const k = ev.kind;
        if (k.type !== "request_started")
          continue;
        const reqUrl = String(k.url ?? "");
        if (!reqUrl)
          continue;
        const reqObj = this.makeStartedRequest(reqUrl, seq, k);
        const matched = typeof predicate === "function" ? await predicate(reqObj) : matchesUrlPattern(reqUrl, predicate);
        if (matched && !this.claimedRequestSeqs.has(seq)) {
          this.claimedRequestSeqs.add(seq);
          if (seq > this.lastWaitRequestSeq) {
            this.lastWaitRequestSeq = seq;
          }
          return reqObj;
        }
      }
      await this.waitForTimeout(30);
    }
    throw new Error(`waitForRequest timed out after ${timeout}ms`);
  }
  async flushNetworkNow() {
    if (this.networkClient && !this.closed) {
      await this.flushNetwork();
    }
  }
  async flushHarRecorders() {
    if (this.harRecorders.length === 0)
      return;
    const recorders = this.harRecorders.splice(0);
    for (const recorder of recorders) {
      await recorder.flush();
    }
  }
  async route(url, handler) {
    this.routes.push({
      matcher: url,
      cdpPattern: toCdpFetchPattern(url),
      handler
    });
    await this.syncFetchPatterns();
  }
  async routeFromHAR(har, options) {
    const pattern = options?.url ?? "**/*";
    if (options?.update) {
      const recorder = HarRecorder.fromRouteUpdateOptions(har, options, this.browserContext?.engineName);
      this.harRecorders.push(recorder);
      await this.route(pattern, (route, request) => recorder.handleUpdateRoute(route, request));
      return;
    }
    const router = await HarRouter.create(har, options);
    await this.route(pattern, (route, request) => router.handleRoute(route, request));
  }
  getOrCreateWsRouteManager() {
    if (!this.wsRouteManager) {
      this.wsRouteManager = new WsRouteManager(() => this.browserContext?.wsRouteEntries() ?? [], matchesUrlPattern);
    }
    return this.wsRouteManager;
  }
  async ensureWsRouteInstalled(skipInitScript = false) {
    if (this.wsRouteInstalled)
      return;
    this.wsRouteInstalled = true;
    const manager = this.getOrCreateWsRouteManager();
    try {
      if (!this.hasExposedBinding(WS_ROUTE_BINDING_NAME)) {
        await this.registerExposedBinding(WS_ROUTE_BINDING_NAME, (_source, action, payload) => manager.handleBridgeCall(action, payload ?? {}), false, false);
      }
      if (!skipInitScript) {
        await this.addInitScript(WS_ROUTE_INIT_SCRIPT);
      }
      await this.evaluate(WS_ROUTE_INIT_SCRIPT).catch(() => {
        return;
      });
    } catch (err) {
      this.wsRouteInstalled = false;
      throw err;
    }
  }
  async routeWebSocket(url, handler) {
    if (typeof handler !== "function") {
      throw new Error("page.routeWebSocket: handler must be a function");
    }
    this.getOrCreateWsRouteManager().addPageRoute({ matcher: url, handler });
    await this.ensureWsRouteInstalled(false);
  }
  async unroute(url, handler) {
    this.routes = this.routes.filter((r) => !sameUrlMatcher(r.matcher, url) || handler !== undefined && r.handler !== handler);
    await this.syncFetchPatterns();
  }
  async unrouteAll() {
    this.routes = [];
    await this.syncFetchPatterns();
  }
  handlerChain(url) {
    const contextRoutes = this.browserContext ? this.browserContext.routeEntries() : [];
    return [...this.routes].reverse().concat([...contextRoutes].reverse()).filter((r) => matchesUrlPattern(url, r.matcher));
  }
  async syncFetchPatterns() {
    const contextRoutes = this.browserContext ? this.browserContext.routeEntries() : [];
    const all = [...this.routes, ...contextRoutes];
    if (all.length === 0 && !this.routeClient)
      return;
    if (!this.routeClient) {
      this.routeClient = new DaemonSocketClient(this.socketPath);
    }
    const patterns = Array.from(new Set(all.map((r) => r.cdpPattern)));
    this.routeControlClient ??= new DaemonSocketClient(this.socketPath);
    await this.routeControlClient.send(this.sessionId, "set_network_routes", { patterns });
    if (patterns.length > 0 && !this.routeLoopActive) {
      this.routeLoopActive = true;
      this.runRouteLoop();
    } else if (patterns.length === 0) {
      this.routeLoopActive = false;
    }
  }
  async runRouteLoop() {
    const routeClient = this.routeClient;
    while (this.routeLoopActive && routeClient && this.routeClient === routeClient) {
      try {
        const resp = await routeClient.send(this.sessionId, "poll_route_intercept", {
          timeout_ms: 200
        });
        const payload = resp.data?.payload;
        if (!payload)
          continue;
        let resolved = false;
        let overrides = {};
        let stepDone = false;
        let settleStep = null;
        const markHandled = (done) => {
          if (resolved || stepDone)
            throw new Error("Route is already handled!");
          stepDone = true;
          if (done)
            resolved = true;
          settleStep?.(done);
        };
        const postDataText = () => overrides.postData !== undefined ? typeof overrides.postData === "string" ? overrides.postData : Buffer.from(overrides.postData).toString("utf8") : payload.post_data ?? null;
        const reqObj = makeRequest({
          url: () => overrides.url ?? payload.url,
          method: () => overrides.method ?? payload.method,
          headers: () => overrides.headers ?? payload.headers ?? {},
          postData: postDataText,
          resourceType: () => payload.resource_type
        });
        const routeObj = {
          request: () => reqObj,
          fetch: async (opts) => {
            const contextStore = contextCookieStore(this.browserContext);
            const sentCookies = Object.keys(reqObj.headers()).some((k) => k.toLowerCase() === "cookie");
            const fetcher = new APIRequestContextImpl({
              cookies: {
                headerFor: async (url) => {
                  if (sentCookies || this.browserContext.engineName !== "webkit" && this.browserContext.engineName !== "ios-safari") {
                    return;
                  }
                  const sock = new DaemonSocketClient(this.socketPath);
                  try {
                    const resp = await sock.send(this.sessionId, "context_get_cookies", {
                      urls: [url]
                    });
                    const list = resp.data?.payload ?? [];
                    const header = list.map((c) => `${c.name}=${c.value}`).join("; ");
                    return header || undefined;
                  } catch {
                    return;
                  } finally {
                    sock.close();
                  }
                },
                store: async (url, setCookies) => {
                  contextStore.store(url, setCookies).catch(() => {});
                },
                storageState: (opts) => contextStore.storageState(opts)
              }
            });
            return fetcher.fetch(opts?.url ?? reqObj.url(), {
              method: opts?.method ?? reqObj.method(),
              headers: opts?.headers ?? reqObj.headers(),
              data: opts?.postData ?? reqObj.postData() ?? undefined,
              maxRedirects: opts?.maxRedirects,
              timeout: opts?.timeout
            });
          },
          fallback: async (opts) => {
            if (resolved || stepDone)
              throw new Error("Route is already handled!");
            overrides = { ...overrides, ...opts ?? {} };
            markHandled(false);
          },
          fulfill: async (opts) => {
            markHandled(true);
            const base = opts?.response;
            const baseHeaders = {};
            for (const [k, v] of Object.entries(base?.headers() ?? {})) {
              if (/^(content-length|content-encoding|transfer-encoding)$/i.test(k))
                continue;
              baseHeaders[k.toLowerCase()] = v;
            }
            const headers = opts?.headers ? Object.fromEntries(Object.entries(opts.headers).map(([k, v]) => [k.toLowerCase(), String(v)])) : baseHeaders;
            if (base && opts?.body === undefined && opts?.json === undefined) {
              opts = { ...opts, body: new Uint8Array(await base.body()) };
            }
            let bodyBase64 = "";
            if (opts?.contentType)
              headers["content-type"] = opts.contentType;
            if (opts?.json !== undefined) {
              const jsonText = JSON.stringify(opts.json);
              if (!opts.contentType)
                headers["content-type"] = "application/json";
              bodyBase64 = Buffer.from(jsonText, "utf8").toString("base64");
            } else if (opts?.body !== undefined) {
              bodyBase64 = opts.body instanceof Uint8Array ? Buffer.from(opts.body).toString("base64") : Buffer.from(opts.body, "utf8").toString("base64");
            }
            await routeClient.send(this.sessionId, "resolve_route_intercept", {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: "fulfill",
                status: opts?.status ?? base?.status() ?? 200,
                headers,
                body_base64: bodyBase64
              }
            });
          },
          abort: async (errorCode) => {
            const reason = abortReason(errorCode);
            markHandled(true);
            await routeClient.send(this.sessionId, "resolve_route_intercept", {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: "abort",
                error_reason: reason
              }
            });
          },
          continue: async (opts) => {
            markHandled(true);
            opts = { ...overrides, ...opts ?? {} };
            const postDataBase64 = opts?.postData !== undefined ? opts.postData instanceof Uint8Array ? Buffer.from(opts.postData).toString("base64") : Buffer.from(opts.postData, "utf8").toString("base64") : undefined;
            await routeClient.send(this.sessionId, "resolve_route_intercept", {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: "continue",
                url: opts?.url,
                method: opts?.method,
                headers: opts?.headers,
                post_data_base64: postDataBase64
              }
            });
          }
        };
        (async () => {
          try {
            for (const entry of this.handlerChain(payload.url)) {
              stepDone = false;
              const handled = new Promise((resolve) => {
                settleStep = resolve;
              });
              await entry.handler(routeObj, reqObj);
              if (await handled)
                break;
            }
            settleStep = null;
            stepDone = false;
            if (!resolved) {
              await routeObj.continue();
            }
          } catch {
            settleStep = null;
            stepDone = false;
            if (!resolved) {
              try {
                await routeObj.continue();
              } catch {}
            }
          }
        })();
      } catch {
        break;
      }
    }
  }
  async cleanup() {
    onPageUrl(this.sessionId, null);
    this.client.setSessionSlowMo(this.sessionId, undefined);
    this.routeLoopActive = false;
    this.dialogLoopActive = false;
    this.popupLoopActive = false;
    this.dialogEnablePromise = null;
    this.dialogWaiters = [];
    this.fileChooserLoopActive = false;
    this.fileChooserEnablePromise = null;
    this.fileChooserWaiters = [];
    this.popupWaiters = [];
    this.locatorHandlers = [];
    this.activeLocatorHandlerEntry = null;
    const rc = this.routeClient;
    this.routeClient = null;
    const rcc = this.routeControlClient;
    this.routeControlClient = null;
    if (rcc) {
      try {
        await Promise.race([
          rcc.send(this.sessionId, "set_network_routes", { patterns: [] }, { privileged: true }),
          new Promise((resolve) => setTimeout(resolve, 500))
        ]);
      } catch {} finally {
        rcc.close();
      }
    }
    rc?.close();
    const dc = this.dialogControlClient;
    this.dialogControlClient = null;
    if (dc) {
      try {
        await Promise.race([
          dc.send(this.sessionId, "set_dialog_interception", { enabled: false }),
          new Promise((resolve) => setTimeout(resolve, 500))
        ]);
      } catch {} finally {
        dc.close();
      }
    }
    const dp = this.dialogPollClient;
    this.dialogPollClient = null;
    dp?.close();
    const fcc = this.fileChooserControlClient;
    this.fileChooserControlClient = null;
    if (fcc) {
      try {
        await Promise.race([
          fcc.send(this.sessionId, "set_file_chooser_interception", { enabled: false }),
          new Promise((resolve) => setTimeout(resolve, 500))
        ]);
      } catch {} finally {
        fcc.close();
      }
    }
    const fcp = this.fileChooserPollClient;
    this.fileChooserPollClient = null;
    fcp?.close();
    this.wsRouteManager?.dispose();
    this.wsRouteManager = null;
    this.stopBindingLoop();
    this.stopWorkerFeed();
    for (const w of this.knownWorkers.values()) {
      w.markClosed();
    }
    this.knownWorkers.clear();
    this.stopConsoleFeed();
    this.stopNetworkFeed();
    this.stopFrameFeed();
    this.stopDownloadFeed();
    const pc = this.popupClient;
    this.popupClient = null;
    pc?.close();
    await this.finalizeVideo();
    if (this.ownsClient) {
      this.client.close();
    }
  }
  video() {
    return this.videoImpl;
  }
  videoHandle() {
    return this.videoImpl;
  }
  async finalizeVideo() {
    if (!this.videoImpl)
      return;
    if (this.videoStopPromise) {
      await this.videoStopPromise;
      return;
    }
    const video = this.videoImpl;
    this.videoStopPromise = (async () => {
      if (video.isFinalized())
        return;
      const stopClient = new DaemonSocketClient(this.socketPath);
      try {
        const resp = await Promise.race([
          stopClient.send(this.sessionId, "stop_video", undefined, { privileged: true }),
          new Promise((resolve) => setTimeout(() => resolve(null), 15000))
        ]);
        const payload = resp?.data?.payload;
        if (payload && typeof payload.path === "string" && payload.path.length > 0) {
          video.markFinalized(payload.path);
          return;
        }
        if (fsSync2.existsSync(video.targetPath)) {
          video.markFinalized(video.targetPath);
        } else {
          video.markFailed(new Error(`Video recording timed out before finalizing ${video.targetPath}`));
        }
      } catch (err) {
        if (fsSync2.existsSync(video.targetPath)) {
          video.markFinalized(video.targetPath);
        } else {
          video.markFailed(err instanceof Error ? err : new Error(String(err)));
        }
      } finally {
        stopClient.close();
      }
    })();
    await this.videoStopPromise;
  }
  markClosed() {
    if (this.closed)
      return;
    this.closed = true;
    onPageUrl(this.sessionId, null);
    this.stopFileChooserLoop();
    this.wsRouteManager?.dispose();
    this.wsRouteManager = null;
    this.stopBindingLoop();
    this.stopWorkerFeed();
    for (const w of this.knownWorkers.values()) {
      w.markClosed();
    }
    this.knownWorkers.clear();
    this.stopConsoleFeed();
    this.stopNetworkFeed();
    this.stopFrameFeed();
    this.stopDownloadFeed();
    this.browserContext?.unregisterPage(this);
    this.emit("close");
  }
  async close() {
    if (this.closed)
      return;
    await this.flushNetworkNow().catch(() => {
      return;
    });
    await this.flushHarRecorders();
    this.closed = true;
    onPageUrl(this.sessionId, null);
    this.browserContext?.unregisterPage(this);
    await this.cleanup();
    if (!this.isPrimary) {
      const closeClient = new DaemonSocketClient(this.socketPath);
      try {
        await Promise.race([
          closeClient.send("default", "close_session", {
            target_session: this.sessionId,
            all: false
          }),
          new Promise((resolve) => setTimeout(resolve, 500))
        ]);
      } catch {} finally {
        closeClient.close();
      }
    }
    this.emit("close");
  }
  async screenshot(options) {
    const query = buildScreenshotQuery(options);
    const resp = await this.client.send(this.sessionId, "locator_query", {
      query,
      ...options?.timeout !== undefined ? { timeout_ms: options.timeout } : {}
    });
    const res = resp.data?.payload;
    const bytes = Buffer.from(res.base64, "base64");
    if (options?.path) {
      await fs8.mkdir(path7.dirname(options.path), { recursive: true });
      await fs8.writeFile(options.path, bytes);
    }
    return bytes;
  }
  async captureTraceScreenshot() {
    if (this.closed)
      return null;
    try {
      const query = buildScreenshotQuery({ type: "jpeg", quality: 60 });
      query.trace_frame = true;
      const resp = await this.client.send(this.sessionId, "locator_query", {
        query,
        timeout_ms: 2000
      });
      const res = resp.data?.payload;
      return res?.base64 ? Buffer.from(res.base64, "base64") : null;
    } catch {
      return null;
    }
  }
  async captureTraceHtml() {
    if (this.closed)
      return null;
    try {
      const resp = await this.client.send(this.sessionId, "locator_query", {
        query: { query: "page_content" },
        timeout_ms: 2000
      });
      return typeof resp.data?.payload === "string" ? resp.data.payload : String(resp.data?.payload ?? "");
    } catch {
      return null;
    }
  }
  async flushTelemetryForTrace() {
    if (this.closed)
      return;
    await this.flushNetworkNow().catch(() => {
      return;
    });
    if (this.consoleClient) {
      await this.flushConsole().catch(() => {
        return;
      });
    }
  }
  async pdf(options) {
    const dim = (v) => v === undefined ? undefined : typeof v === "number" ? `${v}px` : v;
    const args = {};
    if (options) {
      if (options.scale !== undefined)
        args.scale = options.scale;
      if (options.displayHeaderFooter !== undefined) {
        args.display_header_footer = options.displayHeaderFooter;
      }
      if (options.headerTemplate !== undefined)
        args.header_template = options.headerTemplate;
      if (options.footerTemplate !== undefined)
        args.footer_template = options.footerTemplate;
      if (options.printBackground !== undefined)
        args.print_background = options.printBackground;
      if (options.landscape !== undefined)
        args.landscape = options.landscape;
      if (options.pageRanges !== undefined)
        args.page_ranges = options.pageRanges;
      if (options.format !== undefined)
        args.format = options.format;
      if (options.width !== undefined)
        args.width = dim(options.width);
      if (options.height !== undefined)
        args.height = dim(options.height);
      if (options.margin !== undefined) {
        args.margin = {
          ...options.margin.top !== undefined ? { top: dim(options.margin.top) } : {},
          ...options.margin.right !== undefined ? { right: dim(options.margin.right) } : {},
          ...options.margin.bottom !== undefined ? { bottom: dim(options.margin.bottom) } : {},
          ...options.margin.left !== undefined ? { left: dim(options.margin.left) } : {}
        };
      }
      if (options.preferCSSPageSize !== undefined) {
        args.prefer_css_page_size = options.preferCSSPageSize;
      }
      if (options.outline !== undefined)
        args.outline = options.outline;
      if (options.tagged !== undefined)
        args.tagged = options.tagged;
    }
    const resp = await this.client.send(this.sessionId, "page_pdf", args);
    const res = resp.data?.payload;
    const buf = Buffer.from(res.base64, "base64");
    if (options?.path) {
      await fs8.mkdir(path7.dirname(options.path), { recursive: true });
      await fs8.writeFile(options.path, buf);
    }
    return buf;
  }
  on(event, listener) {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === "dialog") {
      this.ensureDialogLoop();
    } else if (event === "filechooser") {
      this.ensureFileChooserLoop();
    } else if (event === "worker") {
      this.ensureWorkerFeed();
    } else if (event === "popup") {
      this.ensurePopupLoop();
    } else if (event === "console" || event === "pageerror") {
      this.ensureConsoleFeed();
    } else if (event === "request" || event === "response" || event === "requestfinished" || event === "requestfailed") {
      this.ensureNetworkFeed();
    } else if (event === "frameattached" || event === "framenavigated" || event === "framedetached") {
      this.ensureFrameFeed();
    } else if (event === "download") {
      this.ensureDownloadFeed();
    }
  }
  once(event, listener) {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
    if (event === "dialog") {
      this.ensureDialogLoop();
    } else if (event === "filechooser") {
      this.ensureFileChooserLoop();
    } else if (event === "worker") {
      this.ensureWorkerFeed();
    } else if (event === "popup") {
      this.ensurePopupLoop();
    } else if (event === "console" || event === "pageerror") {
      this.ensureConsoleFeed();
    } else if (event === "request" || event === "response" || event === "requestfinished" || event === "requestfailed") {
      this.ensureNetworkFeed();
    } else if (event === "frameattached" || event === "framenavigated" || event === "framedetached") {
      this.ensureFrameFeed();
    } else if (event === "download") {
      this.ensureDownloadFeed();
    }
  }
  off(event, listener) {
    const list = this.listeners.get(event);
    if (list) {
      this.listeners.set(event, list.filter((fn) => fn !== listener));
    }
    const onceList = this.onceListeners.get(event);
    if (onceList) {
      this.onceListeners.set(event, onceList.filter((fn) => fn !== listener));
    }
    if ((event === "console" || event === "pageerror") && !this.hasConsoleListeners()) {
      this.stopConsoleFeed();
    }
    if ((event === "request" || event === "response" || event === "requestfinished" || event === "requestfailed") && !this.hasNetworkListeners()) {
      this.stopNetworkFeed();
    }
    if ((event === "frameattached" || event === "framenavigated" || event === "framedetached") && !this.hasFrameListeners()) {
      this.stopFrameFeed();
    }
    if (event === "download" && !this.hasDownloadConsumers()) {
      this.stopDownloadFeed();
    }
    if (event === "worker" && !this.hasWorkerListeners()) {
      this.stopWorkerFeed();
    }
    if (event === "filechooser" && !this.hasFileChooserConsumers()) {
      this.stopFileChooserLoop();
    }
    if (event === "dialog" && !this.hasDialogConsumers()) {
      this.dialogLoopActive = false;
      this.dialogEnablePromise = null;
      const dp = this.dialogPollClient;
      this.dialogPollClient = null;
      dp?.close();
      if (this.dialogControlClient) {
        this.dialogControlClient.send(this.sessionId, "set_dialog_interception", { enabled: false }).catch(() => {
          return;
        });
      }
    } else if (event === "popup" && !this.hasPopupConsumers()) {
      this.popupLoopActive = false;
      const pc = this.popupClient;
      this.popupClient = null;
      pc?.close();
    }
  }
  addListener(event, listener) {
    this.on(event, listener);
  }
  removeListener(event, listener) {
    this.off(event, listener);
  }
  removeAllListeners(event) {
    const events = event !== undefined ? [event] : Array.from(new Set([...this.listeners.keys(), ...this.onceListeners.keys()]));
    for (const ev of events) {
      const fns = [
        ...this.listeners.get(ev) ?? [],
        ...this.onceListeners.get(ev) ?? []
      ];
      for (const fn of fns) {
        this.off(ev, fn);
      }
      this.listeners.delete(ev);
      this.onceListeners.delete(ev);
    }
  }
  async waitForEvent(event, optionsOrPredicate) {
    const predicate = typeof optionsOrPredicate === "function" ? optionsOrPredicate : optionsOrPredicate?.predicate;
    const rawTimeout = typeof optionsOrPredicate === "function" ? undefined : optionsOrPredicate?.timeout;
    const timeout = this.resolveActionTimeout(rawTimeout);
    if (event === "filechooser") {
      return await raceTestAbort(new Promise((resolve, reject) => {
        let settled = false;
        const finish = (fc) => {
          if (settled)
            return;
          settled = true;
          if (timer)
            clearTimeout(timer);
          this.fileChooserWaiters = this.fileChooserWaiters.filter((w) => w !== waiter);
          resolve(fc);
        };
        const fail = (err) => {
          if (settled)
            return;
          settled = true;
          if (timer)
            clearTimeout(timer);
          this.fileChooserWaiters = this.fileChooserWaiters.filter((w) => w !== waiter);
          reject(err);
        };
        const timer = timeout === 0 ? null : setTimeout(() => {
          fail(new Error(`waitForEvent('filechooser') timed out after ${timeout}ms`));
        }, timeout);
        const waiter = async (fc) => {
          if (settled)
            return;
          if (!predicate) {
            finish(fc);
            return;
          }
          try {
            const matched = await Promise.resolve(predicate(fc));
            if (matched)
              finish(fc);
          } catch (err) {
            fail(err);
          }
        };
        this.fileChooserWaiters.push(waiter);
        this.ensureFileChooserLoop();
      }));
    }
    if (event === "dialog") {
      await this.ensureDialogLoop();
      return await raceTestAbort(new Promise((resolve, reject) => {
        let settled = false;
        const timer = timeout === 0 ? null : setTimeout(() => {
          if (settled)
            return;
          settled = true;
          this.dialogWaiters = this.dialogWaiters.filter((w) => w !== waiter);
          reject(new Error(`waitForEvent('dialog') timed out after ${timeout}ms`));
        }, timeout);
        const waiter = (dialog) => {
          if (settled)
            return;
          settled = true;
          if (timer)
            clearTimeout(timer);
          resolve(dialog);
        };
        this.dialogWaiters.push(waiter);
      }));
    }
    if (event === "popup") {
      this.ensurePopupLoop();
      return await raceTestAbort(new Promise((resolve, reject) => {
        let settled = false;
        const timer = timeout === 0 ? null : setTimeout(() => {
          if (settled)
            return;
          settled = true;
          this.popupWaiters = this.popupWaiters.filter((w) => w !== waiter);
          reject(new Error(`waitForEvent('popup') timed out after ${timeout}ms`));
        }, timeout);
        const waiter = (popupPage) => {
          if (settled)
            return;
          settled = true;
          if (timer)
            clearTimeout(timer);
          resolve(popupPage);
        };
        this.popupWaiters.push(waiter);
      }));
    }
    return await raceTestAbort(new Promise((resolve, reject) => {
      let settled = false;
      const finish = (val) => {
        if (settled)
          return;
        settled = true;
        if (timer)
          clearTimeout(timer);
        this.off(event, handler);
        resolve(val);
      };
      const fail = (err) => {
        if (settled)
          return;
        settled = true;
        if (timer)
          clearTimeout(timer);
        this.off(event, handler);
        reject(err);
      };
      const handler = (...args) => {
        if (settled)
          return;
        const val = args.length <= 1 ? args[0] : args;
        if (!predicate) {
          finish(val);
          return;
        }
        Promise.resolve(predicate(val)).then((matched) => {
          if (matched)
            finish(val);
        }).catch((err) => fail(err));
      };
      const timer = timeout === 0 ? null : setTimeout(() => {
        fail(new Error(`waitForEvent('${event}') timed out after ${timeout}ms`));
      }, timeout);
      this.on(event, handler);
    }));
  }
  attachContextForwarder(event, listener, fromStart = false) {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === "dialog") {
      this.ensureDialogLoop();
    } else if (event === "popup") {
      this.ensurePopupLoop();
    } else if (event === "console" || event === "pageerror") {
      this.ensureConsoleFeed(fromStart);
    } else if (event === "request" || event === "response" || event === "requestfinished" || event === "requestfailed") {
      this.ensureNetworkFeed(fromStart);
    } else if (event === "download") {
      this.ensureDownloadFeed();
    }
  }
  async addLocatorHandler(locator, handler, options) {
    if (!isLocatorLike(locator)) {
      throw new Error("page.addLocatorHandler: locator must be a PlayRight Locator");
    }
    if (locator.sessionId !== this.sessionId) {
      throw new Error("page.addLocatorHandler: locator must belong to the same Page");
    }
    if (typeof handler !== "function") {
      throw new Error("page.addLocatorHandler: handler must be a function");
    }
    const times = options?.times;
    if (times !== undefined) {
      if (typeof times !== "number" || !Number.isFinite(times) || times < 0) {
        throw new Error(`page.addLocatorHandler: times must be a non-negative number, got ${String(times)}`);
      }
      if (times === 0)
        return;
    }
    this.locatorHandlers.push({
      locator,
      chainKey: JSON.stringify(locator.chain),
      handler,
      noWaitAfter: !!options?.noWaitAfter,
      remainingTimes: times,
      runningPromise: null
    });
  }
  async removeLocatorHandler(locator) {
    if (!isLocatorLike(locator)) {
      throw new Error("page.removeLocatorHandler: locator must be a PlayRight Locator");
    }
    const chainKey = JSON.stringify(locator.chain);
    const removed = [];
    this.locatorHandlers = this.locatorHandlers.filter((entry) => {
      if (entry.chainKey === chainKey) {
        removed.push(entry);
        return false;
      }
      return true;
    });
    for (const entry of removed) {
      if (entry.runningPromise && entry !== this.activeLocatorHandlerEntry) {
        await entry.runningPromise.catch(() => {
          return;
        });
      }
    }
  }
  async runLocatorHandlers(deadline, ranNoWaitAfter) {
    if (this.activeLocatorHandlerEntry !== null || this.locatorHandlers.length === 0 || this.closed) {
      return false;
    }
    let anyRan = false;
    while (!this.closed && this.locatorHandlers.length > 0 && Date.now() < deadline) {
      let ranThisPass = false;
      const snapshot = [...this.locatorHandlers];
      for (const entry of snapshot) {
        if (!this.locatorHandlers.includes(entry))
          continue;
        if (entry.noWaitAfter && ranNoWaitAfter.has(entry))
          continue;
        if (Date.now() >= deadline)
          break;
        const visible = await entry.locator.isVisible();
        if (!visible)
          continue;
        if (!this.locatorHandlers.includes(entry))
          continue;
        if (entry.remainingTimes !== undefined) {
          entry.remainingTimes -= 1;
          if (entry.remainingTimes <= 0) {
            this.locatorHandlers = this.locatorHandlers.filter((e) => e !== entry);
          }
        }
        if (entry.noWaitAfter) {
          ranNoWaitAfter.add(entry);
        }
        anyRan = true;
        ranThisPass = true;
        this.activeLocatorHandlerEntry = entry;
        let resolveRun;
        entry.runningPromise = new Promise((r) => {
          resolveRun = r;
        });
        try {
          await entry.handler(entry.locator);
          if (!entry.noWaitAfter) {
            const remaining = Math.max(1, deadline - Date.now());
            await entry.locator.waitFor({ state: "hidden", timeout: remaining });
          }
        } finally {
          this.activeLocatorHandlerEntry = null;
          entry.runningPromise = null;
          resolveRun();
        }
      }
      if (!ranThisPass)
        break;
    }
    return anyRan;
  }
  locatorHandlerHooks = {
    hasLocatorHandlers: () => this.locatorHandlers.length > 0,
    isRunningLocatorHandler: () => this.activeLocatorHandlerEntry !== null,
    runLocatorHandlers: (deadline, ranNoWaitAfter) => this.runLocatorHandlers(deadline, ranNoWaitAfter)
  };
  rootLocator() {
    return new LocatorImpl(this.client, this.sessionId, [], () => this.defaultTimeout, this.settleMode, () => this.waitDialogReady(), (u) => {
      this.currentUrl = u;
    }, this.locatorHandlerHooks, this.handleHost(), this, () => this.hasExplicitActionTimeout());
  }
  frameLocator(selector) {
    return new FrameLocatorImpl(this.locator(selector));
  }
  async dragAndDrop(source, target, options) {
    await this.locator(source).dragTo(this.locator(target), options);
  }
  locator(selector, options) {
    return this.rootLocator().locator(selector, options);
  }
  getByRole(role, options) {
    return this.rootLocator().getByRole(role, options);
  }
  getByText(text, options) {
    return this.rootLocator().getByText(text, options);
  }
  getByLabel(text, options) {
    return this.rootLocator().getByLabel(text, options);
  }
  getByPlaceholder(text, options) {
    return this.rootLocator().getByPlaceholder(text, options);
  }
  getByAltText(text, options) {
    return this.rootLocator().getByAltText(text, options);
  }
  getByTitle(text, options) {
    return this.rootLocator().getByTitle(text, options);
  }
  getByTestId(testId) {
    return this.rootLocator().getByTestId(testId);
  }
}
var FORWARDED_PAGE_EVENTS = new Set([
  "console",
  "pageerror",
  "dialog",
  "request",
  "response",
  "requestfinished",
  "requestfailed"
]);

class BrowserContextImpl {
  request;
  primaryPage;
  openPages;
  recordedVideos = [];
  listeners = new Map;
  onceListeners = new Map;
  pageForwarders = new Map;
  primaryDeferred = false;
  contextRoutes = [];
  harRecorders = [];
  contextWsRoutes = [];
  contextWsInitScriptAdded = false;
  contextBindings = new Map;
  clockImpl = null;
  tracingImpl = null;
  defaultTimeoutOverride;
  defaultNavigationTimeoutOverride;
  engineName = "chromium";
  setDefaultTimeout(timeout) {
    this.defaultTimeoutOverride = timeout;
  }
  setDefaultNavigationTimeout(timeout) {
    this.defaultNavigationTimeoutOverride = timeout;
  }
  getDefaultTimeoutOverride() {
    return this.defaultTimeoutOverride;
  }
  getDefaultNavigationTimeoutOverride() {
    return this.defaultNavigationTimeoutOverride;
  }
  get clock() {
    if (!this.clockImpl) {
      this.clockImpl = new ClockImpl({
        addInitScript: (script) => this.addInitScript(script),
        pages: () => this.openPages.filter((p) => !p.isClosed()).map((p) => ({ evaluate: (script) => p.evaluate(script) })),
        browserName: () => this.engineName
      });
    }
    return this.clockImpl;
  }
  get tracing() {
    if (!this.tracingImpl) {
      this.tracingImpl = new TracingImpl({
        engineName: this.engineName,
        pagesForTrace: () => this.openPages,
        ownsTarget: (target) => {
          if (target === this || target === this.request)
            return true;
          if (target && typeof target === "object") {
            const sid = target.sessionId;
            if (typeof sid === "string") {
              return this.openPages.some((p) => p.sessionId === sid);
            }
            const pageFn = target.page;
            if (typeof pageFn === "function") {
              const p = pageFn.call(target);
              return this.openPages.includes(p);
            }
          }
          return false;
        },
        pageIdForTarget: (target) => {
          if (target && typeof target === "object") {
            const sid = target.sessionId;
            if (typeof sid === "string")
              return `page@${sid}`;
            const pageFn = target.page;
            if (typeof pageFn === "function") {
              const p = pageFn.call(target);
              if (p && typeof p.sessionId === "string")
                return `page@${p.sessionId}`;
            }
          }
          return;
        },
        subscribeTraceEvents: (handlers) => {
          this.on("console", handlers.onConsole);
          this.on("pageerror", handlers.onPageError);
          this.on("response", handlers.onResponse);
          this.on("requestfailed", handlers.onRequestFailed);
          return () => {
            this.off("console", handlers.onConsole);
            this.off("pageerror", handlers.onPageError);
            this.off("response", handlers.onResponse);
            this.off("requestfailed", handlers.onRequestFailed);
          };
        }
      });
    }
    return this.tracingImpl;
  }
  isTracingActive() {
    return this.tracingImpl?.isActive() ?? false;
  }
  closeHook = null;
  closed = false;
  serviceWorkerClient = null;
  knownServiceWorkers = new Map;
  serviceWorkerTimer = null;
  serviceWorkerFlushing = false;
  routeEntries() {
    return this.contextRoutes;
  }
  wsRouteEntries() {
    return this.contextWsRoutes;
  }
  async route(url, handler) {
    this.contextRoutes.push({ matcher: url, cdpPattern: toCdpFetchPattern(url), handler });
    await this.syncPageRoutes();
  }
  async routeFromHAR(har, options) {
    const pattern = options?.url ?? "**/*";
    if (options?.update) {
      const recorder = HarRecorder.fromRouteUpdateOptions(har, options, this.engineName);
      this.harRecorders.push(recorder);
      await this.route(pattern, (route, request) => recorder.handleUpdateRoute(route, request));
      return;
    }
    const router = await HarRouter.create(har, options);
    await this.route(pattern, (route, request) => router.handleRoute(route, request));
  }
  startHarRecording(options, baseDir) {
    const recorder = HarRecorder.fromRecordHarOptions(options, baseDir, this.engineName);
    this.harRecorders.push(recorder);
    this.on("response", (res) => recorder.recordResponseEvent(res));
  }
  async routeWebSocket(url, handler) {
    if (typeof handler !== "function") {
      throw new Error("browserContext.routeWebSocket: handler must be a function");
    }
    this.contextWsRoutes.push({ matcher: url, handler });
    if (!this.contextWsInitScriptAdded) {
      this.contextWsInitScriptAdded = true;
      await this.addInitScript(WS_ROUTE_INIT_SCRIPT);
    }
    for (const p of this.openPages) {
      if (!p.isClosed()) {
        await p.ensureWsRouteInstalled(true);
      }
    }
  }
  async unroute(url, handler) {
    this.contextRoutes = this.contextRoutes.filter((r) => !sameUrlMatcher(r.matcher, url) || handler !== undefined && r.handler !== handler);
    await this.syncPageRoutes();
  }
  async unrouteAll() {
    this.contextRoutes = [];
    await this.syncPageRoutes();
  }
  async syncPageRoutes() {
    for (const p of this.openPages) {
      if (!p.isClosed())
        await p.syncFetchPatterns();
    }
  }
  deferPrimaryPage() {
    this.primaryDeferred = true;
  }
  onClose(hook) {
    this.closeHook = hook;
  }
  isClosed() {
    return this.closed;
  }
  constructor(page) {
    this.primaryPage = page;
    this.openPages = [page];
    const primaryVideo = page.videoHandle();
    if (primaryVideo) {
      this.recordedVideos.push(primaryVideo);
    }
    if (page.initOptions.actionTimeout !== undefined) {
      this.defaultTimeoutOverride = page.initOptions.actionTimeout;
    }
    if (page.initOptions.navigationTimeout !== undefined) {
      this.defaultNavigationTimeoutOverride = page.initOptions.navigationTimeout;
    }
    page.setBrowserContext(this);
  }
  videos() {
    return [...this.recordedVideos];
  }
  async attachChildSession(sessionId, viewport, opener = null, videoPath = null) {
    const existing = this.openPages.find((p) => p.sessionId === sessionId);
    if (existing) {
      return existing;
    }
    const childClient = new DaemonSocketClient(this.primaryPage.socketPath);
    const child = new PageImpl(childClient, this.primaryPage.socketPath, sessionId, {
      ...this.primaryPage.initOptions,
      ownsClient: true,
      isPrimary: false,
      viewport,
      opener,
      videoPath
    });
    const childVideo = child.videoHandle();
    if (childVideo) {
      this.recordedVideos.push(childVideo);
    }
    child.setBrowserContext(this);
    this.openPages.push(child);
    try {
      const resp = await child.client.send(child.sessionId, "locator_query", {
        query: { query: "page_url" }
      });
      if (resp.data?.payload) {
        child.setKnownUrl(String(resp.data.payload));
      }
    } catch {}
    if (this.contextRoutes.length > 0)
      await child.syncFetchPatterns();
    if (this.contextWsRoutes.length > 0)
      await child.ensureWsRouteInstalled(true);
    for (const [name, entry] of this.contextBindings) {
      await child.registerExposedBinding(name, entry.callback, entry.needsHandle, true);
    }
    this.attachAllForwardersToPage(child, true);
    this.emit("page", child);
    if (this.hasPageWaiters()) {
      child.ensurePopupLoop();
    }
    return child;
  }
  hasListeners(event) {
    return (this.listeners.get(event)?.length ?? 0) > 0 || (this.onceListeners.get(event)?.length ?? 0) > 0;
  }
  activePages() {
    return this.openPages.filter((p) => !p.isClosed() && !(this.primaryDeferred && p === this.primaryPage));
  }
  attachForwarder(page, event, fromStart) {
    if (!FORWARDED_PAGE_EVENTS.has(event) || page.isClosed())
      return;
    let byEvent = this.pageForwarders.get(page);
    if (!byEvent) {
      byEvent = new Map;
      this.pageForwarders.set(page, byEvent);
    }
    if (byEvent.has(event))
      return;
    const fwd = event === "dialog" ? (dialog) => this.emitAsync("dialog", dialog) : (...args) => this.emit(event, ...args);
    byEvent.set(event, fwd);
    page.attachContextForwarder(event, fwd, fromStart);
  }
  attachAllForwardersToPage(page, fromStart) {
    for (const event of FORWARDED_PAGE_EVENTS) {
      if (this.hasListeners(event)) {
        this.attachForwarder(page, event, fromStart);
      }
    }
  }
  detachForwarderFromAllPages(event) {
    for (const [page, byEvent] of this.pageForwarders) {
      const fwd = byEvent.get(event);
      if (fwd) {
        byEvent.delete(event);
        page.off(event, fwd);
      }
      if (byEvent.size === 0) {
        this.pageForwarders.delete(page);
      }
    }
  }
  detachAllForwardersFromPage(page) {
    const byEvent = this.pageForwarders.get(page);
    if (!byEvent)
      return;
    for (const [event, fwd] of byEvent) {
      page.off(event, fwd);
    }
    this.pageForwarders.delete(page);
  }
  emit(event, ...args) {
    const onceFns = [...this.onceListeners.get(event) ?? []];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
      if (FORWARDED_PAGE_EVENTS.has(event) && !this.hasListeners(event)) {
        this.detachForwarderFromAllPages(event);
      }
    }
    const persistentFns = [...this.listeners.get(event) ?? []];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        fn(...args);
      } catch {}
    }
  }
  async emitAsync(event, ...args) {
    const onceFns = [...this.onceListeners.get(event) ?? []];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
      if (FORWARDED_PAGE_EVENTS.has(event) && !this.hasListeners(event)) {
        this.detachForwarderFromAllPages(event);
      }
    }
    const persistentFns = [...this.listeners.get(event) ?? []];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        await Promise.resolve(fn(...args));
      } catch {}
    }
  }
  hasPageWaiters() {
    return this.hasListeners("page");
  }
  unregisterPage(page) {
    this.detachAllForwardersFromPage(page);
    this.openPages = this.openPages.filter((p) => p !== page);
  }
  async newPage() {
    if (this.primaryDeferred) {
      this.primaryDeferred = false;
      this.attachAllForwardersToPage(this.primaryPage, false);
      this.emit("page", this.primaryPage);
      if (this.hasPageWaiters()) {
        this.primaryPage.ensurePopupLoop();
      }
      return this.primaryPage;
    }
    const resp = await this.primaryPage.client.send(this.primaryPage.sessionId, "context_new_page");
    const payload = resp.data?.payload;
    if (!payload?.session_id) {
      throw new Error("context_new_page did not return a child session_id");
    }
    return await this.attachChildSession(payload.session_id, viewportOf(payload.viewport), null, payload.video_path ?? null);
  }
  pages() {
    return this.activePages();
  }
  serviceWorkers() {
    if (!this.closed) {
      this.syncServiceWorkers();
    }
    return [...this.knownServiceWorkers.values()];
  }
  ensureServiceWorkerFeed() {
    if (this.serviceWorkerClient || this.closed)
      return;
    this.serviceWorkerClient = new DaemonSocketClient(this.primaryPage.socketPath);
    this.serviceWorkerTimer = setInterval(() => {
      if (!this.serviceWorkerFlushing)
        this.flushServiceWorkers();
    }, 100);
    this.serviceWorkerTimer.unref?.();
    this.flushServiceWorkers();
  }
  stopServiceWorkerFeed() {
    if (this.serviceWorkerTimer) {
      clearInterval(this.serviceWorkerTimer);
      this.serviceWorkerTimer = null;
    }
    const c = this.serviceWorkerClient;
    this.serviceWorkerClient = null;
    c?.close();
  }
  async syncServiceWorkers() {
    if (this.closed || this.primaryPage.isClosed())
      return;
    const sock = this.serviceWorkerClient ?? new DaemonSocketClient(this.primaryPage.socketPath);
    const ephemeral = sock !== this.serviceWorkerClient;
    try {
      const resp = await sock.send(this.primaryPage.sessionId, "list_service_workers");
      this.reconcileServiceWorkers(resp.data?.payload);
    } catch {} finally {
      if (ephemeral)
        sock.close();
    }
  }
  async flushServiceWorkers() {
    const feed = this.serviceWorkerClient;
    if (!feed || this.closed || this.primaryPage.isClosed() || this.serviceWorkerFlushing)
      return;
    this.serviceWorkerFlushing = true;
    try {
      const resp = await feed.send(this.primaryPage.sessionId, "list_service_workers");
      this.reconcileServiceWorkers(resp.data?.payload);
    } catch {} finally {
      this.serviceWorkerFlushing = false;
    }
  }
  reconcileServiceWorkers(raw) {
    if (!Array.isArray(raw))
      return;
    const liveIds = new Set;
    const newlyAdded = [];
    for (const item of raw) {
      if (!item || typeof item.worker_id !== "string" || !item.worker_id)
        continue;
      liveIds.add(item.worker_id);
      if (!this.knownServiceWorkers.has(item.worker_id)) {
        const w = new WorkerImpl(this.primaryPage.client, this.primaryPage.sessionId, item.worker_id, typeof item.url === "string" ? item.url : "", () => this.defaultTimeoutOverride ?? DEFAULT_ACTION_TIMEOUT_MS);
        this.knownServiceWorkers.set(item.worker_id, w);
        newlyAdded.push(w);
      }
    }
    for (const [id, worker] of [...this.knownServiceWorkers.entries()]) {
      if (!liveIds.has(id)) {
        this.knownServiceWorkers.delete(id);
        worker.markClosed();
      }
    }
    for (const w of newlyAdded) {
      this.emit("serviceworker", w);
    }
  }
  on(event, listener) {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === "page") {
      for (const p of this.activePages()) {
        p.ensurePopupLoop();
      }
    } else if (event === "serviceworker") {
      this.ensureServiceWorkerFeed();
    } else if (FORWARDED_PAGE_EVENTS.has(event)) {
      for (const p of this.activePages()) {
        this.attachForwarder(p, event, false);
      }
    }
    return this;
  }
  once(event, listener) {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
    if (event === "page") {
      for (const p of this.activePages()) {
        p.ensurePopupLoop();
      }
    } else if (event === "serviceworker") {
      this.ensureServiceWorkerFeed();
    } else if (FORWARDED_PAGE_EVENTS.has(event)) {
      for (const p of this.activePages()) {
        this.attachForwarder(p, event, false);
      }
    }
    return this;
  }
  off(event, listener) {
    const list = this.listeners.get(event);
    if (list) {
      this.listeners.set(event, list.filter((fn) => fn !== listener));
    }
    const onceList = this.onceListeners.get(event);
    if (onceList) {
      this.onceListeners.set(event, onceList.filter((fn) => fn !== listener));
    }
    if (event === "serviceworker" && !this.hasListeners("serviceworker")) {
      this.stopServiceWorkerFeed();
    }
    if (FORWARDED_PAGE_EVENTS.has(event) && !this.hasListeners(event)) {
      this.detachForwarderFromAllPages(event);
    }
    return this;
  }
  addListener(event, listener) {
    return this.on(event, listener);
  }
  removeListener(event, listener) {
    return this.off(event, listener);
  }
  removeAllListeners(event) {
    if (event === undefined) {
      this.listeners.clear();
      this.onceListeners.clear();
      this.stopServiceWorkerFeed();
      for (const forwarded of FORWARDED_PAGE_EVENTS) {
        this.detachForwarderFromAllPages(forwarded);
      }
    } else {
      this.listeners.delete(event);
      this.onceListeners.delete(event);
      if (event === "serviceworker") {
        this.stopServiceWorkerFeed();
      }
      if (FORWARDED_PAGE_EVENTS.has(event)) {
        this.detachForwarderFromAllPages(event);
      }
    }
    return this;
  }
  async waitForEvent(event, optionsOrPredicate) {
    const predicate = typeof optionsOrPredicate === "function" ? optionsOrPredicate : optionsOrPredicate?.predicate;
    const rawTimeout = typeof optionsOrPredicate === "function" ? undefined : optionsOrPredicate?.timeout;
    const timeout = rawTimeout ?? this.defaultTimeoutOverride ?? DEFAULT_ACTION_TIMEOUT_MS;
    return await raceTestAbort(new Promise((resolve, reject) => {
      let settled = false;
      const finish = (val) => {
        if (settled)
          return;
        settled = true;
        if (timer)
          clearTimeout(timer);
        this.off(event, handler);
        resolve(val);
      };
      const fail = (err) => {
        if (settled)
          return;
        settled = true;
        if (timer)
          clearTimeout(timer);
        this.off(event, handler);
        reject(err);
      };
      const handler = (...args) => {
        const val = args.length <= 1 ? args[0] : args;
        if (!predicate) {
          finish(val);
          return;
        }
        Promise.resolve(predicate(val)).then((matched) => {
          if (matched)
            finish(val);
        }).catch((err) => fail(err));
      };
      const timer = timeout === 0 ? null : setTimeout(() => {
        fail(new Error(`context.waitForEvent('${event}') timed out after ${timeout}ms`));
      }, timeout);
      this.on(event, handler);
    }));
  }
  normalizeCookies(raw) {
    if (!Array.isArray(raw))
      return [];
    return raw.map((c) => {
      const rec = c;
      return {
        name: String(rec.name ?? ""),
        value: String(rec.value ?? ""),
        domain: String(rec.domain ?? ""),
        path: String(rec.path ?? "/"),
        expires: typeof rec.expires === "number" ? rec.expires : -1,
        httpOnly: !!rec.httpOnly,
        secure: !!rec.secure,
        sameSite: rec.sameSite === "Strict" || rec.sameSite === "Lax" || rec.sameSite === "None" ? rec.sameSite : "Lax"
      };
    });
  }
  async cookies(urls) {
    const urlList = urls === undefined ? [] : Array.isArray(urls) ? urls : [urls];
    const resp = await this.primaryPage.client.send(this.primaryPage.sessionId, "context_get_cookies", { urls: urlList });
    return this.normalizeCookies(resp.data?.payload);
  }
  async addCookies(cookies) {
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_add_cookies", {
      cookies
    });
  }
  async clearCookies() {
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_clear_cookies");
  }
  async grantPermissions(permissions, options) {
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_grant_permissions", {
      permissions,
      origin: options?.origin ?? null
    });
  }
  async clearPermissions() {
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_clear_permissions");
  }
  async setOffline(offline) {
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_set_offline", {
      offline: Boolean(offline)
    });
  }
  async setGeolocation(geolocation) {
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_set_geolocation", {
      geolocation: geolocation === null ? null : {
        latitude: geolocation.latitude,
        longitude: geolocation.longitude,
        ...geolocation.accuracy !== undefined ? { accuracy: geolocation.accuracy } : {}
      }
    });
  }
  async setExtraHTTPHeaders(headers) {
    const copy = { ...headers };
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_set_extra_headers", {
      headers: copy
    });
    if (this.request instanceof APIRequestContextImpl) {
      this.request.setExtraHTTPHeaders(copy);
    }
  }
  async addInitScript(script, arg) {
    const resolved = await resolveInitScriptSource(script, arg);
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_add_init_script", {
      script: resolved,
      page_only: false
    });
  }
  hasExposedBinding(name) {
    return this.contextBindings.has(name);
  }
  async exposeFunction(name, callback) {
    if (typeof callback !== "function") {
      throw new Error("browserContext.exposeFunction: callback must be a function");
    }
    await this.exposeBinding(name, (_source, ...args) => callback(...args));
  }
  async exposeBinding(name, callback, options) {
    if (!name || typeof name !== "string") {
      throw new Error("browserContext.exposeBinding: name must be a non-empty string");
    }
    if (typeof callback !== "function") {
      throw new Error("browserContext.exposeBinding: callback must be a function");
    }
    if (this.contextBindings.has(name)) {
      throw new Error(`Function "${name}" has been already registered`);
    }
    for (const p of this.openPages) {
      if (!p.isClosed() && p.hasExposedBinding(name)) {
        throw new Error(`Function "${name}" has been already registered in one of the pages`);
      }
    }
    const needsHandle = !!options?.handle;
    this.contextBindings.set(name, { callback, needsHandle });
    const registeredPages = [];
    try {
      for (const p of this.openPages) {
        if (!p.isClosed()) {
          await p.registerExposedBinding(name, callback, needsHandle, true);
          registeredPages.push(p);
        }
      }
    } catch (err) {
      this.contextBindings.delete(name);
      for (const p of registeredPages) {
        p.unregisterExposedBindingLocal(name);
      }
      throw err;
    }
  }
  async storageState(options) {
    const resp = await this.primaryPage.client.send(this.primaryPage.sessionId, "context_storage_state", { indexed_db: !!options?.indexedDB });
    const raw = resp.data?.payload ?? {};
    const state = {
      cookies: this.normalizeCookies(raw.cookies),
      origins: Array.isArray(raw.origins) ? raw.origins : []
    };
    if (options?.path) {
      await fs8.mkdir(path7.dirname(options.path), { recursive: true });
      await fs8.writeFile(options.path, JSON.stringify(state, null, 2), { mode: 384 });
      try {
        await fs8.chmod(options.path, 384);
      } catch {}
    }
    return state;
  }
  async newCDPSession(page) {
    if (!(page instanceof PageImpl) || !this.openPages.includes(page)) {
      throw new Error("browserContext.newCDPSession: page must be a page of this context");
    }
    if (page.isClosed()) {
      throw new Error("browserContext.newCDPSession: the page has been closed");
    }
    return CDPSessionImpl.attach({
      client: page.client,
      socketPath: page.socketPath,
      sessionId: page.sessionId
    });
  }
  async close() {
    if (this.closed)
      return;
    let harFlushError = null;
    if (this.harRecorders.length > 0) {
      for (const p of this.openPages) {
        if (!p.isClosed()) {
          await p.flushNetworkNow().catch(() => {
            return;
          });
        }
      }
      const recorders = this.harRecorders.splice(0);
      for (const recorder of recorders) {
        try {
          await recorder.flush();
        } catch (err) {
          if (harFlushError === null)
            harFlushError = err;
        }
      }
    }
    for (const p of this.openPages) {
      if (!p.isClosed()) {
        try {
          await p.flushHarRecorders();
        } catch (err) {
          if (harFlushError === null)
            harFlushError = err;
        }
      }
    }
    this.closed = true;
    this.tracingImpl?.dispose();
    this.stopServiceWorkerFeed();
    for (const sw of this.knownServiceWorkers.values()) {
      sw.markClosed();
    }
    this.knownServiceWorkers.clear();
    for (const forwarded of FORWARDED_PAGE_EVENTS) {
      this.detachForwarderFromAllPages(forwarded);
    }
    this.contextWsRoutes = [];
    const children = this.openPages.filter((p) => p !== this.primaryPage);
    for (const child of children) {
      await child.close();
    }
    await this.primaryPage.cleanup();
    this.primaryPage.markClosed();
    if (this.closeHook) {
      const hook = this.closeHook;
      this.closeHook = null;
      await hook();
    }
    this.emit("close", this);
    this.listeners.clear();
    this.onceListeners.clear();
    if (harFlushError !== null) {
      throw harFlushError;
    }
  }
}
var REDIRECT_STATUSES2 = [301, 302, 303, 307, 308];
function safeUrlPredicate(url, predicate) {
  try {
    return predicate(new URL(url));
  } catch {
    return false;
  }
}
function removeHeader(headers, name) {
  for (const k of Object.keys(headers))
    if (k.toLowerCase() === name.toLowerCase())
      delete headers[k];
}
function setCookieValues(headers) {
  const h = headers;
  if (typeof h.getSetCookie === "function")
    return h.getSetCookie();
  const single = headers.get("set-cookie");
  return single ? [single] : [];
}
function jarCookieStore(jar) {
  return {
    headerFor: async (url) => jar.headerFor(url),
    store: async (url, setCookies) => jar.storeFromResponse(url, setCookies),
    storageState: async () => ({ cookies: jar.all(), origins: [] })
  };
}
function contextCookieStore(context) {
  return {
    headerFor: async (url) => {
      const cookies = await context.cookies(url);
      return cookies.length ? cookies.map((c) => `${c.name}=${c.value}`).join("; ") : undefined;
    },
    store: async (url, setCookies) => {
      if (setCookies.length === 0)
        return;
      const parsed = CookieJar.parseSetCookies(url, setCookies);
      if (parsed.length)
        await context.addCookies(parsed);
    },
    storageState: (opts) => context.storageState(opts)
  };
}

class APIRequestContextImpl {
  baseURL;
  extraHeaders;
  ignoreHTTPSErrors;
  cookieStore;
  timeout;
  disposed = null;
  constructor(baseURLOrInit, extraHeaders) {
    const init = typeof baseURLOrInit === "object" && baseURLOrInit !== null ? baseURLOrInit : { baseURL: baseURLOrInit, extraHTTPHeaders: extraHeaders };
    this.baseURL = init.baseURL;
    this.extraHeaders = init.extraHTTPHeaders ?? {};
    this.ignoreHTTPSErrors = !!init.ignoreHTTPSErrors;
    this.cookieStore = init.cookies ?? jarCookieStore(new CookieJar);
    this.timeout = init.timeout ?? 30000;
  }
  async get(url, options) {
    return this.fetch(url, { ...options, method: "GET" });
  }
  async head(url, options) {
    return this.fetch(url, { ...options, method: "HEAD" });
  }
  async post(url, options) {
    return this.fetch(url, { ...options, method: "POST" });
  }
  async put(url, options) {
    return this.fetch(url, { ...options, method: "PUT" });
  }
  async patch(url, options) {
    return this.fetch(url, { ...options, method: "PATCH" });
  }
  async delete(url, options) {
    return this.fetch(url, { ...options, method: "DELETE" });
  }
  async storageState(options) {
    if (this.disposed !== null) {
      throw new Error(`apiRequestContext.storageState: ${this.disposed}`);
    }
    const state = await this.cookieStore.storageState(options?.indexedDB !== undefined ? { indexedDB: options.indexedDB } : undefined);
    if (options?.path) {
      await fs8.mkdir(path7.dirname(options.path), { recursive: true });
      await fs8.writeFile(options.path, JSON.stringify(state, null, 2), { mode: 384 });
      try {
        await fs8.chmod(options.path, 384);
      } catch {}
    }
    return state;
  }
  async dispose(options) {
    this.disposed = options?.reason ?? "Request context disposed.";
  }
  setExtraHTTPHeaders(headers) {
    this.extraHeaders = { ...headers };
  }
  async fetch(urlOrRequest, options) {
    if (this.disposed !== null) {
      throw new Error(`apiRequestContext.fetch: ${this.disposed}`);
    }
    let url;
    let inherited = {};
    if (typeof urlOrRequest === "string") {
      url = urlOrRequest;
    } else {
      url = urlOrRequest.url();
      inherited = {
        method: urlOrRequest.method(),
        headers: urlOrRequest.headers(),
        data: urlOrRequest.postData() ?? undefined
      };
    }
    const resolved = this.baseURL ? new URL(url, this.baseURL).toString() : url;
    const u = new URL(resolved);
    if (options?.params) {
      const params = options.params instanceof URLSearchParams ? [...options.params.entries()] : typeof options.params === "string" ? [...new URLSearchParams(options.params).entries()] : Object.entries(options.params);
      for (const [k, v] of params)
        u.searchParams.append(k, String(v));
    }
    const headers = {};
    const setHeader = (name, value) => {
      removeHeader(headers, name);
      headers[name] = value;
    };
    for (const source of [this.extraHeaders, inherited.headers ?? {}, options?.headers ?? {}]) {
      for (const [k, v] of Object.entries(source))
        setHeader(k, String(v));
    }
    const hasHeader = (name) => Object.keys(headers).some((k) => k.toLowerCase() === name);
    let body = inherited.data;
    if (options?.data !== undefined) {
      if (typeof options.data === "string") {
        body = options.data;
      } else if (options.data instanceof Uint8Array) {
        body = options.data;
      } else {
        body = JSON.stringify(options.data);
        if (!hasHeader("content-type"))
          headers["content-type"] = "application/json";
      }
    } else if (options?.form !== undefined) {
      const form = options.form instanceof FormData ? options.form : null;
      if (form) {
        body = new URLSearchParams([...form.entries()].map(([k, v]) => [k, String(v)])).toString();
      } else {
        body = new URLSearchParams(Object.entries(options.form).map(([k, v]) => [k, String(v)])).toString();
      }
      if (!hasHeader("content-type"))
        headers["content-type"] = "application/x-www-form-urlencoded";
    } else if (options?.multipart instanceof FormData) {
      body = options.multipart;
    } else if (options?.multipart !== undefined) {
      const fd = new FormData;
      for (const [k, v] of Object.entries(options.multipart)) {
        if (v && typeof v === "object" && "buffer" in v) {
          const file = v;
          fd.append(k, new Blob([file.buffer], { type: file.mimeType ?? "application/octet-stream" }), file.name);
        } else {
          fd.append(k, String(v));
        }
      }
      body = fd;
    }
    const method = (options?.method ?? inherited.method ?? "GET").toUpperCase();
    const limit = options?.maxRedirects ?? 20;
    const timeout = options?.timeout ?? this.timeout;
    const signal = timeout > 0 ? AbortSignal.timeout(timeout) : undefined;
    let target = u.toString();
    let currentMethod = method;
    let payload = body;
    let res;
    for (let hops = 0;; hops++) {
      const hopHeaders = { ...headers };
      const cookieHeader = await this.cookieStore.headerFor(target);
      if (cookieHeader && !Object.keys(hopHeaders).some((k) => k.toLowerCase() === "cookie")) {
        hopHeaders.cookie = cookieHeader;
      }
      try {
        if (this.ignoreHTTPSErrors && target.startsWith("https:")) {
          res = await insecureHttpsFetch(target, currentMethod, hopHeaders, currentMethod === "GET" || currentMethod === "HEAD" ? undefined : payload, signal);
        } else {
          res = await globalThis.fetch(target, {
            redirect: "manual",
            method: currentMethod,
            headers: hopHeaders,
            body: currentMethod === "GET" || currentMethod === "HEAD" ? undefined : payload,
            signal
          });
        }
      } catch (err) {
        if (signal?.aborted)
          throw new Error(`Request timed out after ${timeout}ms`);
        throw err;
      }
      await this.cookieStore.store(target, setCookieValues(res.headers));
      const location = res.headers.get("location");
      if (limit === 0 || !REDIRECT_STATUSES2.includes(res.status) || !location)
        break;
      if (hops >= limit) {
        await res.body?.cancel();
        throw new Error(`Max redirect count of ${limit} exceeded`);
      }
      await res.body?.cancel();
      const next = new URL(location, target);
      removeHeader(headers, "cookie");
      if (next.origin !== new URL(target).origin) {
        removeHeader(headers, "authorization");
        removeHeader(headers, "proxy-authorization");
      }
      target = next.toString();
      if ((res.status === 301 || res.status === 302) && currentMethod === "POST" || res.status === 303 && currentMethod !== "GET" && currentMethod !== "HEAD") {
        currentMethod = "GET";
        payload = undefined;
        for (const h of ["content-encoding", "content-language", "content-length", "content-location", "content-type"]) {
          removeHeader(headers, h);
        }
      }
    }
    const bodyBytes = Buffer.from(await res.arrayBuffer());
    const hdrObj = {};
    const hdrArray = [];
    res.headers.forEach((val, key) => {
      if (key.toLowerCase() === "set-cookie")
        return;
      hdrObj[key] = val;
      hdrArray.push({ name: key, value: val });
    });
    const setCookies = setCookieValues(res.headers);
    if (setCookies.length) {
      hdrObj["set-cookie"] = setCookies.join(`
`);
      for (const v of setCookies)
        hdrArray.push({ name: "Set-Cookie", value: v });
    }
    const finalUrl = target;
    const status = res.status;
    const statusText = res.statusText;
    const response = {
      ...{ _apiName: "APIResponse" },
      status: () => status,
      statusText: () => statusText,
      ok: () => status >= 200 && status <= 299,
      url: () => finalUrl,
      headers: () => ({ ...hdrObj }),
      headersArray: () => hdrArray.map((h) => ({ ...h })),
      headerValue: async (name) => {
        const lower = name.toLowerCase();
        const values = hdrArray.filter((h) => h.name.toLowerCase() === lower).map((h) => h.value);
        return values.length ? values.join(lower === "set-cookie" ? `
` : ", ") : null;
      },
      headerValues: async (name) => {
        const lower = name.toLowerCase();
        return hdrArray.filter((h) => h.name.toLowerCase() === lower).map((h) => h.value);
      },
      body: async () => Buffer.from(bodyBytes),
      text: async () => bodyBytes.toString("utf8"),
      json: async () => JSON.parse(bodyBytes.toString("utf8")),
      dispose: async () => {}
    };
    if (options?.failOnStatusCode && (status < 200 || status >= 400)) {
      let text = bodyBytes.toString("utf8");
      if (text.length > 1000)
        text = text.substring(0, 997) + "...";
      throw new Error(`${status} ${statusText}${text ? `
Response text:
${text}` : ""}`);
    }
    return response;
  }
}
async function insecureHttpsFetch(url, method, headers, body, signal) {
  const reqHeaders = { ...headers };
  let bodyBuf;
  if (body instanceof FormData) {
    const tmp = new globalThis.Response(body);
    const ct = tmp.headers.get("content-type");
    if (ct && !Object.keys(reqHeaders).some((k) => k.toLowerCase() === "content-type")) {
      reqHeaders["content-type"] = ct;
    }
    bodyBuf = Buffer.from(await tmp.arrayBuffer());
  } else if (typeof body === "string") {
    bodyBuf = Buffer.from(body, "utf8");
  } else if (body instanceof Uint8Array) {
    bodyBuf = Buffer.from(body.buffer, body.byteOffset, body.byteLength);
  }
  return new Promise((resolve, reject) => {
    const req = https.request(url, { method, headers: reqHeaders, rejectUnauthorized: false, signal }, (res) => {
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => {
        const hdrs = new Headers;
        for (const [k, v] of Object.entries(res.headers)) {
          if (v === undefined)
            continue;
          if (Array.isArray(v)) {
            for (const item of v)
              hdrs.append(k, item);
          } else {
            hdrs.append(k, v);
          }
        }
        const status = res.statusCode ?? 200;
        let raw = Buffer.concat(chunks);
        if (status === 204 || status === 205 || status === 304) {
          resolve(new globalThis.Response(null, {
            status,
            statusText: res.statusMessage ?? "",
            headers: hdrs
          }));
          return;
        }
        const encHeader = res.headers["content-encoding"];
        if (encHeader && raw.length > 0) {
          const encodings = (Array.isArray(encHeader) ? encHeader.join(",") : encHeader).split(",").map((s) => s.trim().toLowerCase()).filter(Boolean).reverse();
          try {
            for (const enc of encodings) {
              if (enc === "gzip" || enc === "x-gzip") {
                raw = zlib2.gunzipSync(raw);
              } else if (enc === "deflate") {
                try {
                  raw = zlib2.inflateSync(raw);
                } catch {
                  raw = zlib2.inflateRawSync(raw);
                }
              } else if (enc === "br") {
                raw = zlib2.brotliDecompressSync(raw);
              } else if (enc === "identity") {}
            }
          } catch (err) {
            reject(err);
            return;
          }
        }
        resolve(new globalThis.Response(new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength), {
          status,
          statusText: res.statusMessage ?? "",
          headers: hdrs
        }));
      });
      res.on("error", reject);
    });
    req.on("error", reject);
    if (bodyBuf)
      req.write(bodyBuf);
    req.end();
  });
}
instrumentApi(PageImpl.prototype, "page", undefined, [
  "refreshFramesAfterNavigation",
  "runPopupLoop",
  "ensureDialogLoop",
  "runDialogLoop",
  "ensureFileChooserLoop",
  "runFileChooserLoop",
  "syncWorkers",
  "flushWorkers",
  "readConsole",
  "flushConsole",
  "deliverConsole",
  "readNetwork",
  "flushNetwork",
  "deliverNetwork",
  "readFrameEvents",
  "flushFrames",
  "deliverFrames",
  "syncTelemetryWatermark",
  "runRouteLoop",
  "syncFetchPatterns",
  "ensureWsRouteInstalled",
  "waitDialogReady",
  "flushNetworkNow",
  "flushHarRecorders",
  "cleanup",
  "finalizeVideo",
  "videoHandle",
  "captureTraceScreenshot",
  "captureTraceHtml",
  "flushTelemetryForTrace"
]);
instrumentApi(BrowserContextImpl.prototype, "browserContext", undefined, [
  "attachChildSession",
  "syncPageRoutes",
  "syncServiceWorkers",
  "flushServiceWorkers",
  "videos",
  "startHarRecording",
  "isTracingActive"
]);
instrumentApi(APIRequestContextImpl.prototype, "apiRequestContext");
instrumentApi(VideoImpl.prototype, "video", undefined, [
  "markFinalized",
  "markFailed",
  "isFinalized"
]);

// src/expect.ts
function setActiveExpectContext(ctx) {
  globalThis.__playrightExpectContext = ctx;
}
function getActiveExpectContext() {
  return globalThis.__playrightExpectContext ?? null;
}
function clearTransientErrorMeta(ctx) {
  if (!ctx)
    return;
  ctx.lastFailedLocator = undefined;
  ctx.lastExpected = undefined;
  ctx.lastActual = undefined;
  ctx.lastDiffPaths = undefined;
  ctx.lastNearMatches = undefined;
}
function recordErrorMeta(err, locatorDesc) {
  const ctx = getActiveExpectContext();
  if (ctx) {
    if (locatorDesc) {
      ctx.lastFailedLocator = locatorDesc;
    }
    if (err instanceof PlayRightRpcError || typeof err === "object" && err !== null && err.name === "PlayRightRpcError") {
      const rpc = err;
      if (rpc.expected !== undefined)
        ctx.lastExpected = rpc.expected;
      if (rpc.actual !== undefined)
        ctx.lastActual = rpc.actual;
      if (rpc.nearMatches)
        ctx.lastNearMatches = rpc.nearMatches;
      if (rpc.code === "VISUAL_DIFF_FAILED" && rpc.expected && rpc.actual) {
        ctx.lastDiffPaths = {
          expected: rpc.expected,
          actual: rpc.actual,
          diff: rpc.snapshotPath
        };
      }
    }
  }
  throw err;
}
function handleSoftOrThrow(err, soft) {
  const ctx = getActiveExpectContext();
  if (isTestAbortedError(err))
    throw err;
  if (soft && ctx) {
    if (!ctx.softErrors)
      ctx.softErrors = [];
    ctx.softErrors.push(err instanceof Error ? err : new Error(String(err)));
    return;
  }
  throw err;
}
var VIEWPORT_RATIO_FN = `(el) => new Promise((resolve) => {
  const byRect = () => {
    const r = el.getBoundingClientRect();
    const area = r.width * r.height;
    if (!(area > 0)) return 0;
    const w = Math.min(r.right, window.innerWidth) - Math.max(r.left, 0);
    const h = Math.min(r.bottom, window.innerHeight) - Math.max(r.top, 0);
    return w > 0 && h > 0 ? (w * h) / area : 0;
  };
  // IntersectionObserver also accounts for clipping ancestors, but needs a rendered frame;
  // fall back to plain geometry when none is produced.
  let done = false;
  const finish = (v) => { if (!done) { done = true; resolve(v); } };
  try {
    const io = new IntersectionObserver((entries) => {
      io.disconnect();
      finish(entries[entries.length - 1].intersectionRatio);
    });
    io.observe(el);
  } catch (_) {
    finish(byRect());
  }
  setTimeout(() => finish(byRect()), 150);
})`;
function recursiveEquals(a, b, seen = new Map, strict = false) {
  const asym = asymmetricResult(a, b);
  if (asym !== undefined)
    return asym;
  if (typeof a === "number" && typeof b === "number")
    return Object.is(a, b);
  if (a === b)
    return true;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object")
    return false;
  if (seen.get(a) === b)
    return true;
  seen.set(a, b);
  if (a instanceof Date || b instanceof Date) {
    return a instanceof Date && b instanceof Date && a.getTime() === b.getTime();
  }
  if (a instanceof RegExp || b instanceof RegExp) {
    return a instanceof RegExp && b instanceof RegExp && a.source === b.source && a.flags === b.flags;
  }
  if (a instanceof Error || b instanceof Error) {
    return a instanceof Error && b instanceof Error && a.message === b.message && a.name === b.name;
  }
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length)
      return false;
    return a.every((item, i) => recursiveEquals(item, b[i], seen, strict));
  }
  if (a instanceof Map || b instanceof Map || a instanceof Set || b instanceof Set) {
    try {
      assert.deepStrictEqual(a, b);
      return true;
    } catch {
      return false;
    }
  }
  if (ArrayBuffer.isView(a) || ArrayBuffer.isView(b)) {
    if (!ArrayBuffer.isView(a) || !ArrayBuffer.isView(b))
      return false;
    const x = new Uint8Array(a.buffer, a.byteOffset, a.byteLength);
    const y = new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
    return x.length === y.length && x.every((v, i) => v === y[i]);
  }
  if (strict && Object.getPrototypeOf(a) !== Object.getPrototypeOf(b))
    return false;
  const defined = (o) => Object.keys(o).filter((k) => strict || o[k] !== undefined);
  const ka = defined(a);
  const kb = new Set(defined(b));
  if (ka.length !== kb.size)
    return false;
  return ka.every((k) => kb.has(k) && recursiveEquals(a[k], b[k], seen, strict));
}
var ASYMMETRIC_MATCHER = Symbol.for("jest.asymmetricMatcher");
function isAsymmetric(v) {
  return !!v && typeof v === "object" && typeof v.asymmetricMatch === "function";
}
function asymmetricResult(a, b) {
  const isA = isAsymmetric(a);
  const isB = isAsymmetric(b);
  if (isA && isB)
    return;
  if (isA)
    return a.asymmetricMatch(b);
  if (isB)
    return b.asymmetricMatch(a);
  return;
}
function containsAsymmetric(v, seen = new Set) {
  if (isAsymmetric(v))
    return true;
  if (!v || typeof v !== "object" || seen.has(v))
    return false;
  seen.add(v);
  return Object.values(v).some((x) => containsAsymmetric(x, seen));
}
function hasProperty(obj, prop) {
  if (obj === null || obj === undefined)
    return false;
  if (Object.prototype.hasOwnProperty.call(obj, prop))
    return true;
  return hasProperty(Object.getPrototypeOf(obj), prop);
}
function parsePropertyPath(propertyPath) {
  if (Array.isArray(propertyPath)) {
    return propertyPath.map((segment) => String(segment));
  }
  const parts = [];
  let i = 0;
  const len = propertyPath.length;
  while (i < len) {
    if (propertyPath[i] === ".") {
      i++;
      continue;
    }
    if (propertyPath[i] === "[") {
      i++;
      if (i < len && (propertyPath[i] === '"' || propertyPath[i] === "'")) {
        const quote = propertyPath[i++];
        let segment = "";
        while (i < len && propertyPath[i] !== quote) {
          if (propertyPath[i] === "\\" && i + 1 < len) {
            i++;
          }
          segment += propertyPath[i++];
        }
        if (i < len && propertyPath[i] === quote)
          i++;
        if (i < len && propertyPath[i] === "]")
          i++;
        parts.push(segment);
      } else {
        let segment = "";
        while (i < len && propertyPath[i] !== "]") {
          segment += propertyPath[i++];
        }
        if (i < len && propertyPath[i] === "]")
          i++;
        parts.push(segment);
      }
    } else {
      let segment = "";
      while (i < len && propertyPath[i] !== "." && propertyPath[i] !== "[") {
        segment += propertyPath[i++];
      }
      parts.push(segment);
    }
  }
  return parts;
}
function getPropertyPath(obj, segments) {
  if (segments.length === 0) {
    return { hasEndProp: false, value: undefined, traversedPath: [] };
  }
  let cur = obj;
  const traversedPath = [];
  for (let i = 0;i < segments.length; i++) {
    if (cur === null || cur === undefined) {
      return { hasEndProp: false, value: undefined, traversedPath };
    }
    const seg = segments[i];
    if (!hasProperty(cur, seg)) {
      return { hasEndProp: false, value: undefined, traversedPath };
    }
    traversedPath.push(seg);
    cur = cur[seg];
  }
  return { hasEndProp: true, value: cur, traversedPath };
}

class AsymmetricMatcher {
  $$typeof = ASYMMETRIC_MATCHER;
  sample;
  inverse;
  constructor(sample, inverse = false) {
    this.sample = sample;
    this.inverse = inverse;
  }
  describe() {
    return `${this.toString()} ${fmtValue(this.sample)}`;
  }
}

class AnyMatcher extends AsymmetricMatcher {
  constructor(sample) {
    if (typeof sample === "undefined") {
      throw new TypeError("any() expects to be passed a constructor function. Please pass one or use anything() to match any object.");
    }
    super(sample);
  }
  asymmetricMatch(other) {
    const s = this.sample;
    if (s === String)
      return typeof other === "string" || other instanceof String;
    if (s === Number)
      return typeof other === "number" || other instanceof Number;
    if (s === Function)
      return typeof other === "function" || other instanceof Function;
    if (s === Boolean)
      return typeof other === "boolean" || other instanceof Boolean;
    if (s === BigInt)
      return typeof other === "bigint" || other instanceof BigInt;
    if (s === Symbol)
      return typeof other === "symbol" || other instanceof Symbol;
    if (s === Object)
      return typeof other === "object";
    return typeof s === "function" && other instanceof s;
  }
  toString() {
    return "Any";
  }
  describe() {
    return `Any<${this.sample.name || "Function"}>`;
  }
}

class AnythingMatcher extends AsymmetricMatcher {
  constructor() {
    super(undefined);
  }
  asymmetricMatch(other) {
    return other !== null && other !== undefined;
  }
  toString() {
    return "Anything";
  }
  describe() {
    return "Anything";
  }
}

class ObjectContainingMatcher extends AsymmetricMatcher {
  asymmetricMatch(other) {
    if (typeof this.sample !== "object" || this.sample === null) {
      throw new Error(`You must provide an object to ${this.toString()}, not '${typeof this.sample}'.`);
    }
    let result = true;
    for (const prop in this.sample) {
      if (!hasProperty(other, prop) || !recursiveEquals(this.sample[prop], other[prop])) {
        result = false;
        break;
      }
    }
    return this.inverse ? !result : result;
  }
  toString() {
    return `Object${this.inverse ? "Not" : ""}Containing`;
  }
}

class ArrayContainingMatcher extends AsymmetricMatcher {
  asymmetricMatch(other) {
    if (!Array.isArray(this.sample)) {
      throw new Error(`You must provide an array to ${this.toString()}, not '${typeof this.sample}'.`);
    }
    const result = this.sample.length === 0 || Array.isArray(other) && this.sample.every((item) => other.some((another) => recursiveEquals(item, another)));
    return this.inverse ? !result : result;
  }
  toString() {
    return `Array${this.inverse ? "Not" : ""}Containing`;
  }
}

class StringContainingMatcher extends AsymmetricMatcher {
  constructor(sample, inverse = false) {
    if (typeof sample !== "string")
      throw new Error("Expected is not a string");
    super(sample, inverse);
  }
  asymmetricMatch(other) {
    const result = typeof other === "string" && other.includes(this.sample);
    return this.inverse ? !result : result;
  }
  toString() {
    return `String${this.inverse ? "Not" : ""}Containing`;
  }
}

class StringMatchingMatcher extends AsymmetricMatcher {
  constructor(sample, inverse = false) {
    if (typeof sample !== "string" && !(sample instanceof RegExp)) {
      throw new Error("Expected is not a String or a RegExp");
    }
    super(new RegExp(sample), inverse);
  }
  asymmetricMatch(other) {
    this.sample.lastIndex = 0;
    const result = typeof other === "string" && this.sample.test(other);
    return this.inverse ? !result : result;
  }
  toString() {
    return `String${this.inverse ? "Not" : ""}Matching`;
  }
}
function closeTo(expected, received, precision) {
  if (received === expected && Math.abs(received) === Infinity) {
    return { pass: true, receivedDiff: 0, expectedDiff: 0 };
  }
  const expectedDiff = Math.pow(10, -precision) / 2;
  const receivedDiff = Math.abs(expected - received);
  return { pass: receivedDiff < expectedDiff, receivedDiff, expectedDiff };
}

class CloseToMatcher extends AsymmetricMatcher {
  precision;
  constructor(sample, precision = 2, inverse = false) {
    if (typeof sample !== "number")
      throw new Error("Expected is not a Number");
    if (typeof precision !== "number")
      throw new Error("Precision is not a Number");
    super(sample, inverse);
    this.precision = precision;
  }
  asymmetricMatch(other) {
    if (typeof other !== "number")
      return false;
    const result = closeTo(this.sample, other, this.precision).pass;
    return this.inverse ? !result : result;
  }
  toString() {
    return `Number${this.inverse ? "Not" : ""}CloseTo`;
  }
  describe() {
    return `${this.toString()} ${this.sample} (${this.precision} digit${this.precision === 1 ? "" : "s"})`;
  }
}
var asymmetricFactories = {
  any: (sample) => new AnyMatcher(sample),
  anything: () => new AnythingMatcher,
  objectContaining: (sample) => new ObjectContainingMatcher(sample),
  arrayContaining: (sample) => new ArrayContainingMatcher(sample),
  stringContaining: (sample) => new StringContainingMatcher(sample),
  stringMatching: (sample) => new StringMatchingMatcher(sample),
  closeTo: (sample, precision) => new CloseToMatcher(sample, precision),
  not: {
    objectContaining: (sample) => new ObjectContainingMatcher(sample, true),
    arrayContaining: (sample) => new ArrayContainingMatcher(sample, true),
    stringContaining: (sample) => new StringContainingMatcher(sample, true),
    stringMatching: (sample) => new StringMatchingMatcher(sample, true),
    closeTo: (sample, precision) => new CloseToMatcher(sample, precision, true)
  }
};
function matchesObjectSubset(actual, expected) {
  const asym = asymmetricResult(actual, expected);
  if (asym !== undefined)
    return asym;
  if (expected instanceof RegExp) {
    return actual instanceof RegExp && actual.source === expected.source && actual.flags === expected.flags;
  }
  if (expected === null || typeof expected !== "object") {
    return Object.is(actual, expected);
  }
  if (actual === null || typeof actual !== "object")
    return false;
  if (expected instanceof Date) {
    return actual instanceof Date && actual.getTime() === expected.getTime();
  }
  if (Array.isArray(expected)) {
    return Array.isArray(actual) && actual.length === expected.length && expected.every((item, i) => matchesObjectSubset(actual[i], item));
  }
  return Object.keys(expected).every((key) => (key in actual) && matchesObjectSubset(actual[key], expected[key]));
}
function fmtValue(v) {
  if (typeof v === "string")
    return JSON.stringify(v);
  if (v instanceof RegExp)
    return String(v);
  if (v === undefined)
    return "undefined";
  if (isAsymmetric(v))
    return describeAsymmetric(v);
  try {
    if (containsAsymmetric(v)) {
      const shown = [];
      const json = JSON.stringify(v, (_k, x) => {
        if (!isAsymmetric(x))
          return x;
        shown.push(describeAsymmetric(x));
        return `\x01${shown.length - 1}\x01`;
      });
      return json.replace(/"\\u0001(\d+)\\u0001"/g, (_m, i) => shown[Number(i)]);
    }
    return JSON.stringify(v) ?? String(v);
  } catch {
    return String(v);
  }
}
function describeAsymmetric(v) {
  const d = v.describe;
  return typeof d === "function" ? d.call(v) : v.toString();
}
function ariaSnapshotAssertion(expected) {
  const source = unshiftAriaTemplate(expected);
  return { assert: "to_match_aria_snapshot", template: parseAriaTemplate(source), expected: source };
}
function resolveAriaSnapshotPath(name, ctx) {
  let segments;
  if (name !== undefined) {
    if (typeof name !== "string" || !name.trim()) {
      throw new Error("toMatchAriaSnapshot() snapshot name must be a non-empty string");
    }
    const rawSegments = name.split(/[\\/]+/).filter(Boolean);
    if (rawSegments.length === 0) {
      throw new Error("toMatchAriaSnapshot() snapshot name must be a non-empty string");
    }
    const last = rawSegments[rawSegments.length - 1];
    if (!path8.extname(last)) {
      rawSegments[rawSegments.length - 1] = `${last}.aria.yml`;
    }
    segments = rawSegments;
  } else {
    const seq = ctx ? ctx.ariaSnapshotSeq = (ctx.ariaSnapshotSeq ?? 0) + 1 : 1;
    const baseTitle = ctx?.testInfo.titlePath.join("-") || "snapshot";
    const safeBase = baseTitle.replace(/[^a-zA-Z0-9._-]+/g, "-");
    segments = [`${safeBase}-${seq}.aria.yml`];
  }
  if (typeof ctx?.testInfo.snapshotPath === "function") {
    return ctx.testInfo.snapshotPath(...segments);
  }
  const specFile = ctx?.testInfo.file ?? path8.join(process.cwd(), "default.spec.ts");
  const specDir = path8.dirname(specFile);
  const specBase = path8.basename(specFile);
  const snapshotDir = ctx?.snapshotDir ?? "__screenshots__";
  return path8.join(specDir, snapshotDir, specBase, ...segments);
}
function makeLocatorAssertions(loc, negate, soft = false, customMatchers = {}) {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;
  const runAssert = async (assertion, timeout) => {
    if (!soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    try {
      await loc.client.send(loc.sessionId, "assert_locator", {
        locator: loc.chain,
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout
      });
    } catch (err) {
      if (isTestAbortedError(err))
        throw err;
      try {
        recordErrorMeta(err, loc.describe());
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
    }
  };
  const runPolled = async (label, expectedDesc, read, accept, timeout) => {
    const ctx = getActiveExpectContext();
    if (!soft)
      clearTransientErrorMeta(ctx);
    const budget = timeout ?? defaultTimeout;
    const deadline = Date.now() + budget;
    let received = "element not found";
    for (;; ) {
      try {
        const value = await read();
        received = fmtValue(value);
        if (accept(value) !== negate)
          return;
      } catch (err) {
        if (isTestAbortedError(err))
          throw err;
        const code = err.code;
        if (code !== "ELEMENT_NOT_FOUND") {
          try {
            recordErrorMeta(err, loc.describe());
          } catch (recorded) {
            handleSoftOrThrow(recorded, soft);
            return;
          }
        }
        if (code === "ELEMENT_NOT_FOUND" && negate && label.startsWith("toBeInViewport"))
          return;
        received = "element not found";
      }
      if (Date.now() >= deadline)
        break;
      await abortableDelay(Math.min(50, Math.max(1, deadline - Date.now())));
    }
    if (ctx) {
      ctx.lastFailedLocator = loc.describe();
      ctx.lastExpected = negate ? `not ${expectedDesc}` : expectedDesc;
      ctx.lastActual = received;
    }
    handleSoftOrThrow(new Error(`expect(locator).${negate ? "not." : ""}${label} failed after ${budget}ms

Expected: ${negate ? "not " : ""}${expectedDesc}
Received: ${received}`), soft);
  };
  const rawValueBase = makeValueAssertions(loc, negate, soft, false, {});
  const valueBase = {};
  for (const k of Object.keys(rawValueBase)) {
    if (k !== "not" && k !== "resolves" && k !== "rejects")
      valueBase[k] = rawValueBase[k];
  }
  return attachCustomMatchers({
    ...valueBase,
    get not() {
      return makeLocatorAssertions(loc, !negate, soft, customMatchers);
    },
    toBeInViewport: (opts) => {
      const ratio = opts?.ratio;
      return runPolled("toBeInViewport()", ratio === undefined ? "viewport ratio > 0" : `viewport ratio >= ${ratio}`, () => loc.evaluateImmediate(VIEWPORT_RATIO_FN, undefined), (seen) => ratio === undefined || ratio === 0 ? seen > 0 : seen >= ratio - 0.000000001, opts?.timeout);
    },
    toHaveCSS: (name, value, opts) => runPolled(`toHaveCSS(${JSON.stringify(name)})`, fmtValue(value), () => loc.evaluateImmediate("(el, prop) => getComputedStyle(el).getPropertyValue(prop)", name), (seen) => value instanceof RegExp ? new RegExp(value.source, value.flags.replace(/g/g, "")).test(seen) : seen === value, opts?.timeout),
    toBeVisible: (opts) => runAssert({ assert: "to_be_visible" }, opts?.timeout),
    toBeHidden: (opts) => runAssert({ assert: "to_be_hidden" }, opts?.timeout),
    toBeEnabled: (opts) => runAssert({ assert: "to_be_enabled" }, opts?.timeout),
    toBeDisabled: (opts) => runAssert({ assert: "to_be_disabled" }, opts?.timeout),
    toBeChecked: (opts) => runAssert({ assert: "to_be_checked", checked: opts?.checked ?? true }, opts?.timeout),
    toBeFocused: (opts) => runAssert({ assert: "to_be_focused" }, opts?.timeout),
    toHaveText: (expected, opts) => {
      const matchAll = Array.isArray(expected);
      const arr = matchAll ? expected : [expected];
      const matchers = arr.map((x) => toStringMatcher(x, true));
      return runAssert({
        assert: "to_have_text",
        expected: matchers,
        use_inner_text: !!opts?.useInnerText,
        ignore_case: !!opts?.ignoreCase,
        match_all: matchAll
      }, opts?.timeout);
    },
    toContainText: (expected, opts) => {
      const matchAll = Array.isArray(expected);
      const arr = matchAll ? expected : [expected];
      const matchers = arr.map((x) => toStringMatcher(x, false));
      return runAssert({
        assert: "to_contain_text",
        expected: matchers,
        ignore_case: !!opts?.ignoreCase,
        match_all: matchAll
      }, opts?.timeout);
    },
    toHaveValue: (value, opts) => runAssert({ assert: "to_have_value", expected: toStringMatcher(value, true) }, opts?.timeout),
    toHaveAttribute: (name, value, opts) => runAssert({
      assert: "to_have_attribute",
      name,
      expected: value !== undefined ? toStringMatcher(value, true) : undefined
    }, opts?.timeout),
    toHaveClass: (expected, opts) => {
      const matchAll = Array.isArray(expected);
      const arr = matchAll ? expected : [expected];
      const matchers = arr.map((x) => toStringMatcher(x, true));
      return runAssert({ assert: "to_have_class", expected: matchers, match_all: matchAll }, opts?.timeout);
    },
    toContainClass: (expected, opts) => {
      if (Array.isArray(expected)) {
        const requiredLists = expected.map((e) => e.trim().split(/\s+/).filter(Boolean));
        return runPolled(`toContainClass(${fmtValue(expected)})`, fmtValue(expected), () => loc.evaluateAll('(els) => els.map((el) => typeof el.className === "string" ? el.className : (el.getAttribute("class") ?? ""))'), (seen) => seen.length === requiredLists.length && requiredLists.every((req, i) => {
          const actual = new Set((seen[i] ?? "").trim().split(/\s+/).filter(Boolean));
          return req.every((cls) => actual.has(cls));
        }), opts?.timeout);
      }
      const required = expected.trim().split(/\s+/).filter(Boolean);
      return runPolled(`toContainClass(${fmtValue(expected)})`, fmtValue(expected), () => loc.evaluateImmediate('(el) => typeof el.className === "string" ? el.className : (el.getAttribute("class") ?? "")', undefined), (seen) => {
        const actual = new Set(seen.trim().split(/\s+/).filter(Boolean));
        return required.every((cls) => actual.has(cls));
      }, opts?.timeout);
    },
    toHaveCount: (count, opts) => runAssert({ assert: "to_have_count", count }, opts?.timeout),
    toBeEmpty: (opts) => runAssert({ assert: "to_be_empty" }, opts?.timeout),
    toBeAttached: (opts) => runAssert({ assert: "to_be_attached", attached: opts?.attached ?? true }, opts?.timeout),
    toBeEditable: (opts) => runAssert({ assert: "to_be_editable", editable: opts?.editable ?? true }, opts?.timeout),
    toHaveId: (id, opts) => runAssert({ assert: "to_have_id", expected: toStringMatcher(id, true) }, opts?.timeout),
    toHaveValues: (values, opts) => runAssert({ assert: "to_have_values", expected: values.map((v) => toStringMatcher(v, true)) }, opts?.timeout),
    toHaveAccessibleName: (name, opts) => runAssert({
      assert: "to_have_accessible_name",
      expected: toStringMatcher(name, true),
      ignore_case: !!opts?.ignoreCase
    }, opts?.timeout),
    toHaveAccessibleDescription: (description, opts) => runAssert({
      assert: "to_have_accessible_description",
      expected: toStringMatcher(description, true),
      ignore_case: !!opts?.ignoreCase
    }, opts?.timeout),
    toHaveAccessibleErrorMessage: (errorMessage, opts) => runAssert({
      assert: "to_have_accessible_error_message",
      expected: toStringMatcher(errorMessage, true),
      ignore_case: !!opts?.ignoreCase
    }, opts?.timeout),
    toHaveRole: (role, opts) => runAssert({ assert: "to_have_role", role }, opts?.timeout),
    toHaveJSProperty: (name, value, opts) => runPolled(`toHaveJSProperty(${JSON.stringify(name)})`, fmtValue(value), async () => {
      const res = await loc.evaluateImmediate(`(el, prop) => {
              const v = el[prop];
              if (typeof v === 'number') {
                if (Number.isNaN(v)) return { __pr_num: 'NaN' };
                if (v === Infinity) return { __pr_num: 'Infinity' };
                if (v === -Infinity) return { __pr_num: '-Infinity' };
                if (Object.is(v, -0)) return { __pr_num: '-0' };
              }
              return v;
            }`, name);
      if (res && typeof res === "object" && "__pr_num" in res) {
        const tag = res.__pr_num;
        if (tag === "NaN")
          return NaN;
        if (tag === "Infinity")
          return Infinity;
        if (tag === "-Infinity")
          return -Infinity;
        if (tag === "-0")
          return -0;
      }
      return res;
    }, (seen) => recursiveEquals(seen, value), opts?.timeout),
    toMatchAriaSnapshot: async (expectedOrOpts, opts) => {
      const ctx = getActiveExpectContext();
      if (typeof expectedOrOpts === "string") {
        let assertion;
        try {
          assertion = ariaSnapshotAssertion(expectedOrOpts);
        } catch (err) {
          if (!soft)
            clearTransientErrorMeta(ctx);
          const detail = err instanceof Error ? err.message : String(err);
          const wrapped = new Error(`expect(locator).${negate ? "not." : ""}toMatchAriaSnapshot(expected) failed

Error: ${detail}`);
          try {
            recordErrorMeta(wrapped, loc.describe());
          } catch (recorded) {
            handleSoftOrThrow(recorded, soft);
          }
          return;
        }
        return runAssert(assertion, opts?.timeout);
      }
      if (expectedOrOpts !== undefined && (typeof expectedOrOpts !== "object" || expectedOrOpts === null || Array.isArray(expectedOrOpts))) {
        if (!soft)
          clearTransientErrorMeta(ctx);
        const wrapped = new Error(`expect(locator).${negate ? "not." : ""}toMatchAriaSnapshot() failed

Error: expected argument must be a YAML template string or an options object { name?, timeout? }`);
        try {
          recordErrorMeta(wrapped, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
        return;
      }
      if (negate) {
        if (!soft)
          clearTransientErrorMeta(ctx);
        handleSoftOrThrow(new Error("expect(locator).not.toMatchAriaSnapshot() cannot be used with snapshot files (.aria.yml)"), soft);
        return;
      }
      const fileOpts = expectedOrOpts;
      const timeout = fileOpts?.timeout ?? opts?.timeout ?? defaultTimeout;
      let snapshotPath;
      try {
        snapshotPath = resolveAriaSnapshotPath(fileOpts?.name, ctx);
      } catch (err) {
        if (!soft)
          clearTransientErrorMeta(ctx);
        const detail = err instanceof Error ? err.message : String(err);
        const wrapped = new Error(`expect(locator).toMatchAriaSnapshot() failed

Error: ${detail}`);
        try {
          recordErrorMeta(wrapped, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
        return;
      }
      if (!soft)
        clearTransientErrorMeta(ctx);
      const writeActualSnapshot = async () => {
        const actual = await loc.ariaSnapshot({ timeout });
        const normalized = actual.endsWith(`
`) ? actual : `${actual}
`;
        fs9.mkdirSync(path8.dirname(snapshotPath), { recursive: true });
        fs9.writeFileSync(snapshotPath, normalized, "utf8");
      };
      if (!fs9.existsSync(snapshotPath)) {
        try {
          await writeActualSnapshot();
        } catch (err) {
          if (isTestAbortedError(err))
            throw err;
          try {
            recordErrorMeta(err, loc.describe());
          } catch (recorded) {
            handleSoftOrThrow(recorded, soft);
          }
          return;
        }
        if (ctx?.updateSnapshots) {
          return;
        }
        handleSoftOrThrow(new Error(`A snapshot doesn't exist at ${snapshotPath}, writing actual.`), soft);
        return;
      }
      const fileContent = fs9.readFileSync(snapshotPath, "utf8");
      let assertion;
      try {
        const trimmed = fileContent.trimEnd();
        assertion = {
          assert: "to_match_aria_snapshot",
          template: parseAriaTemplate(trimmed),
          expected: trimmed
        };
      } catch (err) {
        if (ctx?.updateSnapshots) {
          try {
            await writeActualSnapshot();
          } catch (writeErr) {
            if (isTestAbortedError(writeErr))
              throw writeErr;
            try {
              recordErrorMeta(writeErr, loc.describe());
            } catch (recorded) {
              handleSoftOrThrow(recorded, soft);
            }
          }
          return;
        }
        const detail = err instanceof Error ? err.message : String(err);
        const wrapped = new Error(`expect(locator).toMatchAriaSnapshot() failed

Snapshot: ${snapshotPath}
Error: ${detail}`);
        try {
          recordErrorMeta(wrapped, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
        return;
      }
      try {
        await loc.client.send(loc.sessionId, "assert_locator", {
          locator: loc.chain,
          assertion,
          negate: false,
          timeout_ms: timeout
        });
        return;
      } catch (err) {
        if (isTestAbortedError(err))
          throw err;
        if (ctx?.updateSnapshots) {
          try {
            await writeActualSnapshot();
          } catch (writeErr) {
            if (isTestAbortedError(writeErr))
              throw writeErr;
            try {
              recordErrorMeta(writeErr, loc.describe());
            } catch (recorded) {
              handleSoftOrThrow(recorded, soft);
            }
          }
          return;
        }
        if (err instanceof Error && !err.message.includes(snapshotPath)) {
          err.message = `${err.message}

Snapshot: ${snapshotPath}`;
        }
        try {
          recordErrorMeta(err, loc.describe());
        } catch (recorded) {
          handleSoftOrThrow(recorded, soft);
        }
      }
    },
    toMatchScreenshot: (nameOrOpts, opts) => runMatchScreenshot(loc.client, loc.sessionId, loc, nameOrOpts, opts, negate, soft),
    toHaveScreenshot: (nameOrOpts, opts) => runMatchScreenshot(loc.client, loc.sessionId, loc, nameOrOpts, opts, negate, soft),
    toPassAccessibilityAudit: async (opts) => {
      if (!soft)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runAccessibilityAudit(loc, opts);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const maxV = opts?.maxViolations ?? 0;
          const msg = negate ? `expect(locator).not.toPassAccessibilityAudit() failed: expected more than ${maxV} violation(s), but found ${result.violations.length} on ${result.url}` : formatAccessibilityFailure(result, maxV);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft)
          throw err;
        handleSoftOrThrow(err, true);
      }
    }
  }, loc, negate, soft, false, customMatchers);
}
function makePageAssertions(page, negate, soft = false, customMatchers = {}) {
  const defaultTimeout = getActiveExpectContext()?.defaultExpectTimeout ?? 5000;
  const runAssert = async (assertion, timeout) => {
    if (!soft) {
      clearTransientErrorMeta(getActiveExpectContext());
    }
    try {
      await page.client.send(page.sessionId, "assert_page", {
        assertion,
        negate,
        timeout_ms: timeout ?? defaultTimeout
      });
      return true;
    } catch (err) {
      if (isTestAbortedError(err))
        throw err;
      try {
        recordErrorMeta(err, "page");
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
      return false;
    }
  };
  const syncPageUrl = async () => {
    try {
      const resp = await page.client.send(page.sessionId, "locator_query", {
        query: { query: "page_url" }
      });
      if (resp.data?.payload)
        page.setKnownUrl(String(resp.data.payload));
    } catch (err) {
      if (isTestAbortedError(err))
        throw err;
    }
  };
  const rawValueBase = makeValueAssertions(page, negate, soft, false, {});
  const valueBase = {};
  for (const k of Object.keys(rawValueBase)) {
    if (k !== "not" && k !== "resolves" && k !== "rejects")
      valueBase[k] = rawValueBase[k];
  }
  return attachCustomMatchers({
    ...valueBase,
    get not() {
      return makePageAssertions(page, !negate, soft, customMatchers);
    },
    toMatchAriaSnapshot: (expectedOrOpts, opts) => makeLocatorAssertions(page.locator("body"), negate, soft).toMatchAriaSnapshot(expectedOrOpts, opts),
    toHaveURL: (urlOrRegExp, opts) => {
      if (typeof urlOrRegExp === "function") {
        const predicate = urlOrRegExp;
        return (async () => {
          if (!soft)
            clearTransientErrorMeta(getActiveExpectContext());
          const deadline = Date.now() + (opts?.timeout ?? defaultTimeout);
          let last = "";
          for (;; ) {
            let ok = false;
            try {
              const resp = await page.client.send(page.sessionId, "locator_query", {
                query: { query: "page_url" }
              });
              last = String(resp.data?.payload ?? "");
              ok = !!predicate(new URL(last));
            } catch (err) {
              if (isTestAbortedError(err))
                throw err;
              ok = false;
            }
            if (ok !== negate) {
              if (ok)
                page.setKnownUrl(last);
              return;
            }
            if (Date.now() >= deadline)
              break;
            await abortableDelay(Math.min(50, Math.max(1, deadline - Date.now())));
          }
          const ctx = getActiveExpectContext();
          if (ctx) {
            ctx.lastFailedLocator = "page";
            ctx.lastExpected = `${negate ? "not " : ""}URL accepted by the predicate`;
            ctx.lastActual = last;
          }
          handleSoftOrThrow(new Error(`expect(page).${negate ? "not." : ""}toHaveURL(predicate) failed
Received: ${last}`), soft);
        })();
      }
      const resolved = typeof urlOrRegExp === "string" && page.baseURL && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(urlOrRegExp) ? new URL(urlOrRegExp, page.baseURL).toString() : urlOrRegExp;
      return (async () => {
        const passed = await runAssert({ assert: "to_have_url", expected: toStringMatcher(resolved, true) }, opts?.timeout);
        if (passed && !negate)
          await syncPageUrl();
      })();
    },
    toHaveTitle: async (titleOrRegExp, opts) => {
      await runAssert({
        assert: "to_have_title",
        expected: toStringMatcher(titleOrRegExp, true)
      }, opts?.timeout);
    },
    toMatchScreenshot: (nameOrOpts, opts) => runMatchScreenshot(page.client, page.sessionId, undefined, nameOrOpts, opts, negate, soft),
    toHaveScreenshot: (nameOrOpts, opts) => runMatchScreenshot(page.client, page.sessionId, undefined, nameOrOpts, opts, negate, soft),
    toPassAccessibilityAudit: async (opts) => {
      if (!soft)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runAccessibilityAudit(page, opts);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const maxV = opts?.maxViolations ?? 0;
          const msg = negate ? `expect(page).not.toPassAccessibilityAudit() failed: expected more than ${maxV} violation(s), but found ${result.violations.length} on ${result.url}` : formatAccessibilityFailure(result, maxV);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft)
          throw err;
        handleSoftOrThrow(err, true);
      }
    },
    toMeetPerformanceBudget: async (budget) => {
      if (!soft)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runPerformanceBudget(page, budget);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const msg = negate ? `expect(page).not.toMeetPerformanceBudget() failed: all metrics stayed within budget on ${result.metrics.url}` : formatPerformanceFailure(result);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft)
          throw err;
        handleSoftOrThrow(err, true);
      }
    },
    toPassSecurityAudit: async (opts) => {
      if (!soft)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        const result = await runSecurityAudit(page, opts);
        const passed = negate ? !result.passed : result.passed;
        if (!passed) {
          const sev = opts?.failOnSeverity ?? "high";
          const msg = negate ? `expect(page).not.toPassSecurityAudit() failed: expected security findings at severity >= ${sev}, but found 0 on ${result.url}` : formatSecurityFailure(result, sev);
          handleSoftOrThrow(new Error(msg), soft);
        }
      } catch (err) {
        if (isTestAbortedError(err) || !soft)
          throw err;
        handleSoftOrThrow(err, true);
      }
    }
  }, page, negate, soft, false, customMatchers);
}
async function runMatchScreenshot(client, sessionId, locator, nameOrOpts, maybeOpts, negate = false, soft = false) {
  const ctx = getActiveExpectContext();
  if (!soft) {
    clearTransientErrorMeta(ctx);
  }
  let rawName;
  let opts;
  if (typeof nameOrOpts === "string") {
    rawName = nameOrOpts;
    opts = maybeOpts;
  } else {
    opts = nameOrOpts ?? maybeOpts;
    const seq = ctx ? ctx.screenshotSeq = (ctx.screenshotSeq ?? 0) + 1 : 1;
    const baseTitle = ctx?.testInfo.titlePath.join("-") || "snapshot";
    rawName = `${baseTitle}-${seq}`;
  }
  const specFile = ctx?.testInfo.file ?? "default.spec.ts";
  const specDir = path8.dirname(specFile);
  const specBase = path8.basename(specFile);
  const engine = ctx?.engine ?? "chromium";
  const snapshotDir = ctx?.snapshotDir ?? "__screenshots__";
  const safeName = rawName.replace(/\.(png|webp)$/i, "").replace(/[^a-zA-Z0-9._-]+/g, "-");
  let baselinePath;
  let playwrightBaselinePath;
  if (ctx?.hasSnapshotPathTemplate && typeof ctx.testInfo.snapshotPath === "function") {
    const nameWithExt = /\.[a-zA-Z0-9]+$/.test(rawName) ? rawName : `${rawName}.png`;
    baselinePath = ctx.testInfo.snapshotPath(nameWithExt);
  } else {
    baselinePath = path8.join(specDir, snapshotDir, specBase, `${engine}-${safeName}.webp`);
    if (typeof nameOrOpts === "string" && /\.png$/i.test(rawName)) {
      const sanitize = (v) => v.replace(/[\x00-\x2C\x2E-\x2F\x3A-\x40\x5B-\x60\x7B-\x7F]+/g, "-");
      const arg = rawName.replace(/\.png$/i, "").split("/").map(sanitize).join(path8.sep);
      const project = ctx?.testInfo.project?.name ? `-${sanitize(ctx.testInfo.project.name)}` : "";
      playwrightBaselinePath = path8.join(specDir, `${specBase}-snapshots`, `${arg}${project}-${process.platform}.png`);
    }
  }
  const artifactDir = ctx?.testInfo.outputDir ?? path8.join(process.cwd(), "test-results", safeName);
  const maskChains = (opts?.mask ?? []).filter((m) => isLocatorLike(m)).map((m) => m.chain);
  try {
    await client.send(sessionId, "match_screenshot", {
      locator: locator?.chain,
      baseline_path: baselinePath,
      playwright_baseline_path: playwrightBaselinePath,
      artifact_dir: artifactDir,
      update_snapshots: !!ctx?.updateSnapshots,
      threshold: opts?.threshold ?? ctx?.defaultVisualOpts?.threshold ?? 0.1,
      max_diff_pixels: opts?.maxDiffPixels ?? ctx?.defaultVisualOpts?.maxDiffPixels,
      max_diff_pixel_ratio: opts?.maxDiffPixelRatio ?? ctx?.defaultVisualOpts?.maxDiffPixelRatio,
      mask: maskChains,
      disable_animations: opts?.animations !== "allow",
      full_page: !!opts?.fullPage,
      negate
    });
  } catch (err) {
    try {
      recordErrorMeta(err, locator ? locator.describe() : "page.toMatchScreenshot");
    } catch (recorded) {
      handleSoftOrThrow(recorded, soft);
    }
  }
}
function makeValueAssertions(actual, negate, soft = false, inPoll = false, customMatchers = {}) {
  const check = (cond, message) => {
    const ctx = getActiveExpectContext();
    if (!soft && !inPoll) {
      clearTransientErrorMeta(ctx);
    }
    const ok = negate ? !cond : cond;
    if (!ok) {
      if (ctx && !inPoll) {
        try {
          ctx.lastActual = JSON.stringify(actual);
        } catch {
          ctx.lastActual = String(actual);
        }
      }
      const err = new Error(negate ? `Expected NOT: ${message}` : message);
      handleSoftOrThrow(err, soft);
    }
  };
  const isDeepEqual = (a, b, strict) => {
    if (!strict)
      return recursiveEquals(a, b);
    if (containsAsymmetric(b) || containsAsymmetric(a)) {
      return recursiveEquals(a, b, new Map, true);
    }
    try {
      assert.deepStrictEqual(a, b);
      return true;
    } catch {
      return false;
    }
  };
  const equality = (matcher, expected, equal) => {
    const ctx = getActiveExpectContext();
    if (!soft && !inPoll)
      clearTransientErrorMeta(ctx);
    if (equal !== negate)
      return;
    if (ctx && !inPoll) {
      ctx.lastExpected = `${negate ? "not " : ""}${fmtValue(expected)}`;
      ctx.lastActual = fmtValue(actual);
    }
    const err = new Error(`expect(received).${negate ? "not." : ""}${matcher}(expected)
` + `Expected: ${negate ? "not " : ""}${fmtValue(expected)}
` + `Received: ${fmtValue(actual)}`);
    handleSoftOrThrow(err, soft);
  };
  const runToThrow = (matcher, expected) => {
    if (!soft && !inPoll)
      clearTransientErrorMeta(getActiveExpectContext());
    if (typeof actual !== "function") {
      handleSoftOrThrow(new Error(`expect(fn).${matcher}() requires a function`), soft);
      return;
    }
    let threw = undefined;
    let didThrow = false;
    try {
      actual();
    } catch (e) {
      didThrow = true;
      threw = e;
    }
    const matchesExpected = (errVal) => {
      if (expected === undefined)
        return true;
      const msg = errVal instanceof Error ? errVal.message : String(errVal);
      if (expected instanceof RegExp) {
        expected.lastIndex = 0;
        return expected.test(msg);
      }
      if (typeof expected === "function") {
        return errVal instanceof expected;
      }
      if (expected instanceof Error) {
        return errVal instanceof expected.constructor && msg.includes(expected.message);
      }
      return msg.includes(String(expected));
    };
    if (!negate) {
      if (!didThrow) {
        handleSoftOrThrow(new Error("Expected function to throw, but it did not"), soft);
        return;
      }
      if (!matchesExpected(threw)) {
        const msg = threw instanceof Error ? threw.message : String(threw);
        handleSoftOrThrow(new Error(`Expected thrown error ${JSON.stringify(msg)} to match ${String(expected)}`), soft);
      }
    } else if (didThrow && matchesExpected(threw)) {
      handleSoftOrThrow(new Error(`Expected function not to throw matching ${expected ?? "any"}, but threw ${String(threw)}`), soft);
    }
  };
  const makePromiseAssertions = (mode, pNegate) => {
    const target = {};
    return new Proxy(target, {
      get(_t, prop) {
        if (prop === "then")
          return;
        if (prop === "not") {
          return makePromiseAssertions(mode, !pNegate);
        }
        if (typeof prop !== "string")
          return;
        return async (...args) => {
          let settledVal;
          let didReject = false;
          try {
            settledVal = await actual;
          } catch (err) {
            didReject = true;
            settledVal = err;
          }
          if (mode === "resolves" && didReject) {
            handleSoftOrThrow(new Error(`expect(promise).resolves.${prop}() failed: promise rejected with ${fmtValue(settledVal)}`), soft);
            return;
          }
          if (mode === "rejects" && !didReject) {
            handleSoftOrThrow(new Error(`expect(promise).rejects.${prop}() failed: promise resolved with ${fmtValue(settledVal)}`), soft);
            return;
          }
          const subject = mode === "rejects" && (prop === "toThrow" || prop === "toThrowError") ? () => {
            throw settledVal;
          } : settledVal;
          const inner = makeValueAssertions(subject, pNegate, soft, false, customMatchers);
          const fn = inner[prop];
          if (typeof fn !== "function") {
            throw new TypeError(`expect(promise).${mode}.${prop} is not a function`);
          }
          await fn(...args);
        };
      }
    });
  };
  return attachCustomMatchers({
    get not() {
      return makeValueAssertions(actual, !negate, soft, inPoll, customMatchers);
    },
    get resolves() {
      return makePromiseAssertions("resolves", negate);
    },
    get rejects() {
      return makePromiseAssertions("rejects", negate);
    },
    toBe(expected) {
      equality("toBe", expected, Object.is(actual, expected));
    },
    toEqual(expected) {
      equality("toEqual", expected, isDeepEqual(actual, expected, false));
    },
    toStrictEqual(expected) {
      equality("toStrictEqual", expected, isDeepEqual(actual, expected, true));
    },
    toMatchObject(expected) {
      equality("toMatchObject", expected, matchesObjectSubset(actual, expected));
    },
    toContain(expected) {
      const has = typeof actual === "string" ? actual.includes(String(expected)) : Array.isArray(actual) ? actual.includes(expected) : actual instanceof Set ? actual.has(expected) : false;
      check(has, `Expected ${fmtValue(actual)} to contain ${fmtValue(expected)}`);
    },
    toMatch(expected) {
      const str = String(actual);
      let ok;
      if (expected instanceof RegExp) {
        expected.lastIndex = 0;
        ok = expected.test(str);
      } else {
        ok = str.includes(expected);
      }
      check(ok, `Expected ${JSON.stringify(str)} to match ${String(expected)}`);
    },
    toBeTruthy() {
      check(Boolean(actual), `Expected ${fmtValue(actual)} to be truthy`);
    },
    toBeFalsy() {
      check(!actual, `Expected ${fmtValue(actual)} to be falsy`);
    },
    toBeNull() {
      check(actual === null, `Expected ${fmtValue(actual)} to be null`);
    },
    toBeUndefined() {
      check(actual === undefined, `Expected ${fmtValue(actual)} to be undefined`);
    },
    toBeDefined() {
      check(actual !== undefined, "Expected value to be defined");
    },
    toBeNaN() {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      const pass = Number.isNaN(actual);
      if (pass !== negate)
        return;
      if (ctx && !inPoll) {
        ctx.lastExpected = negate ? "not NaN" : "NaN";
        ctx.lastActual = fmtValue(actual);
      }
      handleSoftOrThrow(new Error(`expect(received).${negate ? "not." : ""}toBeNaN()

` + `Expected: ${negate ? "not " : ""}NaN
` + `Received: ${fmtValue(actual)}`), soft);
    },
    toBeInstanceOf(expected) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      const head = `expect(received).${negate ? "not." : ""}toBeInstanceOf(expected)`;
      if (typeof expected !== "function") {
        const type = expected === null ? "null" : Array.isArray(expected) ? "array" : typeof expected;
        handleSoftOrThrow(new Error(`${head}

Matcher error: expected value must be a prototype function

` + (expected === null || expected === undefined ? "" : `Expected has type:  ${type}
`) + `Expected has value: ${fmtValue(expected)}`), soft);
        return;
      }
      let pass;
      try {
        pass = actual instanceof expected;
      } catch (err) {
        handleSoftOrThrow(err, soft);
        return;
      }
      if (pass !== negate)
        return;
      const expectedName = expected.name || "Function";
      const receivedCtorName = actual !== null && actual !== undefined && typeof actual.constructor === "function" ? actual.constructor.name || "Function" : undefined;
      if (ctx && !inPoll) {
        ctx.lastExpected = `${negate ? "not " : ""}${expectedName}`;
        ctx.lastActual = receivedCtorName ?? fmtValue(actual);
      }
      const receivedLine = receivedCtorName ? `Received constructor: ${receivedCtorName}` : `Received value: ${fmtValue(actual)}`;
      handleSoftOrThrow(new Error(`${head}

` + `Expected constructor: ${negate ? "not " : ""}${expectedName}
` + (negate ? "" : `${receivedLine}`)), soft);
    },
    toBeGreaterThan(n) {
      check(Number(actual) > n, `Expected ${actual} > ${n}`);
    },
    toBeGreaterThanOrEqual(n) {
      check(Number(actual) >= n, `Expected ${actual} >= ${n}`);
    },
    toBeLessThan(n) {
      check(Number(actual) < n, `Expected ${actual} < ${n}`);
    },
    toBeLessThanOrEqual(n) {
      check(Number(actual) <= n, `Expected ${actual} <= ${n}`);
    },
    toBeCloseTo(expected, numDigits) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      const precision = numDigits ?? 2;
      const head = `expect(received).${negate ? "not." : ""}toBeCloseTo(expected` + `${numDigits === undefined ? "" : ", precision"})`;
      const fmtNumber = (n) => Object.is(n, -0) ? "-0" : String(n);
      for (const [name, value] of [["received", actual], ["expected", expected]]) {
        if (typeof value === "number")
          continue;
        const label = name === "received" ? "Received" : "Expected";
        const type = value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
        handleSoftOrThrow(new Error(`${head}

Matcher error: ${name} value must be a number

` + (value === null || value === undefined ? "" : `${label} has type:  ${type}
`) + `${label} has value: ${fmtValue(value)}`), soft);
        return;
      }
      const received = actual;
      const { pass, receivedDiff, expectedDiff } = closeTo(expected, received, precision);
      if (pass !== negate)
        return;
      if (ctx && !inPoll) {
        ctx.lastExpected = `${negate ? "not " : ""}${fmtNumber(expected)}`;
        ctx.lastActual = fmtNumber(received);
      }
      const receivedDiffStr = fmtNumber(receivedDiff);
      const expectedDiffStr = receivedDiffStr.includes("e") ? expectedDiff.toExponential(0) : precision >= 0 && precision < 20 ? expectedDiff.toFixed(precision + 1) : fmtNumber(expectedDiff);
      const pad = negate ? "    " : "";
      const diffs = `Expected precision:  ${pad}  ${precision}
` + `Expected difference: ${negate ? "not " : ""}< ${expectedDiffStr}
` + `Received difference: ${pad}  ${receivedDiffStr}`;
      const body = negate ? `Expected: not ${fmtNumber(expected)}
` + (receivedDiff === 0 ? "" : `Received:     ${fmtNumber(received)}

${diffs}`) : `Expected: ${fmtNumber(expected)}
Received: ${fmtNumber(received)}

${diffs}`;
      handleSoftOrThrow(new Error(`${head}

${body}`), soft);
    },
    toHaveLength(len) {
      const actualLen = actual?.length;
      check(actualLen === len, `Expected length ${len}, got ${actualLen}`);
    },
    toHaveProperty(keyPath, ...rest) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      const hasExpectedValue = rest.length > 0;
      const expectedValue = rest[0];
      const head = `expect(received).${negate ? "not." : ""}toHaveProperty(path` + `${hasExpectedValue ? ", value" : ""})`;
      if (typeof keyPath !== "string" && !Array.isArray(keyPath)) {
        const type = keyPath === null ? "null" : typeof keyPath;
        handleSoftOrThrow(new Error(`${head}

Matcher error: expected path must be a string or array

` + (keyPath === null || keyPath === undefined ? "" : `Expected has type:  ${type}
`) + `Expected has value: ${fmtValue(keyPath)}`), soft);
        return;
      }
      const segments = parsePropertyPath(keyPath);
      const { hasEndProp, value: propValue } = getPropertyPath(actual, segments);
      const pass = hasEndProp && (!hasExpectedValue || recursiveEquals(propValue, expectedValue));
      if (pass !== negate)
        return;
      if (ctx && !inPoll) {
        ctx.lastExpected = hasExpectedValue ? `${negate ? "not " : ""}${fmtValue(keyPath)} = ${fmtValue(expectedValue)}` : `${negate ? "not " : ""}${fmtValue(keyPath)}`;
        ctx.lastActual = hasEndProp ? fmtValue(propValue) : fmtValue(actual);
      }
      const lines = [
        head,
        "",
        `Expected path: ${negate ? "not " : ""}${fmtValue(keyPath)}`
      ];
      if (hasExpectedValue) {
        lines.push(`Expected value: ${negate ? "not " : ""}${fmtValue(expectedValue)}`);
      }
      if (hasEndProp) {
        lines.push(`Received value: ${fmtValue(propValue)}`);
      } else {
        lines.push(`Received value: ${fmtValue(actual)}`);
      }
      handleSoftOrThrow(new Error(lines.join(`
`)), soft);
    },
    toThrow(expected) {
      runToThrow("toThrow", expected);
    },
    toThrowError(expected) {
      runToThrow("toThrowError", expected);
    },
    toContainEqual(expected) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      const head = `expect(received).${negate ? "not." : ""}toContainEqual(expected) // deep equality`;
      if (actual === null || actual === undefined) {
        handleSoftOrThrow(new Error(`${head}

Matcher error: received value must not be null nor undefined

Received has value: ${fmtValue(actual)}`), soft);
        return;
      }
      let items;
      try {
        items = Array.from(actual);
      } catch {
        items = [];
      }
      const found = items.some((item) => recursiveEquals(item, expected));
      if (found !== negate)
        return;
      if (ctx && !inPoll) {
        ctx.lastExpected = `${negate ? "not " : ""}${fmtValue(expected)}`;
        ctx.lastActual = fmtValue(actual);
      }
      handleSoftOrThrow(new Error(`${head}

Expected value: ${negate ? "not " : ""}${fmtValue(expected)}
` + `Received array: ${negate ? "    " : ""}${fmtValue(actual instanceof Set ? [...actual] : actual)}`), soft);
    },
    toMatchSnapshot(nameOrOptions, _options) {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      if (negate) {
        handleSoftOrThrow(new Error("expect(received).not.toMatchSnapshot() cannot be used with .not"), soft);
        return;
      }
      const isStr = typeof actual === "string";
      const isBin = Buffer.isBuffer(actual) || actual instanceof Uint8Array;
      if (!isStr && !isBin) {
        const type = actual === null ? "null" : Array.isArray(actual) ? "array" : typeof actual;
        handleSoftOrThrow(new Error(`expect(received).toMatchSnapshot()

Matcher error: received value must be a string or Buffer

` + (actual === null || actual === undefined ? "" : `Received has type:  ${type}
`) + `Received has value: ${fmtValue(actual)}`), soft);
        return;
      }
      let rawName;
      if (typeof nameOrOptions === "string" || Array.isArray(nameOrOptions)) {
        rawName = nameOrOptions;
      } else if (nameOrOptions && typeof nameOrOptions === "object") {
        rawName = nameOrOptions.name;
      }
      let segments;
      if (typeof rawName === "string" && rawName.length > 0) {
        segments = [rawName];
      } else if (Array.isArray(rawName) && rawName.length > 0) {
        segments = rawName;
      } else {
        const seq = ctx ? ctx.snapshotSeq = (ctx.snapshotSeq ?? 0) + 1 : 1;
        const baseTitle = ctx?.testInfo.titlePath.join("-") || "snapshot";
        const safeBase = baseTitle.replace(/[^a-zA-Z0-9._-]+/g, "-");
        const ext = isStr ? ".txt" : ".dat";
        segments = [`${safeBase}-${seq}${ext}`];
      }
      let snapshotPath;
      if (typeof ctx?.testInfo.snapshotPath === "function") {
        snapshotPath = ctx.testInfo.snapshotPath(...segments);
      } else {
        const specFile = ctx?.testInfo.file ?? path8.join(process.cwd(), "default.spec.ts");
        const specDir = path8.dirname(specFile);
        const specBase = path8.basename(specFile);
        const snapshotDir = ctx?.snapshotDir ?? "__screenshots__";
        snapshotPath = path8.join(specDir, snapshotDir, specBase, ...segments);
      }
      const actualBuf = isStr ? Buffer.from(actual, "utf8") : Buffer.isBuffer(actual) ? actual : Buffer.from(actual.buffer, actual.byteOffset, actual.byteLength);
      if (!fs9.existsSync(snapshotPath)) {
        fs9.mkdirSync(path8.dirname(snapshotPath), { recursive: true });
        fs9.writeFileSync(snapshotPath, actualBuf);
        if (ctx?.updateSnapshots) {
          return;
        }
        handleSoftOrThrow(new Error(`A snapshot doesn't exist at ${snapshotPath}, writing actual.`), soft);
        return;
      }
      const expectedBuf = fs9.readFileSync(snapshotPath);
      if (expectedBuf.equals(actualBuf)) {
        return;
      }
      if (ctx?.updateSnapshots) {
        fs9.writeFileSync(snapshotPath, actualBuf);
        return;
      }
      if (isStr) {
        const expectedStr = expectedBuf.toString("utf8");
        if (ctx && !inPoll) {
          ctx.lastExpected = fmtValue(expectedStr);
          ctx.lastActual = fmtValue(actual);
        }
        handleSoftOrThrow(new Error(`expect(received).toMatchSnapshot(expected)

` + `Snapshot comparison failed:
` + `  Snapshot: ${snapshotPath}
` + `Expected: ${fmtValue(expectedStr)}
` + `Received: ${fmtValue(actual)}`), soft);
      } else {
        if (ctx && !inPoll) {
          ctx.lastExpected = `Buffer(${expectedBuf.length} bytes)`;
          ctx.lastActual = `Buffer(${actualBuf.length} bytes)`;
        }
        handleSoftOrThrow(new Error(`expect(received).toMatchSnapshot(expected)

` + `Snapshot comparison failed:
` + `  Snapshot: ${snapshotPath}
` + `  Expected: ${expectedBuf.length} bytes
` + `  Received: ${actualBuf.length} bytes`), soft);
      }
    },
    async toBeOK() {
      const ctx = getActiveExpectContext();
      if (!soft && !inPoll)
        clearTransientErrorMeta(ctx);
      const response = actual;
      if (!response || typeof response !== "object" || response._apiName !== "APIResponse" || typeof response.ok !== "function" || typeof response.status !== "function") {
        const received = typeof actual === "object" && actual !== null ? `${actual.constructor?.name ?? "Object"} ${fmtValue(actual)}` : String(actual);
        handleSoftOrThrow(new Error(`toBeOK can be only used with APIResponse object, was called with ${received}`), soft);
        return;
      }
      const ok = !!response.ok();
      if (ok !== negate)
        return;
      const status = response.status();
      const statusText = (typeof response.statusText === "function" ? response.statusText() : "") || HTTP_STATUS_TEXT[status] || "";
      const url = typeof response.url === "function" ? response.url() : "";
      let bodyText = null;
      const contentType = (() => {
        try {
          return response.headers?.()?.["content-type"] ?? "";
        } catch {
          return "";
        }
      })();
      if (contentType && isTextualMimeType(contentType) && typeof response.text === "function") {
        try {
          bodyText = (await response.text()).substring(0, 1000);
        } catch {
          bodyText = null;
        }
      }
      const received = `${status}${statusText ? ` ${statusText}` : ""}`;
      if (ctx && !inPoll) {
        ctx.lastExpected = negate ? "not OK (status outside 200-299)" : "OK (status 200-299)";
        ctx.lastActual = received;
      }
      handleSoftOrThrow(new Error(`expect(response).${negate ? "not." : ""}toBeOK() failed

` + `Call log:
→ ${url}
← ${received}` + (bodyText === null ? "" : `

Response text:
${bodyText}`)), soft);
    },
    async toPass(options) {
      if (!soft && !inPoll)
        clearTransientErrorMeta(getActiveExpectContext());
      if (typeof actual !== "function") {
        handleSoftOrThrow(new Error("expect(fn).toPass() requires a function"), soft);
        return;
      }
      const defaults = getActiveExpectContext()?.defaultToPass;
      const timeout = options?.timeout ?? defaults?.timeout ?? 0;
      const intervals = options?.intervals ?? defaults?.intervals ?? [100, 250, 500, 1000];
      const deadline = timeout > 0 ? Date.now() + timeout : Number.POSITIVE_INFINITY;
      let attempt = 0;
      let lastError;
      for (;; ) {
        try {
          await actual();
          lastError = undefined;
          if (!negate)
            return;
        } catch (err) {
          if (isTestAbortedError(err))
            throw err;
          lastError = err;
          if (negate)
            return;
        }
        if (Date.now() >= deadline)
          break;
        const wait = intervals[Math.min(attempt++, intervals.length - 1)] ?? 1000;
        await abortableDelay(Math.max(1, Math.min(wait, deadline - Date.now())));
      }
      const timeoutMessage = `Timeout ${timeout}ms exceeded while waiting on the predicate`;
      const message = lastError !== undefined ? `${lastError instanceof Error ? lastError.message : String(lastError)}

Call Log:
- ${timeoutMessage}` : timeoutMessage;
      handleSoftOrThrow(new Error(message), soft);
    }
  }, actual, negate, soft, inPoll, customMatchers);
}
var HTTP_STATUS_TEXT = STATUS_CODES;
function isTextualMimeType(mimeType) {
  return /^(text\/.*?|application\/(json|(x-)?javascript|xml.*?|ecmascript|graphql|x-www-form-urlencoded)|image\/svg(\+xml)?|application\/.*?(\+json|\+xml))(;\s*charset=.*)?$/.test(mimeType);
}
function makePollAssertions(fn, negate, options, soft = false, customMatchers = {}) {
  const pollRun = async (op) => {
    const ctx = getActiveExpectContext();
    if (!soft) {
      clearTransientErrorMeta(ctx);
    }
    const timeout = options?.timeout ?? ctx?.defaultExpectTimeout ?? 5000;
    const intervals = options?.intervals ?? [50, 100, 150];
    const deadline = Date.now() + timeout;
    let attempt = 0;
    let lastErr;
    let lastVal;
    while (true) {
      try {
        await refreshPageUrls();
        const val = await fn();
        lastVal = val;
        const assertions = makeValueAssertions(val, negate, false, true, customMatchers);
        await op(assertions);
        return;
      } catch (err) {
        if (isTestAbortedError(err))
          throw err;
        lastErr = err;
      }
      if (Date.now() >= deadline) {
        if (ctx && !soft) {
          try {
            ctx.lastActual = JSON.stringify(lastVal);
          } catch {
            ctx.lastActual = String(lastVal);
          }
        }
        const terminalErr = options?.message ? new Error(`${options.message}: ${lastErr instanceof Error ? lastErr.message : String(lastErr)}`) : lastErr;
        if (soft) {
          handleSoftOrThrow(terminalErr, true);
          return;
        }
        throw terminalErr;
      }
      const waitMs = intervals[Math.min(attempt++, intervals.length - 1)] ?? 100;
      await abortableDelay(Math.min(waitMs, Math.max(1, deadline - Date.now())));
    }
  };
  const assertions = {
    get not() {
      return makePollAssertions(fn, !negate, options, soft, customMatchers);
    },
    toBe: (expected) => pollRun((v) => v.toBe(expected)),
    toEqual: (expected) => pollRun((v) => v.toEqual(expected)),
    toStrictEqual: (expected) => pollRun((v) => v.toStrictEqual(expected)),
    toContain: (expected) => pollRun((v) => v.toContain(expected)),
    toMatch: (expected) => pollRun((v) => v.toMatch(expected)),
    toBeTruthy: () => pollRun((v) => v.toBeTruthy()),
    toBeFalsy: () => pollRun((v) => v.toBeFalsy()),
    toBeNull: () => pollRun((v) => v.toBeNull()),
    toBeUndefined: () => pollRun((v) => v.toBeUndefined()),
    toBeDefined: () => pollRun((v) => v.toBeDefined()),
    toBeNaN: () => pollRun((v) => v.toBeNaN()),
    toBeInstanceOf: (expected) => pollRun((v) => v.toBeInstanceOf(expected)),
    toBeGreaterThan: (n) => pollRun((v) => v.toBeGreaterThan(n)),
    toBeGreaterThanOrEqual: (n) => pollRun((v) => v.toBeGreaterThanOrEqual(n)),
    toBeLessThan: (n) => pollRun((v) => v.toBeLessThan(n)),
    toBeLessThanOrEqual: (n) => pollRun((v) => v.toBeLessThanOrEqual(n)),
    toBeCloseTo: (expected, numDigits) => pollRun((v) => v.toBeCloseTo(expected, numDigits)),
    toHaveLength: (len) => pollRun((v) => v.toHaveLength(len)),
    toHaveProperty: (...args) => pollRun((v) => v.toHaveProperty(...args)),
    toMatchObject: (expected) => pollRun((v) => v.toMatchObject(expected)),
    toContainEqual: (expected) => pollRun((v) => v.toContainEqual(expected))
  };
  const out = assertions;
  for (const name of Object.keys(customMatchers)) {
    if (name === "not" || typeof customMatchers[name] !== "function")
      continue;
    out[name] = (...args) => pollRun((v) => v[name](...args));
  }
  return assertions;
}
var CUSTOM_MATCHERS = Symbol.for("playright.customMatchers");
var identityColor = (str) => str;
function makeMatcherUtils() {
  return {
    matcherHint(matcherName, received = "received", expected = "expected", options) {
      const clean = matcherName.startsWith(".") ? matcherName.slice(1) : matcherName;
      let hint = `expect(${received})`;
      if (options?.promise)
        hint += `.${options.promise}`;
      if (options?.isNot)
        hint += ".not";
      hint += `.${clean}(`;
      if (expected) {
        hint += expected;
        if (options?.secondArgument)
          hint += `, ${options.secondArgument}`;
      }
      hint += ")";
      if (options?.comment)
        hint += ` // ${options.comment}`;
      return hint;
    },
    printReceived: (object) => fmtValue(object),
    printExpected: (value) => fmtValue(value),
    stringify: (object) => fmtValue(object),
    printDiffOrStringify: (expected, received, expectedLabel = "Expected", receivedLabel = "Received") => `${expectedLabel}: ${fmtValue(expected)}
${receivedLabel}: ${fmtValue(received)}`,
    diff: (a, b) => `Expected: ${fmtValue(a)}
Received: ${fmtValue(b)}`,
    pluralize: (word, count) => `${count} ${word}${count === 1 ? "" : "s"}`,
    EXPECTED_COLOR: identityColor,
    RECEIVED_COLOR: identityColor,
    DIM_COLOR: identityColor,
    INVERTED_COLOR: identityColor,
    BOLD_WEIGHT: identityColor
  };
}
function makeMatcherState(negate) {
  return {
    isNot: negate,
    promise: "",
    timeout: getActiveExpectContext()?.defaultExpectTimeout ?? 5000,
    expand: true,
    equals: (a, b, _customTesters, strictCheck) => recursiveEquals(a, b, new Map, !!strictCheck),
    utils: makeMatcherUtils()
  };
}
function handleCustomMatcherResult(result, negate, soft, inPoll) {
  const passed = negate ? !result.pass : result.pass;
  if (passed)
    return;
  const ctx = getActiveExpectContext();
  if (ctx && !inPoll) {
    if (result.expected !== undefined)
      ctx.lastExpected = fmtValue(result.expected);
    if (result.actual !== undefined)
      ctx.lastActual = fmtValue(result.actual);
  }
  const msg = typeof result.message === "function" ? result.message() : String(result.message ?? "Custom matcher failed");
  handleSoftOrThrow(new Error(msg), soft);
}
function attachCustomMatchers(target, actual, negate, soft, inPoll, customMatchers) {
  const keys = Object.keys(customMatchers);
  if (keys.length === 0)
    return target;
  const out = target;
  for (const name of keys) {
    if (name === "not")
      continue;
    const matcher = customMatchers[name];
    if (typeof matcher !== "function")
      continue;
    out[name] = (...args) => {
      if (!soft && !inPoll) {
        clearTransientErrorMeta(getActiveExpectContext());
      }
      const state = makeMatcherState(negate);
      try {
        const raw = matcher.call(state, actual, ...args);
        if (raw && (typeof raw === "object" || typeof raw === "function") && typeof raw.then === "function") {
          return Promise.resolve(raw).then((resolved) => {
            handleCustomMatcherResult(resolved, negate, soft, inPoll);
          }).catch((err) => {
            handleSoftOrThrow(err, soft);
          });
        }
        handleCustomMatcherResult(raw, negate, soft, inPoll);
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    };
  }
  return target;
}
function trackAssertions(target, name, locator) {
  return new Proxy(target, {
    get(t, prop, receiver) {
      const value = Reflect.get(t, prop, receiver);
      if (typeof prop !== "string")
        return value;
      if (typeof value === "function") {
        return (...args) => trackApiCall(`${name}.${prop}`, locator ? () => locator.describe() : undefined, () => value.apply(t, args));
      }
      if (value && typeof value === "object")
        return trackAssertions(value, `${name}.${prop}`, locator);
      return value;
    }
  });
}
function withMessage(target, message) {
  const text = typeof message === "string" ? message : message?.message;
  if (!text)
    return target;
  const decorate = (err) => {
    if (err instanceof Error && !isTestAbortedError(err) && !err.message.startsWith(text)) {
      err.message = `${text}

${err.message}`;
    }
    return err;
  };
  return new Proxy(target, {
    get(t, prop, receiver) {
      const value = Reflect.get(t, prop, receiver);
      if (typeof value === "function") {
        return (...args) => {
          const softBefore = getActiveExpectContext()?.softErrors?.length ?? 0;
          const tagSoft = () => {
            const list = getActiveExpectContext()?.softErrors ?? [];
            for (let i = softBefore;i < list.length; i++)
              decorate(list[i]);
          };
          try {
            const out = value.apply(t, args);
            if (out && typeof out.then === "function") {
              return out.then((v) => {
                tagSoft();
                return v;
              }, (e) => {
                throw decorate(e);
              });
            }
            tagSoft();
            return out;
          } catch (e) {
            throw decorate(e);
          }
        };
      }
      if (value && typeof value === "object")
        return withMessage(value, text);
      return value;
    }
  });
}
function expectImpl(actual, soft = false, message, customMatchers = {}) {
  if (isLocatorLike(actual)) {
    return withMessage(trackAssertions(makeLocatorAssertions(actual, false, soft, customMatchers), "expect", actual), message);
  }
  if (isPageLike(actual)) {
    return withMessage(trackAssertions(makePageAssertions(actual, false, soft, customMatchers), "expect"), message);
  }
  return withMessage(trackAssertions(makeValueAssertions(actual, false, soft, false, customMatchers), "expect"), message);
}
function createExpect(customMatchers) {
  const softFn = Object.assign((actual, message) => expectImpl(actual, true, message, customMatchers), {
    poll: (fn, options) => trackAssertions(makePollAssertions(fn, false, options, true, customMatchers), "expect.poll")
  });
  const fn = Object.assign((actual, message) => expectImpl(actual, false, message, customMatchers), {
    soft: softFn,
    poll: (fn, options) => trackAssertions(makePollAssertions(fn, false, options, false, customMatchers), "expect.poll"),
    extend: (matchers) => createExpect({ ...customMatchers, ...matchers }),
    ...asymmetricFactories
  });
  Object.defineProperty(fn, CUSTOM_MATCHERS, {
    value: customMatchers,
    enumerable: false,
    configurable: false,
    writable: false
  });
  return fn;
}
var expect = createExpect({});

// src/warmup.ts
async function warmEngine(client, engine, boundMs) {
  const warm = (async () => {
    try {
      const resp = await client.send("default", "lease_test_context", { engine }, { privileged: true });
      const sid = resp.data?.payload?.session_id;
      if (!sid)
        return "failed";
      await client.send(sid, "release_test_context", {}, { privileged: true });
      return "ready";
    } catch {
      return "failed";
    }
  })();
  let timer;
  const stalled = new Promise((resolve) => {
    timer = setTimeout(() => resolve("stalled"), boundMs);
  });
  try {
    return await Promise.race([warm, stalled]);
  } finally {
    if (timer)
      clearTimeout(timer);
  }
}

// src/runner.ts
import { readFileSync } from "node:fs";
function fixtureParamNames(fn, invalid) {
  if (typeof fn !== "function")
    return [];
  const src = Function.prototype.toString.call(fn);
  const head = src.match(/^\s*(?:async\s*)?(?:function\s*\*?\s*[\w$]*|[\w$]+)?\s*\(/);
  if (!head) {
    const bare = src.match(/^\s*(?:async\s+)?([\w$]+)\s*=>/);
    if (!bare)
      return [];
    invalid?.("First argument must use the object destructuring pattern: " + bare[1]);
    return null;
  }
  let i = head[0].length;
  while (i < src.length && /\s/.test(src[i]))
    i++;
  if (src[i] === ")")
    return [];
  if (src[i] !== "{") {
    const bare = src.slice(i).match(/^([\w$]+)\s*(?=[,)=])/);
    if (bare)
      invalid?.("First argument must use the object destructuring pattern: " + bare[1]);
    return null;
  }
  const names = [];
  let depth = 0;
  let token = "";
  const flush = () => {
    const part = token.trim();
    token = "";
    if (!part)
      return true;
    if (part.startsWith("...")) {
      invalid?.(`Rest property "${part}" is not supported. List all used fixtures explicitly, separated by comma.`);
      return false;
    }
    const key = part.split(/[:=]/)[0].trim().replace(/^['"]|['"]$/g, "");
    if (!/^[A-Za-z_$][\w$]*$/.test(key))
      return false;
    names.push(key);
    return true;
  };
  for (;i < src.length; i++) {
    const ch = src[i];
    if (ch === "'" || ch === '"' || ch === "`") {
      const start = i;
      while (++i < src.length && src[i] !== ch) {
        if (src[i] === "\\")
          i++;
      }
      token += src.slice(start, i + 1);
      continue;
    }
    if (ch === "/" && src[i + 1] === "/") {
      const eol = src.indexOf(`
`, i);
      i = eol < 0 ? src.length : eol;
      continue;
    }
    if (ch === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      if (end < 0)
        return null;
      i = end + 1;
      continue;
    }
    if (ch === "{" || ch === "[" || ch === "(") {
      depth++;
      if (depth === 1)
        continue;
    } else if (ch === "}" || ch === "]" || ch === ")") {
      depth--;
      if (depth === 0) {
        return flush() ? names : null;
      }
    } else if (ch === "," && depth === 1) {
      if (!flush())
        return null;
      continue;
    }
    if (depth >= 1)
      token += ch;
  }
  return null;
}
function resetRegistry(file) {
  const reg = {
    currentFile: file,
    nextId: 1,
    nextScopeId: 2,
    hasOnly: false,
    tests: [],
    scopeStack: [
      {
        scopeId: 1,
        titlePath: [],
        useOptions: {},
        beforeEachHooks: [],
        afterEachHooks: [],
        beforeAllHooks: [],
        afterAllHooks: []
      }
    ]
  };
  globalThis.__playrightRegistry = reg;
  return reg;
}
function getRegistry() {
  const g = globalThis;
  if (!g.__playrightRegistry) {
    return resetRegistry("unknown.spec.ts");
  }
  return g.__playrightRegistry;
}
function topScope() {
  const reg = getRegistry();
  return reg.scopeStack[reg.scopeStack.length - 1];
}
function mergedUseOptions() {
  const reg = getRegistry();
  let merged = {};
  for (const s of reg.scopeStack) {
    merged = { ...merged, ...s.useOptions };
  }
  return merged;
}
function mergedSlow() {
  return getRegistry().scopeStack.some((s) => s.slow === true);
}
function mergedTimeoutMs() {
  const reg = getRegistry();
  let timeoutMs;
  for (const s of reg.scopeStack) {
    if (s.timeoutMs !== undefined) {
      timeoutMs = s.timeoutMs;
    }
  }
  return timeoutMs;
}
function isInternalFrame(rawLine) {
  const norm = rawLine.replace(/\\/g, "/");
  return norm.includes("node:internal") || norm.includes("/node_modules/") || norm.includes("/@crewkit/playright/") || norm.includes("/@playright/test/") || norm.includes("/packages/test/src/") || norm.includes("/packages/test/dist/") || norm.includes("/sdk/test/src/") || norm.includes("/sdk/test/dist/");
}
function callerLocation() {
  const stack = new Error().stack ?? "";
  const lines = stack.split(`
`);
  const currentFileNorm = getRegistry().currentFile.replace(/\\/g, "/");
  for (let i = 1;i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line)
      continue;
    const norm = line.replace(/\\/g, "/");
    if (norm.includes(currentFileNorm)) {
      const m = line.match(/:(\d+)(?::(\d+))?\)?$/);
      if (m)
        return { line: Number(m[1]), column: Number(m[2] ?? 1) };
    }
  }
  for (let i = 1;i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line || isInternalFrame(line)) {
      continue;
    }
    const m = line.match(/:(\d+)(?::(\d+))?\)?$/);
    if (m)
      return { line: Number(m[1]), column: Number(m[2] ?? 1) };
  }
  return { line: 1, column: 1 };
}
function sourceLine(file, line) {
  try {
    return readFileSync(file, "utf8").split(`
`)[line - 1] ?? "";
  } catch {
    return "";
  }
}
var HOOK_LOCATIONS = Symbol.for("playright.hookLocations");
var hookStore = globalThis;
var hookLocations = hookStore[HOOK_LOCATIONS] ??= new WeakMap;
function hookLocation(fn) {
  const loc = hookLocations.get(fn);
  if (!loc)
    return;
  const { file, line, column, kind } = loc;
  const method = sourceLine(file, line).indexOf("." + kind);
  return { file, line, column: method === -1 ? column : method + 2 };
}
var builtinNames = {
  page: true,
  context: true,
  request: true,
  baseURL: true,
  browserName: true,
  browser: true,
  playwright: true,
  storageState: true,
  extraHTTPHeaders: true,
  ignoreHTTPSErrors: true,
  viewport: true,
  deviceScaleFactor: true,
  locale: true,
  timezoneId: true,
  colorScheme: true,
  offline: true,
  geolocation: true,
  userAgent: true,
  isMobile: true,
  hasTouch: true,
  httpCredentials: true,
  javaScriptEnabled: true,
  recordHar: true
};
var builtinKeys = new Set([
  ...Object.keys(builtinNames),
  "trace",
  "video",
  "mock",
  "screenshot",
  "defaultBrowserType",
  "headless",
  "channel",
  "launchOptions",
  "connectOptions",
  "acceptDownloads",
  "bypassCSP",
  "permissions",
  "proxy",
  "clientCertificates",
  "actionTimeout",
  "testIdAttribute",
  "navigationTimeout",
  "serviceWorkers",
  "contextOptions"
]);
var testResources = new Set(["page", "context", "request"]);
function validateFixtureSignatures(reg) {
  const errors = new Set;
  const checkedPools = new Set;
  for (const test of reg.tests) {
    const report = (message) => {
      const line = sourceLine(test.file, test.line);
      errors.add(`${message}
  at ${test.file}:${test.line}
> ${test.line} | ${line}`);
    };
    const names = fixtureParamNames(test.fn, report);
    for (const name of names ?? []) {
      if (!builtinKeys.has(name) && !Object.hasOwn(test.customFixtures, name)) {
        report(`Test has unknown parameter "${name}".`);
      }
    }
    const pool = test.customFixtures;
    if (checkedPools.has(pool))
      continue;
    checkedPools.add(pool);
    for (const [name, def] of Object.entries(pool)) {
      for (let layer = def;layer; layer = layer.parent) {
        const deps = fixtureParamNames(layer.fn, report);
        for (const dep of deps ?? []) {
          const target = dep === name ? layer.parent : Object.hasOwn(pool, dep) ? pool[dep] : undefined;
          if (!target && !builtinKeys.has(dep)) {
            report(`Fixture "${name}" has unknown parameter "${dep}".`);
          } else if (layer.scope === "worker" && (target?.scope === "test" || testResources.has(dep))) {
            report(`worker fixture "${name}" cannot depend on a test fixture "${dep}".`);
          }
        }
      }
    }
  }
  return [...errors];
}
var CUSTOM_FIXTURES = Symbol.for("playright.customFixtures");
function fixtureDefinition(raw, parent) {
  const tuple = Array.isArray(raw) && raw.length === 2 && raw[1] && typeof raw[1] === "object" && (typeof raw[0] === "function" || ["scope", "auto", "timeout", "option", "box", "title"].some((k) => (k in raw[1])));
  const [value, opts] = tuple ? raw : [raw, undefined];
  const metadata = {
    scope: opts?.scope ?? parent?.scope ?? "test",
    auto: opts?.auto ?? parent?.auto ?? false,
    timeout: opts?.timeout ?? parent?.timeout,
    parent
  };
  if (opts?.option || typeof value !== "function") {
    return { ...metadata, optionDefault: value, isOption: true, deps: [] };
  }
  return { ...metadata, fn: value, isOption: false, deps: fixtureParamNames(value) };
}
function scopedFixtures(base, owners) {
  if (!owners.some((owner) => owner.fixtures))
    return base;
  const result = { ...base };
  for (const owner of owners) {
    for (const [name, def] of Object.entries(owner.fixtures ?? {})) {
      result[name] = mergeFixtureLayers(result[name], def);
    }
  }
  return result;
}
function buildTestFn(customFixtures, mode = {}) {
  const register = (titleOrCond, fnOrReasonOrDetails, maybeFn) => {
    let details;
    let fnOrReason = fnOrReasonOrDetails;
    if (typeof titleOrCond === "string" && fnOrReasonOrDetails && typeof fnOrReasonOrDetails === "object") {
      details = fnOrReasonOrDetails;
      fnOrReason = maybeFn;
    }
    const reg = getRegistry();
    const scope = topScope();
    if (typeof titleOrCond === "function" && (mode.skip || mode.fixme || mode.fail)) {
      const label = mode.fail ? "fail" : mode.fixme ? "fixme" : "skip";
      if (globalThis.__playrightActiveTestInfo) {
        throw new Error(`test.${label}(callback) can only be called at file or describe scope, not inside a test body`);
      }
      const entry = {
        fn: titleOrCond,
        reason: typeof fnOrReason === "string" ? fnOrReason : undefined,
        fixme: !!mode.fixme
      };
      if (mode.fail) {
        if (!scope.failConditions)
          scope.failConditions = [];
        scope.failConditions.push(entry);
      } else {
        if (!scope.skipConditions)
          scope.skipConditions = [];
        scope.skipConditions.push(entry);
      }
      return;
    }
    if ((typeof titleOrCond === "boolean" || titleOrCond === undefined) && (mode.skip || mode.fixme || mode.fail)) {
      if (mode.fail) {
        if (titleOrCond !== false) {
          const reason = typeof fnOrReason === "string" ? fnOrReason : undefined;
          const activeInfo = globalThis.__playrightActiveTestInfo;
          if (activeInfo) {
            globalThis.__playrightActiveTestExpectedFail = { reason };
            activeInfo.expectedStatus = "failed";
            activeInfo.annotations?.push({
              type: "fail",
              ...reason ? { description: reason } : {}
            });
          } else {
            scope.expectedFail = true;
            if (reason) {
              if (!scope.annotations)
                scope.annotations = [];
              scope.annotations.push({ type: "fail", description: reason });
            }
          }
        }
        return;
      }
      if (titleOrCond === true || titleOrCond === undefined) {
        const reason = typeof fnOrReason === "string" ? fnOrReason : "";
        const activeInfo = globalThis.__playrightActiveTestInfo;
        if (activeInfo) {
          throw new Error(`__PR_SKIP__:${reason}`);
        }
        if (mode.fixme)
          scope.fixme = true;
        else
          scope.skip = true;
        if (reason) {
          if (!scope.annotations)
            scope.annotations = [];
          scope.annotations.push({ type: mode.fixme ? "fixme" : "skip", description: reason });
        }
      }
      return;
    }
    if (typeof titleOrCond !== "string" || typeof fnOrReason !== "function") {
      throw new Error("test(title, fn) requires a test title string and a test body function");
    }
    const owners = [...reg.scopeStack];
    const reverse = [...owners].reverse();
    const allSkipConditions = reg.scopeStack.flatMap((s) => s.skipConditions ?? []);
    const allFailConditions = reg.scopeStack.flatMap((s) => s.failConditions ?? []);
    const scopeSkip = reg.scopeStack.some((s) => !!s.skip || !!s.fixme);
    const scopeFixme = reg.scopeStack.some((s) => !!s.fixme);
    const scopeFail = reg.scopeStack.some((s) => !!s.expectedFail);
    const scopeOnly = reg.scopeStack.some((s) => !!s.only);
    const scopes = reg.scopeStack.map((s) => ({
      id: s.scopeId,
      beforeAllHooks: s.beforeAllHooks,
      afterAllHooks: s.afterAllHooks
    }));
    if (mode.only || scopeOnly) {
      reg.hasOnly = true;
    }
    const serialScope = reg.scopeStack.find((s) => s.serial);
    const modeScope = serialScope ? serialScope : [...reg.scopeStack].reverse().find((s) => s.mode !== undefined);
    reg.tests.push({
      id: reg.nextId++,
      title: titleOrCond,
      titlePath: [...scope.titlePath, titleOrCond],
      file: reg.currentFile,
      line: callerLocation().line,
      skip: !!mode.skip || !!mode.fixme || scopeSkip,
      only: !!mode.only || scopeOnly,
      fixme: !!mode.fixme || scopeFixme,
      expectedFail: !!mode.fail || scopeFail || undefined,
      timeoutMs: mergedTimeoutMs(),
      slow: mergedSlow(),
      useOptions: mergedUseOptions(),
      customFixtures: scopedFixtures(customFixtures, owners),
      get beforeEachHooks() {
        return owners.flatMap((s) => s.beforeEachHooks);
      },
      get afterEachHooks() {
        return reverse.flatMap((s) => s.afterEachHooks);
      },
      get beforeAllHooks() {
        return owners.flatMap((s) => s.beforeAllHooks);
      },
      get afterAllHooks() {
        return reverse.flatMap((s) => s.afterAllHooks);
      },
      skipConditions: allSkipConditions.length > 0 ? allSkipConditions : undefined,
      failConditions: allFailConditions.length > 0 ? allFailConditions : undefined,
      scopes,
      fn: fnOrReason,
      serialScopeId: serialScope?.scopeId,
      mode: serialScope ? "serial" : modeScope?.mode,
      modeScopeId: modeScope?.scopeId ?? reg.scopeStack[0].scopeId,
      retries: [...reg.scopeStack].reverse().find((s) => s.retries !== undefined)?.retries,
      tags: [
        ...reg.scopeStack.flatMap((s) => s.tags ?? []),
        ...detailList(details?.tag),
        ...titleOrCond.match(/@[\w-]+/g) ?? []
      ],
      annotations: [
        ...reg.scopeStack.flatMap((s) => s.annotations ?? []),
        ...detailList(details?.annotation)
      ]
    });
  };
  const fnObj = register;
  const pushDescribe = (title, body, dMode, details) => {
    const reg = getRegistry();
    const parent = topScope();
    if (mode.only || dMode.only) {
      reg.hasOnly = true;
    }
    reg.scopeStack.push({
      scopeId: reg.nextScopeId++,
      titlePath: title ? [...parent.titlePath, title] : parent.titlePath,
      useOptions: {},
      beforeEachHooks: [],
      afterEachHooks: [],
      beforeAllHooks: [],
      afterAllHooks: [],
      skip: !!mode.skip || !!dMode.skip,
      only: !!mode.only || !!dMode.only,
      fixme: !!mode.fixme || !!dMode.fixme,
      expectedFail: !!mode.fail,
      serial: !!dMode.serial,
      mode: dMode.mode,
      tags: [...detailList(details?.tag), ...title.match(/@[\w-]+/g) ?? []],
      annotations: detailList(details?.annotation)
    });
    try {
      body();
    } finally {
      reg.scopeStack.pop();
    }
  };
  const describeWith = (dMode) => (a, b, c) => {
    if (typeof a === "function")
      return pushDescribe("", a, dMode);
    if (typeof b === "function")
      return pushDescribe(a, b, dMode);
    return pushDescribe(a, c, dMode, b);
  };
  const describeFn = describeWith({});
  describeFn.serial = describeWith({ serial: true, mode: "serial" });
  describeFn.parallel = describeWith({ mode: "parallel" });
  describeFn.configure = (options) => {
    const scope = topScope();
    if (options?.mode === "serial") {
      scope.serial = true;
      scope.mode = "serial";
    } else if (options?.mode === "parallel") {
      scope.mode = "parallel";
    } else if (options?.mode === "default") {
      scope.mode = "default";
    }
    if (options?.retries !== undefined)
      scope.retries = options.retries;
    if (options?.timeout !== undefined)
      scope.timeoutMs = options.timeout;
  };
  describeFn.skip = (title, body) => pushDescribe(title, body, { skip: true });
  describeFn.only = (title, body) => pushDescribe(title, body, { only: true });
  describeFn.fixme = (title, body) => pushDescribe(title, body, { fixme: true });
  fnObj.expect = expect;
  fnObj.describe = describeFn;
  fnObj.beforeAll = (fn) => {
    hookLocations.set(fn, { ...callerLocation(), file: getRegistry().currentFile, kind: "beforeAll" });
    topScope().beforeAllHooks.push(fn);
  };
  fnObj.afterAll = (fn) => {
    hookLocations.set(fn, { ...callerLocation(), file: getRegistry().currentFile, kind: "afterAll" });
    topScope().afterAllHooks.push(fn);
  };
  fnObj.beforeEach = (fn) => {
    hookLocations.set(fn, { ...callerLocation(), file: getRegistry().currentFile, kind: "beforeEach" });
    topScope().beforeEachHooks.push(fn);
  };
  fnObj.afterEach = (fn) => {
    hookLocations.set(fn, { ...callerLocation(), file: getRegistry().currentFile, kind: "afterEach" });
    topScope().afterEachHooks.push(fn);
  };
  fnObj.use = (options) => {
    const scope = topScope();
    const values = { ...scope.useOptions };
    for (const [name, raw] of Object.entries(options)) {
      if (typeof raw === "function" || Array.isArray(raw) && typeof raw[0] === "function") {
        const defs = scope.fixtures ??= {};
        const previous = defs[name];
        const def = fixtureDefinition(raw, previous);
        const inherited = previous ?? customFixtures[name];
        if (inherited && !(Array.isArray(raw) && raw[1]?.scope))
          def.scope = inherited.scope;
        defs[name] = def;
      } else {
        values[name] = raw;
      }
    }
    scope.useOptions = values;
  };
  fnObj.setTimeout = (ms) => {
    const setter = globalThis.__playrightSetActiveTestTimeout;
    if (setter) {
      setter(ms);
    } else {
      topScope().timeoutMs = ms;
    }
  };
  fnObj.slow = (condition) => {
    if (condition === false)
      return;
    const g = globalThis;
    const info = g.__playrightActiveTestInfo;
    const setter = g.__playrightSetActiveTestTimeout;
    if (!info || !setter) {
      topScope().slow = true;
      return;
    }
    const marked = info;
    if (marked.__slowApplied)
      return;
    marked.__slowApplied = true;
    setter(info.timeout * 3);
  };
  fnObj.info = () => {
    const info = globalThis.__playrightActiveTestInfo;
    if (!info)
      throw new Error("test.info() can only be called while a test is running");
    return info;
  };
  fnObj.step = async (_title, body) => {
    return await body();
  };
  fnObj.extend = (fixtures) => {
    const added = {};
    for (const [name, raw] of Object.entries(fixtures)) {
      added[name] = fixtureDefinition(raw, customFixtures[name]);
    }
    return buildTestFn({ ...customFixtures, ...added }, mode);
  };
  fnObj.mergeTests = mergeTests;
  Object.defineProperty(fnObj, CUSTOM_FIXTURES, {
    value: customFixtures,
    enumerable: false,
    configurable: false,
    writable: false
  });
  if (!mode.skip) {
    fnObj.skip = buildTestFn(customFixtures, { ...mode, skip: true });
  }
  if (!mode.only) {
    fnObj.only = buildTestFn(customFixtures, { ...mode, only: true });
  }
  if (!mode.fixme) {
    fnObj.fixme = buildTestFn(customFixtures, { ...mode, fixme: true });
  }
  if (!mode.fail) {
    fnObj.fail = buildTestFn(customFixtures, { ...mode, fail: true });
  }
  return fnObj;
}
function detailList(value) {
  if (value === undefined)
    return [];
  return Array.isArray(value) ? value : [value];
}
function fixtureChain(def) {
  const chain = [];
  for (let cur = def;cur; cur = cur.parent) {
    chain.unshift(cur);
  }
  return chain;
}
function mergeFixtureLayers(existing, incoming) {
  if (!existing) {
    return incoming;
  }
  const seenOrigins = new Set;
  for (const layer of fixtureChain(existing)) {
    seenOrigins.add(layer.origin ?? layer);
  }
  let head = existing;
  for (const layer of fixtureChain(incoming)) {
    const orig = layer.origin ?? layer;
    if (seenOrigins.has(orig))
      continue;
    seenOrigins.add(orig);
    head = { ...layer, parent: head, origin: orig };
  }
  return head;
}
function mergeTests(...tests) {
  const merged = {};
  for (const t of tests) {
    const fixtures = t?.[CUSTOM_FIXTURES];
    if (!fixtures)
      continue;
    for (const [name, def] of Object.entries(fixtures)) {
      merged[name] = mergeFixtureLayers(merged[name], def);
    }
  }
  return buildTestFn(merged);
}
var test = buildTestFn({});

// src/worker.ts
var WARMUP_MIN_BOUND_MS = 60000;
function emitEvent(ev) {
  process.stdout.write(`__PR_EVENT__:${JSON.stringify(ev)}
`);
}
function sanitizeForFilePath(s) {
  return s.replace(/[\x00-\x2C\x2E-\x2F\x3A-\x40\x5B-\x60\x7B-\x7F]+/g, "-");
}
function matrixCellUseOverrides(cell) {
  if (!cell)
    return {};
  return {
    viewport: { width: cell.width, height: cell.height },
    colorScheme: cell.theme,
    engine: cell.engine,
    isMobile: cell.isMobile,
    hasTouch: cell.hasTouch,
    deviceScaleFactor: cell.deviceScaleFactor
  };
}
function buildMatrixSnapshotPath(opts) {
  const baseDir = path9.join(path9.dirname(opts.absFile), opts.snapshotDir, path9.basename(opts.absFile));
  const flat = opts.segments.flatMap((s) => s.split(/[/\\]+/)).filter((s) => Boolean(s) && s !== "." && s !== "..");
  if (flat.length === 0)
    return baseDir;
  const safeProject = sanitizeForFilePath(opts.projectName).replace(/^-+|-+$/g, "") || "matrix";
  const dirs = flat.slice(0, -1).map((s) => sanitizeForFilePath(s).replace(/^-+|-+$/g, "")).filter(Boolean);
  const last = flat[flat.length - 1];
  const rawExt = path9.extname(last);
  const safeExt = /^\.[a-zA-Z0-9]+$/.test(rawExt) ? rawExt : "";
  const stem = safeExt ? last.slice(0, -safeExt.length) : last;
  const safeStem = sanitizeForFilePath(stem).replace(/^-+|-+$/g, "") || "snapshot";
  return path9.join(baseDir, ...dirs, `${safeProject}-${safeStem}${safeExt}`);
}
function expandSnapshotPathTemplate(opts) {
  const relFile = path9.relative(opts.testDir, opts.absFile);
  const testFileDir = path9.dirname(relFile);
  const testFileName = path9.basename(opts.absFile);
  const sanitizedProject = opts.projectName ? sanitizeForFilePath(opts.projectName) : "";
  const sanitizedTestName = sanitizeForFilePath(opts.titlePath.join("-"));
  const flat = opts.segments.flatMap((s) => s.split(/[/\\]+/)).filter(Boolean);
  let arg = "";
  let ext = "";
  if (flat.length > 0) {
    const last = flat[flat.length - 1];
    ext = path9.extname(last);
    const lastNoExt = ext ? last.slice(0, -ext.length) : last;
    arg = [...flat.slice(0, -1), lastNoExt].map(sanitizeForFilePath).join(path9.sep);
  }
  const values = {
    snapshotDir: opts.snapshotDir,
    testDir: opts.testDir,
    platform: process.platform,
    snapshotSuffix: process.platform,
    projectName: sanitizedProject,
    testName: sanitizedTestName,
    testFilePath: relFile,
    testFileDir,
    testFileName,
    arg,
    ext
  };
  const expanded = opts.template.replace(/\{(-?)(snapshotDir|testDir|platform|snapshotSuffix|projectName|testName|testFilePath|testFileDir|testFileName|arg|ext)\}/g, (_m, dash, key) => {
    const val = values[key] ?? "";
    if (dash)
      return val ? `-${val}` : "";
    return val;
  });
  return path9.resolve(opts.testDir, expanded);
}
async function loadStorageState(state, configDir) {
  if (state === undefined || state === null)
    return;
  if (typeof state === "string") {
    return JSON.parse(await fs10.readFile(path9.resolve(configDir, state), "utf8"));
  }
  return state;
}
function resolveVideoConfig(raw) {
  if (!raw)
    return { mode: "off" };
  if (typeof raw === "string") {
    const mode = raw;
    if (mode === "off" || mode === "on" || mode === "retain-on-failure" || mode === "on-first-retry" || mode === "on-all-retries") {
      return { mode };
    }
    return { mode: "off" };
  }
  if (typeof raw === "object" && "mode" in raw && typeof raw.mode === "string") {
    return {
      mode: raw.mode,
      size: raw.size
    };
  }
  return { mode: "off" };
}
function shouldRecordVideo(mode, retry) {
  switch (mode) {
    case "on":
    case "retain-on-failure":
      return true;
    case "on-first-retry":
      return retry === 1;
    case "on-all-retries":
      return retry >= 1;
    case "off":
    default:
      return false;
  }
}
function resolveTraceConfig(raw) {
  const defaults = {
    screenshots: true,
    snapshots: true,
    sources: true,
    attachments: true
  };
  if (!raw)
    return { mode: "off", ...defaults };
  const isValidMode = (m) => m === "off" || m === "on" || m === "retain-on-failure" || m === "on-first-retry" || m === "on-all-retries" || m === "retain-on-first-failure";
  if (typeof raw === "string") {
    return { mode: isValidMode(raw) ? raw : "off", ...defaults };
  }
  if (typeof raw === "object" && "mode" in raw && typeof raw.mode === "string") {
    return {
      mode: isValidMode(raw.mode) ? raw.mode : "off",
      screenshots: raw.screenshots ?? true,
      snapshots: raw.snapshots ?? true,
      sources: raw.sources ?? true,
      attachments: raw.attachments ?? true
    };
  }
  return { mode: "off", ...defaults };
}
function shouldRecordTrace(mode, retry) {
  switch (mode) {
    case "on":
    case "retain-on-failure":
      return true;
    case "retain-on-first-failure":
      return retry === 0;
    case "on-first-retry":
      return retry === 1;
    case "on-all-retries":
      return retry >= 1;
    case "off":
    default:
      return false;
  }
}
function shouldRetainTrace(mode, retry, attemptFailed) {
  switch (mode) {
    case "on":
      return true;
    case "on-first-retry":
      return retry === 1;
    case "on-all-retries":
      return retry >= 1;
    case "retain-on-failure":
      return attemptFailed;
    case "retain-on-first-failure":
      return retry === 0 && attemptFailed;
    case "off":
    default:
      return false;
  }
}
async function leaseBrowserContext(client, socketPath, engine, useOpts, configDir, recordVideo) {
  const rawLease = client.send("default", "lease_test_context", {
    engine,
    viewport: useOpts.viewport ? {
      width: useOpts.viewport.width,
      height: useOpts.viewport.height,
      device_scale_factor: useOpts.deviceScaleFactor ?? 1
    } : undefined,
    color_scheme: useOpts.colorScheme,
    locale: useOpts.locale,
    timezone_id: useOpts.timezoneId,
    extra_headers: useOpts.extraHTTPHeaders ?? {},
    as_profile: useOpts.as,
    ignore_https_errors: !!useOpts.ignoreHTTPSErrors,
    offline: !!useOpts.offline,
    geolocation: useOpts.geolocation ?? undefined,
    user_agent: useOpts.userAgent,
    is_mobile: !!useOpts.isMobile,
    has_touch: !!useOpts.hasTouch,
    http_credentials: useOpts.httpCredentials ?? undefined,
    javascript_enabled: useOpts.javaScriptEnabled ?? true,
    record_video: recordVideo ? {
      dir: path9.resolve(recordVideo.dir),
      ...recordVideo.size ? { size: recordVideo.size } : {}
    } : undefined
  }, { privileged: true });
  let leaseAborted = false;
  let leaseResp;
  try {
    leaseResp = await raceTestAbort(rawLease);
  } catch (err) {
    leaseAborted = true;
    rawLease.then(async (lateResp) => {
      if (!leaseAborted)
        return;
      const lateSid = lateResp.data?.payload?.session_id;
      if (lateSid) {
        await client.send(lateSid, "release_test_context", {}, { privileged: true });
      }
    }).catch(() => {
      return;
    });
    throw err;
  }
  const leased = leaseResp.data?.payload;
  const sessionId = leased.session_id;
  const page = new PageImpl(client, socketPath, sessionId, {
    baseURL: useOpts.baseURL,
    viewport: viewportOf(leased.viewport),
    actionTimeout: useOpts.actionTimeout,
    navigationTimeout: useOpts.navigationTimeout,
    settleMode: useOpts.settleMode,
    videoPath: leased.video_path ?? null,
    slowMo: useOpts.launchOptions?.slowMo
  });
  const context = new BrowserContextImpl(page);
  context.engineName = engine;
  context.request = new APIRequestContextImpl({
    baseURL: useOpts.baseURL,
    extraHTTPHeaders: useOpts.extraHTTPHeaders,
    ignoreHTTPSErrors: useOpts.ignoreHTTPSErrors,
    cookies: contextCookieStore(context)
  });
  if (useOpts.recordHar) {
    context.startHarRecording(useOpts.recordHar, configDir);
  }
  try {
    const rawState = await loadStorageState(useOpts.storageState, configDir);
    if (Array.isArray(rawState?.cookies) && rawState.cookies.length > 0) {
      await context.addCookies(rawState.cookies);
    }
    if (Array.isArray(rawState?.origins) && rawState.origins.length > 0) {
      const origins = rawState.origins.filter((o) => {
        if (!o || typeof o.origin !== "string")
          return false;
        const hasLs = Array.isArray(o.localStorage) && o.localStorage.length > 0;
        const hasIdb = Array.isArray(o.indexedDB) && o.indexedDB.length > 0;
        return hasLs || hasIdb;
      }).map((o) => ({
        origin: o.origin,
        localStorage: Array.isArray(o.localStorage) ? o.localStorage : [],
        ...Array.isArray(o.indexedDB) && o.indexedDB.length > 0 ? { indexedDB: o.indexedDB } : {}
      }));
      if (origins.length > 0) {
        await client.send(sessionId, "context_seed_storage_origins", { origins });
      }
    }
  } catch (err) {
    try {
      await context.close();
      await client.send(sessionId, "release_test_context", {}, { privileged: true });
    } catch {}
    throw err;
  }
  return { sessionId, page, context };
}
function makeBrowser(args) {
  let tracingPath = null;
  const browser = {
    newContext: async (o = {}) => {
      const ctxOpts = { ...args.baseUse() };
      if (!("recordHar" in o)) {
        delete ctxOpts.recordHar;
      }
      for (const [k, v] of Object.entries(o)) {
        if (k !== "recordVideo") {
          ctxOpts[k] = v;
        }
      }
      const extra = await leaseBrowserContext(args.client, args.socketPath, args.engine, ctxOpts, args.configDir, o.recordVideo);
      extra.context.deferPrimaryPage();
      extra.context.onClose(async () => {
        try {
          await args.client.send(extra.sessionId, "release_test_context", {}, { privileged: true });
        } catch {}
      });
      const traceCfg = args.autoTrace?.();
      if (traceCfg?.enabled) {
        await extra.context.tracing.start({
          title: traceCfg.title,
          screenshots: traceCfg.screenshots,
          snapshots: traceCfg.snapshots,
          sources: traceCfg.sources
        });
        args.extraTracedContexts?.push(extra.context);
      }
      args.extraContexts.push(extra.context);
      return extra.context;
    },
    newPage: async (o) => (await browser.newContext(o)).newPage(),
    contexts: () => {
      const main = args.mainContext();
      return [...main ? [main] : [], ...args.extraContexts].filter((c) => !c.isClosed());
    },
    browserType: () => ({ name: () => args.engine }),
    version: () => "",
    isConnected: () => true,
    newBrowserCDPSession: async () => {
      const session = await BrowserCDPSessionImpl.attach({
        client: args.client,
        socketPath: args.socketPath,
        engine: args.engine
      });
      args.browserCdpSessions?.push(session);
      return session;
    },
    startTracing: async (page, options) => {
      let opts = options;
      if (opts === undefined && page !== undefined && typeof page === "object" && page !== null && !("goto" in page)) {
        opts = page;
      }
      await args.client.send("default", "browser_start_tracing", {
        engine: args.engine,
        screenshots: !!opts?.screenshots,
        ...opts?.categories ? { categories: opts.categories } : {}
      });
      tracingPath = opts?.path ?? null;
      if (args.browserTracingState)
        args.browserTracingState.active = true;
    },
    stopTracing: async () => {
      const outPath = tracingPath;
      tracingPath = null;
      if (args.browserTracingState)
        args.browserTracingState.active = false;
      const resp = await args.client.send("default", "browser_stop_tracing", {
        engine: args.engine
      });
      const b64 = resp.data?.payload?.base64;
      if (typeof b64 !== "string") {
        throw new Error("browser.stopTracing: playrightd returned no trace payload");
      }
      const buf = Buffer.from(b64, "base64");
      if (outPath) {
        const resolved = path9.resolve(outPath);
        const dir = path9.dirname(resolved);
        await fs10.mkdir(dir, { recursive: true });
        const tmpPath = path9.join(dir, `${path9.basename(resolved)}.playright-${process.pid}-${randomUUID4()}.tmp`);
        try {
          await fs10.writeFile(tmpPath, buf);
          await fs10.rename(tmpPath, resolved);
        } catch (err) {
          await fs10.unlink(tmpPath).catch(() => {
            return;
          });
          throw err;
        }
      }
      return buf;
    }
  };
  return browser;
}
async function closeContexts(contexts) {
  for (const c of contexts) {
    try {
      await c.close();
    } catch {}
  }
}
function slugify(parts) {
  return parts.join("-").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 80);
}
async function writeAttachment(job, target, body) {
  if (!job.retentionDir) {
    await fs10.writeFile(target, body);
    return target;
  }
  const file = await fs10.open(target, "wx", 384).catch((error) => {
    if (error.code !== "EEXIST")
      throw error;
    target += `-${randomUUID4()}`;
    return fs10.open(target, "wx", 384);
  });
  try {
    await file.writeFile(body);
    const stat = await file.stat({ bigint: true });
    const absolute = await fs10.realpath(target);
    const key = createHash4("sha256").update(absolute).digest("hex");
    const record = `{"path":${JSON.stringify(absolute)},"kind":"results","pid":${process.pid},` + `"dev":${stat.dev},"ino":${stat.ino},"ctime":${stat.ctimeNs / 1000000000n},"ctime_ns":${stat.ctimeNs % 1000000000n}}`;
    const tmp = path9.join(job.retentionDir, `${key}.${randomUUID4()}.new`);
    await fs10.writeFile(tmp, record, { flag: "wx", mode: 384 });
    await fs10.rename(tmp, path9.join(job.retentionDir, `${key}.json`));
    return target;
  } finally {
    await file.close();
  }
}
function hookDiagnostic(message, location) {
  if (!location)
    return new Error(message);
  const { file, line, column } = location;
  let excerpt = "";
  try {
    const source = fsSync3.readFileSync(file, "utf8").split(/\r?\n/)[line - 1];
    if (source !== undefined)
      excerpt = `
> ${line} | ${source}`;
  } catch {}
  return new Error(`${message}
    at ${file}:${line}:${column}${excerpt}`);
}
function errorLocationInSpec(err, specFile) {
  if (!(err instanceof Error))
    return;
  const callSite = err[API_CALL_SITE];
  return locationInStack(err.stack, specFile) ?? (typeof callSite === "string" ? locationInStack(callSite, specFile) : undefined);
}
function locationInStack(stack, specFile) {
  if (!stack)
    return;
  const wanted = specFile.replace(/\\/g, "/");
  for (const raw of stack.split(`
`)) {
    const line = raw.replace(/\\/g, "/");
    const at = line.indexOf(wanted);
    if (at < 0)
      continue;
    const m = line.slice(at + wanted.length).match(/^(?:\?[^:)]*)?:(\d+)(?::(\d+))?/);
    if (m)
      return `${specFile}:${m[1]}${m[2] ? `:${m[2]}` : ""}`;
  }
  return;
}
var CONTEXT_OPTION_KEYS = [
  "baseURL",
  "storageState",
  "extraHTTPHeaders",
  "ignoreHTTPSErrors",
  "viewport",
  "deviceScaleFactor",
  "locale",
  "timezoneId",
  "colorScheme",
  "offline",
  "geolocation",
  "userAgent",
  "isMobile",
  "hasTouch",
  "httpCredentials",
  "javaScriptEnabled",
  "recordHar",
  "trace",
  "video",
  "mock"
];
function selectFixtures(t) {
  const defs = t.customFixtures;
  const runnable = Object.keys(defs).filter((k) => !defs[k].isOption);
  const wanted = new Set;
  let everything = false;
  for (const fn of [
    t.fn,
    ...t.beforeEachHooks,
    ...t.afterEachHooks,
    ...(t.skipConditions ?? []).map((c) => c.fn),
    ...(t.failConditions ?? []).map((c) => c.fn)
  ]) {
    const names = fixtureParamNames(fn);
    if (names === null)
      everything = true;
    else
      for (const n of names)
        wanted.add(n);
  }
  for (const k of runnable) {
    if (defs[k].auto)
      wanted.add(k);
  }
  const builtinDeps = {
    page: ["context", ...CONTEXT_OPTION_KEYS],
    context: [...CONTEXT_OPTION_KEYS],
    request: [...CONTEXT_OPTION_KEYS]
  };
  for (const name of [...wanted]) {
    for (const dep of builtinDeps[name] ?? [])
      wanted.add(dep);
  }
  for (const k of CONTEXT_OPTION_KEYS)
    wanted.add(k);
  const roots = everything ? runnable : runnable.filter((k) => wanted.has(k));
  const ordered = [];
  const seen = new Set;
  const visit = (name) => {
    if (seen.has(name) || !defs[name] || defs[name].isOption)
      return;
    seen.add(name);
    for (let layer = defs[name];layer; layer = layer.parent) {
      for (const dep of layer.deps ?? runnable) {
        if (dep !== name)
          visit(dep);
      }
    }
    ordered.push(name);
  };
  for (const k of CONTEXT_OPTION_KEYS)
    if (roots.includes(k))
      visit(k);
  const optionPrefix = ordered.length;
  for (const k of roots)
    if (defs[k].auto && defs[k].scope === "worker")
      visit(k);
  for (const k of roots)
    if (defs[k].auto)
      visit(k);
  for (const k of roots)
    visit(k);
  return { ordered, optionPrefix };
}
function testTimeoutError(ms) {
  const text = `Test timeout of ${ms}ms exceeded.`;
  const call = pendingApiCall();
  if (!call)
    return new TestAbortedError(text);
  const err = new TestAbortedError(`${call.name}: ${text}${call.locator ? `
Call log:
  - waiting for ${call.locator}` : ""}`);
  const frames = call.stack.split(`
`).slice(1).join(`
`);
  if (frames)
    err.stack = `${err.name}: ${err.message}
${frames}`;
  const ctx = getActiveExpectContext();
  if (ctx && call.locator)
    ctx.lastFailedLocator = call.locator;
  return err;
}
async function runWithFixtures(t, builtin, testInfo, timeoutMs, onTimeout, useOptions, workerFixtures, workerInfo) {
  const { ordered: keys, optionPrefix } = selectFixtures(t);
  const createBrowserFixtures = builtin.__createBrowserFixtures;
  const resolved = { ...builtin };
  delete resolved.__createBrowserFixtures;
  for (const [name, def] of Object.entries(t.customFixtures)) {
    for (let layer = def;layer; layer = layer.parent) {
      if (layer.isOption) {
        resolved[name] = name in useOptions ? useOptions[name] : layer.optionDefault;
        break;
      }
    }
  }
  let inAfterEach = false;
  let timedOut = false;
  let timeoutError;
  const plainDelay = (ms) => new Promise((r) => setTimeout(r, ms));
  let idx = 0;
  let primaryError = null;
  let timer = null;
  let rejectTimeout = null;
  const timeoutRace = new Promise((_resolve, reject) => {
    rejectTimeout = reject;
  });
  timeoutRace.catch(() => {});
  const disarm = () => {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
  };
  const startedAt = Date.now();
  const armTimer = (ms, resetClock = false) => {
    disarm();
    testInfo.timeout = ms;
    const effective = ms > 0 && Number.isFinite(ms) ? Math.round(ms) : 0;
    emitEvent({
      type: "test_timeout",
      timeoutMs: effective,
      ...resetClock ? { resetClock: true, retry: testInfo.retry } : {}
    });
    if (ms > 0 && Number.isFinite(ms)) {
      const remaining = Math.max(0, startedAt + ms - Date.now());
      setTestDeadline(startedAt + ms);
      timer = setTimeout(() => {
        const err = inAfterEach ? new TestAbortedError(`Test timeout of ${ms}ms exceeded while running "afterEach" hook.`) : testTimeoutError(ms);
        timeoutError = err;
        timedOut = true;
        emitEvent({ type: "test_teardown", timedOut: true });
        onTimeout(err);
        rejectTimeout?.(err);
      }, remaining);
    } else {
      setTestDeadline(null);
    }
  };
  const g = globalThis;
  g.__playrightSetActiveTestTimeout = (ms) => armTimer(ms, false);
  g.__playrightActiveTestInfo = testInfo;
  armTimer(timeoutMs, true);
  const steps = [];
  const pushLayers = (name) => {
    const layers = [];
    for (let layer = t.customFixtures[name];layer; layer = layer.parent) {
      if (layer.isOption)
        break;
      if (layer.fn)
        layers.unshift(layer);
    }
    for (const def of layers)
      steps.push({ name, def });
  };
  keys.slice(0, optionPrefix).forEach(pushLayers);
  if (createBrowserFixtures) {
    steps.push({
      name: "__browser",
      def: {
        fn: async (fixtures, use) => {
          const made = await createBrowserFixtures(fixtures);
          Object.assign(resolved, made);
          await use(undefined);
        }
      }
    });
  }
  keys.slice(optionPrefix).forEach(pushLayers);
  let setupLifted = false;
  const liftAfterInterruptedSetup = () => {
    if (setupLifted)
      return;
    setupLifted = true;
    liftTestAbort();
  };
  const invokeNext = async () => {
    if (timedOut) {
      liftAfterInterruptedSetup();
      return;
    }
    if (idx < steps.length) {
      const { name: k, def } = steps[idx++];
      if (def.scope === "worker") {
        try {
          await workerFixtures.resolve(k, def, resolved, workerInfo, builtin);
          await invokeNext();
        } catch (err) {
          if (primaryError === null)
            primaryError = err;
        }
        return;
      }
      let used = false;
      let inner;
      try {
        await def.fn(resolved, async (val) => {
          if (used)
            throw new Error(`use() was called twice in fixture "${k}"`);
          used = true;
          resolved[k] = val;
          inner = invokeNext();
          await inner;
        }, testInfo);
        await inner;
      } catch (err) {
        if (primaryError === null)
          primaryError = err;
      }
      if (!used && primaryError === null) {
        primaryError = new Error(`use() was not called in fixture "${k}"`);
      }
      if (!used && timedOut)
        liftAfterInterruptedSetup();
      return;
    }
    let skippedByCondition = false;
    let expectedFail = Boolean(t.expectedFail);
    globalThis.__playrightActiveTestExpectedFail = null;
    if (expectedFail) {
      testInfo.expectedStatus = "failed";
      testInfo.annotations.push({ type: "fail" });
    }
    const body = (async () => {
      for (const cond of t.skipConditions ?? []) {
        if (cond.fn(resolved)) {
          skippedByCondition = true;
          testInfo.annotations.push({
            type: cond.fixme ? "fixme" : "skip",
            ...cond.reason ? { description: cond.reason } : {}
          });
          throw new Error(`__PR_SKIP__:${cond.reason ?? ""}`);
        }
      }
      for (const cond of t.failConditions ?? []) {
        if (cond.fn(resolved)) {
          expectedFail = true;
          testInfo.expectedStatus = "failed";
          testInfo.annotations.push({
            type: "fail",
            ...cond.reason ? { description: cond.reason } : {}
          });
        }
      }
      for (const hook of t.beforeEachHooks) {
        await hook(resolved, testInfo);
      }
      await t.fn(resolved, testInfo);
    })();
    body.catch((error) => {
      if (timedOut && workerFixtures.closing)
        console.log(String(error));
    });
    try {
      await Promise.race([body, timeoutRace]);
    } catch (err) {
      if (primaryError === null)
        primaryError = err;
    } finally {
      if (timedOut) {
        const stopped = await Promise.race([
          body.then(() => true, () => true),
          plainDelay(250).then(() => false)
        ]);
        if (stopped)
          liftTestAbort();
        else
          endTestAbortScope();
      }
      const isExpectedFail = expectedFail || Boolean(globalThis.__playrightActiveTestExpectedFail);
      globalThis.__playrightActiveTestExpectedFail = null;
      const isSkipped = primaryError instanceof Error && primaryError.message.startsWith("__PR_SKIP__:");
      const activeExpectCtx = globalThis.__playrightExpectContext;
      const hasSoftErrors = Boolean(activeExpectCtx?.softErrors && activeExpectCtx.softErrors.length > 0);
      if (isExpectedFail && !isSkipped && !timedOut) {
        if (primaryError === null && !hasSoftErrors) {
          primaryError = new Error("Expected to fail, but passed.");
        } else {
          primaryError = null;
          if (activeExpectCtx?.softErrors) {
            activeExpectCtx.softErrors.length = 0;
          }
        }
      }
      testInfo.duration = Math.max(1, Date.now() - startedAt);
      testInfo.status = timedOut ? "timedOut" : primaryError === null ? "passed" : isSkipped ? "skipped" : "failed";
      if (!skippedByCondition) {
        for (const hook of t.afterEachHooks) {
          inAfterEach = true;
          try {
            const running = Promise.resolve(hook(resolved, testInfo));
            if (timedOut)
              await running;
            else
              await Promise.race([running, timeoutRace]);
          } catch (hookErr) {
            if (primaryError === null || primaryError instanceof Error && primaryError.message.startsWith("__PR_SKIP__:")) {
              primaryError = hookErr instanceof Error && !timedOut ? new Error(String(hookErr), { cause: hookErr }) : hookErr;
              testInfo.status = timedOut ? "timedOut" : "failed";
            }
          } finally {
            inAfterEach = false;
          }
        }
      }
    }
  };
  const chain = runInApiCallScope(() => invokeNext());
  try {
    const timeoutFired = timeoutRace.then(() => false, () => true);
    const hitTimeout = await Promise.race([chain.then(() => false), timeoutFired]);
    if (hitTimeout) {
      if (primaryError === null || primaryError instanceof Error && primaryError.message.startsWith("__PR_SKIP__:")) {
        primaryError = timeoutError ?? testTimeoutError(testInfo.timeout);
      }
      const teardownBudget = Math.min(Math.max(testInfo.timeout, 1000), 1e4);
      const finished = await Promise.race([
        chain.then(() => true),
        plainDelay(teardownBudget).then(() => false)
      ]);
      if (!finished) {
        console.error(`[playright] teardown of "${t.title}" did not finish within ${teardownBudget}ms after its timeout`);
        onTimeout(isTestAbortedError(primaryError) ? primaryError : new TestAbortedError("Teardown abandoned."));
      }
    }
  } finally {
    disarm();
    setTestDeadline(null);
    if (!timedOut)
      emitEvent({ type: "test_teardown" });
    endTestAbortScope();
    delete g.__playrightSetActiveTestTimeout;
    delete g.__playrightActiveTestInfo;
  }
  if (primaryError !== null) {
    throw primaryError;
  }
}
async function runGlobalHooks(hooks, config) {
  const loadDefault = async (file) => {
    const mod = await import(pathToFileURL(path9.resolve(file)).href);
    const fn = mod.default ?? mod;
    if (typeof fn !== "function") {
      throw new Error(`${file} must export a default function`);
    }
    return fn;
  };
  const envBefore = { ...process.env };
  let returnedTeardown;
  if (hooks.setup) {
    returnedTeardown = await (await loadDefault(hooks.setup))(config);
  }
  const envDelta = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined && envBefore[key] !== value)
      envDelta[key] = value;
  }
  process.stdout.write(`
__PR_GLOBAL_READY__:${JSON.stringify({ env: envDelta })}
`);
  await new Promise((resolve) => {
    process.stdin.once("data", () => resolve());
    process.stdin.once("end", () => resolve());
    process.stdin.resume();
  });
  if (typeof returnedTeardown === "function") {
    await returnedTeardown();
  }
  if (hooks.teardown) {
    await (await loadDefault(hooks.teardown))(config);
  }
}
function toRegexList(val) {
  if (!val)
    return [];
  if (typeof val === "string")
    return [new RegExp(val)];
  return Array.isArray(val) ? val : [val];
}
function projectConfig(job, config) {
  if (job.projectIndex !== undefined)
    return config.projects?.[job.projectIndex];
  const name = job.matrixCell?.baseProject ?? job.projectName;
  return name ? config.projects?.find((p) => p.name === name) : undefined;
}
function selectTests(job, config, reg, absFile, rawFile) {
  const projectCfg = projectConfig(job, config);
  const grepList = job.grep ? [new RegExp(job.grep)] : toRegexList(projectCfg?.grep ?? config.grep);
  const grepInvertList = job.grepInvert ? [new RegExp(job.grepInvert)] : toRegexList(projectCfg?.grepInvert ?? config.grepInvert);
  const fileLineFilter = job.lineFilters?.[absFile] ?? job.lineFilters?.[rawFile] ?? job.lineFilter;
  const hasOnly = reg.tests.some((t) => t.only);
  const excluded = (job.excludeTests ?? []).filter((e) => e.file === absFile);
  const included = job.includeTests && job.includeTests.length > 0 ? job.includeTests : null;
  const onlyIds = job.onlyTestIds && job.onlyTestIds.length > 0 ? new Set(job.onlyTestIds) : null;
  return reg.tests.filter((t) => {
    if (hasOnly && !t.only)
      return false;
    if (onlyIds && !onlyIds.has(t.id))
      return false;
    if (excluded.some((e) => e.line === t.line && e.titlePath.length === t.titlePath.length && e.titlePath.every((part, i) => part === t.titlePath[i]))) {
      return false;
    }
    if (included && !included.some((inc) => path9.resolve(inc.file) === absFile && inc.titlePath.length === t.titlePath.length && inc.titlePath.every((part, i) => part === t.titlePath[i]))) {
      return false;
    }
    const fullTitle = t.titlePath.join(" ");
    if (grepList.length > 0 && !grepList.some((re) => re.test(fullTitle)))
      return false;
    if (grepInvertList.length > 0 && grepInvertList.some((re) => re.test(fullTitle)))
      return false;
    if (typeof fileLineFilter === "number" && Math.abs(t.line - fileLineFilter) > 3) {
      return false;
    }
    return true;
  });
}
async function collectTests(job, config) {
  process.on("unhandledRejection", () => {});
  const counts = {};
  const listed = [];
  const units = [];
  const projectCfg = projectConfig(job, config);
  const fullyParallel = projectCfg?.fullyParallel ?? config.fullyParallel ?? false;
  let loadErrors = 0;
  for (const file of job.specFiles) {
    const absFile = path9.resolve(file);
    const reg = resetRegistry(absFile);
    try {
      await import(`${pathToFileURL(absFile).href}?t=${Date.now()}`);
      const errors = validateFixtureSignatures(reg);
      if (errors.length)
        throw new Error(errors.join(`
`));
      const selected = selectTests(job, config, reg, absFile, file);
      counts[file] = selected.length;
      if (job.listOnly) {
        for (const t of selected) {
          listed.push({
            file: absFile,
            line: t.line,
            title: t.title,
            titlePath: t.titlePath,
            projectName: job.projectName ?? ""
          });
        }
      }
      if (job.collectUnits) {
        if ((job.forbidOnly || config.forbidOnly) && (reg.hasOnly || reg.tests.some((t) => t.only))) {
          units.push({ file, testIds: [] });
        } else if (selected.length > 0) {
          const groupByScope = new Map;
          for (const t of selected) {
            const isParallel = t.serialScopeId === undefined && (t.mode === "parallel" || t.mode === undefined && fullyParallel);
            if (isParallel) {
              units.push({ file, testIds: [t.id] });
            } else {
              const scopeKey = t.serialScopeId ?? t.modeScopeId ?? 1;
              let group = groupByScope.get(scopeKey);
              if (!group) {
                group = { file, testIds: [] };
                groupByScope.set(scopeKey, group);
                units.push(group);
              }
              group.testIds.push(t.id);
            }
          }
        }
      }
    } catch (err) {
      if (job.listOnly) {
        const msg = err instanceof Error ? err.stack ?? err.message : String(err);
        process.stderr.write(`Error loading ${file}:
${msg}
`);
        loadErrors++;
      }
      counts[file] = 1;
      if (job.collectUnits) {
        units.push({ file, testIds: [] });
      }
    }
  }
  if (job.listOnly && loadErrors > 0) {
    throw new Error(`${loadErrors} test file(s) failed to load`);
  }
  const writeStdoutChunk = (chunk) => new Promise((resolve, reject) => {
    process.stdout.write(chunk, (err) => err ? reject(err) : resolve());
  });
  if (job.listOnly) {
    await writeStdoutChunk(`
__PR_COLLECT_TESTS__:${JSON.stringify(listed)}
`);
  }
  if (job.collectUnits) {
    await writeStdoutChunk(`
__PR_COLLECT_UNITS__:${JSON.stringify(units)}
`);
  }
  await writeStdoutChunk(`
__PR_COLLECT__:${JSON.stringify(counts)}
`);
}
function resolveBaseURL(baseURL, origin) {
  if (baseURL === undefined)
    return origin;
  const placeholder = origin.replace(/:\d+$/, ":0");
  if (!baseURL.startsWith(placeholder))
    return baseURL;
  const suffix = baseURL.slice(placeholder.length);
  return !suffix || /^[/?#]/.test(suffix) ? origin + suffix : baseURL;
}
async function main() {
  const rawJob = process.env.PLAYRIGHT_WORKER_JOB;
  if (!rawJob) {
    throw new Error("PLAYRIGHT_WORKER_JOB not set");
  }
  const job = JSON.parse(rawJob);
  process.env.TEST_WORKER_INDEX = String(job.workerIndex ?? 0);
  process.env.TEST_PARALLEL_INDEX = String(job.parallelIndex ?? 0);
  if (job.matrixCell) {
    process.env.PLAYRIGHT_MATRIX_CELL = job.matrixCell.id;
    process.env.PLAYRIGHT_MATRIX_VIEWPORT = job.matrixCell.viewport;
    process.env.PLAYRIGHT_MATRIX_THEME = job.matrixCell.theme;
    process.env.PLAYRIGHT_MATRIX_ENGINE = job.matrixCell.engine;
  }
  const matrixUse = matrixCellUseOverrides(job.matrixCell);
  let config = {};
  if (job.configPath) {
    const mod = await import(pathToFileURL(job.configPath).href);
    config = mod.default ?? mod;
  }
  if (job.metadata) {
    config = {
      ...config,
      metadata: { ...config.metadata ?? {}, ...job.metadata }
    };
  } else if (config.metadata === undefined) {
    config = { ...config, metadata: {} };
  }
  const origins = job.webServerOrigins;
  const serverOrigin = origins?.length === 1 ? origins[0] : null;
  if (origins?.some(Boolean) && config.webServer) {
    const servers = Array.isArray(config.webServer) ? config.webServer : [config.webServer];
    const resolved = servers.map((server, i) => {
      const origin = origins[i];
      return origin ? { ...server, url: resolveBaseURL(server.url, origin) } : server;
    });
    config = { ...config, webServer: Array.isArray(config.webServer) ? resolved : resolved[0] };
  }
  if (serverOrigin) {
    config = {
      ...config,
      use: { ...config.use, baseURL: resolveBaseURL(config.use?.baseURL, serverOrigin) },
      projects: config.projects?.map((p) => p.use?.baseURL ? { ...p, use: { ...p.use, baseURL: resolveBaseURL(p.use.baseURL, serverOrigin) } } : p)
    };
    if (job.projectUse?.baseURL) {
      job.projectUse.baseURL = resolveBaseURL(job.projectUse.baseURL, serverOrigin);
    }
  } else if (!config.use?.baseURL && config.webServer && !Array.isArray(config.webServer)) {
    const port = config.webServer.port;
    if (typeof port === "number" && port > 0) {
      config = {
        ...config,
        use: { ...config.use, baseURL: `http://localhost:${port}` }
      };
    }
  }
  if (job.globalHooks) {
    await runGlobalHooks(job.globalHooks, config);
    return;
  }
  if (job.collectOnly) {
    await collectTests(job, config);
    return;
  }
  let rejectHook;
  process.on("unhandledRejection", (reason) => {
    if (isTestAbortedError(reason))
      return;
    if (rejectHook)
      return rejectHook(reason);
    console.error(reason);
    process.exit(1);
  });
  let warnedWebkitLocale = false;
  const warmedEngines = new Set;
  const client = new DaemonSocketClient(job.socketPath);
  await client.connect();
  const fileConfigDir = job.configPath ? path9.dirname(job.configPath) : process.cwd();
  const scopedResources = (use) => {
    const requests = [];
    const newContext = async (o = {}) => {
      const jar = new CookieJar;
      const state = await loadStorageState("storageState" in o ? o.storageState : use.storageState, fileConfigDir);
      jar.add(state?.cookies);
      const rc = new APIRequestContextImpl({
        baseURL: "baseURL" in o ? o.baseURL : use.baseURL,
        extraHTTPHeaders: "extraHTTPHeaders" in o ? o.extraHTTPHeaders : use.extraHTTPHeaders,
        ignoreHTTPSErrors: "ignoreHTTPSErrors" in o ? o.ignoreHTTPSErrors : use.ignoreHTTPSErrors,
        cookies: jarCookieStore(jar),
        timeout: o.timeout
      });
      requests.push(rc);
      return rc;
    };
    const contexts = [];
    const sessions = [];
    const tracing = { active: false };
    const engine = job.engineOverride ?? use.engine ?? "chromium";
    const browser = makeBrowser({
      client,
      socketPath: job.socketPath,
      engine,
      configDir: fileConfigDir,
      baseUse: () => use,
      mainContext: () => null,
      extraContexts: contexts,
      browserCdpSessions: sessions,
      browserTracingState: tracing
    });
    return {
      builtins: { browser, playwright: { request: { newContext }, selectors } },
      async dispose() {
        if (tracing.active) {
          await client.send("default", "browser_stop_tracing", { engine }, { privileged: true }).catch(() => {
            return;
          });
        }
        for (const session of sessions)
          await session.detach().catch(() => {
            return;
          });
        await closeContexts(contexts);
        for (const request of requests)
          await request.dispose();
      }
    };
  };
  const workerResources = new Map;
  const workerFixtures = new WorkerFixtures(job.workerIndex ?? 0, job.workerIndexStride ?? 1, (info) => {
    let resources = workerResources.get(info.workerIndex);
    if (!resources) {
      resources = scopedResources(info.project.use);
      workerResources.set(info.workerIndex, resources);
    }
    return resources.builtins;
  });
  try {
    const loadedSuites = [];
    for (const file of job.specFiles) {
      const absFile = path9.resolve(file);
      const reg = resetRegistry(absFile);
      try {
        await import(`${pathToFileURL(absFile).href}?t=${Date.now()}`);
      } catch (loadErr) {
        const engine = job.engineOverride ?? job.matrixCell?.engine ?? job.projectUse?.engine ?? config.use?.engine ?? "chromium";
        emitEvent({
          type: "test_result",
          file: absFile,
          line: 0,
          title: `${path9.relative(process.cwd(), absFile)}: failed to load`,
          titlePath: [],
          projectName: job.projectName ?? engine,
          engine,
          status: "failed",
          durationMs: 0,
          errorMessage: loadErr instanceof Error ? loadErr.stack ?? loadErr.message : String(loadErr),
          telemetryEvents: []
        });
        emitEvent({ type: "file_done", file });
        continue;
      }
      const errors = validateFixtureSignatures(reg);
      if (errors.length) {
        emitEvent({ type: "collection_error", message: errors.join(`
`) });
        emitEvent({ type: "file_done", file });
        continue;
      }
      if ((job.forbidOnly || config.forbidOnly) && (reg.hasOnly || reg.tests.some((t) => t.only))) {
        throw new Error(`forbidOnly is enabled in configuration, but test.only / describe.only was found in ${absFile}`);
      }
      loadedSuites.push({ absFile, rawFile: file, reg });
      emitEvent({ type: "file_loaded", file });
    }
    for (const [suiteIndex, { absFile, rawFile: file, reg }] of loadedSuites.entries()) {
      const selected = selectTests(job, config, reg, absFile, file);
      if (selected.length === 0) {
        emitEvent({ type: "file_done", file });
        continue;
      }
      const fileUse = {
        ...config.use ?? {},
        ...job.projectUse ?? {},
        ...matrixUse
      };
      const hookResources = scopedResources(fileUse);
      let hookRequest = null;
      const hookFixtures = {
        ...hookResources.builtins,
        browserName: job.engineOverride ?? fileUse.engine ?? "chromium",
        baseURL: fileUse.baseURL,
        storageState: fileUse.storageState,
        extraHTTPHeaders: fileUse.extraHTTPHeaders,
        ignoreHTTPSErrors: fileUse.ignoreHTTPSErrors,
        viewport: fileUse.viewport,
        deviceScaleFactor: fileUse.deviceScaleFactor,
        locale: fileUse.locale,
        timezoneId: fileUse.timezoneId,
        colorScheme: fileUse.colorScheme,
        offline: fileUse.offline,
        geolocation: fileUse.geolocation,
        userAgent: fileUse.userAgent,
        isMobile: fileUse.isMobile,
        hasTouch: fileUse.hasTouch,
        httpCredentials: fileUse.httpCredentials,
        recordHar: fileUse.recordHar
      };
      const workerInfo = {
        project: { name: job.projectName ?? "", use: { ...fileUse } },
        ...job.matrixCell ? { matrixCell: { ...job.matrixCell } } : {},
        workerIndex: job.workerIndex ?? 0,
        parallelIndex: job.parallelIndex ?? 0,
        config
      };
      const activeScopes = [];
      const scopeCustomFixtures = new Map;
      const failedScopeErrors = new Map;
      let hookRetry = 0;
      let hookUse = fileUse;
      const runHook = async (h, kind, hookTimeoutMs, customDefs) => {
        const hookInfo = { ...workerInfo, retry: hookRetry };
        const controller = new AbortController;
        const hookAbort = controller.signal;
        const started = Date.now();
        const globals = globalThis;
        const previousSetter = globals.__playrightSetActiveTestTimeout;
        let timer;
        const interrupted = new Promise((interrupt) => {
          rejectHook = (reason) => {
            const match = errorLocationInSpec(reason, absFile)?.match(/:(\d+):(\d+)$/);
            interrupt(hookDiagnostic(String(reason), match ? { file: absFile, line: Number(match[1]), column: Number(match[2]) } : hookLocation(h)));
          };
          const arm = (ms) => {
            if (hookAbort.aborted)
              return;
            if (timer)
              clearTimeout(timer);
            const bounded = ms > 0 && Number.isFinite(ms);
            emitEvent({ type: "test_timeout", timeoutMs: bounded ? ms : 0, resetClock: true, retry: hookRetry });
            if (!bounded)
              return;
            const remaining = Math.max(0, ms - (Date.now() - started));
            timer = setTimeout(() => {
              interrupt(hookDiagnostic(`"${kind}" hook timeout of ${ms}ms exceeded.`, hookLocation(h)));
            }, remaining);
          };
          globals.__playrightSetActiveTestTimeout = arm;
          arm(hookTimeoutMs);
        });
        try {
          const running = (async () => {
            const wanted = fixtureParamNames(h);
            const baseHookFixtures = { ...hookFixtures };
            const layers = [];
            let needsRequest = wanted === null || wanted.includes("request");
            if (customDefs && Object.keys(customDefs).length > 0) {
              for (const [name, def] of Object.entries(customDefs)) {
                if (def.isOption) {
                  baseHookFixtures[name] = name in hookUse ? hookUse[name] : def.optionDefault;
                }
              }
              const runnable = Object.keys(customDefs).filter((k) => !customDefs[k].isOption);
              const roots = wanted === null ? runnable : runnable.filter((k) => wanted.includes(k));
              const ordered = [];
              const visited = new Set;
              const visit = (name) => {
                if (visited.has(name) || !customDefs[name] || customDefs[name].isOption)
                  return;
                visited.add(name);
                for (let layer = customDefs[name];layer; layer = layer.parent) {
                  const deps = layer.deps ?? runnable;
                  if (layer.deps === null || deps.includes("request"))
                    needsRequest = true;
                  for (const dep of deps) {
                    if (dep !== name)
                      visit(dep);
                  }
                }
                ordered.push(name);
              };
              for (const k of runnable) {
                if (customDefs[k].auto && customDefs[k].scope === "worker")
                  visit(k);
              }
              for (const k of runnable) {
                if (customDefs[k].auto === "all-hooks-included")
                  visit(k);
              }
              for (const r of roots)
                visit(r);
              for (const name of ordered) {
                const chain = [];
                for (let layer = customDefs[name];layer; layer = layer.parent) {
                  chain.push(layer);
                }
                chain.reverse();
                for (const layer of chain) {
                  if (layer.isOption) {
                    baseHookFixtures[name] = name in hookUse ? hookUse[name] : layer.optionDefault;
                  } else if (layer.fn) {
                    layers.push({ name, def: layer });
                  }
                }
              }
            }
            if (!hookRequest && needsRequest) {
              hookRequest = await hookResources.builtins.playwright.request.newContext();
            }
            baseHookFixtures.request = hookRequest ?? undefined;
            const prevAttr = getTestIdAttribute();
            const appliedFileAttr = fileUse.testIdAttribute;
            if (appliedFileAttr) {
              selectors.setTestIdAttribute(appliedFileAttr);
            }
            const aborted = new Promise((resolve) => {
              if (hookAbort.aborted)
                resolve();
              else
                hookAbort.addEventListener("abort", () => resolve(), { once: true });
            });
            const invokeLayer = async (idx) => {
              if (hookAbort.aborted)
                return;
              if (idx >= layers.length) {
                const body = Promise.resolve(h(baseHookFixtures, hookInfo));
                body.catch((error) => {
                  if (hookAbort.aborted && workerFixtures.closing)
                    console.log(String(error));
                });
                await Promise.race([body, aborted]);
                return;
              }
              const { name, def } = layers[idx];
              if (def.scope === "worker") {
                await workerFixtures.resolve(name, def, baseHookFixtures, workerInfo, hookFixtures);
                await invokeLayer(idx + 1);
                return;
              }
              let inner;
              let innerError;
              await def.fn(baseHookFixtures, async (value) => {
                if (inner)
                  throw new Error(`use() was called twice in fixture "${name}"`);
                baseHookFixtures[name] = value;
                inner = invokeLayer(idx + 1).catch((error) => {
                  innerError = error;
                });
                await inner;
              }, hookInfo);
              if (!inner)
                throw new Error(`use() was not called in fixture "${name}"`);
              await inner;
              if (innerError !== undefined)
                throw innerError;
            };
            try {
              await invokeLayer(0);
            } finally {
              if (appliedFileAttr && getTestIdAttribute() === appliedFileAttr) {
                selectors.setTestIdAttribute(prevAttr);
              }
            }
          })();
          const interruption = await Promise.race([running, interrupted]);
          if (interruption) {
            if (timer)
              clearTimeout(timer);
            controller.abort();
            const budget = Math.min(Math.max(hookTimeoutMs, 1000), 1e4);
            emitEvent({ type: "test_timeout", timeoutMs: budget, resetClock: true, retry: hookRetry });
            const expired = new Promise((_, reject) => {
              timer = setTimeout(() => reject(new Error(`Fixture teardown exceeded ${budget}ms`)), budget);
            });
            try {
              await Promise.race([running, expired]);
            } catch (cleanupError) {
              interruption.message += `
${String(cleanupError)}`;
            }
            throw interruption;
          }
        } finally {
          rejectHook = undefined;
          if (timer)
            clearTimeout(timer);
          if (previousSetter === undefined)
            delete globals.__playrightSetActiveTestTimeout;
          else
            globals.__playrightSetActiveTestTimeout = previousSetter;
          controller.abort();
          emitEvent({ type: "test_timeout", timeoutMs: 0 });
        }
      };
      const closeScopesDownTo = async (targetLen, hookTimeoutMs) => {
        let error;
        while (activeScopes.length > targetLen) {
          const closing = activeScopes.pop();
          const customDefs = scopeCustomFixtures.get(closing.id);
          scopeCustomFixtures.delete(closing.id);
          for (const h of closing.afterAllHooks) {
            try {
              await runHook(h, "afterAll", hookTimeoutMs, customDefs);
            } catch (cause) {
              if (!failedScopeErrors.has(closing.id)) {
                error ??= cause instanceof Error ? cause : new Error(String(cause));
                targetLen = 0;
              }
            }
          }
        }
        return error;
      };
      const sharedDepth = (next) => {
        if (next && !workerFixtures.compatible(next))
          return 0;
        let depth = 0;
        while (depth < activeScopes.length && next?.scopes[depth]?.id === activeScopes[depth].id)
          depth++;
        return depth;
      };
      const failedSerial = new Set;
      const filePrevTestIdAttr = getTestIdAttribute();
      try {
        for (const [testIndex, t] of selected.entries()) {
          const useOpts = {
            ...config.use ?? {},
            ...job.projectUse ?? {},
            ...t.useOptions,
            ...matrixUse
          };
          if (serverOrigin && useOpts.baseURL) {
            useOpts.baseURL = resolveBaseURL(useOpts.baseURL, serverOrigin);
          }
          const engine = job.engineOverride ?? job.matrixCell?.engine ?? useOpts.engine ?? "chromium";
          const projectName = job.projectName ?? engine;
          if (t.skip || t.scopes.some((scope) => failedScopeErrors.has(scope.id)) || t.serialScopeId !== undefined && failedSerial.has(t.serialScopeId)) {
            emitEvent({
              type: "test_result",
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: "skipped",
              durationMs: 0,
              telemetryEvents: []
            });
            continue;
          }
          const testTimeoutMs = (t.timeoutMs ?? job.timeoutMs ?? config.timeout ?? 30000) * (t.slow ? 3 : 1);
          const maxAttempts = 1 + (t.retries ?? job.retries ?? config.retries ?? 0);
          const resumed = (job.resumeAttempts ?? []).find((r) => r.file === absFile && r.line === t.line && r.titlePath.length === t.titlePath.length && r.titlePath.every((part, i) => part === t.titlePath[i]));
          if (resumed && resumed.attempt >= maxAttempts) {
            emitEvent({
              type: "test_result",
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: "failed",
              retry: resumed.attempt - 1,
              durationMs: resumed.durationMs,
              errorMessage: resumed.errorMessage,
              telemetryEvents: []
            });
            if (t.serialScopeId !== undefined)
              failedSerial.add(t.serialScopeId);
            continue;
          }
          await closeScopesDownTo(sharedDepth(t), testTimeoutMs);
          hookUse = useOpts;
          const workerIndex = workerFixtures.forTest(t);
          if (workerInfo.workerIndex !== workerIndex) {
            workerInfo.workerIndex = workerIndex;
            emitEvent({ type: "worker_index", index: workerIndex });
          }
          emitEvent({
            type: "test_begin",
            file: absFile,
            line: t.line,
            title: t.title,
            titlePath: t.titlePath,
            projectName,
            engine,
            timeoutMs: testTimeoutMs
          });
          const enterScopes = async () => {
            for (let i = activeScopes.length;i < t.scopes.length; i++) {
              const entering = t.scopes[i];
              activeScopes.push(entering);
              scopeCustomFixtures.set(entering.id, t.customFixtures);
              for (const h of entering.beforeAllHooks) {
                try {
                  await runHook(h, "beforeAll", testTimeoutMs, t.customFixtures);
                } catch (cause) {
                  const error = cause instanceof Error ? cause : new Error(String(cause));
                  if (hookRetry + 1 === maxAttempts)
                    failedScopeErrors.set(entering.id, error);
                  return error;
                }
              }
            }
          };
          if (!warmedEngines.has(engine)) {
            const warmBoundMs = Math.max(testTimeoutMs, WARMUP_MIN_BOUND_MS);
            emitEvent({ type: "test_timeout", timeoutMs: warmBoundMs, resetClock: true });
            const warmClient = new DaemonSocketClient(job.socketPath);
            try {
              const outcome = await warmEngine(warmClient, engine, warmBoundMs);
              if (outcome === "ready") {
                warmedEngines.add(engine);
              } else if (outcome === "stalled") {
                console.error(`[playright] the daemon did not answer the ${engine} warm-up within ${warmBoundMs}ms`);
              }
            } finally {
              warmClient.close();
            }
            emitEvent({ type: "test_timeout", timeoutMs: 0 });
          }
          let finalEvent = null;
          for (let attempt = resumed?.attempt ?? 0;attempt < maxAttempts; attempt++) {
            hookRetry = attempt;
            const setupError = await enterScopes();
            if (setupError) {
              await closeScopesDownTo(0, testTimeoutMs);
              finalEvent = {
                type: "test_result",
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: "failed",
                retry: attempt,
                durationMs: 0,
                errorMessage: setupError.message,
                telemetryEvents: []
              };
              continue;
            }
            const started = Date.now();
            const slugParts = [path9.basename(absFile, ".ts"), ...t.titlePath, projectName];
            if (job.projectIndex !== undefined && !projectConfig(job, config)?.name) {
              slugParts.push(`project-${job.projectIndex + 1}`);
            }
            if (attempt > 0)
              slugParts.push(`retry${attempt}`);
            const repeatSuffix = job.repeatEachIndex ? `-repeat${job.repeatEachIndex}` : "";
            const outputDir = path9.join(job.resultsDir, slugify(slugParts) + repeatSuffix);
            const projectCfg = projectConfig(job, config);
            const snapshotPathTemplate = projectCfg?.snapshotPathTemplate ?? config.snapshotPathTemplate;
            const resolvedTestDir = config.testDir ? path9.resolve(fileConfigDir, config.testDir) : fileConfigDir;
            const rawSnapshotDir = projectCfg?.snapshotDir ?? config.snapshotDir ?? useOpts.snapshotDir;
            const resolvedSnapshotDir = rawSnapshotDir ? path9.resolve(fileConfigDir, rawSnapshotDir) : resolvedTestDir;
            const testInfo = {
              duration: 0,
              skip(condition = true, description) {
                if (!condition)
                  return;
                testInfo.expectedStatus = "skipped";
                testInfo.annotations.push({ type: "skip", description });
                throw new Error(`__PR_SKIP__:${description ?? ""}`);
              },
              title: t.title,
              titlePath: t.titlePath,
              file: absFile,
              line: t.line,
              retry: attempt,
              projectName,
              project: { name: projectName, use: { ...useOpts } },
              ...job.matrixCell ? { matrixCell: { ...job.matrixCell } } : {},
              workerIndex: workerInfo.workerIndex,
              parallelIndex: job.parallelIndex ?? 0,
              repeatEachIndex: job.repeatEachIndex ?? 0,
              outputDir,
              snapshotPath: (...segments) => {
                if (snapshotPathTemplate) {
                  return expandSnapshotPathTemplate({
                    template: snapshotPathTemplate,
                    testDir: resolvedTestDir,
                    snapshotDir: resolvedSnapshotDir,
                    absFile,
                    projectName,
                    titlePath: t.titlePath,
                    segments
                  });
                }
                if (job.matrixCell) {
                  return buildMatrixSnapshotPath({
                    absFile,
                    snapshotDir: useOpts.snapshotDir ?? "__screenshots__",
                    projectName,
                    segments
                  });
                }
                const defaultPath = path9.join(path9.dirname(absFile), useOpts.snapshotDir ?? "__screenshots__", path9.basename(absFile), ...segments);
                if (!rawSnapshotDir && !fsSync3.existsSync(defaultPath)) {
                  const pwDir = `${absFile}-snapshots`;
                  if (fsSync3.existsSync(pwDir)) {
                    const resolvedPwDir = path9.resolve(pwDir);
                    const plat = process.platform;
                    const safeProject = sanitizeForFilePath(projectName);
                    const last = segments[segments.length - 1] ?? "snapshot.png";
                    const ext = path9.extname(last);
                    const stem = ext ? last.slice(0, -ext.length) : last;
                    const prefix = segments.slice(0, -1);
                    const candidates = [
                      path9.join(pwDir, ...prefix, `${stem}-${safeProject}-${plat}${ext}`),
                      path9.join(pwDir, ...prefix, `${stem}-${plat}${ext}`),
                      path9.join(pwDir, ...segments)
                    ];
                    for (const cand of candidates) {
                      const resolvedCand = path9.resolve(cand);
                      if (resolvedCand.startsWith(resolvedPwDir + path9.sep) && fsSync3.existsSync(resolvedCand)) {
                        return cand;
                      }
                    }
                  }
                }
                return defaultPath;
              },
              timeout: t.timeoutMs ?? job.timeoutMs ?? config.timeout ?? 30000,
              expectedStatus: "passed",
              annotations: [...t.annotations],
              tags: [...t.tags],
              attachments: [],
              outputPath: (...segments) => {
                const target = path9.join(outputDir, ...segments);
                fsSync3.mkdirSync(path9.dirname(target), { recursive: true });
                return target;
              },
              attach: async (name, options) => {
                const contentType = options.contentType ?? (options.path ? "application/octet-stream" : "text/plain");
                if (options.path) {
                  testInfo.attachments.push({ name, contentType, path: path9.resolve(options.path) });
                  return;
                }
                const body = Buffer.isBuffer(options.body) ? options.body : Buffer.from(String(options.body ?? ""), "utf8");
                await fs10.mkdir(outputDir, { recursive: true });
                const target = path9.join(outputDir, `attachment-${testInfo.attachments.length + 1}-${slugify([name])}`);
                const file = await writeAttachment(job, target, body);
                testInfo.attachments.push({ name, contentType, path: file, body });
              }
            };
            beginTestAbortScope();
            const prevTestIdAttr = getTestIdAttribute();
            if (useOpts.testIdAttribute) {
              selectors.setTestIdAttribute(useOpts.testIdAttribute);
            }
            if ((engine === "webkit" || engine === "ios-safari") && useOpts.locale && !warnedWebkitLocale) {
              warnedWebkitLocale = true;
              console.error("[playright] note: on WebKit, `locale` is emulated for page JavaScript (navigator.language, Intl, Date); the Accept-Language request header keeps the system value.");
            }
            let cleanupExtras = null;
            const expectCtx = {
              testInfo,
              engine,
              updateSnapshots: job.updateSnapshots,
              defaultExpectTimeout: config.expect?.timeout ?? 5000,
              snapshotDir: useOpts.snapshotDir ?? "__screenshots__",
              hasSnapshotPathTemplate: Boolean(snapshotPathTemplate || job.matrixCell),
              defaultVisualOpts: config.expect?.toMatchScreenshot,
              defaultToPass: config.expect?.toPass,
              lastFailedLocator: undefined,
              lastExpected: undefined,
              lastActual: undefined,
              lastDiffPaths: undefined,
              lastNearMatches: undefined,
              softErrors: [],
              screenshotSeq: 0
            };
            setActiveExpectContext(expectCtx);
            let sessionId = null;
            let context = null;
            let page = null;
            let effectiveUse = { ...useOpts };
            let effectiveVideoCfg = resolveVideoConfig(useOpts.video);
            let effectiveTraceCfg = resolveTraceConfig(useOpts.trace);
            let autoTracingStarted = false;
            let mockVaultSession = null;
            const visitedRoutes = new Set;
            const recordVisitedRoute = (rawUrl, priority = false) => {
              if (!rawUrl)
                return;
              if (!priority && visitedRoutes.size >= 64)
                return;
              if (priority && visitedRoutes.size >= 128)
                return;
              if (rawUrl.startsWith("about:") || rawUrl.startsWith("data:") || rawUrl.startsWith("blob:"))
                return;
              try {
                const u = new URL(rawUrl);
                const p = u.pathname.length > 1 ? u.pathname.replace(/\/+$/, "") : u.pathname;
                if (p)
                  visitedRoutes.add(p.toLowerCase());
              } catch {}
            };
            let failedErr = null;
            let skippedDynamic = false;
            let failureSomPath;
            let telemetryEvents = [];
            try {
              const configDir = job.configPath ? path9.dirname(job.configPath) : process.cwd();
              effectiveUse = { ...useOpts };
              let mainContext = null;
              const extraContexts = [];
              const requestContexts = [];
              const newRequestContext = async (o = {}) => {
                const merged = {
                  baseURL: "baseURL" in o ? o.baseURL : effectiveUse.baseURL,
                  extraHTTPHeaders: "extraHTTPHeaders" in o ? o.extraHTTPHeaders : effectiveUse.extraHTTPHeaders,
                  ignoreHTTPSErrors: "ignoreHTTPSErrors" in o ? o.ignoreHTTPSErrors : effectiveUse.ignoreHTTPSErrors,
                  storageState: "storageState" in o ? o.storageState : effectiveUse.storageState
                };
                const jar = new CookieJar;
                const state = await loadStorageState(merged.storageState, configDir);
                jar.add(state?.cookies);
                const rc = new APIRequestContextImpl({
                  baseURL: merged.baseURL,
                  extraHTTPHeaders: merged.extraHTTPHeaders,
                  ignoreHTTPSErrors: merged.ignoreHTTPSErrors,
                  cookies: jarCookieStore(jar),
                  timeout: o.timeout
                });
                requestContexts.push(rc);
                return rc;
              };
              const extraTracedContexts = [];
              const browserCdpSessions = [];
              const browserTracingState = { active: false };
              const browser = makeBrowser({
                client,
                socketPath: job.socketPath,
                engine,
                configDir,
                baseUse: () => effectiveUse,
                mainContext: () => mainContext,
                extraContexts,
                extraTracedContexts,
                autoTrace: () => ({
                  enabled: shouldRecordTrace(effectiveTraceCfg.mode, attempt),
                  screenshots: effectiveTraceCfg.screenshots,
                  snapshots: effectiveTraceCfg.snapshots,
                  sources: effectiveTraceCfg.sources,
                  title: t.titlePath.join(" › ")
                }),
                browserCdpSessions,
                browserTracingState
              });
              cleanupExtras = async () => {
                const attemptFailedForExtra = !skippedDynamic && (!!failedErr || expectCtx.softErrors.length > 0);
                const retainExtra = !skippedDynamic && shouldRetainTrace(effectiveTraceCfg.mode, attempt, attemptFailedForExtra);
                for (let i = 0;i < extraTracedContexts.length; i++) {
                  const ctx = extraTracedContexts[i];
                  if (!ctx.isTracingActive())
                    continue;
                  try {
                    if (retainExtra) {
                      const extraTracePath = testInfo.outputPath(`trace-context-${i + 1}.zip`);
                      await ctx.tracing.stop({ path: extraTracePath });
                      if (fsSync3.existsSync(extraTracePath)) {
                        testInfo.attachments.push({
                          name: `trace-context-${i + 1}`,
                          contentType: "application/zip",
                          path: extraTracePath
                        });
                      }
                    } else {
                      await ctx.tracing.stop();
                    }
                  } catch {}
                }
                if (browserTracingState.active) {
                  browserTracingState.active = false;
                  await client.send("default", "browser_stop_tracing", { engine }, { privileged: true }).catch(() => {
                    return;
                  });
                }
                for (const cdp of browserCdpSessions) {
                  await cdp.detach().catch(() => {
                    return;
                  });
                }
                await closeContexts(extraContexts);
                for (const rc of requestContexts)
                  await rc.dispose();
              };
              const effectiveTimeout = (t.timeoutMs ?? job.timeoutMs ?? config.timeout ?? 30000) * (t.slow ? 3 : 1);
              if (t.slow)
                testInfo.__slowApplied = true;
              const createBrowserFixtures = async (resolvedOpts) => {
                const ctxUse = { ...useOpts };
                for (const k of CONTEXT_OPTION_KEYS) {
                  if (k in resolvedOpts)
                    ctxUse[k] = resolvedOpts[k];
                }
                effectiveUse = ctxUse;
                effectiveVideoCfg = resolveVideoConfig(ctxUse.video);
                const recordMainVideo = shouldRecordVideo(effectiveVideoCfg.mode, attempt);
                const mainRecordVideo = recordMainVideo ? {
                  dir: outputDir,
                  ...effectiveVideoCfg.size ? { size: effectiveVideoCfg.size } : {}
                } : undefined;
                const leased = await leaseBrowserContext(client, job.socketPath, engine, ctxUse, configDir, mainRecordVideo);
                sessionId = leased.sessionId;
                context = leased.context;
                page = leased.page;
                mainContext = leased.context;
                leased.context.on("response", (res) => {
                  const rt = res.request().resourceType();
                  if (rt === "document") {
                    recordVisitedRoute(res.url(), true);
                  } else if (rt === "fetch" || rt === "xhr") {
                    recordVisitedRoute(res.url(), false);
                  }
                });
                const mockCfg = resolveMockConfig(ctxUse.mock, process.env.PLAYRIGHT_MOCK, process.env.PLAYRIGHT_MOCK_DIR);
                if (mockCfg) {
                  const relSpec = path9.relative(process.cwd(), absFile).replace(/\\/g, "/");
                  const vaultTestId = `${relSpec}::${t.titlePath.join(" › ")}`;
                  mockVaultSession = await MockVaultSession.attach(leased.context, vaultTestId, process.cwd(), mockCfg);
                }
                effectiveTraceCfg = resolveTraceConfig(ctxUse.trace);
                if (shouldRecordTrace(effectiveTraceCfg.mode, attempt)) {
                  await leased.context.tracing.start({
                    title: t.titlePath.join(" › "),
                    screenshots: effectiveTraceCfg.screenshots,
                    snapshots: effectiveTraceCfg.snapshots,
                    sources: effectiveTraceCfg.sources
                  });
                  autoTracingStarted = true;
                }
                const request = await newRequestContext();
                return { page: leased.page, context: leased.context, request };
              };
              await runWithFixtures(t, {
                ...useOpts,
                __createBrowserFixtures: createBrowserFixtures,
                baseURL: useOpts.baseURL,
                browserName: engine,
                browser,
                playwright: { request: { newContext: newRequestContext }, selectors },
                storageState: useOpts.storageState,
                extraHTTPHeaders: useOpts.extraHTTPHeaders,
                ignoreHTTPSErrors: useOpts.ignoreHTTPSErrors,
                viewport: useOpts.viewport,
                deviceScaleFactor: useOpts.deviceScaleFactor,
                locale: useOpts.locale,
                timezoneId: useOpts.timezoneId,
                colorScheme: useOpts.colorScheme,
                offline: useOpts.offline,
                geolocation: useOpts.geolocation,
                userAgent: useOpts.userAgent,
                isMobile: useOpts.isMobile,
                hasTouch: useOpts.hasTouch,
                httpCredentials: useOpts.httpCredentials,
                javaScriptEnabled: useOpts.javaScriptEnabled,
                recordHar: useOpts.recordHar,
                trace: useOpts.trace,
                video: useOpts.video,
                mock: useOpts.mock
              }, testInfo, effectiveTimeout, (err) => {
                const ids = new Set;
                if (sessionId)
                  ids.add(sessionId);
                for (const c of [...mainContext ? [mainContext] : [], ...extraContexts]) {
                  for (const p of c.pages())
                    ids.add(p.sessionId);
                }
                abortRunningTest(err, [...ids]);
              }, useOpts, workerFixtures, workerInfo);
            } catch (err) {
              if (err instanceof Error && err.message.startsWith("__PR_SKIP__:")) {
                skippedDynamic = true;
              } else {
                failedErr = err;
              }
            } finally {
              if (!skippedDynamic && failedErr === null && expectCtx.softErrors.length === 0) {
                let auditCfg;
                try {
                  auditCfg = resolveAuditConfig(effectiveUse.audit, process.env.PLAYRIGHT_AUDIT);
                } catch (cfgErr) {
                  failedErr = cfgErr;
                  auditCfg = undefined;
                }
                if (auditCfg) {
                  const candidatePage = page && !page.isClosed() ? page : context ? context.pages().find((p) => !p.isClosed()) ?? null : null;
                  const pageUrl = candidatePage ? candidatePage.url() : "";
                  const isBlankPage = !pageUrl || pageUrl === "about:blank";
                  if (candidatePage && !isBlankPage) {
                    const AUDIT_TIMEOUT_MS = 15000;
                    let auditTimer;
                    try {
                      const auditReport = await Promise.race([
                        runConfiguredAudits(candidatePage, auditCfg),
                        new Promise((_, reject) => {
                          auditTimer = setTimeout(() => reject(new Error(`Quality gate audit timed out after ${AUDIT_TIMEOUT_MS}ms`)), AUDIT_TIMEOUT_MS);
                        })
                      ]);
                      await fs10.mkdir(outputDir, { recursive: true });
                      const auditBody = Buffer.from(JSON.stringify(auditReport, null, 2), "utf8");
                      const auditPath = await writeAttachment(job, path9.join(outputDir, "playright-audit.json"), auditBody);
                      testInfo.attachments.push({
                        name: "playright-audit",
                        contentType: "application/json",
                        path: auditPath
                      });
                      if (!auditReport.passed) {
                        if (auditReport.mode === "warn") {
                          const warningText = auditReport.failures.join(`

`);
                          testInfo.annotations.push({
                            type: "audit-warning",
                            description: warningText
                          });
                          process.stderr.write(`[playright audit warning] ${t.titlePath.join(" › ")}:
${warningText}
`);
                        } else {
                          failedErr = new Error(auditReport.failures.join(`

`));
                        }
                      }
                    } catch (auditErr) {
                      failedErr = auditErr;
                    } finally {
                      if (auditTimer !== undefined)
                        clearTimeout(auditTimer);
                    }
                  }
                }
              }
              if (page && !page.isClosed()) {
                recordVisitedRoute(page.url(), true);
              }
              if (mockVaultSession && !skippedDynamic && failedErr === null && expectCtx.softErrors.length === 0) {
                try {
                  await mockVaultSession.flush();
                } catch (mockErr) {
                  failedErr = mockErr;
                }
              }
              selectors.setTestIdAttribute(prevTestIdAttr);
              setActiveExpectContext(null);
              if (cleanupExtras)
                await cleanupExtras();
              const madeContext = context;
              if (madeContext && autoTracingStarted && madeContext.isTracingActive()) {
                const attemptFailedForTrace = !skippedDynamic && (!!failedErr || expectCtx.softErrors.length > 0);
                try {
                  if (!skippedDynamic && shouldRetainTrace(effectiveTraceCfg.mode, attempt, attemptFailedForTrace)) {
                    const tracePath = testInfo.outputPath("trace.zip");
                    await madeContext.tracing.stop({ path: tracePath });
                    if (fsSync3.existsSync(tracePath)) {
                      testInfo.attachments.push({
                        name: "trace",
                        contentType: "application/zip",
                        path: tracePath
                      });
                    }
                  } else {
                    await madeContext.tracing.stop();
                  }
                } catch {}
              }
              if (madeContext) {
                try {
                  await madeContext.close();
                } catch {}
              }
            }
            if (!skippedDynamic && expectCtx.softErrors.length > 0) {
              const softSummary = expectCtx.softErrors.map((e, i) => `Soft assertion ${i + 1}: ${e.message}`).join(`
`);
              if (failedErr === null) {
                failedErr = expectCtx.softErrors.length === 1 ? expectCtx.softErrors[0] : new Error(softSummary);
              } else {
                const primaryMsg = failedErr instanceof Error ? failedErr.message : String(failedErr);
                failedErr = new Error(`${primaryMsg}
${softSummary}`);
              }
            }
            if (sessionId) {
              try {
                if (failedErr && useOpts.screenshot !== "off") {
                  await fs10.mkdir(outputDir, { recursive: true });
                  failureSomPath = path9.join(outputDir, "failure-som.webp");
                  const occupied = (p) => {
                    try {
                      fsSync3.lstatSync(p);
                      return true;
                    } catch {
                      return false;
                    }
                  };
                  if (job.retentionDir && occupied(failureSomPath)) {
                    let candidate = path9.join(outputDir, `${Date.now()}-failure-som.webp`);
                    let seq = 1;
                    while (occupied(candidate)) {
                      candidate = path9.join(outputDir, `${Date.now()}${seq++}-failure-som.webp`);
                    }
                    failureSomPath = candidate;
                  }
                }
                const relResp = await client.send(sessionId, "release_test_context", { capture_failure_snap: failureSomPath }, { privileged: true });
                telemetryEvents = relResp.data?.payload ?? [];
              } catch {}
            }
            if (failureSomPath && !fsSync3.existsSync(failureSomPath))
              failureSomPath = undefined;
            let nextIndex = testIndex + 1;
            while (selected[nextIndex]?.skip)
              nextIndex++;
            const depth = failedErr ? 0 : sharedDepth(selected[nextIndex]);
            const teardownError = await closeScopesDownTo(depth, testTimeoutMs);
            if (teardownError && !failedErr) {
              failedErr = teardownError;
              skippedDynamic = false;
            }
            const preserveOutput = config.preserveOutput ?? "always";
            const attemptFailed = !skippedDynamic && !!failedErr;
            const madeCtxForVideo = context;
            if (madeCtxForVideo && shouldRecordVideo(effectiveVideoCfg.mode, attempt)) {
              for (const video of madeCtxForVideo.videos()) {
                if (effectiveVideoCfg.mode === "retain-on-failure" && !attemptFailed) {
                  await video.delete().catch(() => {});
                } else if (!skippedDynamic) {
                  try {
                    const vp = await video.path();
                    if (vp && fsSync3.existsSync(vp)) {
                      testInfo.attachments.push({
                        name: "video",
                        contentType: "video/webm",
                        path: vp
                      });
                    }
                  } catch {}
                }
              }
            }
            const hasAuditWarning = testInfo.annotations.some((a) => a.type === "audit-warning");
            if (preserveOutput === "never" || preserveOutput === "failures-only" && !attemptFailed && !hasAuditWarning) {
              await fs10.rm(outputDir, { recursive: true, force: true }).catch(() => {});
              if (preserveOutput === "never") {
                failureSomPath = undefined;
              }
            }
            const reportedAttachments = testInfo.attachments.filter((a) => typeof a.path === "string" && fsSync3.existsSync(a.path)).map((a) => ({ name: a.name, contentType: a.contentType, path: a.path }));
            const durationMs = Date.now() - started;
            if (skippedDynamic) {
              finalEvent = {
                type: "test_result",
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: "skipped",
                durationMs,
                telemetryEvents: [],
                ...reportedAttachments.length > 0 ? { attachments: reportedAttachments } : {}
              };
              break;
            }
            if (!failedErr) {
              finalEvent = {
                type: "test_result",
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: "passed",
                retry: attempt,
                durationMs,
                telemetryEvents: [],
                ...visitedRoutes.size > 0 ? { visitedRoutes: [...visitedRoutes] } : {},
                ...reportedAttachments.length > 0 ? { attachments: reportedAttachments } : {}
              };
              break;
            }
            const errMsg = failedErr instanceof Error ? failedErr.message : String(failedErr);
            const rpcErr = failedErr instanceof PlayRightRpcError || typeof failedErr === "object" && failedErr !== null && failedErr.name === "PlayRightRpcError" ? failedErr : null;
            finalEvent = {
              type: "test_result",
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: "failed",
              retry: attempt,
              durationMs,
              errorMessage: errMsg,
              errorLocation: errorLocationInSpec(failedErr, absFile),
              locator: expectCtx.lastFailedLocator,
              expected: expectCtx.lastExpected ?? rpcErr?.expected,
              actual: expectCtx.lastActual ?? rpcErr?.actual,
              nearMatches: expectCtx.lastNearMatches ?? rpcErr?.nearMatches,
              failureSomPath,
              diffPaths: expectCtx.lastDiffPaths,
              telemetryEvents,
              ...visitedRoutes.size > 0 ? { visitedRoutes: [...visitedRoutes] } : {},
              ...reportedAttachments.length > 0 ? { attachments: reportedAttachments } : {}
            };
            if (/A snapshot doesn't exist at /.test(errMsg))
              break;
          }
          if (finalEvent) {
            if (finalEvent.status === "failed") {
              if (t.serialScopeId !== undefined)
                failedSerial.add(t.serialScopeId);
              if (job.maxFailures) {
                emitEvent({ ...finalEvent, awaitFailureDecision: true });
                process.stdin.resume();
                const [decision] = await once(process.stdin, "data");
                process.stdin.pause();
                if (decision[0] === 1) {
                  let count = selected.length - testIndex - 1;
                  for (const other of loadedSuites.slice(suiteIndex + 1)) {
                    count += selectTests(job, config, other.reg, other.absFile, other.rawFile).length;
                  }
                  if (count > 0)
                    emitEvent({ type: "tests_not_run", count });
                  return;
                }
                continue;
              }
            }
            emitEvent(finalEvent);
          }
        }
      } finally {
        await closeScopesDownTo(0, job.timeoutMs ?? config.timeout ?? 30000);
        selectors.setTestIdAttribute(filePrevTestIdAttr);
        await hookResources.dispose();
      }
      emitEvent({ type: "file_done", file });
    }
  } finally {
    try {
      if (workerFixtures.hasInstances() || workerResources.size) {
        const timeoutMs = job.timeoutMs || config.timeout || 30000;
        emitEvent({ type: "worker_teardown", timeoutMs });
        try {
          await workerFixtures.close(timeoutMs);
        } finally {
          for (const resources of workerResources.values())
            await resources.dispose();
          emitEvent({ type: "worker_teardown", timeoutMs: 0 });
        }
      }
    } finally {
      client.close();
    }
  }
}
var exitWhenFlushed = (code) => {
  process.exitCode = code;
  let exited = false;
  const done = () => {
    if (exited)
      return;
    exited = true;
    process.exit(code);
  };
  const flushStdout = () => {
    if (!process.stdout.isTTY) {
      process.stdout.end(done);
    } else {
      process.stdout.write("", done);
    }
  };
  if (code !== 0 && !process.stderr.isTTY) {
    process.stderr.write("", flushStdout);
  } else {
    flushStdout();
  }
  const fallback = setTimeout(done, 2000);
  fallback.unref?.();
};
main().then(() => exitWhenFlushed(0), (err) => {
  console.error(err);
  exitWhenFlushed(1);
});
