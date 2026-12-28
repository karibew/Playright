import { DaemonSocketClient, type RpcResponseEnvelope } from './ipc.ts';
import type { CDPSession, EngineName } from './types.ts';
import { SimpleEventEmitter } from './utils.ts';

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

/** Host for a browser-level CDP session (`browser.newBrowserCDPSession()`). */
export interface BrowserCdpSessionHost {
  client: DaemonSocketClient;
  socketPath: string;
  engine: EngineName;
}

/** How long the background read waits for an event before asking again. */
const POLL_WAIT_MS = 500;

abstract class BaseCDPSession implements CDPSession {
  protected readonly id: string;
  protected readonly loopClient: DaemonSocketClient;
  protected readonly drainClient: DaemonSocketClient;
  private readonly emitter = new SimpleEventEmitter();
  /** Highest sequence number delivered (and acknowledged to the daemon). */
  protected delivered = 0;
  protected detached = false;

  protected constructor(socketPath: string, id: string) {
    this.id = id;
    this.loopClient = new DaemonSocketClient(socketPath);
    this.drainClient = new DaemonSocketClient(socketPath);
  }

  protected abstract sendCommand(
    method: string,
    params: Record<string, unknown>
  ): Promise<RpcResponseEnvelope>;

  protected abstract pollCommand(
    client: DaemonSocketClient,
    timeoutMs: number
  ): Promise<RpcResponseEnvelope>;

  protected abstract detachCommand(): Promise<void>;

  protected afterSend(): Promise<void> | void {
    // Subclasses may drain events synchronously after `send`.
  }

  protected onStop(): void {
    // Subclasses may clean up extra hooks.
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async send(method: string, params?: Record<string, unknown>): Promise<any> {
    if (this.detached) {
      throw new Error(`CDPSession.send(${method}): the CDP session is detached`);
    }
    const resp = await this.sendCommand(method, params ?? {});
    await this.afterSend();
    return resp.data?.payload ?? {};
  }

  on(event: string, listener: Listener): this {
    this.emitter.addEventListener(event, listener, false);
    return this;
  }

  addListener(event: string, listener: Listener): this {
    this.emitter.addEventListener(event, listener, false);
    return this;
  }

  once(event: string, listener: Listener): this {
    this.emitter.addEventListener(event, listener, true);
    return this;
  }

  off(event: string, listener: Listener): this {
    this.emitter.removeEventListener(event, listener);
    return this;
  }

  removeListener(event: string, listener: Listener): this {
    this.emitter.removeEventListener(event, listener);
    return this;
  }

  removeAllListeners(event?: string): this {
    this.emitter.removeAllEventListeners(event);
    return this;
  }

  async detach(): Promise<void> {
    if (this.detached) return;
    this.stop();
    await this.detachCommand();
  }

  protected startLoop(): void {
    void this.runLoop();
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
  protected async read(client: DaemonSocketClient, timeoutMs: number): Promise<void> {
    if (this.detached) return;
    const resp = await this.pollCommand(client, timeoutMs);
    const payload = resp.data?.payload as { events?: CdpEventWire[]; detached?: boolean } | undefined;
    for (const ev of payload?.events ?? []) {
      // `detach()` may have run while this read was in flight: nothing is emitted after it.
      if (this.detached) return;
      // The other read may already have delivered it.
      if (ev.seq <= this.delivered) continue;
      this.delivered = ev.seq;
      this.emitter.emitEvent(ev.method, [ev.params]);
    }
    if (payload?.detached) this.stop();
  }

  protected stop(): void {
    if (this.detached) return;
    this.detached = true;
    this.onStop();
    this.loopClient.close();
    this.drainClient.close();
  }
}

/**
 * `browserContext.newCDPSession(page)`. The daemon queues the session's events; they reach the
 * listeners from two reads that share one watermark, so each event is delivered once and in
 * order:
 * - after every command of the page (this session's `send` included), so a check written on the
 *   next line sees what the command produced;
 * - from a background long poll, for what the page does on its own.
 */
export class CDPSessionImpl extends BaseCDPSession {
  private readonly host: CdpSessionHost;
  private readonly hookKey: string;

  static async attach(host: CdpSessionHost): Promise<CDPSessionImpl> {
    const resp = await host.client.send(host.sessionId, 'cdp_session_attach');
    const id = (resp.data?.payload as { cdp_session_id?: string } | undefined)?.cdp_session_id;
    if (!id) throw new Error('newCDPSession: playrightd returned no CDP session id');
    return new CDPSessionImpl(host, id);
  }

  private constructor(host: CdpSessionHost, id: string) {
    super(host.socketPath, id);
    this.host = host;
    this.hookKey = `cdp:${id}`;
    host.client.setSessionHook(
      host.sessionId,
      { before: async () => {}, after: () => this.read(this.drainClient, 0) },
      this.hookKey
    );
    this.startLoop();
  }

  protected sendCommand(
    method: string,
    params: Record<string, unknown>
  ): Promise<RpcResponseEnvelope> {
    return this.host.client.send(this.host.sessionId, 'cdp_session_send', {
      cdp_session_id: this.id,
      method,
      params,
    });
  }

  protected pollCommand(
    client: DaemonSocketClient,
    timeoutMs: number
  ): Promise<RpcResponseEnvelope> {
    return client.send(this.host.sessionId, 'cdp_session_poll', {
      cdp_session_id: this.id,
      after_seq: this.delivered,
      timeout_ms: timeoutMs,
    });
  }

  protected async detachCommand(): Promise<void> {
    await this.host.client.send(this.host.sessionId, 'cdp_session_detach', {
      cdp_session_id: this.id,
    });
  }

  protected override onStop(): void {
    this.host.client.setSessionHook(this.host.sessionId, null, this.hookKey);
  }
}

/**
 * `browser.newBrowserCDPSession()`: sends browser-level CDP commands (`sessionId: None`)
 * and receives browser-level CDP events on Chromium. Rejects with `UnsupportedByEngine` on WebKit.
 */
export class BrowserCDPSessionImpl extends BaseCDPSession {
  private readonly host: BrowserCdpSessionHost;

  static async attach(host: BrowserCdpSessionHost): Promise<BrowserCDPSessionImpl> {
    const resp = await host.client.send('default', 'browser_cdp_session_attach', {
      engine: host.engine,
    });
    const id = (resp.data?.payload as { cdp_session_id?: string } | undefined)?.cdp_session_id;
    if (!id) throw new Error('newBrowserCDPSession: playrightd returned no CDP session id');
    return new BrowserCDPSessionImpl(host, id);
  }

  private constructor(host: BrowserCdpSessionHost, id: string) {
    super(host.socketPath, id);
    this.host = host;
    this.startLoop();
  }

  protected sendCommand(
    method: string,
    params: Record<string, unknown>
  ): Promise<RpcResponseEnvelope> {
    return this.host.client.send('default', 'browser_cdp_session_send', {
      engine: this.host.engine,
      cdp_session_id: this.id,
      method,
      params,
    });
  }

  protected override async afterSend(): Promise<void> {
    await this.read(this.drainClient, 0).catch(() => undefined);
  }

  protected pollCommand(
    client: DaemonSocketClient,
    timeoutMs: number
  ): Promise<RpcResponseEnvelope> {
    return client.send('default', 'browser_cdp_session_poll', {
      engine: this.host.engine,
      cdp_session_id: this.id,
      after_seq: this.delivered,
      timeout_ms: timeoutMs,
    });
  }

  protected async detachCommand(): Promise<void> {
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
}
