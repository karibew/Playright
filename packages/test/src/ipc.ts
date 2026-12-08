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
  private pending: PendingCall[] = [];
  private queue: Promise<void> = Promise.resolve();

  constructor(socketPath: string) {
    this.socketPath = socketPath;
  }

  async connect(): Promise<void> {
    if (this.socket && !this.socket.destroyed) return;
    await new Promise<void>((resolve, reject) => {
      const sock = net.createConnection({ path: this.socketPath }, () => {
        // Negotiate UTF-8 JSON framing ('J' = 0x4A)
        sock.write(Buffer.from([0x4a]));
        this.socket = sock;
        resolve();
      });
      sock.once('error', (err) => reject(err));
      sock.on('data', (chunk: Buffer) => this.onData(chunk));
      sock.on('close', () => {
        while (this.pending.length > 0) {
          const item = this.pending.shift();
          item?.reject(new Error('playrightd socket closed unexpectedly'));
        }
      });
    });
  }

  private onData(chunk: Buffer): void {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    while (this.buffer.length >= 4) {
      const frameLen = this.buffer.readUInt32LE(0);
      if (this.buffer.length < 4 + frameLen) break;
      const payload = this.buffer.subarray(4, 4 + frameLen).toString('utf8');
      this.buffer = this.buffer.subarray(4 + frameLen);
      const item = this.pending.shift();
      if (item) {
        try {
          item.resolve(JSON.parse(payload) as RpcResponseEnvelope);
        } catch (err) {
          item.reject(err instanceof Error ? err : new Error(String(err)));
        }
      }
    }
  }

  async send(
    sessionId: string,
    cmdType: string,
    args?: unknown
  ): Promise<RpcResponseEnvelope> {
    await this.connect();

    const run = async (): Promise<RpcResponseEnvelope> => {
      if (!this.socket || this.socket.destroyed) {
        await this.connect();
      }
      const req = {
        protocol_version: PROTOCOL_VERSION,
        request_id: this.nextReqId++,
        session_id: sessionId,
        client_pid: process.pid,
        command: args !== undefined ? { type: cmdType, args } : { type: cmdType },
      };
      const jsonBytes = Buffer.from(JSON.stringify(req), 'utf8');
      const lenBuf = Buffer.allocUnsafe(4);
      lenBuf.writeUInt32LE(jsonBytes.length, 0);

      const resp = await new Promise<RpcResponseEnvelope>((resolve, reject) => {
        this.pending.push({ resolve, reject });
        this.socket!.write(Buffer.concat([lenBuf, jsonBytes]));
      });

      if (resp.status === 'error' && resp.error) {
        throw new PlayRightRpcError(resp.error);
      }
      return resp;
    };

    const next = this.queue.then(run, run);
    this.queue = next.then(
      () => undefined,
      () => undefined
    );
    return next;
  }

  close(): void {
    if (this.socket && !this.socket.destroyed) {
      this.socket.end();
      this.socket.destroy();
    }
    this.socket = null;
  }
}
