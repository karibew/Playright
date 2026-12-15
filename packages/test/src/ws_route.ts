import crypto from 'node:crypto';
import net from 'node:net';
import tls from 'node:tls';
import type { UrlMatcher } from './frame.ts';
import type { BinaryBuffer, WebSocketRoute } from './types.ts';

export const WS_ROUTE_BINDING_NAME = '__pr_ws_route_bridge';

export interface WsRouteEntry {
  matcher: UrlMatcher;
  handler: (ws: WebSocketRoute) => Promise<void> | void;
}

type PagePushEvent =
  | { type: 'open'; protocol: string; extensions: string }
  | { type: 'message'; kind: 'text' | 'binary'; data: string }
  | { type: 'close'; code: number; reason: string; wasClean: boolean }
  | { type: 'error' };

interface UpstreamCallbacks {
  onOpen: (protocol: string, extensions: string) => void;
  onMessage: (message: string | BinaryBuffer) => void;
  onError: () => void;
  onClose: (code: number, reason: string, wasClean: boolean) => void;
}

interface UpstreamClient {
  send(message: string | BinaryBuffer): void;
  close(code?: number, reason?: string): void;
  terminate(): void;
}

function isValidSendableCloseCode(code: number | undefined): code is number {
  return typeof code === 'number' && (code === 1000 || (code >= 3000 && code <= 4999));
}

function createNativeGlobalUpstream(
  url: string,
  protocols: string[],
  cb: UpstreamCallbacks
): UpstreamClient {
  const GlobalWS = (globalThis as unknown as { WebSocket: typeof WebSocket }).WebSocket;
  const ws = protocols.length > 0 ? new GlobalWS(url, protocols) : new GlobalWS(url);
  ws.binaryType = 'arraybuffer';

  let opened = false;
  let closed = false;
  let pendingClose: { code?: number; reason?: string } | null = null;
  const pendingSends: Array<string | BinaryBuffer> = [];

  const doClose = (code?: number, reason?: string) => {
    if (closed) return;
    try {
      if (isValidSendableCloseCode(code)) {
        ws.close(code, reason ?? '');
      } else {
        ws.close();
      }
    } catch {
      try {
        ws.close();
      } catch {
        // Ignore close errors on already-closing sockets.
      }
    }
  };

  ws.addEventListener('open', () => {
    opened = true;
    cb.onOpen(ws.protocol || '', ws.extensions || '');
    while (pendingSends.length > 0 && ws.readyState === GlobalWS.OPEN) {
      const next = pendingSends.shift()!;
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

  ws.addEventListener('message', (ev: MessageEvent) => {
    const data = ev.data;
    if (typeof data === 'string') {
      cb.onMessage(data);
    } else if (data instanceof ArrayBuffer) {
      cb.onMessage(Buffer.from(data));
    } else if (ArrayBuffer.isView(data)) {
      cb.onMessage(Buffer.from(data.buffer, data.byteOffset, data.byteLength));
    } else if (typeof Blob !== 'undefined' && data instanceof Blob) {
      void data
        .arrayBuffer()
        .then((buf) => cb.onMessage(Buffer.from(buf)))
        .catch(() => {});
    } else {
      cb.onMessage(String(data));
    }
  });

  ws.addEventListener('error', () => {
    if (!closed) cb.onError();
  });

  ws.addEventListener('close', (ev: CloseEvent) => {
    if (closed) return;
    closed = true;
    cb.onClose(ev.code ?? 1005, ev.reason ?? '', !!ev.wasClean);
  });

  return {
    send(message: string | BinaryBuffer) {
      if (closed) return;
      if (!opened) {
        pendingSends.push(message);
        return;
      }
      if (ws.readyState === GlobalWS.OPEN) {
        try {
          ws.send(message);
        } catch {
          // Ignore send errors on closing socket.
        }
      }
    },
    close(code?: number, reason?: string) {
      if (closed) return;
      if (!opened) {
        pendingClose = { code, reason };
        doClose(code, reason);
        return;
      }
      doClose(code, reason);
    },
    terminate() {
      if (closed) return;
      closed = true;
      try {
        ws.close();
      } catch {
        // Best-effort cleanup.
      }
    },
  };
}

/**
 * Minimal RFC 6455 client over `node:net` / `node:tls` used as a fallback if
 * `globalThis.WebSocket` is unavailable.
 */
function createFallbackRfc6455Upstream(
  rawUrl: string,
  protocols: string[],
  cb: UpstreamCallbacks
): UpstreamClient {
  const parsed = new URL(rawUrl);
  const isSecure = parsed.protocol === 'wss:';
  const port = parsed.port ? Number(parsed.port) : isSecure ? 443 : 80;
  const host = parsed.hostname;
  const pathWithQuery = `${parsed.pathname || '/'}${parsed.search || ''}`;
  const wsKey = crypto.randomBytes(16).toString('base64');
  const expectedAccept = crypto
    .createHash('sha1')
    .update(wsKey + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11')
    .digest('base64');

  const socket: net.Socket = isSecure
    ? tls.connect({ host, port, servername: host })
    : net.connect({ host, port });

  let handshakeDone = false;
  let closed = false;
  let rxBuf = Buffer.alloc(0);
  let fragOpcode: number | null = null;
  let fragChunks: Buffer[] = [];
  const pendingSends: Array<string | BinaryBuffer> = [];
  let pendingClose: { code?: number; reason?: string } | null = null;

  const finishClose = (code: number, reason: string, wasClean: boolean) => {
    if (closed) return;
    closed = true;
    try {
      socket.destroy();
    } catch {
      // Ignore destroy errors.
    }
    cb.onClose(code, reason, wasClean);
  };

  const writeFrame = (opcode: number, payload: Buffer) => {
    if (closed || socket.destroyed) return;
    const len = payload.length;
    const maskKey = crypto.randomBytes(4);
    let headerLen = 2 + 4;
    if (len >= 126 && len < 65536) headerLen += 2;
    else if (len >= 65536) headerLen += 8;

    const frame = Buffer.allocUnsafe(headerLen + len);
    frame[0] = 0x80 | (opcode & 0x0f);
    let offset = 2;
    if (len < 126) {
      frame[1] = 0x80 | len;
    } else if (len < 65536) {
      frame[1] = 0x80 | 126;
      frame.writeUInt16BE(len, 2);
      offset = 4;
    } else {
      frame[1] = 0x80 | 127;
      frame.writeBigUInt64BE(BigInt(len), 2);
      offset = 10;
    }
    maskKey.copy(frame, offset);
    offset += 4;
    for (let i = 0; i < len; i++) {
      frame[offset + i] = payload[i] ^ maskKey[i & 3];
    }
    try {
      socket.write(frame);
    } catch {
      // Ignore write error on closed socket.
    }
  };

  const sendMessage = (message: string | BinaryBuffer) => {
    if (typeof message === 'string') {
      writeFrame(0x1, Buffer.from(message, 'utf8'));
    } else {
      writeFrame(0x2, Buffer.from(message));
    }
  };

  const sendCloseFrame = (code?: number, reason?: string) => {
    if (isValidSendableCloseCode(code)) {
      const reasonBuf = Buffer.from(reason ?? '', 'utf8');
      const payload = Buffer.allocUnsafe(2 + reasonBuf.length);
      payload.writeUInt16BE(code, 0);
      reasonBuf.copy(payload, 2);
      writeFrame(0x8, payload);
    } else {
      writeFrame(0x8, Buffer.alloc(0));
    }
  };

  const processFrames = () => {
    while (!closed) {
      if (rxBuf.length < 2) return;
      const b0 = rxBuf[0];
      const b1 = rxBuf[1];
      const fin = (b0 & 0x80) !== 0;
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let payloadLen = b1 & 0x7f;
      let offset = 2;

      if (payloadLen === 126) {
        if (rxBuf.length < 4) return;
        payloadLen = rxBuf.readUInt16BE(2);
        offset = 4;
      } else if (payloadLen === 127) {
        if (rxBuf.length < 10) return;
        payloadLen = Number(rxBuf.readBigUInt64BE(2));
        offset = 10;
      }

      const maskLen = masked ? 4 : 0;
      if (rxBuf.length < offset + maskLen + payloadLen) return;

      let payload = Buffer.from(rxBuf.subarray(offset + maskLen, offset + maskLen + payloadLen));
      if (masked) {
        const mask = rxBuf.subarray(offset, offset + 4);
        for (let i = 0; i < payload.length; i++) {
          payload[i] ^= mask[i & 3];
        }
      }
      rxBuf = rxBuf.subarray(offset + maskLen + payloadLen);

      if (opcode === 0x8) {
        let code = 1005;
        let reason = '';
        if (payload.length >= 2) {
          code = payload.readUInt16BE(0);
          reason = payload.subarray(2).toString('utf8');
        }
        sendCloseFrame(code, reason);
        finishClose(code, reason, true);
        return;
      }
      if (opcode === 0x9) {
        writeFrame(0xa, payload);
        continue;
      }
      if (opcode === 0xa) {
        continue;
      }
      if (opcode === 0x0) {
        if (fragOpcode === null) continue;
        fragChunks.push(payload);
        if (fin) {
          const full = Buffer.concat(fragChunks);
          const op = fragOpcode;
          fragOpcode = null;
          fragChunks = [];
          cb.onMessage(op === 0x1 ? full.toString('utf8') : full);
        }
        continue;
      }
      if (opcode === 0x1 || opcode === 0x2) {
        if (fin) {
          cb.onMessage(opcode === 0x1 ? payload.toString('utf8') : payload);
        } else {
          fragOpcode = opcode;
          fragChunks = [payload];
        }
      }
    }
  };

  socket.on('connect', () => {
    const lines = [
      `GET ${pathWithQuery} HTTP/1.1`,
      `Host: ${parsed.host}`,
      'Upgrade: websocket',
      'Connection: Upgrade',
      `Sec-WebSocket-Key: ${wsKey}`,
      'Sec-WebSocket-Version: 13',
    ];
    if (protocols.length > 0) {
      lines.push(`Sec-WebSocket-Protocol: ${protocols.join(', ')}`);
    }
    lines.push('', '');
    socket.write(lines.join('\r\n'));
  });

  socket.on('data', (chunk: Buffer) => {
    rxBuf = rxBuf.length === 0 ? chunk : Buffer.concat([rxBuf, chunk]);
    if (!handshakeDone) {
      const idx = rxBuf.indexOf('\r\n\r\n');
      if (idx === -1) return;
      const head = rxBuf.subarray(0, idx).toString('utf8');
      rxBuf = rxBuf.subarray(idx + 4);
      const headerLines = head.split('\r\n');
      const statusLine = headerLines[0] ?? '';
      if (!statusLine.includes(' 101 ')) {
        cb.onError();
        finishClose(1006, 'WebSocket handshake failed', false);
        return;
      }
      const headers = new Map<string, string>();
      for (let i = 1; i < headerLines.length; i++) {
        const sep = headerLines[i].indexOf(':');
        if (sep > 0) {
          headers.set(
            headerLines[i].slice(0, sep).trim().toLowerCase(),
            headerLines[i].slice(sep + 1).trim()
          );
        }
      }
      if (headers.get('sec-websocket-accept') !== expectedAccept) {
        cb.onError();
        finishClose(1006, 'Invalid Sec-WebSocket-Accept', false);
        return;
      }
      handshakeDone = true;
      cb.onOpen(
        headers.get('sec-websocket-protocol') ?? '',
        headers.get('sec-websocket-extensions') ?? ''
      );
      while (pendingSends.length > 0 && !closed) {
        sendMessage(pendingSends.shift()!);
      }
      if (pendingClose) {
        const pc = pendingClose;
        pendingClose = null;
        sendCloseFrame(pc.code, pc.reason);
      }
    }
    processFrames();
  });

  socket.on('error', () => {
    if (!closed) cb.onError();
  });

  socket.on('close', () => {
    finishClose(1006, '', false);
  });

  return {
    send(message: string | BinaryBuffer) {
      if (closed) return;
      if (!handshakeDone) {
        pendingSends.push(message);
        return;
      }
      sendMessage(message);
    },
    close(code?: number, reason?: string) {
      if (closed) return;
      if (!handshakeDone) {
        pendingClose = { code, reason };
        return;
      }
      sendCloseFrame(code, reason);
      socket.end();
    },
    terminate() {
      if (closed) return;
      closed = true;
      try {
        socket.destroy();
      } catch {
        // Best-effort cleanup.
      }
    },
  };
}

function createUpstreamWebSocket(
  url: string,
  protocols: string[],
  cb: UpstreamCallbacks
): UpstreamClient {
  // Bun's global WebSocket.protocol can return corrupted string slices after open;
  // prefer the pure RFC 6455 net/tls client on Bun and whenever global WebSocket is absent.
  const isBun = typeof (globalThis as unknown as { Bun?: unknown }).Bun !== 'undefined';
  if (!isBun && typeof (globalThis as unknown as { WebSocket?: unknown }).WebSocket === 'function') {
    return createNativeGlobalUpstream(url, protocols, cb);
  }
  return createFallbackRfc6455Upstream(url, protocols, cb);
}

class WsConnection {
  readonly id: string;
  readonly url: string;
  readonly protocols: string[];
  readonly pageRoute: WebSocketRoute;

  private pageQueue: PagePushEvent[] = [];
  private preOpenPageQueue: PagePushEvent[] = [];
  private pullWaiter: {
    resolve: (events: PagePushEvent[]) => void;
    timer: ReturnType<typeof setTimeout>;
  } | null = null;

  private pageOpened = false;
  private pageClosed = false;
  private pageSentClose = false;
  private pageMessageHandler: ((message: string | BinaryBuffer) => void | Promise<void>) | null =
    null;
  private pageCloseHandler: ((code?: number, reason?: string) => void | Promise<void>) | null =
    null;

  private serverConnected = false;
  private serverClosed = false;
  private upstream: UpstreamClient | null = null;
  private serverMessageHandler: ((message: string | BinaryBuffer) => void | Promise<void>) | null =
    null;
  private serverCloseHandler: ((code?: number, reason?: string) => void | Promise<void>) | null =
    null;

  private disposed = false;

  constructor(id: string, url: string, protocols: string[]) {
    this.id = id;
    this.url = url;
    this.protocols = protocols;

    this.pageRoute = {
      url: () => this.url,
      send: (message: string | BinaryBuffer) => {
        this.sendToPage(message);
      },
      close: async (options?: { code?: number; reason?: string }) => {
        this.closePage(options);
      },
      onMessage: (handler: (message: string | BinaryBuffer) => void | Promise<void>) => {
        this.pageMessageHandler = handler;
      },
      onClose: (handler: (code?: number, reason?: string) => void | Promise<void>) => {
        this.pageCloseHandler = handler;
      },
      connectToServer: () => this.connectToServer(),
    };
  }

  onHandlerSettled(): void {
    if (this.disposed || this.serverConnected || this.pageOpened || this.pageClosed) return;
    this.emitPageOpen('', '');
  }

  pullEvents(): Promise<PagePushEvent[]> {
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
    return new Promise<PagePushEvent[]>((resolve) => {
      const timer = setTimeout(() => {
        if (this.pullWaiter?.resolve === resolve) {
          this.pullWaiter = null;
          resolve([]);
        }
      }, 15_000);
      timer.unref?.();
      this.pullWaiter = { resolve, timer };
    });
  }

  handlePageMessage(kind: 'text' | 'binary', data: string): void {
    if (this.disposed) return;
    const msg: string | BinaryBuffer =
      kind === 'binary' ? Buffer.from(data, 'base64') : data;
    if (this.pageMessageHandler) {
      void Promise.resolve(this.pageMessageHandler(msg)).catch(() => {});
    } else if (this.upstream && !this.serverClosed) {
      this.upstream.send(msg);
    }
  }

  handlePageClose(code?: number, reason?: string): void {
    if (this.disposed || this.pageSentClose) return;
    this.pageSentClose = true;
    if (this.pageCloseHandler) {
      void Promise.resolve(this.pageCloseHandler(code, reason))
        .catch(() => {})
        .finally(() => {
          if (!this.pageClosed) {
            this.closePage({ code: code ?? 1000, reason: reason ?? '' });
          }
        });
      return;
    }
    if (this.upstream && !this.serverClosed) {
      this.closeServer({ code, reason });
    } else if (!this.pageClosed) {
      this.closePage({ code: code ?? 1000, reason: reason ?? '' });
    }
  }

  dispose(): void {
    if (this.disposed) return;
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

  private pushToPage(event: PagePushEvent): void {
    if (this.disposed) return;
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
    this.pageQueue.push(event);
  }

  private emitPageOpen(protocol: string, extensions: string): void {
    if (this.pageOpened || this.pageClosed || this.disposed) return;
    this.pageOpened = true;
    this.pushToPage({ type: 'open', protocol, extensions });
    if (this.preOpenPageQueue.length > 0) {
      const queued = this.preOpenPageQueue;
      this.preOpenPageQueue = [];
      for (const ev of queued) {
        this.pushToPage(ev);
      }
    }
  }

  private sendToPage(message: string | BinaryBuffer): void {
    if (this.pageClosed || this.disposed) return;
    const ev: PagePushEvent =
      typeof message === 'string'
        ? { type: 'message', kind: 'text', data: message }
        : { type: 'message', kind: 'binary', data: Buffer.from(message).toString('base64') };

    if (!this.pageOpened) {
      if (this.serverConnected) {
        this.preOpenPageQueue.push(ev);
        return;
      }
      this.emitPageOpen('', '');
    }
    this.pushToPage(ev);
  }

  private closePage(options?: { code?: number; reason?: string }): void {
    if (this.pageClosed || this.disposed) return;
    this.pageClosed = true;
    const code = options?.code ?? 1000;
    const reason = options?.reason ?? '';
    const wasClean = code === 1000 || (code >= 3000 && code <= 4999);
    this.pushToPage({ type: 'close', code, reason, wasClean });
  }

  private closeServer(options?: { code?: number; reason?: string }): void {
    if (this.serverClosed || !this.upstream) return;
    this.serverClosed = true;
    this.upstream.close(options?.code, options?.reason);
  }

  private connectToServer(): WebSocketRoute {
    if (this.serverConnected) {
      throw new Error('WebSocketRoute.connectToServer: already connected to server');
    }
    this.serverConnected = true;

    this.upstream = createUpstreamWebSocket(this.url, this.protocols, {
      onOpen: (protocol, extensions) => {
        if (this.disposed) return;
        this.emitPageOpen(protocol, extensions);
      },
      onMessage: (message) => {
        if (this.disposed) return;
        if (this.serverMessageHandler) {
          void Promise.resolve(this.serverMessageHandler(message)).catch(() => {});
        } else {
          this.sendToPage(message);
        }
      },
      onError: () => {
        if (this.disposed || this.pageClosed) return;
        this.pushToPage({ type: 'error' });
      },
      onClose: (code, reason, wasClean) => {
        this.serverClosed = true;
        if (this.disposed) return;
        if (this.serverCloseHandler) {
          void Promise.resolve(this.serverCloseHandler(code, reason)).catch(() => {});
        } else if (!this.pageClosed) {
          this.pageClosed = true;
          this.pushToPage({ type: 'close', code, reason, wasClean });
        }
      },
    });

    const serverRoute: WebSocketRoute = {
      url: () => this.url,
      send: (message: string | BinaryBuffer) => {
        if (this.disposed || this.serverClosed || !this.upstream) return;
        this.upstream.send(typeof message === 'string' ? message : Buffer.from(message));
      },
      close: async (options?: { code?: number; reason?: string }) => {
        this.closeServer(options);
      },
      onMessage: (handler: (message: string | BinaryBuffer) => void | Promise<void>) => {
        this.serverMessageHandler = handler;
      },
      onClose: (handler: (code?: number, reason?: string) => void | Promise<void>) => {
        this.serverCloseHandler = handler;
      },
      connectToServer: () => {
        throw new Error(
          'WebSocketRoute.connectToServer: cannot be called on a server-side WebSocketRoute'
        );
      },
    };
    return serverRoute;
  }
}

export class WsRouteManager {
  private readonly pageRoutes: WsRouteEntry[] = [];
  private readonly getContextRoutes: () => WsRouteEntry[];
  private readonly matchesUrl: (url: string, pattern: UrlMatcher) => boolean;
  private readonly connections = new Map<string, WsConnection>();
  private disposed = false;

  constructor(
    getContextRoutes: () => WsRouteEntry[],
    matchesUrl: (url: string, pattern: UrlMatcher) => boolean
  ) {
    this.getContextRoutes = getContextRoutes;
    this.matchesUrl = matchesUrl;
  }

  addPageRoute(entry: WsRouteEntry): void {
    this.pageRoutes.push(entry);
  }

  private findMatch(url: string): WsRouteEntry | null {
    // LIFO within page routes first, then LIFO within context routes.
    for (let i = this.pageRoutes.length - 1; i >= 0; i--) {
      if (this.matchesUrl(url, this.pageRoutes[i].matcher)) {
        return this.pageRoutes[i];
      }
    }
    const ctxRoutes = this.getContextRoutes();
    for (let i = ctxRoutes.length - 1; i >= 0; i--) {
      if (this.matchesUrl(url, ctxRoutes[i].matcher)) {
        return ctxRoutes[i];
      }
    }
    return null;
  }

  async handleBridgeCall(action: string, payload: Record<string, unknown>): Promise<unknown> {
    if (this.disposed) {
      if (action === 'open') return { matched: false };
      if (action === 'pull') return [];
      return null;
    }

    const id = typeof payload?.id === 'string' ? payload.id : '';

    if (action === 'open') {
      const url = typeof payload?.url === 'string' ? payload.url : '';
      const protocols = Array.isArray(payload?.protocols)
        ? payload.protocols.map((p) => String(p))
        : [];
      const matched = this.findMatch(url);
      if (!matched) {
        return { matched: false };
      }
      const conn = new WsConnection(id, url, protocols);
      this.connections.set(id, conn);

      let handlerPromise: Promise<void>;
      try {
        handlerPromise = Promise.resolve(matched.handler(conn.pageRoute));
      } catch (err) {
        handlerPromise = Promise.reject(err);
      }
      void handlerPromise
        .then(() => {
          conn.onHandlerSettled();
        })
        .catch(() => {
          conn.onHandlerSettled();
        });
      return { matched: true };
    }

    const conn = this.connections.get(id);
    if (!conn) {
      return action === 'pull' ? [] : null;
    }

    if (action === 'pull') {
      const events = await conn.pullEvents();
      if (events.some((e) => e.type === 'close')) {
        this.connections.delete(id);
      }
      return events;
    }

    if (action === 'send') {
      const kind = payload?.kind === 'binary' ? 'binary' : 'text';
      const data = typeof payload?.data === 'string' ? payload.data : '';
      conn.handlePageMessage(kind, data);
      return null;
    }

    if (action === 'close') {
      const code = typeof payload?.code === 'number' ? payload.code : undefined;
      const reason = typeof payload?.reason === 'string' ? payload.reason : undefined;
      conn.handlePageClose(code, reason);
      return null;
    }

    return null;
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    for (const conn of this.connections.values()) {
      conn.dispose();
    }
    this.connections.clear();
  }
}

/**
 * Injected into pages via `addInitScript` (and evaluated immediately on already-loaded pages)
 * to intercept `window.WebSocket` on both Chromium and WebKit.
 */
export const WS_ROUTE_INIT_SCRIPT = `(() => {
  if (globalThis.__prWsRouteInstalled) return;
  globalThis.__prWsRouteInstalled = true;

  const NativeWebSocket = globalThis.WebSocket;
  if (typeof NativeWebSocket !== 'function') return;

  const BINDING = ${JSON.stringify(WS_ROUTE_BINDING_NAME)};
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

  class RoutedWebSocket extends EventTarget {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url, protocols) {
      super();
      const resolved = resolveWsUrl(url);
      const protocolList = normalizeProtocols(protocols);

      this._id = 'ws_' + (nextId++) + '_' + Math.random().toString(36).slice(2, 8);
      this._rawUrl = url;
      this._rawProtocols = protocols;
      this._url = resolved.href;
      this._origin = resolved.origin;
      this._readyState = RoutedWebSocket.CONNECTING;
      this._protocol = '';
      this._extensions = '';
      this._binaryType = 'blob';
      this._bufferedAmount = 0;

      this._native = null;
      this._mode = 'pending'; // 'pending' | 'intercepted' | 'passthrough'
      this._pendingClose = null;
      this._sendChain = Promise.resolve();

      this._handlers = { open: null, message: null, error: null, close: null };
      this._wrappers = { open: null, message: null, error: null, close: null };

      void bridgeCall('open', {
        id: this._id,
        url: this._url,
        protocols: protocolList,
      }).then((res) => {
        if (res && res.matched) {
          this._mode = 'intercepted';
          if (this._pendingClose) {
            const pc = this._pendingClose;
            this._pendingClose = null;
            this._sendCloseToNode(pc.code, pc.reason);
          }
          void this._runPullLoop();
        } else {
          this._switchToPassthrough();
        }
      }, () => {
        this._switchToPassthrough();
      });
    }

    get url() { return this._native ? this._native.url : this._url; }
    get readyState() { return this._native ? this._native.readyState : this._readyState; }
    get protocol() { return this._native ? this._native.protocol : this._protocol; }
    get extensions() { return this._native ? this._native.extensions : this._extensions; }
    get bufferedAmount() { return this._native ? this._native.bufferedAmount : this._bufferedAmount; }

    get binaryType() { return this._native ? this._native.binaryType : this._binaryType; }
    set binaryType(val) {
      if (val !== 'blob' && val !== 'arraybuffer') return;
      this._binaryType = val;
      if (this._native) this._native.binaryType = val;
    }

    _getHandler(type) { return this._handlers[type]; }
    _setHandler(type, fn) {
      if (this._wrappers[type]) {
        this.removeEventListener(type, this._wrappers[type]);
        this._wrappers[type] = null;
      }
      if (typeof fn === 'function') {
        this._handlers[type] = fn;
        const wrapper = (ev) => fn.call(this, ev);
        this._wrappers[type] = wrapper;
        this.addEventListener(type, wrapper);
      } else {
        this._handlers[type] = null;
      }
    }

    get onopen() { return this._getHandler('open'); }
    set onopen(fn) { this._setHandler('open', fn); }
    get onmessage() { return this._getHandler('message'); }
    set onmessage(fn) { this._setHandler('message', fn); }
    get onerror() { return this._getHandler('error'); }
    set onerror(fn) { this._setHandler('error', fn); }
    get onclose() { return this._getHandler('close'); }
    set onclose(fn) { this._setHandler('close', fn); }

    _switchToPassthrough() {
      if (this._mode !== 'pending') return;
      this._mode = 'passthrough';
      let native;
      try {
        native = this._rawProtocols !== undefined
          ? new NativeWebSocket(this._rawUrl, this._rawProtocols)
          : new NativeWebSocket(this._rawUrl);
      } catch (err) {
        this._readyState = RoutedWebSocket.CLOSED;
        this.dispatchEvent(new Event('error'));
        this.dispatchEvent(new CloseEvent('close', { code: 1006, reason: '', wasClean: false }));
        return;
      }
      this._native = native;
      native.binaryType = this._binaryType;

      native.addEventListener('open', () => {
        this._readyState = native.readyState;
        this._protocol = native.protocol;
        this._extensions = native.extensions;
        this.dispatchEvent(new Event('open'));
      });
      native.addEventListener('message', (e) => {
        this.dispatchEvent(new MessageEvent('message', {
          data: e.data,
          origin: e.origin,
          lastEventId: e.lastEventId,
        }));
      });
      native.addEventListener('error', () => {
        this._readyState = native.readyState;
        this.dispatchEvent(new Event('error'));
      });
      native.addEventListener('close', (e) => {
        this._readyState = native.readyState;
        this.dispatchEvent(new CloseEvent('close', {
          code: e.code,
          reason: e.reason,
          wasClean: e.wasClean,
        }));
      });

      if (this._pendingClose) {
        const pc = this._pendingClose;
        this._pendingClose = null;
        if (pc.code !== undefined) native.close(pc.code, pc.reason);
        else native.close();
      }
    }

    async _runPullLoop() {
      while (this._readyState !== RoutedWebSocket.CLOSED) {
        let events;
        try {
          events = await bridgeCall('pull', { id: this._id });
        } catch {
          break;
        }
        if (!Array.isArray(events)) break;
        for (const ev of events) {
          if (!ev || typeof ev !== 'object') continue;
          if (ev.type === 'open') {
            if (this._readyState === RoutedWebSocket.CONNECTING) {
              this._readyState = RoutedWebSocket.OPEN;
              this._protocol = ev.protocol || '';
              this._extensions = ev.extensions || '';
              this.dispatchEvent(new Event('open'));
            }
          } else if (ev.type === 'message') {
            if (this._readyState === RoutedWebSocket.CLOSED) continue;
            let data;
            if (ev.kind === 'binary') {
              const bytes = base64ToBytes(ev.data || '');
              data = this._binaryType === 'arraybuffer'
                ? bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength)
                : new Blob([bytes]);
            } else {
              data = ev.data ?? '';
            }
            this.dispatchEvent(new MessageEvent('message', { data, origin: this._origin }));
          } else if (ev.type === 'error') {
            this.dispatchEvent(new Event('error'));
          } else if (ev.type === 'close') {
            if (this._readyState !== RoutedWebSocket.CLOSED) {
              this._readyState = RoutedWebSocket.CLOSED;
              this.dispatchEvent(new CloseEvent('close', {
                code: typeof ev.code === 'number' ? ev.code : 1005,
                reason: typeof ev.reason === 'string' ? ev.reason : '',
                wasClean: ev.wasClean !== false,
              }));
            }
            return;
          }
        }
      }
    }

    _sendCloseToNode(code, reason) {
      this._sendChain = this._sendChain.then(() =>
        bridgeCall('close', {
          id: this._id,
          code: code !== undefined ? code : 1000,
          reason: reason !== undefined ? String(reason) : '',
        })
      ).catch(() => {});
    }

    send(data) {
      if (this._native) {
        return this._native.send(data);
      }
      if (this._readyState === RoutedWebSocket.CONNECTING) {
        throw new DOMException(
          "Failed to execute 'send' on 'WebSocket': Still in CONNECTING state.",
          'InvalidStateError'
        );
      }
      if (this._readyState === RoutedWebSocket.CLOSING || this._readyState === RoutedWebSocket.CLOSED) {
        return;
      }

      if (typeof data === 'string') {
        this._sendChain = this._sendChain.then(() =>
          bridgeCall('send', { id: this._id, kind: 'text', data })
        ).catch(() => {});
      } else if (data instanceof ArrayBuffer) {
        const b64 = bytesToBase64(new Uint8Array(data));
        this._sendChain = this._sendChain.then(() =>
          bridgeCall('send', { id: this._id, kind: 'binary', data: b64 })
        ).catch(() => {});
      } else if (ArrayBuffer.isView(data)) {
        const b64 = bytesToBase64(new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
        this._sendChain = this._sendChain.then(() =>
          bridgeCall('send', { id: this._id, kind: 'binary', data: b64 })
        ).catch(() => {});
      } else if (typeof Blob !== 'undefined' && data instanceof Blob) {
        this._sendChain = this._sendChain.then(async () => {
          const buf = await data.arrayBuffer();
          const b64 = bytesToBase64(new Uint8Array(buf));
          await bridgeCall('send', { id: this._id, kind: 'binary', data: b64 });
        }).catch(() => {});
      } else {
        const str = String(data);
        this._sendChain = this._sendChain.then(() =>
          bridgeCall('send', { id: this._id, kind: 'text', data: str })
        ).catch(() => {});
      }
    }

    close(code, reason) {
      if (this._native) {
        if (code !== undefined) return this._native.close(code, reason);
        return this._native.close();
      }
      if (code !== undefined) {
        if (typeof code !== 'number' || (code !== 1000 && (code < 3000 || code > 4999))) {
          throw new DOMException(
            "Failed to execute 'close' on 'WebSocket': The code must be either 1000, or between 3000 and 4999.",
            'InvalidAccessError'
          );
        }
      }
      if (this._readyState === RoutedWebSocket.CLOSING || this._readyState === RoutedWebSocket.CLOSED) {
        return;
      }
      this._readyState = RoutedWebSocket.CLOSING;
      if (this._mode === 'pending') {
        this._pendingClose = { code, reason };
      } else {
        this._sendCloseToNode(code, reason);
      }
    }
  }

  Object.defineProperty(RoutedWebSocket.prototype, 'CONNECTING', { value: 0 });
  Object.defineProperty(RoutedWebSocket.prototype, 'OPEN', { value: 1 });
  Object.defineProperty(RoutedWebSocket.prototype, 'CLOSING', { value: 2 });
  Object.defineProperty(RoutedWebSocket.prototype, 'CLOSED', { value: 3 });

  globalThis.WebSocket = RoutedWebSocket;
})();`;
