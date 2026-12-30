import { randomUUID } from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';

export const PROTOCOL_VERSION = 1;

export interface RpcErrorPayload {
  code: string;
  message: string;
  failed_step_index?: number;
  near_matches?: Array<{
    ref_id: number;
    role: string;
    name: string;
    test_id?: string;
    placeholder?: string;
  }>;
  snapshot_path?: string;
  expected?: string;
  actual?: string;
  retryable: boolean;
}

export interface TelemetryEventPayload {
  seq: number;
  timestamp_ms: number;
  kind: Record<string, unknown> & { type: string };
}

export interface SessionHook {
  before(): Promise<void>;
  after(): Promise<void>;
}

export interface RpcResponseEnvelope {
  protocol_version: number;
  request_id: number;
  session_id: string;
  status: 'ok' | 'error';
  elapsed_ms: number;
  data?: { kind: string; payload?: unknown };
  telemetry_delta?: { events: TelemetryEventPayload[]; total_dropped: number };
  error?: RpcErrorPayload;
  /** The session's main-frame URL after its latest navigation, numbered (see `onPageUrl`). */
  page_url?: { url: string; seq: number };
  /** Lowercase pathnames visited by a leased test context, returned on `ReleaseTestContext`. */
  visited_routes?: string[];
}

type PageUrlListener = (url: string, seq: number) => void;
interface PageUrlWatch {
  listener: PageUrlListener;
  /** One cheap command for the session, whose reply carries its current stamp. */
  refresh: () => Promise<unknown>;
}

/**
 * Per-session listeners for the `page_url` stamp of replies. Shared through `globalThis`: the
 * runner and the spec files may load this module from two bundles, and a reply read by any
 * connection (the page's, its route loop's) must reach the page.
 */
function pageUrlListeners(): Map<string, PageUrlWatch> {
  const g = globalThis as { __playrightPageUrlListeners?: Map<string, PageUrlWatch> };
  return (g.__playrightPageUrlListeners ??= new Map());
}

function pageUrlCounterState(): { count: number } {
  const g = globalThis as { __playrightPageUrlIpcCount?: { count: number } };
  return (g.__playrightPageUrlIpcCount ??= { count: 0 });
}

/** Monotonic count of daemon replies that carried a `page_url` stamp. */
export function getPageUrlIpcCount(): number {
  return pageUrlCounterState().count;
}

/** True when at least one open page is registered for `page_url` stamp updates. */
export function hasPageUrlListeners(): boolean {
  return pageUrlListeners().size > 0;
}

/** Number of open pages currently registered for `page_url` stamp updates. */
export function pageUrlListenerCount(): number {
  return pageUrlListeners().size;
}

/** Calls `listener` with every new main-frame URL the daemon reports for `sessionId`. */
export function onPageUrl(sessionId: string, watch: PageUrlWatch | null): void {
  if (watch) pageUrlListeners().set(sessionId, watch);
  else pageUrlListeners().delete(sessionId);
}

/**
 * Brings `page.url()` of every open page up to date. For loops that only read it (as
 * `expect.poll(() => page.url())`): no other command would bring the daemon's stamp back.
 */
export async function refreshPageUrls(): Promise<void> {
  const listeners = pageUrlListeners();
  if (listeners.size === 0) return;
  await Promise.all([...listeners.values()].map((w) => w.refresh().catch(() => undefined)));
}

/** Playwright-compatible `TimeoutError` class (`import { errors } from '@playwright/test'`). */
export class TimeoutError extends Error {
  constructor(message?: string) {
    super(message);
    this.name = 'TimeoutError';
  }
}

export class PlayRightRpcError extends Error {
  code: string;
  expected?: string;
  actual?: string;
  snapshotPath?: string;
  nearMatches?: Array<{
    ref_id: number;
    role: string;
    name: string;
    test_id?: string;
    placeholder?: string;
  }>;

  constructor(err: RpcErrorPayload) {
    super(err.message);
    this.name = 'PlayRightRpcError';
    this.code = err.code;
    this.expected = err.expected;
    this.actual = err.actual;
    this.snapshotPath = err.snapshot_path;
    this.nearMatches = err.near_matches;
  }
}

export class PlayRightTimeoutError extends TimeoutError {
  code: string;
  expected?: string;
  actual?: string;
  snapshotPath?: string;
  nearMatches?: Array<{
    ref_id: number;
    role: string;
    name: string;
    test_id?: string;
    placeholder?: string;
  }>;

  constructor(err: RpcErrorPayload) {
    super(err.message);
    this.name = 'TimeoutError';
    this.code = err.code;
    this.expected = err.expected;
    this.actual = err.actual;
    this.snapshotPath = err.snapshot_path;
    this.nearMatches = err.near_matches;
  }
}

export function isPlayRightRpcError(err: unknown): err is PlayRightRpcError | PlayRightTimeoutError {
  return (
    err instanceof PlayRightRpcError ||
    err instanceof PlayRightTimeoutError ||
    (typeof err === 'object' &&
      err !== null &&
      typeof (err as { code?: unknown }).code === 'string' &&
      ((err as { name?: string }).name === 'PlayRightRpcError' ||
        (err as { name?: string }).name === 'TimeoutError'))
  );
}

function isRpcTimeoutPayload(err: RpcErrorPayload): boolean {
  if (err.code === 'ASSERTION_FAILED' || err.code === 'STRICT_MODE_VIOLATION') {
    return false;
  }
  if (
    err.code === 'NAVIGATION_TIMEOUT' ||
    err.code === 'SETTLE_TIMEOUT' ||
    err.code === 'ACTION_TIMEOUT' ||
    err.code === 'TIMEOUT' ||
    err.code === 'ELEMENT_NOT_FOUND' ||
    err.code === 'ELEMENT_NOT_VISIBLE' ||
    err.code === 'ELEMENT_DISABLED' ||
    err.code === 'ELEMENT_OBSCURED' ||
    err.code === 'ELEMENT_NOT_STABLE'
  ) {
    return true;
  }
  const msg = err.message ?? '';
  return (
    /\btimeout\s+\d+\s*ms\s+exceeded\b/i.test(msg) ||
    /\btimed out\b/i.test(msg) ||
    /\bwithin\s+\d+\s*ms\b/i.test(msg)
  );
}

interface PendingCall {
  resolve: (resp: RpcResponseEnvelope) => void;
  reject: (err: Error) => void;
  sessionId: string;
  privileged: boolean;
  timer?: ReturnType<typeof setTimeout>;
}

/** Thrown into every pending and future operation of a test once it has timed out. */
export class TestAbortedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'TestAbortedError';
  }
}

/**
 * Per-process state that lets the runner stop a test body it cannot cancel: once a test is
 * aborted, its sessions refuse further calls, its pending calls and timers reject, and no
 * daemon-side wait may outlive the test deadline.
 */
interface TestAbortState {
  /** Error of the test currently being torn down, if it was aborted. */
  aborted: TestAbortedError | null;
  /** Sessions that belong to aborted tests; they never accept another call. */
  abortedSessions: Set<string>;
  /** Sessions aborted for the test that is running now (a subset of `abortedSessions`). */
  currentAborted: Set<string>;
  /** Wall-clock deadline (ms epoch) of the running test, if any. */
  deadlineAt: number | null;
  timers: Set<(err: Error) => void>;
  clients: Set<DaemonSocketClient>;
}

export function testAbortState(): TestAbortState {
  const g = globalThis as Record<string, unknown>;
  if (!g.__playrightTestAbort) {
    g.__playrightTestAbort = {
      aborted: null,
      abortedSessions: new Set<string>(),
      currentAborted: new Set<string>(),
      deadlineAt: null,
      timers: new Set(),
      clients: new Set(),
    } satisfies TestAbortState;
  }
  return g.__playrightTestAbort as TestAbortState;
}

/** Marks the start of a test: clears the abort flag left by the previous one. */
export function beginTestAbortScope(): void {
  const st = testAbortState();
  st.aborted = null;
  st.deadlineAt = null;
  st.currentAborted = new Set<string>();
}

/**
 * The aborted body has stopped: its teardown (afterEach hooks, fixture teardowns) may use the
 * page again.
 */
export function liftTestAbort(): void {
  const st = testAbortState();
  st.aborted = null;
  // Only this test's sessions: those of an earlier body that never stopped stay refused.
  for (const id of st.currentAborted) st.abortedSessions.delete(id);
  st.currentAborted = new Set<string>();
}

/** True for the error thrown into an aborted test, whichever bundle created it. */
export function isTestAbortedError(err: unknown): boolean {
  return err instanceof TestAbortedError || (err as { name?: string } | null)?.name === 'TestAbortedError';
}

/**
 * End of a test's lifecycle. Local waits work again for whatever runs next (scope hooks,
 * the next test); sessions of a body that never stopped stay refused.
 */
export function endTestAbortScope(): void {
  const st = testAbortState();
  st.aborted = null;
  st.deadlineAt = null;
}

export function setTestDeadline(deadlineAt: number | null): void {
  testAbortState().deadlineAt = deadlineAt;
}

/** Aborts the running test: everything it is waiting on rejects with `err`, now and later. */
export function abortRunningTest(err: TestAbortedError, sessionIds: string[]): void {
  const st = testAbortState();
  st.aborted = err;
  st.deadlineAt = null;
  for (const id of sessionIds) {
    st.abortedSessions.add(id);
    st.currentAborted.add(id);
  }
  for (const reject of [...st.timers]) reject(err);
  st.timers.clear();
  for (const client of st.clients) client.rejectSessions(st.abortedSessions, err);
}

/**
 * Rejection delivered on a later macrotask. A timed-out body that swallows errors in a loop
 * would otherwise spin on microtasks and starve the runner's own event loop.
 */
function rejectOnNextTick(err: Error): Promise<never> {
  return new Promise<never>((_resolve, reject) => setTimeout(() => reject(err), 5));
}

/** `setTimeout` as a promise that rejects as soon as the running test is aborted. */
export function abortableDelay(ms: number): Promise<void> {
  const st = testAbortState();
  if (st.aborted) return rejectOnNextTick(st.aborted);
  return new Promise<void>((resolve, reject) => {
    const onAbort = (err: Error) => {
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

/**
 * `promise`, except that it rejects as soon as the running test is aborted: for waits that
 * are not daemon calls (an event that may never come).
 */
export function raceTestAbort<T>(promise: Promise<T>): Promise<T> {
  const st = testAbortState();
  if (st.aborted) return rejectOnNextTick(st.aborted) as Promise<T>;
  return new Promise<T>((resolve, reject) => {
    const onAbort = (err: Error) => reject(err);
    st.timers.add(onAbort);
    promise.then(
      (value) => {
        st.timers.delete(onAbort);
        resolve(value);
      },
      (err) => {
        st.timers.delete(onAbort);
        reject(err);
      }
    );
  });
}

/** Runs one phase of a session's hooks, one after the other. A failed hook never fails the command. */
async function runHooks(hooks: SessionHook[], phase: 'before' | 'after'): Promise<void> {
  for (const hook of hooks) {
    try {
      await hook[phase]();
    } catch {
      // Ignored, see above.
    }
  }
}

/** Slack left to the test timer so it, not a capped daemon wait, reports the timeout. */
const DEADLINE_SLACK_MS = 250;

/** User-facing page/locator action commands delayed by `launchOptions.slowMo`. */
const SLOW_MO_COMMANDS = new Set([
  'open',
  'navigate_history',
  'navigate_frame',
  'set_content',
  'locator_action',
  'press',
  'keyboard_down',
  'keyboard_up',
  'keyboard_type',
  'keyboard_insert_text',
  'mouse_move',
  'mouse_down',
  'mouse_up',
  'mouse_click_at',
  'touchscreen_tap',
  'mouse_wheel',
  'bring_to_front',
  'set_viewport',
]);

interface RemoteTcpConfig {
  host: string;
  port: number;
  token: string;
  displayUrl: string;
}

export type DaemonTarget =
  | { kind: 'uds'; path: string }
  | { kind: 'tcp'; host: string; port: number; token: string; displayUrl: string };

const DAEMON_ENDPOINTS_KEY = Symbol.for('playright.daemonEndpoints');
export const DAEMON_ENDPOINT_PREFIX = 'playright-ep://';

function daemonEndpointRegistry(): Map<string, DaemonTarget> {
  const g = globalThis as Record<symbol, unknown>;
  let map = g[DAEMON_ENDPOINTS_KEY] as Map<string, DaemonTarget> | undefined;
  if (!map) {
    map = new Map<string, DaemonTarget>();
    g[DAEMON_ENDPOINTS_KEY] = map;
  }
  return map;
}

/**
 * Registers an in-process daemon connection target under an opaque `playright-ep://<uuid>` key.
 * Bearer tokens stay inside the process registry and never appear in `socketPath` strings or errors.
 */
export function registerDaemonEndpoint(target: DaemonTarget): string {
  const key = `${DAEMON_ENDPOINT_PREFIX}${randomUUID()}`;
  daemonEndpointRegistry().set(key, target);
  return key;
}

/** Removes a previously registered `playright-ep://<uuid>` target from the in-process registry. */
export function unregisterDaemonEndpoint(key: string): void {
  if (key.startsWith(DAEMON_ENDPOINT_PREFIX)) {
    daemonEndpointRegistry().delete(key);
  }
}

/** Looks up a registered `playright-ep://<uuid>` target, if still active. */
export function resolveRegisteredDaemonEndpoint(key: string): DaemonTarget | undefined {
  if (!key.startsWith(DAEMON_ENDPOINT_PREFIX)) return undefined;
  return daemonEndpointRegistry().get(key);
}

const REMOTE_AUTH_TIMEOUT_MS = 10_000;
const MAX_FRAME_BYTES = 64 * 1024 * 1024;

export function parseRemoteEndpoint(raw: string): { host: string; port: number; displayUrl: string } {
  const trimmed = raw.trim();
  if (!trimmed.startsWith('tcp://')) {
    throw new Error(
      `Invalid PLAYRIGHT_REMOTE '${trimmed}': expected tcp://<host>:<port> (e.g. tcp://127.0.0.1:9444)`
    );
  }
  const rest = trimmed.slice('tcp://'.length);
  if (
    !rest ||
    rest.includes('/') ||
    rest.includes('?') ||
    rest.includes('#') ||
    rest.includes('@') ||
    /\s/.test(rest)
  ) {
    throw new Error(
      `Invalid PLAYRIGHT_REMOTE '${trimmed}': expected tcp://<host>:<port> with no path, query, or userinfo`
    );
  }
  let host: string;
  let portStr: string;
  if (rest.startsWith('[')) {
    const closeIdx = rest.indexOf(']:');
    if (closeIdx < 0) {
      throw new Error(
        `Invalid IPv6 PLAYRIGHT_REMOTE '${trimmed}': expected tcp://[<ipv6>]:<port>`
      );
    }
    host = rest.slice(1, closeIdx);
    portStr = rest.slice(closeIdx + 2);
    if (!host || !net.isIPv6(host)) {
      throw new Error(`Invalid IPv6 address '${host}' in PLAYRIGHT_REMOTE '${trimmed}'`);
    }
  } else {
    const colonIdx = rest.lastIndexOf(':');
    if (colonIdx <= 0) {
      throw new Error(`Invalid PLAYRIGHT_REMOTE '${trimmed}': missing :<port>`);
    }
    host = rest.slice(0, colonIdx);
    portStr = rest.slice(colonIdx + 1);
    if (host.includes(':')) {
      throw new Error(
        `Invalid host in PLAYRIGHT_REMOTE '${trimmed}': wrap IPv6 addresses in brackets, e.g. tcp://[::1]:9444`
      );
    }
  }
  if (!/^\d+$/.test(portStr)) {
    throw new Error(`Invalid port '${portStr}' in PLAYRIGHT_REMOTE '${trimmed}'`);
  }
  const port = Number.parseInt(portStr, 10);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`Invalid port '${portStr}' in PLAYRIGHT_REMOTE '${trimmed}': must be 1..=65535`);
  }
  const displayUrl = host.includes(':') ? `tcp://[${host}]:${port}` : `tcp://${host}:${port}`;
  return { host, port, displayUrl };
}

function resolveRemoteTcpConfig(): RemoteTcpConfig | null {
  const rawRemote = process.env.PLAYRIGHT_REMOTE?.trim();
  if (!rawRemote) return null;
  const endpoint = parseRemoteEndpoint(rawRemote);
  let token = '';
  const tokenFile = process.env.PLAYRIGHT_REMOTE_TOKEN_FILE?.trim();
  if (tokenFile) {
    token = fs.readFileSync(tokenFile, 'utf8').trim();
  } else if (process.env.PLAYRIGHT_REMOTE_TOKEN !== undefined) {
    token = process.env.PLAYRIGHT_REMOTE_TOKEN.trim();
  }
  if (!token) {
    throw new Error(
      `PLAYRIGHT_REMOTE (${endpoint.displayUrl}) requires authentication: set PLAYRIGHT_REMOTE_TOKEN or PLAYRIGHT_REMOTE_TOKEN_FILE`
    );
  }
  return { ...endpoint, token };
}

interface PendingAuth {
  sock: net.Socket;
  timer: ReturnType<typeof setTimeout>;
  displayUrl: string;
  resolve: () => void;
  reject: (err: Error) => void;
}

export class DaemonSocketClient {
  private socketPath: string;
  private socket: net.Socket | null = null;
  private connectingSock: net.Socket | null = null;
  private rxChunks: Buffer[] = [];
  private rxOffset = 0;
  private rxBytes = 0;
  private nextReqId = 1;
  private pending = new Map<number, PendingCall>();
  private authPending: PendingAuth | null = null;
  private connecting: Promise<void> | null = null;
  private connectWaiters = 0;
  private closed = false;
  private onDisconnect?: () => void;
  private everConnected = false;
  private disconnectNotified = false;

  private clearRxBuffer(): void {
    this.rxChunks.length = 0;
    this.rxOffset = 0;
    this.rxBytes = 0;
  }

  private peekUInt32LE(): number {
    const first = this.rxChunks[0];
    if (first.length - this.rxOffset >= 4) {
      return first.readUInt32LE(this.rxOffset);
    }
    let val = 0;
    let shift = 0;
    let idx = 0;
    let off = this.rxOffset;
    for (let i = 0; i < 4; i++) {
      while (off >= this.rxChunks[idx].length) {
        idx++;
        off = 0;
      }
      val |= this.rxChunks[idx][off++] << shift;
      shift += 8;
    }
    return val >>> 0;
  }

  private skipRxBytes(n: number): void {
    let rem = n;
    this.rxBytes -= n;
    while (rem > 0) {
      const head = this.rxChunks[0];
      const avail = head.length - this.rxOffset;
      if (rem < avail) {
        this.rxOffset += rem;
        return;
      }
      rem -= avail;
      this.rxChunks.shift();
      this.rxOffset = 0;
    }
  }

  private readRxUtf8(n: number): string {
    if (n === 0) return '';
    const head = this.rxChunks[0];
    const avail = head.length - this.rxOffset;
    if (avail >= n) {
      const str = head.toString('utf8', this.rxOffset, this.rxOffset + n);
      this.rxBytes -= n;
      if (avail === n) {
        this.rxChunks.shift();
        this.rxOffset = 0;
      } else {
        this.rxOffset += n;
      }
      return str;
    }
    const out = Buffer.allocUnsafe(n);
    let written = 0;
    this.rxBytes -= n;
    while (written < n) {
      const chunk = this.rxChunks[0];
      const chunkAvail = chunk.length - this.rxOffset;
      const take = Math.min(chunkAvail, n - written);
      chunk.copy(out, written, this.rxOffset, this.rxOffset + take);
      written += take;
      if (take === chunkAvail) {
        this.rxChunks.shift();
        this.rxOffset = 0;
      } else {
        this.rxOffset += take;
      }
    }
    return out.toString('utf8');
  }

  constructor(socketPath: string, options?: { onDisconnect?: () => void }) {
    this.socketPath = socketPath;
    this.onDisconnect = options?.onDisconnect;
    testAbortState().clients.add(this);
  }

  /** Registers or replaces the unexpected-disconnect callback invoked once if the socket drops. */
  setOnDisconnect(cb: (() => void) | undefined): void {
    this.onDisconnect = cb;
    if (cb && this.disconnectNotified && !this.closed) {
      queueMicrotask(() => {
        if (!this.closed) {
          try {
            cb();
          } catch {
            // Never let a disconnect listener crash socket teardown.
          }
        }
      });
    }
  }

  private notifyUnexpectedDisconnect(): void {
    if (this.closed || !this.everConnected || this.disconnectNotified) return;
    this.disconnectNotified = true;
    if (this.onDisconnect) {
      try {
        this.onDisconnect();
      } catch {
        // Never let a disconnect listener crash socket teardown.
      }
    }
  }

  /** Rejects this client's pending calls that belong to aborted sessions. */
  private abandoned = new Set<RpcResponseEnvelope['request_id']>();

  rejectSessions(sessionIds: Set<string>, err: Error): void {
    for (const [reqId, item] of [...this.pending]) {
      if (!item.privileged && sessionIds.has(item.sessionId)) {
        this.pending.delete(reqId);
        if (item.timer) clearTimeout(item.timer);
        // The daemon still answers this request later: that reply must be dropped, not
        // handed to whichever request happens to be pending then.
        this.abandoned.add(reqId);
        item.reject(err);
      }
    }
  }

  private rejectAllPending(err: Error): void {
    for (const item of this.pending.values()) {
      if (item.timer) clearTimeout(item.timer);
      item.reject(err);
    }
    this.pending.clear();
  }

  async connect(): Promise<void> {
    if (this.closed) {
      throw new Error('DaemonSocketClient is closed');
    }
    if (this.socket && !this.socket.destroyed) return;
    if (this.connecting) return this.connecting;

    this.connecting = new Promise<void>((resolve, reject) => {
      let settled = false;
      this.clearRxBuffer();

      let remote: RemoteTcpConfig | null = null;
      let udsPath = this.socketPath;
      if (this.socketPath.startsWith(DAEMON_ENDPOINT_PREFIX)) {
        const registered = daemonEndpointRegistry().get(this.socketPath);
        if (!registered) {
          settled = true;
          reject(
            new Error(
              'PlayRight daemon endpoint is no longer registered (browser or server has been closed)'
            )
          );
          return;
        }
        if (registered.kind === 'tcp') {
          remote = {
            host: registered.host,
            port: registered.port,
            token: registered.token,
            displayUrl: registered.displayUrl,
          };
        } else {
          udsPath = registered.path;
        }
      } else {
        try {
          remote = resolveRemoteTcpConfig();
        } catch (err) {
          settled = true;
          reject(err instanceof Error ? err : new Error(String(err)));
          return;
        }
      }

      if (remote) {
        const remoteCfg = remote;
        const sock = net.createConnection(
          { host: remoteCfg.host, port: remoteCfg.port },
          () => {
            if (this.closed) {
              sock.destroy();
              if (!settled) {
                settled = true;
                reject(new Error('DaemonSocketClient closed'));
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
                reject(
                  new Error(
                    `Timed out authenticating with remote playrightd at ${remoteCfg.displayUrl}`
                  )
                );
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
              reject: (err: Error) => {
                if (!settled) {
                  settled = true;
                  reject(err);
                }
              },
            };
            // Negotiate UTF-8 JSON framing ('J' = 0x4A) followed by length-prefixed AuthHandshake frame.
            const authJson = JSON.stringify({ token: remoteCfg.token });
            const authLen = Buffer.byteLength(authJson, 'utf8');
            const authFrame = Buffer.allocUnsafe(5 + authLen);
            authFrame[0] = 0x4a;
            authFrame.writeUInt32LE(authLen, 1);
            authFrame.write(authJson, 5, authLen, 'utf8');
            sock.write(authFrame);
          }
        );
        this.connectingSock = sock;
        sock.on('error', (err) => {
          if (this.connectingSock === sock) {
            this.connectingSock = null;
          }
          if (this.authPending?.sock === sock) {
            clearTimeout(this.authPending.timer);
            this.authPending = null;
          }
          const wrapped = new Error(
            `Failed to connect to remote playrightd at ${remoteCfg.displayUrl}: ${err.message}`
          );
          if (!settled) {
            settled = true;
            reject(wrapped);
          }
          this.rejectAllPending(wrapped);
        });
        sock.on('data', (chunk: Buffer) => this.onData(chunk));
        sock.on('close', () => {
          if (this.connectingSock === sock) {
            this.connectingSock = null;
          }
          if (this.authPending?.sock === sock) {
            clearTimeout(this.authPending.timer);
            this.authPending = null;
          }
          this.clearRxBuffer();
          if (this.socket === sock) {
            this.socket = null;
          }
          if (!settled) {
            settled = true;
            reject(
              new Error(
                `Remote playrightd (${remoteCfg.displayUrl}) closed connection during authentication`
              )
            );
          }
          this.abandoned.clear();
          this.rejectAllPending(
            new Error(`Remote playrightd (${remoteCfg.displayUrl}) closed connection unexpectedly`)
          );
          this.notifyUnexpectedDisconnect();
        });
        return;
      }

      const sock = net.createConnection({ path: udsPath }, () => {
        if (this.closed) {
          sock.destroy();
          if (!settled) {
            settled = true;
            reject(new Error('DaemonSocketClient closed'));
          }
          return;
        }
        // Negotiate UTF-8 JSON framing ('J' = 0x4A)
        sock.write(Buffer.from([0x4a]));
        this.connectingSock = null;
        this.socket = sock;
        this.everConnected = true;
        settled = true;
        resolve();
      });
      this.connectingSock = sock;
      sock.on('error', (err) => {
        if (this.connectingSock === sock) {
          this.connectingSock = null;
        }
        if (!settled) {
          settled = true;
          reject(err);
        }
        this.rejectAllPending(err instanceof Error ? err : new Error(String(err)));
      });
      sock.on('data', (chunk: Buffer) => this.onData(chunk));
      sock.on('close', () => {
        if (this.connectingSock === sock) {
          this.connectingSock = null;
        }
        this.clearRxBuffer();
        if (this.socket === sock) {
          this.socket = null;
        }
        if (!settled) {
          settled = true;
          reject(new Error('playrightd socket closed before handshake'));
        }
        this.abandoned.clear();
        this.rejectAllPending(new Error('playrightd socket closed unexpectedly'));
        this.notifyUnexpectedDisconnect();
      });
    }).finally(() => {
      this.connecting = null;
    });

    return this.connecting;
  }

  private onData(chunk: Buffer): void {
    if (chunk.length > 0) {
      this.rxChunks.push(chunk);
      this.rxBytes += chunk.length;
    }
    while (this.rxBytes >= 4) {
      const frameLen = this.peekUInt32LE();
      if (frameLen > MAX_FRAME_BYTES) {
        const err = new Error(
          `playrightd frame length ${frameLen} exceeds maximum allowed ${MAX_FRAME_BYTES}`
        );
        this.clearRxBuffer();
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
      if (this.rxBytes < 4 + frameLen) break;
      this.skipRxBytes(4);
      const payload = this.readRxUtf8(frameLen);
      if (this.authPending) {
        const pendingAuth = this.authPending;
        this.authPending = null;
        clearTimeout(pendingAuth.timer);
        let authResp: { ok?: boolean; error?: string };
        try {
          authResp = JSON.parse(payload) as { ok?: boolean; error?: string };
        } catch (err) {
          pendingAuth.sock.destroy();
          pendingAuth.reject(
            new Error(
              `Invalid auth response from remote playrightd (${pendingAuth.displayUrl}): ${
                err instanceof Error ? err.message : String(err)
              }`
            )
          );
          return;
        }
        if (authResp.ok === true) {
          if (this.connectingSock === pendingAuth.sock) {
            this.connectingSock = null;
          }
          this.socket = pendingAuth.sock;
          this.everConnected = true;
          pendingAuth.resolve();
          continue;
        }
        pendingAuth.sock.destroy();
        pendingAuth.reject(
          new Error(
            `Remote playrightd authentication failed (${pendingAuth.displayUrl}): ${
              authResp.error ?? 'unauthorized'
            }`
          )
        );
        return;
      }
      let resp: RpcResponseEnvelope;
      try {
        resp = JSON.parse(payload) as RpcResponseEnvelope;
      } catch (err) {
        const parseErr = err instanceof Error ? err : new Error(String(err));
        const firstKey = this.pending.keys().next().value;
        if (firstKey !== undefined) {
          const item = this.pending.get(firstKey);
          this.pending.delete(firstKey);
          this.abandoned.add(firstKey);
          if (item?.timer) clearTimeout(item.timer);
          item?.reject(parseErr);
        }
        continue;
      }
      if (resp.page_url) {
        pageUrlCounterState().count++;
        // Before the caller resumes: `page.url()` right after this command sees the new URL.
        try {
          pageUrlListeners().get(resp.session_id)?.listener(resp.page_url.url, resp.page_url.seq);
        } catch {
          // A listener must never break the connection.
        }
      }
      if (this.abandoned.delete(resp.request_id)) continue;
      const item = this.pending.get(resp.request_id);
      if (item) {
        this.pending.delete(resp.request_id);
        if (item.timer) clearTimeout(item.timer);
        item.resolve(resp);
      } else if (
        (typeof resp.request_id !== 'number' || resp.request_id <= 0) &&
        this.pending.size > 0
      ) {
        const fallbackKey = this.pending.keys().next().value;
        if (fallbackKey !== undefined) {
          const fb = this.pending.get(fallbackKey);
          this.pending.delete(fallbackKey);
          if (fb?.timer) clearTimeout(fb.timer);
          fb?.resolve(resp);
        }
      }
    }
  }

  /**
   * Work to run around every command of one session: `before` is awaited before the request
   * is written, `after` once its reply is in (page event listeners use it to collect what the
   * command produced before the caller's next line runs).
   */
  private sessionHooks = new Map<string, Map<string, SessionHook>>();
  private sessionSlowMo = new Map<string, number>();

  /** Configures per-session `launchOptions.slowMo` delay (ms) applied after each action. */
  setSessionSlowMo(sessionId: string, slowMoMs: number | undefined): void {
    if (typeof slowMoMs === 'number' && Number.isFinite(slowMoMs) && slowMoMs > 0) {
      this.sessionSlowMo.set(sessionId, slowMoMs);
    } else {
      this.sessionSlowMo.delete(sessionId);
    }
  }

  /** Sets (or with `null`, removes) the hook `key` of a session; a session may have several. */
  setSessionHook(sessionId: string, hook: SessionHook | null, key = 'default'): void {
    let hooks = this.sessionHooks.get(sessionId);
    if (hook) {
      if (!hooks) this.sessionHooks.set(sessionId, (hooks = new Map()));
      hooks.set(key, hook);
    } else if (hooks) {
      hooks.delete(key);
      if (hooks.size === 0) this.sessionHooks.delete(sessionId);
    }
  }

  /**
   * `privileged` calls are the runner's own teardown (release, close): they go through even
   * for a session whose test was aborted.
   */
  async send(
    sessionId: string,
    cmdType: string,
    args?: unknown,
    opts?: { privileged?: boolean; timeoutMs?: number }
  ): Promise<RpcResponseEnvelope> {
    const hooks = this.sessionHooks.get(sessionId);
    let resp: RpcResponseEnvelope;
    if (!hooks || hooks.size === 0) {
      resp = await this.sendRaw(sessionId, cmdType, args, opts);
    } else {
      const list = [...hooks.values()];
      await runHooks(list, 'before');
      try {
        resp = await this.sendRaw(sessionId, cmdType, args, opts);
      } finally {
        await runHooks(list, 'after');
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

  private async connectWithTimeout(timeoutMs: number | undefined, cmdType: string): Promise<void> {
    if (timeoutMs === undefined) {
      this.connectWaiters++;
      try {
        await this.connect();
      } finally {
        this.connectWaiters = Math.max(0, this.connectWaiters - 1);
      }
      return;
    }
    this.connectWaiters++;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        this.connect(),
        new Promise<never>((_resolve, reject) => {
          timer = setTimeout(() => {
            // Only destroy the in-flight socket if no sibling caller is still waiting on it.
            if (this.connectWaiters <= 1 && this.connectingSock && !this.connectingSock.destroyed) {
              this.connectingSock.destroy();
            }
            reject(
              new PlayRightTimeoutError({
                code: 'TIMEOUT',
                message: `playrightd RPC "${cmdType}" timed out connecting after ${timeoutMs}ms`,
                retryable: false,
              })
            );
          }, timeoutMs);
        }),
      ]);
    } finally {
      if (timer) clearTimeout(timer);
      this.connectWaiters = Math.max(0, this.connectWaiters - 1);
    }
  }

  private async sendRaw(
    sessionId: string,
    cmdType: string,
    args?: unknown,
    opts?: { privileged?: boolean; timeoutMs?: number }
  ): Promise<RpcResponseEnvelope> {
    if (this.closed) {
      throw new Error('DaemonSocketClient is closed');
    }
    const privileged = !!opts?.privileged;
    const rawTimeoutMs = opts?.timeoutMs;
    const boundedTimeoutMs =
      typeof rawTimeoutMs === 'number' && Number.isFinite(rawTimeoutMs) && rawTimeoutMs > 0
        ? Math.min(Math.ceil(rawTimeoutMs), 2_147_483_647)
        : undefined;
    const deadlineAt = boundedTimeoutMs !== undefined ? Date.now() + boundedTimeoutMs : undefined;
    // Reuse the outermost tracked ApiCall's stack when available so happy-path commands never
    // allocate a duplicate `Error` (and never format `.stack` unless the daemon returns an error).
    const activeApiCall = privileged
      ? undefined
      : (
          globalThis as {
            __playrightApiCalls?: { calls?: { getStore(): { stack: string } | undefined } };
          }
        ).__playrightApiCalls?.calls?.getStore();
    const callSite = !privileged && !activeApiCall ? new Error() : null;
    const abortState = testAbortState();
    if (!privileged && abortState.abortedSessions.has(sessionId)) {
      return rejectOnNextTick(
        abortState.aborted ?? new TestAbortedError('Test was aborted after its timeout.')
      );
    }
    // A daemon-side wait must not outlive the test: cap it to the time the test has left.
    // Page-side evaluations carry no timeout of their own, yet can wait on a promise forever
    // while holding the session: they get the test's remaining time as their bound.
    if (
      !privileged &&
      abortState.deadlineAt !== null &&
      args !== null &&
      typeof args === 'object'
    ) {
      const left = Math.max(1, abortState.deadlineAt - Date.now() + DEADLINE_SLACK_MS);
      const asked = (args as { timeout_ms?: unknown }).timeout_ms;
      if (asked === undefined && cmdType === 'eval') {
        args = { ...(args as object), timeout_ms: Math.ceil(left) };
      } else if (asked === undefined && cmdType === 'locator_query') {
        // Never longer than the daemon's own default for a query without a timeout.
        args = { ...(args as object), timeout_ms: Math.ceil(Math.min(left, 5000)) };
      } else if (typeof asked === 'number' && asked > left) {
        args = { ...(args as object), timeout_ms: Math.ceil(left) };
      }
    }
    const remainingForConnect =
      deadlineAt !== undefined ? Math.min(deadlineAt - Date.now(), 2_147_483_647) : undefined;
    if (remainingForConnect !== undefined && remainingForConnect <= 0) {
      throw new PlayRightTimeoutError({
        code: 'TIMEOUT',
        message: `playrightd RPC "${cmdType}" timed out after ${boundedTimeoutMs}ms`,
        retryable: false,
      });
    }
    await this.connectWithTimeout(remainingForConnect, cmdType);
    if (!this.socket || this.socket.destroyed) {
      const retryConnect =
        deadlineAt !== undefined ? Math.min(deadlineAt - Date.now(), 2_147_483_647) : undefined;
      if (retryConnect !== undefined && retryConnect <= 0) {
        throw new PlayRightTimeoutError({
          code: 'TIMEOUT',
          message: `playrightd RPC "${cmdType}" timed out after ${boundedTimeoutMs}ms`,
          retryable: false,
        });
      }
      await this.connectWithTimeout(retryConnect, cmdType);
    }
    if (deadlineAt !== undefined && Date.now() >= deadlineAt) {
      throw new PlayRightTimeoutError({
        code: 'TIMEOUT',
        message: `playrightd RPC "${cmdType}" timed out after ${boundedTimeoutMs}ms`,
        retryable: false,
      });
    }
    const reqId = this.nextReqId++;
    const req = {
      protocol_version: PROTOCOL_VERSION,
      request_id: reqId,
      session_id: sessionId,
      client_pid: process.pid,
      command: args !== undefined ? { type: cmdType, args } : { type: cmdType },
    };
    const jsonStr = JSON.stringify(req);
    const payloadLen = Buffer.byteLength(jsonStr, 'utf8');
    const frame = Buffer.allocUnsafe(4 + payloadLen);
    frame.writeUInt32LE(payloadLen, 0);
    frame.write(jsonStr, 4, payloadLen, 'utf8');

    const resp = await new Promise<RpcResponseEnvelope>((resolve, reject) => {
      if (this.closed || !this.socket || this.socket.destroyed) {
        reject(new Error('playrightd socket is closed'));
        return;
      }
      let timer: ReturnType<typeof setTimeout> | undefined;
      if (deadlineAt !== undefined) {
        const remaining = Math.max(1, Math.min(deadlineAt - Date.now(), 2_147_483_647));
        timer = setTimeout(() => {
          const entry = this.pending.get(reqId);
          if (!entry) return;
          this.pending.delete(reqId);
          this.abandoned.add(reqId);
          entry.reject(
            new PlayRightTimeoutError({
              code: 'TIMEOUT',
              message: `playrightd RPC "${cmdType}" timed out after ${boundedTimeoutMs}ms`,
              retryable: false,
            })
          );
        }, remaining);
      }
      this.pending.set(reqId, { resolve, reject, sessionId, privileged, timer });
      this.socket.write(frame, (writeErr) => {
        if (writeErr) {
          const entry = this.pending.get(reqId);
          if (entry) {
            this.pending.delete(reqId);
            if (entry.timer) clearTimeout(entry.timer);
            entry.reject(writeErr);
          }
        }
      });
    });

    if (resp.status === 'error' && resp.error) {
      const err = isRpcTimeoutPayload(resp.error)
        ? new PlayRightTimeoutError(resp.error)
        : new PlayRightRpcError(resp.error);
      const rawStack = activeApiCall ? activeApiCall.stack : (callSite?.stack ?? '');
      const frames = rawStack ? rawStack.split('\n').slice(1).join('\n') : '';
      if (frames) err.stack = `${err.name}: ${err.message}\n${frames}`;
      throw err;
    }
    return resp;
  }

  close(): void {
    this.closed = true;
    testAbortState().clients.delete(this);
    if (this.authPending) {
      clearTimeout(this.authPending.timer);
      const pendingAuth = this.authPending;
      this.authPending = null;
      pendingAuth.sock.destroy();
      pendingAuth.reject(new Error('DaemonSocketClient closed'));
    }
    if (this.connectingSock && !this.connectingSock.destroyed) {
      this.connectingSock.destroy();
    }
    this.connectingSock = null;
    this.clearRxBuffer();
    this.abandoned.clear();
    this.rejectAllPending(new Error('DaemonSocketClient closed'));
    if (this.socket && !this.socket.destroyed) {
      this.socket.end();
      this.socket.destroy();
    }
    this.socket = null;
  }
}
