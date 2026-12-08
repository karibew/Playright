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

export interface RpcResponseEnvelope {
  protocol_version: number;
  request_id: number;
  session_id: string;
  status: 'ok' | 'error';
  elapsed_ms: number;
  data?: { kind: string; payload?: unknown };
  telemetry_delta?: { events: TelemetryEventPayload[]; total_dropped: number };
  error?: RpcErrorPayload;
}

export class PlayRightRpcError extends Error {
  code: string;
  expected?: string;
  actual?: string;
  snapshotPath?: string;
  nearMatches?: Array<{ ref_id: number; role: string; name: string }>;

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

interface PendingCall {
  resolve: (resp: RpcResponseEnvelope) => void;
  reject: (err: Error) => void;
}

export class DaemonSocketClient {
  private socketPath: string;
  private socket: net.Socket | null = null;
  private buffer: Buffer = Buffer.alloc(0);
  private nextReqId = 1;
  private pending = new Map<number, PendingCall>();
  private connecting: Promise<void> | null = null;
  private closed = false;

  constructor(socketPath: string) {
    this.socketPath = socketPath;
  }

  private rejectAllPending(err: Error): void {
    for (const item of this.pending.values()) {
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
      this.buffer = Buffer.alloc(0);
      const sock = net.createConnection({ path: this.socketPath }, () => {
        // Negotiate UTF-8 JSON framing ('J' = 0x4A)
        sock.write(Buffer.from([0x4a]));
        this.socket = sock;
        settled = true;
        resolve();
      });
      sock.on('error', (err) => {
        if (!settled) {
          settled = true;
          reject(err);
        }
        this.rejectAllPending(err instanceof Error ? err : new Error(String(err)));
      });
      sock.on('data', (chunk: Buffer) => this.onData(chunk));
      sock.on('close', () => {
        this.buffer = Buffer.alloc(0);
        if (this.socket === sock) {
          this.socket = null;
        }
        if (!settled) {
          settled = true;
          reject(new Error('playrightd socket closed before handshake'));
        }
        this.rejectAllPending(new Error('playrightd socket closed unexpectedly'));
      });
    }).finally(() => {
      this.connecting = null;
    });

    return this.connecting;
  }

  private onData(chunk: Buffer): void {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    while (this.buffer.length >= 4) {
      const frameLen = this.buffer.readUInt32LE(0);
      if (this.buffer.length < 4 + frameLen) break;
      const payload = this.buffer.subarray(4, 4 + frameLen).toString('utf8');
      this.buffer = this.buffer.subarray(4 + frameLen);
      let resp: RpcResponseEnvelope;
      try {
        resp = JSON.parse(payload) as RpcResponseEnvelope;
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

  async send(
    sessionId: string,
    cmdType: string,
    args?: unknown
  ): Promise<RpcResponseEnvelope> {
    if (this.closed) {
      throw new Error('DaemonSocketClient is closed');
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
      command: args !== undefined ? { type: cmdType, args } : { type: cmdType },
    };
    const jsonBytes = Buffer.from(JSON.stringify(req), 'utf8');
    const lenBuf = Buffer.allocUnsafe(4);
    lenBuf.writeUInt32LE(jsonBytes.length, 0);

    const resp = await new Promise<RpcResponseEnvelope>((resolve, reject) => {
      if (this.closed || !this.socket || this.socket.destroyed) {
        reject(new Error('playrightd socket is closed'));
        return;
      }
      this.pending.set(reqId, { resolve, reject });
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

    if (resp.status === 'error' && resp.error) {
      throw new PlayRightRpcError(resp.error);
    }
    return resp;
  }

  close(): void {
    this.closed = true;
    this.buffer = Buffer.alloc(0);
    this.rejectAllPending(new Error('DaemonSocketClient closed'));
    if (this.socket && !this.socket.destroyed) {
      this.socket.end();
      this.socket.destroy();
    }
    this.socket = null;
  }
}
