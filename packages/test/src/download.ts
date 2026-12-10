import fs from 'node:fs/promises';
import { createReadStream } from 'node:fs';
import path from 'node:path';
import type { Readable } from 'node:stream';
import { DaemonSocketClient, abortableDelay } from './ipc.ts';
import type { Download, Page } from './types.ts';

interface DownloadEvent {
  seq: number;
  timestamp_ms: number;
  kind: {
    type: string;
    download_id?: string;
    url?: string;
    suggested_filename?: string;
    state?: string;
    path?: string | null;
    error?: string | null;
  };
}

async function readDownloadEvents(client: DaemonSocketClient, sessionId: string): Promise<DownloadEvent[]> {
  const resp = await client.send(sessionId, 'get_downloads', { since_seq: 0 }, { privileged: true });
  const list = (resp.data?.payload ?? []) as DownloadEvent[];
  return [...list].sort((a, b) => a.seq - b.seq);
}

/**
 * A file name an untrusted page chose (`<a download>`, Content-Disposition), made safe to join
 * to a directory: its last path component (`/`, `\` and their Unicode look-alikes split), no
 * control or bidi-override characters, no leading dot (no hidden files), no trailing dot or space
 * and no Windows device name, never empty, `.` or `..`, at most 255 bytes. Playwright hands the
 * raw name out; a hostile one such as `../../.zshrc` would otherwise escape the directory of a
 * `saveAs(join(dir, name))`.
 */
export function safeDownloadName(raw: string): string {
  const parts = String(raw ?? '')
    .split(/[\\/\u2044\u2215\u29f8\uff0f\uff3c]/)
    .filter((p) => p.length > 0);
  let name = (parts[parts.length - 1] ?? '')
    // eslint-disable-next-line no-control-regex
    .replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, '')
    .trim();
  while (Buffer.byteLength(name, 'utf8') > 255) name = Array.from(name).slice(0, -1).join('');
  name = name.replace(/^\.+/, (dots) => '_'.repeat(dots.length)).replace(/[. ]+$/, '');
  if (/^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i.test(name)) name = `_${name}`;
  if (name === '' || /^_+$/.test(name)) return 'download';
  return name;
}

/** A file the page downloaded; the file is stored in the context's private download directory. */
export class DownloadImpl implements Download {
  private final: { state: string; path: string | null; error: string | null } | null = null;

  private readonly socketPath: string;
  private readonly sessionId: string;
  private readonly owner: Page;
  private readonly id: string;
  private readonly sourceUrl: string;

  constructor(
    socketPath: string,
    sessionId: string,
    owner: Page,
    id: string,
    sourceUrl: string,
    filename: string
  ) {
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.owner = owner;
    this.id = id;
    this.sourceUrl = sourceUrl;
    this.filename = safeDownloadName(filename);
  }

  private readonly filename: string;

  url(): string {
    return this.sourceUrl;
  }

  suggestedFilename(): string {
    return this.filename;
  }

  page(): Page {
    return this.owner;
  }

  /** Waits until the download completed, failed or was canceled. */
  private async finished(): Promise<{ state: string; path: string | null; error: string | null }> {
    if (this.final) return this.final;
    // No cap of its own, like Playwright: the test timeout (an abort) ends the wait, as does
    // the page closing before the download finished.
    const client = new DaemonSocketClient(this.socketPath);
    try {
      for (;;) {
        const events = await readDownloadEvents(client, this.sessionId);
        for (const ev of events) {
          if (ev.kind.download_id !== this.id) continue;
          const state = ev.kind.state ?? '';
          if (state === 'completed' || state === 'canceled' || state === 'failed') {
            this.final = { state, path: ev.kind.path ?? null, error: ev.kind.error ?? null };
            return this.final;
          }
        }
        if (this.owner.isClosed()) {
          throw new Error('Target page, context or browser has been closed');
        }
        await abortableDelay(40);
      }
    } finally {
      client.close();
    }
  }

  async path(): Promise<string> {
    const f = await this.finished();
    if (f.state !== 'completed' || !f.path) {
      throw new Error(f.error ?? `download ${f.state}`);
    }
    return f.path;
  }

  async saveAs(destination: string): Promise<void> {
    const source = await this.path();
    await fs.mkdir(path.dirname(path.resolve(destination)), { recursive: true });
    await fs.copyFile(source, destination);
  }

  async failure(): Promise<string | null> {
    const f = await this.finished();
    return f.state === 'completed' ? null : (f.error ?? f.state);
  }

  async createReadStream(): Promise<Readable | null> {
    const f = await this.finished();
    if (f.state !== 'completed' || !f.path) return null;
    return createReadStream(f.path);
  }

  async delete(): Promise<void> {
    const f = await this.finished();
    if (f.path) await fs.rm(f.path, { force: true });
  }

  async cancel(): Promise<void> {
    if (this.final) return;
    const client = new DaemonSocketClient(this.socketPath);
    try {
      await client.send(this.sessionId, 'cancel_download', { download_id: this.id });
    } catch {
      // Already finished: nothing to cancel.
    } finally {
      client.close();
    }
  }
}

/**
 * Polls a session for downloads that start after it was created and hands each new one to
 * `onDownload`. Runs only while a `download` listener or waiter exists.
 */
export class DownloadFeed {
  private client: DaemonSocketClient | null;
  private timer: ReturnType<typeof setInterval> | null = null;
  private seen = new Set<string>();
  private busy = false;
  /** Only downloads that began after the listener was registered are delivered. */
  private readonly registeredAt = Date.now();

  private readonly socketPath: string;
  private readonly sessionId: string;
  private readonly owner: Page;
  private readonly onDownload: (download: Download) => void;

  constructor(
    socketPath: string,
    sessionId: string,
    owner: Page,
    onDownload: (download: Download) => void
  ) {
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.owner = owner;
    this.onDownload = onDownload;
    this.client = new DaemonSocketClient(socketPath);
    this.timer = setInterval(() => void this.poll(), 50);
    (this.timer as { unref?: () => void }).unref?.();
    void this.poll();
  }

  private async poll(): Promise<void> {
    const client = this.client;
    if (!client || this.busy) return;
    this.busy = true;
    try {
      const events = await readDownloadEvents(client, this.sessionId);
      // The first event of each download tells when it began (by the daemon's clock, which is
      // this machine's: no snapshot is taken, so a download racing the registration is kept).
      const first = new Map<string, DownloadEvent>();
      for (const ev of events) {
        const id = ev.kind.download_id;
        if (id && !first.has(id)) first.set(id, ev);
      }
      for (const [id, ev] of first) {
        if (this.seen.has(id)) continue;
        this.seen.add(id);
        if (ev.timestamp_ms < this.registeredAt) continue;
        this.onDownload(
          new DownloadImpl(
            this.socketPath,
            this.sessionId,
            this.owner,
            id,
            ev.kind.url ?? '',
            ev.kind.suggested_filename ?? 'download'
          )
        );
      }
    } catch {
      // The session is going away.
    } finally {
      this.busy = false;
    }
  }

  stop(): void {
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    const client = this.client;
    this.client = null;
    client?.close();
  }
}
