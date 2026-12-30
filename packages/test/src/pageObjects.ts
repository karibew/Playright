import fs from 'node:fs/promises';
import path from 'node:path';
import { instrumentApi } from './apiCall.ts';
import { RemoteJSHandleImpl } from './handles.ts';
import { DaemonSocketClient, raceTestAbort, TimeoutError } from './ipc.ts';
import { serializeEvaluateArg } from './serializeArg.ts';
import {
  BROWSER_SERIALIZE_RESULT_EXPR,
  canWrapAsExpression,
  decodeEvaluateResult,
} from './evaluateCodec.ts';
import { normalizeFnSource, SimpleEventEmitter } from './utils.ts';
import type {
  Dialog,
  DialogType,
  FileChooser,
  FilePayload,
  JSHandle,
  Locator,
  Page,
  TimeoutOption,
  Video,
  WaitForEventOptions,
  Worker,
} from './types.ts';

export type EvaluateHost = {
  evaluate<R, Arg = unknown>(
    fn: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R>;
};

export class JSHandleImpl<T = unknown> extends RemoteJSHandleImpl<T> {
  constructor(page: EvaluateHost, value: T, unserializable = false, preview?: string) {
    super({
      fallbackPage: page,
      handleId: null,
      localValue: value,
      localUnserializable: unserializable,
      preview,
    });
  }
}

export class DialogImpl implements Dialog {
  private readonly controlClient: DaemonSocketClient;
  private readonly sessionId: string;
  private readonly dialogId: string;
  private readonly dialogType: DialogType;
  private readonly dialogMessage: string;
  private readonly defaultVal: string;
  private handled = false;
  private pendingOp: Promise<void> | null = null;

  constructor(
    controlClient: DaemonSocketClient,
    sessionId: string,
    payload: {
      dialog_id: string;
      dialog_type: DialogType;
      message: string;
      default_value?: string | null;
    }
  ) {
    this.controlClient = controlClient;
    this.sessionId = sessionId;
    this.dialogId = payload.dialog_id;
    this.dialogType = payload.dialog_type;
    this.dialogMessage = payload.message;
    this.defaultVal = payload.default_value ?? '';
  }

  type(): DialogType {
    return this.dialogType;
  }

  message(): string {
    return this.dialogMessage;
  }

  defaultValue(): string {
    return this.defaultVal;
  }

  isHandled(): boolean {
    return this.handled;
  }

  async waitSettled(): Promise<void> {
    if (this.pendingOp) {
      try {
        await this.pendingOp;
      } catch {
        // Ignore settlement errors
      }
    }
  }

  async accept(promptText?: string): Promise<void> {
    if (this.handled) {
      return await this.waitSettled();
    }
    this.handled = true;
    const p = this.controlClient
      .send(this.sessionId, 'resolve_dialog', {
        dialog_id: this.dialogId,
        accept: true,
        prompt_text: promptText,
      })
      .then(() => undefined);
    this.pendingOp = p;
    await p;
  }

  async dismiss(): Promise<void> {
    if (this.handled) {
      return await this.waitSettled();
    }
    this.handled = true;
    const p = this.controlClient
      .send(this.sessionId, 'resolve_dialog', {
        dialog_id: this.dialogId,
        accept: false,
      })
      .then(() => undefined);
    this.pendingOp = p;
    await p;
  }
}

export function guessFileMimeType(name: string): string {
  const ext = path.extname(name).toLowerCase();
  switch (ext) {
    case '.txt':
      return 'text/plain';
    case '.html':
    case '.htm':
      return 'text/html';
    case '.css':
      return 'text/css';
    case '.js':
    case '.mjs':
      return 'application/javascript';
    case '.json':
      return 'application/json';
    case '.png':
      return 'image/png';
    case '.jpg':
    case '.jpeg':
      return 'image/jpeg';
    case '.gif':
      return 'image/gif';
    case '.svg':
      return 'image/svg+xml';
    case '.pdf':
      return 'application/pdf';
    case '.csv':
      return 'text/csv';
    case '.xml':
      return 'application/xml';
    default:
      return 'application/octet-stream';
  }
}

export class FileChooserImpl implements FileChooser {
  private readonly controlClient: DaemonSocketClient;
  private readonly sessionId: string;
  private readonly pageRef: Page;
  private readonly chooserId: string;
  private readonly multiple: boolean;
  private readonly selector: string | null;

  constructor(
    controlClient: DaemonSocketClient,
    sessionId: string,
    pageRef: Page,
    payload: {
      chooser_id: string;
      is_multiple: boolean;
      selector?: string | null;
    }
  ) {
    this.controlClient = controlClient;
    this.sessionId = sessionId;
    this.pageRef = pageRef;
    this.chooserId = payload.chooser_id;
    this.multiple = !!payload.is_multiple;
    this.selector = payload.selector ?? null;
  }

  page(): Page {
    return this.pageRef;
  }

  element(): Locator {
    return this.selector
      ? this.pageRef.locator(this.selector)
      : this.pageRef.locator('input[type="file"]').first();
  }

  isMultiple(): boolean {
    return this.multiple;
  }

  async setFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    _options?: TimeoutOption
  ): Promise<void> {
    const list = Array.isArray(files) ? files : [files];
    if (!this.multiple && list.length > 1) {
      throw new Error('Non-multiple file input can only accept single file');
    }
    const hasPaths = list.some((f) => typeof f === 'string');
    if (hasPaths && !list.every((f) => typeof f === 'string')) {
      throw new Error('File paths cannot be mixed with buffers');
    }
    if (!hasPaths && list.length > 0) {
      const payloads = (list as FilePayload[]).map((f) => {
        if (!f || typeof f !== 'object' || typeof f.name !== 'string' || f.buffer === undefined) {
          throw new Error('setFiles expects file paths or { name, mimeType, buffer } objects');
        }
        return {
          name: f.name,
          mime_type: f.mimeType || guessFileMimeType(f.name),
          base64: Buffer.from(f.buffer).toString('base64'),
        };
      });
      await this.controlClient.send(this.sessionId, 'resolve_file_chooser', {
        chooser_id: this.chooserId,
        files: [],
        payloads,
      });
      return;
    }
    const resolvedPaths = (list as string[]).map((f) => {
      if (typeof f !== 'string' || !f.trim()) {
        throw new Error('setFiles requires non-empty file path string(s)');
      }
      return path.resolve(f);
    });
    await this.controlClient.send(this.sessionId, 'resolve_file_chooser', {
      chooser_id: this.chooserId,
      files: resolvedPaths,
      payloads: [],
    });
  }
}

export class WorkerImpl implements Worker {
  readonly workerId: string;
  private readonly workerUrl: string;
  private readonly client: DaemonSocketClient;
  private readonly sessionId: string;
  private readonly defaultTimeout: () => number;
  private readonly onListen?: () => void;
  private closed = false;
  private readonly emitter = new SimpleEventEmitter();
  private readonly activeWaitForEventCancelers = new Set<{
    event: string;
    cancel: (err: Error) => void;
    inFlight?: () => boolean;
  }>();

  constructor(
    client: DaemonSocketClient,
    sessionId: string,
    workerId: string,
    url: string,
    defaultTimeout: () => number,
    onListen?: () => void
  ) {
    this.client = client;
    this.sessionId = sessionId;
    this.workerId = workerId;
    this.workerUrl = url;
    this.defaultTimeout = defaultTimeout;
    this.onListen = onListen;
  }

  hasCloseListeners(): boolean {
    return !this.closed && this.emitter.hasListeners('close');
  }

  url(): string {
    return this.workerUrl;
  }

  async evaluate<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    if (this.closed) {
      throw new Error('worker.evaluate: Worker has been closed');
    }
    const rawExpr =
      typeof pageFunction === 'function'
        ? `(${normalizeFnSource(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''})`
        : arg !== undefined
          ? `(${pageFunction})(${serializeEvaluateArg(arg)})`
          : pageFunction;
    const wrapBox =
      typeof pageFunction === 'function' || arg !== undefined || canWrapAsExpression(rawExpr);
    const expression = wrapBox
      ? `(async () => { const __v = await (${rawExpr}); return { __pr_wire: (${BROWSER_SERIALIZE_RESULT_EXPR})(__v) }; })()`
      : rawExpr;
    const resp = await this.client.send(this.sessionId, 'eval_in_worker', {
      worker_id: this.workerId,
      expression,
      await_promise: true,
    });
    const rawPayload = resp.data?.payload;
    if (wrapBox && rawPayload && typeof rawPayload === 'object') {
      const box = rawPayload as { __pr_wire?: unknown; __pr_undef?: boolean; __pr_val?: R };
      if (typeof box.__pr_wire === 'string') {
        return decodeEvaluateResult(box.__pr_wire) as R;
      }
      if ('__pr_undef' in box) {
        return undefined as R;
      }
      if ('__pr_val' in box) {
        return box.__pr_val as R;
      }
    }
    return rawPayload as R;
  }

  async evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>> {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const val = await this.evaluate<Awaited<R>, Arg>(pageFunction as any, arg);
    return new JSHandleImpl<Awaited<R>>(this, val);
  }

  on(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  on(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  on(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.addEventListener(event, listener, false);
    if (event === 'close' && !this.closed) this.onListen?.();
    return this;
  }

  once(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  once(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  once(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.addEventListener(event, listener, true);
    if (event === 'close' && !this.closed) this.onListen?.();
    return this;
  }

  off(event: 'close', listener: (worker: Worker) => void | Promise<void>): this;
  off(event: string, listener: (...args: unknown[]) => void): this;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  off(event: string, listener: (...args: any[]) => unknown): this {
    this.emitter.removeEventListener(event, listener);
    return this;
  }

  waitForEvent(event: 'close', optionsOrPredicate?: WaitForEventOptions<Worker>): Promise<Worker>;
  waitForEvent(event: string, optionsOrPredicate?: WaitForEventOptions<unknown>): Promise<unknown>;
  async waitForEvent(
    event: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    optionsOrPredicate?: WaitForEventOptions<any>
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
  ): Promise<any> {
    const predicate =
      typeof optionsOrPredicate === 'function'
        ? optionsOrPredicate
        : optionsOrPredicate?.predicate;
    if (this.closed) {
      if (event !== 'close') {
        throw new Error('Target page, context or browser has been closed');
      }
      if (!predicate) {
        return this;
      }
      const matched = await Promise.resolve(predicate(this));
      if (matched) {
        return this;
      }
      throw new Error('Target page, context or browser has been closed');
    }
    const rawTimeout =
      typeof optionsOrPredicate === 'function' ? undefined : optionsOrPredicate?.timeout;
    const timeout = rawTimeout ?? this.defaultTimeout();
    return await raceTestAbort(
      new Promise<unknown>((resolve, reject) => {
        let settled = false;
        let predicateInFlight = false;
        let cancelerEntry: {
          event: string;
          cancel: (err: Error) => void;
          inFlight?: () => boolean;
        } | null = null;
        const finish = (val: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (cancelerEntry) this.activeWaitForEventCancelers.delete(cancelerEntry);
          this.off(event, handler);
          resolve(val);
        };
        const fail = (err: unknown) => {
          if (settled) return;
          settled = true;
          if (timer) clearTimeout(timer);
          if (cancelerEntry) this.activeWaitForEventCancelers.delete(cancelerEntry);
          this.off(event, handler);
          reject(err);
        };
        const handler = (...args: unknown[]) => {
          if (settled) return;
          const val = args.length <= 1 ? args[0] : args;
          if (!predicate) {
            finish(val);
            return;
          }
          try {
            const res = predicate(val);
            if (res && typeof (res as PromiseLike<unknown>).then === 'function') {
              predicateInFlight = true;
              Promise.resolve(res)
                .then((matched) => {
                  predicateInFlight = false;
                  if (matched) finish(val);
                  else if (event === 'close' && this.closed) {
                    fail(new Error('Target page, context or browser has been closed'));
                  }
                })
                .catch((err) => {
                  predicateInFlight = false;
                  fail(err);
                });
            } else if (res) {
              finish(val);
            }
          } catch (err) {
            fail(err);
          }
        };
        const timer =
          timeout === 0
            ? null
            : setTimeout(() => {
                fail(new TimeoutError(`worker.waitForEvent('${event}') timed out after ${timeout}ms`));
              }, timeout);
        cancelerEntry = { event, cancel: fail, inFlight: () => predicateInFlight };
        this.activeWaitForEventCancelers.add(cancelerEntry);
        this.on(event, handler);
      })
    );
  }

  markClosed(): void {
    if (this.closed) return;
    this.closed = true;
    const cancelWaiters = (includeClose: boolean) => {
      if (this.activeWaitForEventCancelers.size === 0) return;
      const closedErr = new Error('Target page, context or browser has been closed');
      for (const entry of [...this.activeWaitForEventCancelers]) {
        if (!includeClose && entry.event === 'close') continue;
        if (includeClose && entry.event === 'close' && entry.inFlight?.()) continue;
        this.activeWaitForEventCancelers.delete(entry);
        entry.cancel(closedErr);
      }
    };
    cancelWaiters(false);
    this.emitter.emitEvent('close', [this]);
    cancelWaiters(true);
    this.emitter.clearAll();
  }
}

export class VideoImpl implements Video {
  private finalizedPath: string | null = null;
  private deleted = false;
  private resolveFinalized!: (p: string) => void;
  private rejectFinalized!: (err: Error) => void;
  private readonly finalizedPromise: Promise<string>;
  readonly targetPath: string;

  constructor(targetPath: string) {
    this.targetPath = path.resolve(targetPath);
    this.finalizedPromise = new Promise<string>((resolve, reject) => {
      this.resolveFinalized = resolve;
      this.rejectFinalized = reject;
    });
    this.finalizedPromise.catch(() => {});
  }

  markFinalized(actualPath: string): void {
    if (this.finalizedPath !== null) return;
    this.finalizedPath = path.resolve(actualPath);
    this.resolveFinalized(this.finalizedPath);
  }

  markFailed(err: Error): void {
    if (this.finalizedPath !== null) return;
    this.rejectFinalized(err);
  }

  isFinalized(): boolean {
    return this.finalizedPath !== null;
  }

  async path(): Promise<string> {
    return this.finalizedPath ?? this.targetPath;
  }

  async saveAs(targetPath: string): Promise<void> {
    const src = await this.finalizedPromise;
    const dest = path.resolve(targetPath);
    await fs.mkdir(path.dirname(dest), { recursive: true });
    await fs.copyFile(src, dest);
  }

  async delete(): Promise<void> {
    const src = await this.finalizedPromise;
    if (this.deleted) return;
    this.deleted = true;
    try {
      await fs.unlink(src);
    } catch (err) {
      if ((err as NodeJS.ErrnoException)?.code !== 'ENOENT') {
        throw err;
      }
    }
  }
}

instrumentApi(VideoImpl.prototype, 'video', undefined, [
  'markFinalized',
  'markFailed',
  'isFinalized',
]);
