import { DaemonSocketClient } from './ipc.ts';
import type { CDPSession, EngineName } from './types.ts';

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type Listener = (params: any) => void;

interface CdpEventWire {
  seq: number;
  method: string;
  params: unknown;
}

/** The page a CDP session is attached to, as the session sees it. */
export interface CdpSessionHost {
  /** The page's own client: `send` goes through it, so its session hooks run around it. */
  client: DaemonSocketClient;
  socketPath: string;
  sessionId: string;
}

/** How long the background read waits for an event before asking again. */
const POLL_WAIT_MS = 500;

/**
 * `browserContext.newCDPSession(page)`. The daemon queues the session's events; they reach the
 * listeners from two reads that share one watermark, so each event is delivered once and in
 * order:
 * - after every command of the page (this session's `send` included), so a check written on the
 *   next line sees what the command produced;
 * - from a background long poll, for what the page does on its own.
 * The daemon serves one connection's requests in order, so each read has its own connection: a
 * read after a command never waits behind the long poll.
 */
export class CDPSessionImpl implements CDPSession {
  private readonly host: CdpSessionHost;
  private readonly id: string;
  private readonly hookKey: string;
  private readonly loopClient: DaemonSocketClient;
  private readonly drainClient: DaemonSocketClient;
  private listeners = new Map<string, Array<{ fn: Listener; once: boolean }>>();
  /** Highest sequence number delivered (and acknowledged to the daemon). */
  private delivered = 0;
  private detached = false;

  static async attach(host: CdpSessionHost): Promise<CDPSessionImpl> {
    const resp = await host.client.send(host.sessionId, 'cdp_session_attach');
    const id = (resp.data?.payload as { cdp_session_id?: string } | undefined)?.cdp_session_id;
    if (!id) throw new Error('newCDPSession: playrightd returned no CDP session id');
    return new CDPSessionImpl(host, id);
  }

  private constructor(host: CdpSessionHost, id: string) {
    this.host = host;
    this.id = id;
    this.hookKey = `cdp:${id}`;
    this.loopClient = new DaemonSocketClient(host.socketPath);
    this.drainClient = new DaemonSocketClient(host.socketPath);
    host.client.setSessionHook(
      host.sessionId,
      { before: async () => {}, after: () => this.read(this.drainClient, 0) },
      this.hookKey
    );
    void this.runLoop();
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async send(method: string, params?: Record<string, unknown>): Promise<any> {
    if (this.detached) {
      throw new Error(`CDPSession.send(${method}): the CDP session is detached`);
    }
    const resp = await this.host.client.send(this.host.sessionId, 'cdp_session_send', {
      cdp_session_id: this.id,
      method,
      params: params ?? {},
    });
    return resp.data?.payload ?? {};
  }

  on(event: string, listener: Listener): this {
    return this.add(event, listener, false);
  }

  addListener(event: string, listener: Listener): this {
    return this.add(event, listener, false);
  }

  once(event: string, listener: Listener): this {
    return this.add(event, listener, true);
  }

  off(event: string, listener: Listener): this {
    const list = this.listeners.get(event);
    if (!list) return this;
    const i = list.findIndex((l) => l.fn === listener);
    if (i >= 0) list.splice(i, 1);
    if (list.length === 0) this.listeners.delete(event);
    return this;
  }

  removeListener(event: string, listener: Listener): this {
    return this.off(event, listener);
  }

  removeAllListeners(event?: string): this {
    if (event === undefined) this.listeners.clear();
    else this.listeners.delete(event);
    return this;
  }

  async detach(): Promise<void> {
    if (this.detached) return;
    this.stop();
    await this.host.client.send(this.host.sessionId, 'cdp_session_detach', {
      cdp_session_id: this.id,
    });
  }

  private add(event: string, fn: Listener, once: boolean): this {
    let list = this.listeners.get(event);
    if (!list) this.listeners.set(event, (list = []));
    list.push({ fn, once });
    return this;
  }

  private async runLoop(): Promise<void> {
    while (!this.detached) {
      try {
        await this.read(this.loopClient, POLL_WAIT_MS);
      } catch {
        // The page is gone (closed, released at the end of the test) or the test was aborted.
        break;
      }
    }
    this.stop();
  }

  /** Delivers the events queued since the watermark, waiting up to `timeoutMs` for one. */
  private async read(client: DaemonSocketClient, timeoutMs: number): Promise<void> {
    if (this.detached) return;
    const resp = await client.send(this.host.sessionId, 'cdp_session_poll', {
      cdp_session_id: this.id,
      after_seq: this.delivered,
      timeout_ms: timeoutMs,
    });
    const payload = resp.data?.payload as { events?: CdpEventWire[]; detached?: boolean } | undefined;
    for (const ev of payload?.events ?? []) {
      // `detach()` may have run while this read was in flight: nothing is emitted after it.
      if (this.detached) return;
      // The other read may already have delivered it.
      if (ev.seq <= this.delivered) continue;
      this.delivered = ev.seq;
      this.emit(ev.method, ev.params);
    }
    if (payload?.detached) this.stop();
  }

  private emit(event: string, params: unknown): void {
    const list = this.listeners.get(event);
    if (!list) return;
    for (const l of [...list]) {
      if (l.once) this.off(event, l.fn);
      try {
        l.fn(params);
      } catch {
        // A throwing listener must not stop the others or the event feed.
      }
    }
  }

  private stop(): void {
    if (this.detached) return;
    this.detached = true;
    this.host.client.setSessionHook(this.host.sessionId, null, this.hookKey);
    this.loopClient.close();
    this.drainClient.close();
  }
}

/** Host for a browser-level CDP session (`browser.newBrowserCDPSession()`). */
export interface BrowserCdpSessionHost {
  client: DaemonSocketClient;
  socketPath: string;
  engine: EngineName;
}

/**
 * `browser.newBrowserCDPSession()`: sends browser-level CDP commands (`sessionId: None`)
 * and receives browser-level CDP events on Chromium. Rejects with `UnsupportedByEngine` on WebKit.
 */
export class BrowserCDPSessionImpl implements CDPSession {
  private readonly host: BrowserCdpSessionHost;
  private readonly id: string;
  private readonly loopClient: DaemonSocketClient;
  private readonly drainClient: DaemonSocketClient;
  private listeners = new Map<string, Array<{ fn: Listener; once: boolean }>>();
  private delivered = 0;
  private detached = false;

  static async attach(host: BrowserCdpSessionHost): Promise<BrowserCDPSessionImpl> {
    const resp = await host.client.send('default', 'browser_cdp_session_attach', {
      engine: host.engine,
    });
    const id = (resp.data?.payload as { cdp_session_id?: string } | undefined)?.cdp_session_id;
    if (!id) throw new Error('newBrowserCDPSession: playrightd returned no CDP session id');
    return new BrowserCDPSessionImpl(host, id);
  }

  private constructor(host: BrowserCdpSessionHost, id: string) {
    this.host = host;
    this.id = id;
    this.loopClient = new DaemonSocketClient(host.socketPath);
    this.drainClient = new DaemonSocketClient(host.socketPath);
    void this.runLoop();
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async send(method: string, params?: Record<string, unknown>): Promise<any> {
    if (this.detached) {
      throw new Error(`CDPSession.send(${method}): the CDP session is detached`);
    }
    const resp = await this.host.client.send('default', 'browser_cdp_session_send', {
      engine: this.host.engine,
      cdp_session_id: this.id,
      method,
      params: params ?? {},
    });
    await this.read(this.drainClient, 0).catch(() => undefined);
    return resp.data?.payload ?? {};
  }

  on(event: string, listener: Listener): this {
    return this.add(event, listener, false);
  }

  addListener(event: string, listener: Listener): this {
    return this.add(event, listener, false);
  }

  once(event: string, listener: Listener): this {
    return this.add(event, listener, true);
  }

  off(event: string, listener: Listener): this {
    const list = this.listeners.get(event);
    if (!list) return this;
    const i = list.findIndex((l) => l.fn === listener);
    if (i >= 0) list.splice(i, 1);
    if (list.length === 0) this.listeners.delete(event);
    return this;
  }

  removeListener(event: string, listener: Listener): this {
    return this.off(event, listener);
  }

  removeAllListeners(event?: string): this {
    if (event === undefined) this.listeners.clear();
    else this.listeners.delete(event);
    return this;
  }

  async detach(): Promise<void> {
    if (this.detached) return;
    this.stop();
    await this.host.client.send(
      'default',
      'browser_cdp_session_detach',
      {
        engine: this.host.engine,
        cdp_session_id: this.id,
      },
      { privileged: true }
    );
  }

  private add(event: string, fn: Listener, once: boolean): this {
    let list = this.listeners.get(event);
    if (!list) this.listeners.set(event, (list = []));
    list.push({ fn, once });
    return this;
  }

  private async runLoop(): Promise<void> {
    while (!this.detached) {
      try {
        await this.read(this.loopClient, POLL_WAIT_MS);
      } catch {
        break;
      }
    }
    this.stop();
  }

  private async read(client: DaemonSocketClient, timeoutMs: number): Promise<void> {
    if (this.detached) return;
    const resp = await client.send('default', 'browser_cdp_session_poll', {
      engine: this.host.engine,
      cdp_session_id: this.id,
      after_seq: this.delivered,
      timeout_ms: timeoutMs,
    });
    const payload = resp.data?.payload as { events?: CdpEventWire[]; detached?: boolean } | undefined;
    for (const ev of payload?.events ?? []) {
      if (this.detached) return;
      if (ev.seq <= this.delivered) continue;
      this.delivered = ev.seq;
      this.emit(ev.method, ev.params);
    }
    if (payload?.detached) this.stop();
  }

  private emit(event: string, params: unknown): void {
    const list = this.listeners.get(event);
    if (!list) return;
    for (const l of [...list]) {
      if (l.once) this.off(event, l.fn);
      try {
        l.fn(params);
      } catch {
        // A throwing listener must not stop the others or the event feed.
      }
    }
  }

  private stop(): void {
    if (this.detached) return;
    this.detached = true;
    this.loopClient.close();
    this.drainClient.close();
  }
}
