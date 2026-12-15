import crypto from 'node:crypto';
import net from 'node:net';
import tls from 'node:tls';
import type { UrlMatcher } from './frame.ts';
import type { BinaryBuffer, WebSocketRoute } from './types.ts';

export const WS_ROUTE_BINDING_NAME = '__pr_ws_route_bridge';

const WS_PROTOCOL_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
const MAX_HANDSHAKE_BYTES = 64 * 1024;
const MAX_MESSAGE_BYTES = 64 * 1024 * 1024;
const MAX_CLOSE_REASON_BYTES = 123;
const MAX_PAGE_QUEUE_EVENTS = 4096;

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

function truncateUtf8(str: string, maxBytes: number): Buffer {
  const buf = Buffer.from(str, 'utf8');
  if (buf.length <= maxBytes) return buf;
  let end = maxBytes;
  // Avoid splitting a multi-byte UTF-8 sequence (continuation bytes are 0b10xxxxxx).
  while (end > 0 && (buf[end] & 0xc0) === 0x80) {
    end--;
  }
  return buf.subarray(0, end);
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
        const safeReason = truncateUtf8(reason ?? '', MAX_CLOSE_REASON_BYTES).toString('utf8');
        ws.close(code, safeReason);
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
 * Minimal RFC 6455 client over `node:net` / `node:tls` used on Bun, when
 * `ignoreHTTPSErrors` is enabled for `wss://`, or when `globalThis.WebSocket` is absent.
 */
function createFallbackRfc6455Upstream(
  rawUrl: string,
  protocols: string[],
  cb: UpstreamCallbacks,
  ignoreHTTPSErrors = false
): UpstreamClient {
  const safeProtocols = protocols.filter((p) => WS_PROTOCOL_TOKEN_RE.test(p));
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
    ? tls.connect({
        host,
        port,
        rejectUnauthorized: !ignoreHTTPSErrors,
        ...(net.isIP(host) === 0 ? { servername: host } : {}),
      })
    : net.connect({ host, port });

  let handshakeDone = false;
  let closed = false;
  let rxBuf = Buffer.alloc(0);
  let fragOpcode: number | null = null;
  let fragChunks: Buffer[] = [];
  let fragTotalBytes = 0;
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
      const reasonBuf = truncateUtf8(reason ?? '', MAX_CLOSE_REASON_BYTES);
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
        const bigLen = rxBuf.readBigUInt64BE(2);
        if (bigLen > BigInt(MAX_MESSAGE_BYTES)) {
          cb.onError();
          finishClose(1009, 'Message too big', false);
          return;
        }
        payloadLen = Number(bigLen);
        offset = 10;
      }

      if (payloadLen > MAX_MESSAGE_BYTES) {
        cb.onError();
        finishClose(1009, 'Message too big', false);
        return;
      }

      const maskLen = masked ? 4 : 0;
      if (rxBuf.length < offset + maskLen + payloadLen) return;

      const payload = Buffer.from(rxBuf.subarray(offset + maskLen, offset + maskLen + payloadLen));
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
        fragTotalBytes += payload.length;
        if (fragTotalBytes > MAX_MESSAGE_BYTES) {
          fragOpcode = null;
          fragChunks = [];
          fragTotalBytes = 0;
          cb.onError();
          finishClose(1009, 'Message too big', false);
          return;
        }
        fragChunks.push(payload);
        if (fin) {
          const full = Buffer.concat(fragChunks);
          const op = fragOpcode;
          fragOpcode = null;
          fragChunks = [];
          fragTotalBytes = 0;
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
          fragTotalBytes = payload.length;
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
    if (safeProtocols.length > 0) {
      lines.push(`Sec-WebSocket-Protocol: ${safeProtocols.join(', ')}`);
    }
    lines.push('', '');
    socket.write(lines.join('\r\n'));
  });

  socket.on('data', (chunk: Buffer) => {
    rxBuf = rxBuf.length === 0 ? chunk : Buffer.concat([rxBuf, chunk]);
    if (!handshakeDone) {
      const idx = rxBuf.indexOf('\r\n\r\n');
      if (idx === -1) {
        if (rxBuf.length > MAX_HANDSHAKE_BYTES) {
          cb.onError();
          finishClose(1006, 'WebSocket handshake too large', false);
        }
        return;
      }
      if (idx > MAX_HANDSHAKE_BYTES) {
        cb.onError();
        finishClose(1006, 'WebSocket handshake too large', false);
        return;
      }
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
      const upgradeHdr = (headers.get('upgrade') ?? '').toLowerCase();
      const connTokens = (headers.get('connection') ?? '')
        .toLowerCase()
        .split(',')
        .map((t) => t.trim());
      if (upgradeHdr !== 'websocket' || !connTokens.includes('upgrade')) {
        cb.onError();
        finishClose(1006, 'Invalid WebSocket upgrade headers', false);
        return;
      }
      if (headers.get('sec-websocket-accept') !== expectedAccept) {
        cb.onError();
        finishClose(1006, 'Invalid Sec-WebSocket-Accept', false);
        return;
      }
      const returnedProto = headers.get('sec-websocket-protocol');
      if (returnedProto !== undefined && !safeProtocols.includes(returnedProto)) {
        cb.onError();
        finishClose(1006, 'Unexpected Sec-WebSocket-Protocol', false);
        return;
      }
      handshakeDone = true;
      cb.onOpen(
        returnedProto ?? '',
        headers.get('sec-websocket-extensions') ?? ''
      );
      while (pendingSends.length > 0 && !closed) {
        sendMessage(pendingSends.shift()!);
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
  cb: UpstreamCallbacks,
  ignoreHTTPSErrors = false
): UpstreamClient {
  // Bun's global WebSocket.protocol can return corrupted string slices after open;
  // also prefer the RFC 6455 net/tls client when ignoreHTTPSErrors is set for wss://
  // or whenever global WebSocket is absent.
  const isBun = typeof (globalThis as unknown as { Bun?: unknown }).Bun !== 'undefined';
  const needsTlsBypass = ignoreHTTPSErrors && url.toLowerCase().startsWith('wss:');
  if (
    !isBun &&
    !needsTlsBypass &&
    typeof (globalThis as unknown as { WebSocket?: unknown }).WebSocket === 'function'
  ) {
    return createNativeGlobalUpstream(url, protocols, cb);
  }
  return createFallbackRfc6455Upstream(url, protocols, cb, ignoreHTTPSErrors);
}

class WsConnection {
  readonly id: string;
  readonly url: string;
  readonly protocols: string[];
  readonly pageRoute: WebSocketRoute;
  private readonly ignoreHTTPSErrors: boolean;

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

  constructor(id: string, url: string, protocols: string[], ignoreHTTPSErrors = false) {
    this.id = id;
    this.url = url;
    this.protocols = protocols;
    this.ignoreHTTPSErrors = ignoreHTTPSErrors;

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
    if (this.pageQueue.length >= MAX_PAGE_QUEUE_EVENTS) {
      // Preserve 'open' and 'close' lifecycle events; drop oldest buffered message on overflow.
      if (event.type === 'close') {
        const openEv = this.pageQueue[0]?.type === 'open' ? this.pageQueue[0] : null;
        this.pageQueue = openEv ? [openEv, event] : [event];
      } else if (event.type === 'message') {
        const dropIdx = this.pageQueue[0]?.type === 'open' ? 1 : 0;
        if (dropIdx < this.pageQueue.length) {
          this.pageQueue.splice(dropIdx, 1);
        }
        this.pageQueue.push(event);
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
        if (this.preOpenPageQueue.length >= MAX_PAGE_QUEUE_EVENTS) {
          this.preOpenPageQueue.shift();
        }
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

    this.upstream = createUpstreamWebSocket(
      this.url,
      this.protocols,
      {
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
      },
      this.ignoreHTTPSErrors
    );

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
  private readonly ignoreHTTPSErrors: boolean;
  private readonly connections = new Map<string, WsConnection>();
  private disposed = false;

  constructor(
    getContextRoutes: () => WsRouteEntry[],
    matchesUrl: (url: string, pattern: UrlMatcher) => boolean,
    ignoreHTTPSErrors = false
  ) {
    this.getContextRoutes = getContextRoutes;
    this.matchesUrl = matchesUrl;
    this.ignoreHTTPSErrors = ignoreHTTPSErrors;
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
      if (!id) {
        return { matched: false };
      }
      const url = typeof payload?.url === 'string' ? payload.url : '';
      const rawProtocols = Array.isArray(payload?.protocols)
        ? payload.protocols.map((p) => String(p))
        : [];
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
      if (payload?.unload === true) {
        conn.dispose();
        this.connections.delete(id);
      }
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
