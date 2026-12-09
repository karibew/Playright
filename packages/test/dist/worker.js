// src/worker.ts
import fs3 from "node:fs/promises";
import path4 from "node:path";
import { pathToFileURL } from "node:url";

// src/expect.ts
import assert from "node:assert/strict";
import path3 from "node:path";

// src/ipc.ts
import net from "node:net";
var PROTOCOL_VERSION = 1;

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

class DaemonSocketClient {
  socketPath;
  socket = null;
  buffer = Buffer.alloc(0);
  nextReqId = 1;
  pending = new Map;
  connecting = null;
  closed = false;
  constructor(socketPath) {
    this.socketPath = socketPath;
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
      const sock = net.createConnection({ path: this.socketPath }, () => {
        sock.write(Buffer.from([74]));
        this.socket = sock;
        settled = true;
        resolve();
      });
      sock.on("error", (err) => {
        if (!settled) {
          settled = true;
          reject(err);
        }
        this.rejectAllPending(err instanceof Error ? err : new Error(String(err)));
      });
      sock.on("data", (chunk) => this.onData(chunk));
      sock.on("close", () => {
        this.buffer = Buffer.alloc(0);
        if (this.socket === sock) {
          this.socket = null;
        }
        if (!settled) {
          settled = true;
          reject(new Error("playrightd socket closed before handshake"));
        }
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
      if (this.buffer.length < 4 + frameLen)
        break;
      const payload = this.buffer.subarray(4, 4 + frameLen).toString("utf8");
      this.buffer = this.buffer.subarray(4 + frameLen);
      let resp;
      try {
        resp = JSON.parse(payload);
      } catch (err) {
        const parseErr = err instanceof Error ? err : new Error(String(err));
        const firstKey = this.pending.keys().next().value;
        if (firstKey !== undefined) {
          const item2 = this.pending.get(firstKey);
          this.pending.delete(firstKey);
          item2?.reject(parseErr);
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
  async send(sessionId, cmdType, args) {
    if (this.closed) {
      throw new Error("DaemonSocketClient is closed");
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
    if (resp.status === "error" && resp.error) {
      throw new PlayRightRpcError(resp.error);
    }
    return resp;
  }
  close() {
    this.closed = true;
    this.buffer = Buffer.alloc(0);
    this.rejectAllPending(new Error("DaemonSocketClient closed"));
    if (this.socket && !this.socket.destroyed) {
      this.socket.end();
      this.socket.destroy();
    }
    this.socket = null;
  }
}

// src/locator.ts
import fs from "node:fs/promises";
import path from "node:path";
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
var LOCATOR_BRAND = Symbol.for("playright.LocatorImpl");
function isLocatorLike(val) {
  return val instanceof LocatorImpl || typeof val === "object" && val !== null && val[LOCATOR_BRAND] === true;
}

class LocatorImpl {
  [LOCATOR_BRAND] = true;
  chain;
  client;
  sessionId;
  defaultTimeout;
  settleMode;
  beforeAction;
  onUrlUpdate;
  constructor(client, sessionId, steps, defaultTimeout = 5000, settleMode = "smart", beforeAction, onUrlUpdate) {
    this.client = client;
    this.sessionId = sessionId;
    this.chain = { steps };
    this.defaultTimeout = defaultTimeout;
    this.settleMode = settleMode;
    this.beforeAction = beforeAction;
    this.onUrlUpdate = onUrlUpdate;
  }
  append(step) {
    return new LocatorImpl(this.client, this.sessionId, [...this.chain.steps, step], this.defaultTimeout, this.settleMode, this.beforeAction, this.onUrlUpdate);
  }
  locator(selector, options) {
    let next = selector.startsWith("xpath=") || selector.startsWith("//") ? this.append({
      kind: "x_path",
      expression: selector.startsWith("xpath=") ? selector.slice(6) : selector
    }) : this.append({ kind: "css", selector });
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
      level: options?.level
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
    return this.append({
      kind: "test_id",
      matcher: toStringMatcher(testId, true)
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
    return this.append({ kind: "nth", index });
  }
  async runAction(action, timeout) {
    if (this.beforeAction) {
      await this.beforeAction();
    }
    const resp = await this.client.send(this.sessionId, "locator_action", {
      locator: this.chain,
      action,
      timeout_ms: timeout ?? this.defaultTimeout,
      settle_mode: this.settleMode
    });
    const payload = resp.data?.payload;
    if (payload && typeof payload.message === "string" && /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(payload.message)) {
      this.onUrlUpdate?.(payload.message);
    }
    return resp.data?.payload;
  }
  async runQuery(query, timeout) {
    const resp = await this.client.send(this.sessionId, "locator_query", {
      locator: this.chain,
      query,
      timeout_ms: timeout ?? this.defaultTimeout
    });
    return resp.data?.payload;
  }
  async click(options) {
    await this.runAction({
      action: "click",
      button: options?.button ?? "left",
      click_count: options?.clickCount ?? 1,
      force: !!options?.force
    }, options?.timeout);
  }
  async dblclick(options) {
    await this.runAction({
      action: "click",
      button: options?.button ?? "left",
      click_count: 2,
      force: !!options?.force
    }, options?.timeout);
  }
  async fill(value, options) {
    await this.runAction({ action: "fill", value }, options?.timeout);
  }
  async clear(options) {
    await this.runAction({ action: "clear" }, options?.timeout);
  }
  async press(key, options) {
    await this.runAction({ action: "press", key }, options?.timeout);
  }
  async pressSequentially(text, options) {
    await this.runAction({ action: "press_sequentially", text, delay_ms: options?.delay ?? 0 }, options?.timeout);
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
  async hover(options) {
    await this.runAction({ action: "hover", force: !!options?.force }, options?.timeout);
  }
  async focus(options) {
    await this.runAction({ action: "focus" }, options?.timeout);
  }
  async scrollIntoViewIfNeeded(options) {
    await this.runAction({ action: "scroll_into_view" }, options?.timeout);
  }
  async setInputFiles(files, options) {
    const arr = (Array.isArray(files) ? files : [files]).map((f) => {
      if (typeof f !== "string" || !f.trim()) {
        throw new Error("setInputFiles requires non-empty file path string(s)");
      }
      return path.resolve(f);
    });
    await this.runAction({ action: "set_input_files", files: arr }, options?.timeout);
  }
  async textContent(options) {
    return this.runQuery({ query: "text_content" }, options?.timeout);
  }
  async innerText(options) {
    return this.runQuery({ query: "inner_text" }, options?.timeout);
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
  async isEnabled(options) {
    return this.runQuery({ query: "is_enabled" }, options?.timeout);
  }
  async isChecked(options) {
    return this.runQuery({ query: "is_checked" }, options?.timeout);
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
    const res = await this.runQuery({
      query: "screenshot",
      full_page: !!options?.fullPage
    });
    const buf = Buffer.from(res.base64, "base64");
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, buf);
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
    return new LocatorImpl(this.frameOwner.client, this.frameOwner.sessionId, [...this.frameOwner.chain.steps, { kind: "enter_frame" }], this.frameOwner.defaultTimeout, this.frameOwner.settleMode, this.frameOwner.beforeAction, this.frameOwner.onUrlUpdate);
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

// src/page.ts
import fs2 from "node:fs/promises";
import path2 from "node:path";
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
function matchesUrlPattern(url, pattern) {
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
function toCdpFetchPattern(pattern) {
  if (pattern instanceof RegExp)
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
function normalizeFnSource(raw) {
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
    return `(${normalizeFnSource(script.toString())})(${arg !== undefined ? JSON.stringify(arg) : ""});`;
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
      return await fs2.readFile(path2.resolve(script.path), "utf8");
    }
  }
  throw new Error("addInitScript requires a function, string, or { path | content }");
}
var PAGE_BRAND = Symbol.for("playright.PageImpl");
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

class PageImpl {
  [PAGE_BRAND] = true;
  client;
  sessionId;
  baseURL;
  defaultTimeout;
  navigationTimeout;
  settleMode;
  socketPath;
  initOptions;
  ownsClient;
  isPrimary;
  currentUrl = "about:blank";
  closed = false;
  browserContext;
  routes = [];
  routeClient = null;
  routeLoopActive = false;
  dialogPollClient = null;
  dialogControlClient = null;
  dialogLoopActive = false;
  dialogEnablePromise = null;
  dialogWaiters = [];
  popupClient = null;
  popupLoopActive = false;
  popupWaiters = [];
  listeners = new Map;
  onceListeners = new Map;
  lastWaitResponseSeq = 0;
  lastWaitRequestSeq = 0;
  claimedResponseSeqs = new Set;
  claimedRequestSeqs = new Set;
  keyboard;
  mouse;
  constructor(client, socketPath, sessionId, options) {
    this.client = client;
    this.socketPath = socketPath;
    this.sessionId = sessionId;
    this.initOptions = {
      baseURL: options.baseURL,
      actionTimeout: options.actionTimeout,
      navigationTimeout: options.navigationTimeout,
      settleMode: options.settleMode
    };
    this.baseURL = options.baseURL;
    this.defaultTimeout = options.actionTimeout ?? 5000;
    this.navigationTimeout = options.navigationTimeout ?? 15000;
    this.settleMode = options.settleMode ?? "smart";
    this.ownsClient = !!options.ownsClient;
    this.isPrimary = options.isPrimary !== false;
    this.keyboard = {
      press: async (key) => {
        await this.waitDialogReady();
        const resp = await this.client.send(this.sessionId, "press", {
          key,
          snap: false,
          strict_settle: false,
          timeout_ms: this.defaultTimeout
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
      }
    };
    this.mouse = {
      move: async (x, y) => {
        await this.client.send(this.sessionId, "mouse_move", { x, y });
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
  isClosed() {
    return this.closed;
  }
  async waitDialogReady() {
    if (this.dialogEnablePromise) {
      await this.dialogEnablePromise;
    }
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
          const child = await this.browserContext.attachChildSession(payload.session_id);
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
  emit(event, ...args) {
    const onceFns = [...this.onceListeners.get(event) ?? []];
    if (onceFns.length > 0) {
      this.onceListeners.delete(event);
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
  resolveNavTimeout(override) {
    const raw = override ?? this.navigationTimeout;
    return raw === 0 ? 300000 : raw;
  }
  resolveUrl(target) {
    if (!this.baseURL)
      return target;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(target))
      return target;
    return new URL(target, this.baseURL).toString();
  }
  async goto(url, options) {
    await this.waitDialogReady();
    await this.syncTelemetryWatermark();
    const resolved = this.resolveUrl(url);
    const resp = await this.client.send(this.sessionId, "open", {
      url: resolved,
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout)
    });
    const cap = resp.data?.payload;
    if (cap?.url) {
      this.currentUrl = cap.url;
    } else {
      this.currentUrl = resolved;
    }
    return {
      url: () => this.currentUrl,
      status: () => 200,
      ok: () => true,
      headers: () => ({}),
      text: async () => this.content(),
      json: async () => JSON.parse(await this.content())
    };
  }
  async reload(options) {
    const resp = await this.client.send(this.sessionId, "navigate_history", {
      direction: "reload",
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout)
    });
    const cap = resp.data?.payload;
    if (cap?.url)
      this.currentUrl = cap.url;
    return null;
  }
  async goBack(options) {
    const resp = await this.client.send(this.sessionId, "navigate_history", {
      direction: "back",
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout)
    });
    const cap = resp.data?.payload;
    if (cap?.url)
      this.currentUrl = cap.url;
    return null;
  }
  async goForward(options) {
    const resp = await this.client.send(this.sessionId, "navigate_history", {
      direction: "forward",
      snap: false,
      strict_settle: false,
      timeout_ms: this.resolveNavTimeout(options?.timeout)
    });
    const cap = resp.data?.payload;
    if (cap?.url)
      this.currentUrl = cap.url;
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
  async setViewportSize(size) {
    await this.client.send(this.sessionId, "set_viewport", {
      width: size.width,
      height: size.height
    });
  }
  async evaluate(fn, arg) {
    await this.waitDialogReady();
    const wrapBox = typeof fn === "function" || arg !== undefined;
    const rawExpr = typeof fn === "function" ? `(${normalizeFnSource(fn.toString())})(${arg !== undefined ? JSON.stringify(arg) : ""})` : arg !== undefined ? `(${fn})(${JSON.stringify(arg)})` : fn;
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
  async addInitScript(script, arg) {
    const resolved = await resolveInitScriptSource(script, arg);
    await this.client.send(this.sessionId, "context_add_init_script", {
      script: resolved,
      page_only: true
    });
  }
  async waitForURL(url, options) {
    const timeout = this.resolveNavTimeout(options?.timeout);
    if (typeof url === "function") {
      const start = Date.now();
      while (Date.now() - start < timeout) {
        const resp2 = await this.client.send(this.sessionId, "locator_query", {
          query: { query: "page_url" }
        });
        const cur = String(resp2.data?.payload ?? "");
        this.currentUrl = cur;
        if (url(new URL(cur)))
          return;
        await this.waitForTimeout(30);
      }
      throw new Error(`waitForURL timed out after ${timeout}ms`);
    }
    const expected = url instanceof RegExp ? {
      match_kind: "regex",
      source: url.source,
      flags: url.flags.replace(/g/g, "")
    } : { match_kind: "regex", source: globToRegex(this.resolveUrl(url)).source, flags: "" };
    await this.client.send(this.sessionId, "assert_page", {
      assertion: { assert: "to_have_url", expected },
      negate: false,
      timeout_ms: timeout
    });
    const resp = await this.client.send(this.sessionId, "locator_query", {
      query: { query: "page_url" }
    });
    this.currentUrl = String(resp.data?.payload ?? this.currentUrl);
  }
  async waitForTimeout(timeout) {
    await new Promise((r) => setTimeout(r, timeout));
  }
  async waitForResponse(predicate, options) {
    const timeout = options?.timeout ?? 15000;
    const startSeq = this.lastWaitResponseSeq;
    const start = Date.now();
    while (Date.now() - start < timeout) {
      const resp = await this.client.send(this.sessionId, "get_network", {
        errors_only: false,
        clear: false,
        limit: 200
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
        const bodyPreview = k.body_preview != null ? String(k.body_preview) : "";
        const resObj = {
          url: () => reqUrl,
          status: () => status,
          ok: () => status >= 200 && status < 300,
          headers: () => ({}),
          text: async () => bodyPreview,
          json: async () => JSON.parse(bodyPreview || "null")
        };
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
    const timeout = options?.timeout ?? 15000;
    const startSeq = this.lastWaitRequestSeq;
    const start = Date.now();
    while (Date.now() - start < timeout) {
      const resp = await this.client.send(this.sessionId, "get_network", {
        errors_only: false,
        clear: false,
        limit: 200
      });
      const list = resp.data?.payload ?? [];
      for (let i = 0;i < list.length; i++) {
        const ev = list[i];
        const seq = typeof ev.seq === "number" ? ev.seq : 0;
        if (seq <= startSeq || this.claimedRequestSeqs.has(seq))
          continue;
        const k = ev.kind;
        if (k.type !== "http_request" && k.type !== "http_failure" && k.type !== "request_failed") {
          continue;
        }
        const reqUrl = String(k.url ?? "");
        if (!reqUrl)
          continue;
        const method = String(k.method ?? "GET");
        const reqObj = {
          url: () => reqUrl,
          method: () => method,
          headers: () => ({}),
          postData: () => null,
          postDataJSON: () => null,
          resourceType: () => "fetch"
        };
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
  async route(url, handler) {
    this.routes.push({
      matcher: url,
      cdpPattern: toCdpFetchPattern(url),
      handler
    });
    await this.syncFetchPatterns();
  }
  async unroute(url) {
    this.routes = this.routes.filter((r) => String(r.matcher) !== String(url));
    await this.syncFetchPatterns();
  }
  async syncFetchPatterns() {
    if (!this.routeClient) {
      this.routeClient = new DaemonSocketClient(this.socketPath);
    }
    const patterns = Array.from(new Set(this.routes.map((r) => r.cdpPattern)));
    await this.routeClient.send(this.sessionId, "set_network_routes", { patterns });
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
        const reqObj = {
          url: () => payload.url,
          method: () => payload.method,
          headers: () => payload.headers ?? {},
          postData: () => payload.post_data ?? null,
          postDataJSON: () => payload.post_data ? JSON.parse(payload.post_data) : null,
          resourceType: () => payload.resource_type
        };
        const routeObj = {
          request: () => reqObj,
          fulfill: async (opts) => {
            if (resolved)
              return;
            resolved = true;
            const headers = { ...opts?.headers ?? {} };
            let bodyBase64 = "";
            if (opts?.json !== undefined) {
              const jsonText = JSON.stringify(opts.json);
              if (!headers["content-type"] && !headers["Content-Type"]) {
                headers["content-type"] = "application/json";
              }
              bodyBase64 = Buffer.from(jsonText, "utf8").toString("base64");
            } else if (opts?.body !== undefined) {
              if (opts.contentType && !headers["content-type"] && !headers["Content-Type"]) {
                headers["content-type"] = opts.contentType;
              }
              bodyBase64 = opts.body instanceof Uint8Array ? Buffer.from(opts.body).toString("base64") : Buffer.from(opts.body, "utf8").toString("base64");
            }
            await routeClient.send(this.sessionId, "resolve_route_intercept", {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: "fulfill",
                status: opts?.status ?? 200,
                headers,
                body_base64: bodyBase64
              }
            });
          },
          abort: async (errorCode) => {
            if (resolved)
              return;
            resolved = true;
            await routeClient.send(this.sessionId, "resolve_route_intercept", {
              intercept_id: payload.intercept_id,
              resolution: {
                resolution: "abort",
                error_reason: errorCode ?? "Failed"
              }
            });
          },
          continue: async (opts) => {
            if (resolved)
              return;
            resolved = true;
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
            const matching = this.routes.filter((r) => matchesUrlPattern(payload.url, r.matcher));
            const handler = matching.at(-1)?.handler;
            if (handler) {
              await handler(routeObj, reqObj);
            }
            if (!resolved) {
              await routeObj.continue();
            }
          } catch {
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
    this.routeLoopActive = false;
    this.dialogLoopActive = false;
    this.popupLoopActive = false;
    this.dialogEnablePromise = null;
    this.dialogWaiters = [];
    this.popupWaiters = [];
    const rc = this.routeClient;
    this.routeClient = null;
    if (rc) {
      try {
        await Promise.race([
          rc.send(this.sessionId, "set_network_routes", { patterns: [] }),
          new Promise((resolve) => setTimeout(resolve, 500))
        ]);
      } catch {} finally {
        rc.close();
      }
    }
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
    const pc = this.popupClient;
    this.popupClient = null;
    pc?.close();
    if (this.ownsClient) {
      this.client.close();
    }
  }
  markClosed() {
    if (this.closed)
      return;
    this.closed = true;
    this.browserContext?.unregisterPage(this);
    this.emit("close");
  }
  async close() {
    if (this.closed)
      return;
    this.closed = true;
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
    const resp = await this.client.send(this.sessionId, "locator_query", {
      query: { query: "screenshot", full_page: !!options?.fullPage }
    });
    const res = resp.data?.payload;
    const bytes = new Uint8Array(Buffer.from(res.base64, "base64"));
    if (options?.path) {
      await fs2.mkdir(path2.dirname(options.path), { recursive: true });
      await fs2.writeFile(options.path, bytes);
    }
    return bytes;
  }
  on(event, listener) {
    const list = this.listeners.get(event) ?? [];
    list.push(listener);
    this.listeners.set(event, list);
    if (event === "dialog") {
      this.ensureDialogLoop();
    } else if (event === "popup") {
      this.ensurePopupLoop();
    }
  }
  once(event, listener) {
    const list = this.onceListeners.get(event) ?? [];
    list.push(listener);
    this.onceListeners.set(event, list);
    if (event === "dialog") {
      this.ensureDialogLoop();
    } else if (event === "popup") {
      this.ensurePopupLoop();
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
  async waitForEvent(event, options) {
    const timeout = options?.timeout ?? this.defaultTimeout;
    if (event === "dialog") {
      await this.ensureDialogLoop();
      return await new Promise((resolve, reject) => {
        let settled = false;
        const timer = setTimeout(() => {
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
          clearTimeout(timer);
          resolve(dialog);
        };
        this.dialogWaiters.push(waiter);
      });
    }
    if (event === "popup") {
      this.ensurePopupLoop();
      return await new Promise((resolve, reject) => {
        let settled = false;
        const timer = setTimeout(() => {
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
          clearTimeout(timer);
          resolve(popupPage);
        };
        this.popupWaiters.push(waiter);
      });
    }
    return await new Promise((resolve, reject) => {
      let settled = false;
      const handler = (...args) => {
        if (settled)
          return;
        settled = true;
        clearTimeout(timer);
        resolve(args.length <= 1 ? args[0] : args);
      };
      const timer = setTimeout(() => {
        if (settled)
          return;
        settled = true;
        this.off(event, handler);
        reject(new Error(`waitForEvent('${event}') timed out after ${timeout}ms`));
      }, timeout);
      this.once(event, handler);
    });
  }
  rootLocator() {
    return new LocatorImpl(this.client, this.sessionId, [], this.defaultTimeout, this.settleMode, () => this.waitDialogReady(), (u) => {
      this.currentUrl = u;
    });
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

class BrowserContextImpl {
  primaryPage;
  openPages;
  pageWaiters = [];
  constructor(page) {
    this.primaryPage = page;
    this.openPages = [page];
    page.setBrowserContext(this);
  }
  async attachChildSession(sessionId) {
    const existing = this.openPages.find((p) => p.sessionId === sessionId);
    if (existing) {
      return existing;
    }
    const childClient = new DaemonSocketClient(this.primaryPage.socketPath);
    const child = new PageImpl(childClient, this.primaryPage.socketPath, sessionId, {
      ...this.primaryPage.initOptions,
      ownsClient: true,
      isPrimary: false
    });
    child.setBrowserContext(this);
    try {
      const resp = await child.client.send(child.sessionId, "locator_query", {
        query: { query: "page_url" }
      });
      if (resp.data?.payload) {
        child.setKnownUrl(String(resp.data.payload));
      }
    } catch {}
    this.openPages.push(child);
    const waiters = [...this.pageWaiters];
    this.pageWaiters = [];
    for (const waiter of waiters) {
      waiter(child);
    }
    return child;
  }
  hasPageWaiters() {
    return this.pageWaiters.length > 0;
  }
  unregisterPage(page) {
    this.openPages = this.openPages.filter((p) => p !== page);
  }
  async newPage() {
    const resp = await this.primaryPage.client.send(this.primaryPage.sessionId, "context_new_page");
    const payload = resp.data?.payload;
    if (!payload?.session_id) {
      throw new Error("context_new_page did not return a child session_id");
    }
    const child = await this.attachChildSession(payload.session_id);
    if (this.hasPageWaiters()) {
      child.ensurePopupLoop();
    }
    return child;
  }
  pages() {
    return this.openPages.filter((p) => !p.isClosed());
  }
  async waitForEvent(event, options) {
    if (event !== "page") {
      throw new Error(`Unsupported context event '${event}'`);
    }
    const timeout = options?.timeout ?? this.primaryPage.defaultTimeout;
    return await new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        if (settled)
          return;
        settled = true;
        this.pageWaiters = this.pageWaiters.filter((w) => w !== waiter);
        reject(new Error(`context.waitForEvent('page') timed out after ${timeout}ms`));
      }, timeout);
      const waiter = (page) => {
        if (settled)
          return;
        settled = true;
        clearTimeout(timer);
        resolve(page);
      };
      this.pageWaiters.push(waiter);
      for (const p of this.openPages) {
        if (!p.isClosed()) {
          p.ensurePopupLoop();
        }
      }
    });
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
  async addInitScript(script, arg) {
    const resolved = await resolveInitScriptSource(script, arg);
    await this.primaryPage.client.send(this.primaryPage.sessionId, "context_add_init_script", {
      script: resolved,
      page_only: false
    });
  }
  async storageState(options) {
    const resp = await this.primaryPage.client.send(this.primaryPage.sessionId, "context_storage_state");
    const raw = resp.data?.payload ?? {};
    const state = {
      cookies: this.normalizeCookies(raw.cookies),
      origins: Array.isArray(raw.origins) ? raw.origins : []
    };
    if (options?.path) {
      await fs2.mkdir(path2.dirname(options.path), { recursive: true });
      await fs2.writeFile(options.path, JSON.stringify(state, null, 2));
    }
    return state;
  }
  async close() {
    this.pageWaiters = [];
    const children = this.openPages.filter((p) => p !== this.primaryPage);
    for (const child of children) {
      await child.close();
    }
    await this.primaryPage.cleanup();
    this.primaryPage.markClosed();
  }
}

class APIRequestContextImpl {
  baseURL;
  extraHeaders;
  constructor(baseURL, extraHeaders) {
    this.baseURL = baseURL;
    this.extraHeaders = extraHeaders ?? {};
  }
  async get(url, options) {
    return this.fetch(url, { ...options, method: "GET" });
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
  async fetch(url, options) {
    const resolved = this.baseURL ? new URL(url, this.baseURL).toString() : url;
    const u = new URL(resolved);
    if (options?.params) {
      for (const [k, v] of Object.entries(options.params)) {
        u.searchParams.set(k, String(v));
      }
    }
    const headers = {
      ...this.extraHeaders,
      ...options?.headers ?? {}
    };
    let body;
    if (options?.data !== undefined) {
      if (typeof options.data === "string") {
        body = options.data;
      } else {
        body = JSON.stringify(options.data);
        if (!headers["content-type"] && !headers["Content-Type"]) {
          headers["content-type"] = "application/json";
        }
      }
    }
    const res = await globalThis.fetch(u.toString(), {
      method: options?.method ?? "GET",
      headers,
      body
    });
    const textBody = await res.text();
    const hdrObj = {};
    res.headers.forEach((val, key) => {
      hdrObj[key] = val;
    });
    return {
      status: () => res.status,
      ok: () => res.ok,
      url: () => res.url,
      headers: () => hdrObj,
      text: async () => textBody,
      json: async () => JSON.parse(textBody)
    };
  }
}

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
  if (soft && ctx) {
    if (!ctx.softErrors)
      ctx.softErrors = [];
    ctx.softErrors.push(err instanceof Error ? err : new Error(String(err)));
    return;
  }
  throw err;
}
function makeLocatorAssertions(loc, negate, soft = false) {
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
      try {
        recordErrorMeta(err, loc.describe());
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
    }
  };
  return {
    get not() {
      return makeLocatorAssertions(loc, !negate, soft);
    },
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
    toHaveCount: (count, opts) => runAssert({ assert: "to_have_count", count }, opts?.timeout),
    toMatchScreenshot: (nameOrOpts, opts) => runMatchScreenshot(loc.client, loc.sessionId, loc, nameOrOpts, opts, negate, soft),
    toHaveScreenshot: (nameOrOpts, opts) => runMatchScreenshot(loc.client, loc.sessionId, loc, nameOrOpts, opts, negate, soft)
  };
}
function makePageAssertions(page, negate, soft = false) {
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
    } catch (err) {
      try {
        recordErrorMeta(err, "page");
      } catch (recorded) {
        handleSoftOrThrow(recorded, soft);
      }
    }
  };
  return {
    get not() {
      return makePageAssertions(page, !negate, soft);
    },
    toHaveURL: (urlOrRegExp, opts) => {
      const resolved = typeof urlOrRegExp === "string" && page.baseURL && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(urlOrRegExp) ? new URL(urlOrRegExp, page.baseURL).toString() : urlOrRegExp;
      return runAssert({ assert: "to_have_url", expected: toStringMatcher(resolved, true) }, opts?.timeout);
    },
    toHaveTitle: (titleOrRegExp, opts) => runAssert({
      assert: "to_have_title",
      expected: toStringMatcher(titleOrRegExp, true)
    }, opts?.timeout),
    toMatchScreenshot: (nameOrOpts, opts) => runMatchScreenshot(page.client, page.sessionId, undefined, nameOrOpts, opts, negate, soft),
    toHaveScreenshot: (nameOrOpts, opts) => runMatchScreenshot(page.client, page.sessionId, undefined, nameOrOpts, opts, negate, soft)
  };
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
  const specDir = path3.dirname(specFile);
  const specBase = path3.basename(specFile);
  const engine = ctx?.engine ?? "chromium";
  const snapshotDir = ctx?.snapshotDir ?? "__screenshots__";
  const safeName = rawName.replace(/\.(png|webp)$/i, "").replace(/[^a-zA-Z0-9._-]+/g, "-");
  const baselinePath = path3.join(specDir, snapshotDir, specBase, `${engine}-${safeName}.webp`);
  const artifactDir = ctx?.testInfo.outputDir ?? path3.join(process.cwd(), "test-results", safeName);
  const maskChains = (opts?.mask ?? []).filter((m) => isLocatorLike(m)).map((m) => m.chain);
  try {
    await client.send(sessionId, "match_screenshot", {
      locator: locator?.chain,
      baseline_path: baselinePath,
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
function makeValueAssertions(actual, negate, soft = false, inPoll = false) {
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
  return {
    get not() {
      return makeValueAssertions(actual, !negate, soft, inPoll);
    },
    toBe(expected) {
      if (!soft && !inPoll)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        if (!negate) {
          assert.strictEqual(actual, expected);
        } else {
          assert.notStrictEqual(actual, expected);
        }
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    },
    toEqual(expected) {
      if (!soft && !inPoll)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        if (!negate) {
          assert.deepEqual(actual, expected);
        } else {
          assert.notDeepEqual(actual, expected);
        }
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    },
    toStrictEqual(expected) {
      if (!soft && !inPoll)
        clearTransientErrorMeta(getActiveExpectContext());
      try {
        if (!negate) {
          assert.deepStrictEqual(actual, expected);
        } else {
          assert.notDeepStrictEqual(actual, expected);
        }
      } catch (err) {
        handleSoftOrThrow(err, soft);
      }
    },
    toContain(expected) {
      const has = typeof actual === "string" ? actual.includes(String(expected)) : Array.isArray(actual) ? actual.includes(expected) : actual instanceof Set ? actual.has(expected) : false;
      check(has, `Expected ${JSON.stringify(actual)} to contain ${JSON.stringify(expected)}`);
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
      check(Boolean(actual), `Expected ${JSON.stringify(actual)} to be truthy`);
    },
    toBeFalsy() {
      check(!actual, `Expected ${JSON.stringify(actual)} to be falsy`);
    },
    toBeNull() {
      check(actual === null, `Expected ${JSON.stringify(actual)} to be null`);
    },
    toBeUndefined() {
      check(actual === undefined, `Expected ${JSON.stringify(actual)} to be undefined`);
    },
    toBeDefined() {
      check(actual !== undefined, "Expected value to be defined");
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
    toHaveLength(len) {
      const actualLen = actual?.length;
      check(actualLen === len, `Expected length ${len}, got ${actualLen}`);
    },
    toThrow(expected) {
      if (!soft && !inPoll)
        clearTransientErrorMeta(getActiveExpectContext());
      if (typeof actual !== "function") {
        handleSoftOrThrow(new Error("expect(fn).toThrow() requires a function"), soft);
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
    }
  };
}
function makePollAssertions(fn, negate, options, soft = false) {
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
        const val = await fn();
        lastVal = val;
        const assertions = makeValueAssertions(val, negate, false, true);
        op(assertions);
        return;
      } catch (err) {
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
      await new Promise((r) => setTimeout(r, Math.min(waitMs, Math.max(1, deadline - Date.now()))));
    }
  };
  return {
    get not() {
      return makePollAssertions(fn, !negate, options, soft);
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
    toBeGreaterThan: (n) => pollRun((v) => v.toBeGreaterThan(n)),
    toBeGreaterThanOrEqual: (n) => pollRun((v) => v.toBeGreaterThanOrEqual(n)),
    toBeLessThan: (n) => pollRun((v) => v.toBeLessThan(n)),
    toBeLessThanOrEqual: (n) => pollRun((v) => v.toBeLessThanOrEqual(n)),
    toHaveLength: (len) => pollRun((v) => v.toHaveLength(len))
  };
}
function expectImpl(actual, soft = false) {
  if (isLocatorLike(actual)) {
    return makeLocatorAssertions(actual, false, soft);
  }
  if (isPageLike(actual)) {
    return makePageAssertions(actual, false, soft);
  }
  return makeValueAssertions(actual, false, soft);
}
var softExpect = Object.assign((actual) => expectImpl(actual, true), {
  poll: (fn, options) => makePollAssertions(fn, false, options, true)
});
var expect = Object.assign((actual) => expectImpl(actual, false), {
  soft: softExpect,
  poll: (fn, options) => makePollAssertions(fn, false, options)
});

// src/runner.ts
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
function callerLine() {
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
      const m = line.match(/:(\d+)(?::\d+)?\)?$/);
      if (m)
        return parseInt(m[1], 10);
    }
  }
  for (let i = 1;i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line || isInternalFrame(line)) {
      continue;
    }
    const m = line.match(/:(\d+)(?::\d+)?\)?$/);
    if (m)
      return parseInt(m[1], 10);
  }
  return 1;
}
function buildTestFn(customFixtures, mode = {}) {
  const register = (titleOrCond, fnOrReason) => {
    const reg = getRegistry();
    const scope = topScope();
    if (typeof titleOrCond === "boolean" || titleOrCond === undefined) {
      if (titleOrCond === true) {
        throw new Error(`__PR_SKIP__:${typeof fnOrReason === "string" ? fnOrReason : ""}`);
      }
      return;
    }
    if (typeof fnOrReason !== "function") {
      throw new Error("test(title, fn) requires a test body function");
    }
    const allBeforeEach = reg.scopeStack.flatMap((s) => s.beforeEachHooks);
    const allAfterEach = [...reg.scopeStack].reverse().flatMap((s) => s.afterEachHooks);
    const allBeforeAll = reg.scopeStack.flatMap((s) => s.beforeAllHooks);
    const allAfterAll = [...reg.scopeStack].reverse().flatMap((s) => s.afterAllHooks);
    const scopeSkip = reg.scopeStack.some((s) => !!s.skip || !!s.fixme);
    const scopeFixme = reg.scopeStack.some((s) => !!s.fixme);
    const scopeOnly = reg.scopeStack.some((s) => !!s.only);
    const scopes = reg.scopeStack.map((s) => ({
      id: s.scopeId,
      beforeAllHooks: s.beforeAllHooks,
      afterAllHooks: s.afterAllHooks
    }));
    if (mode.only || scopeOnly) {
      reg.hasOnly = true;
    }
    reg.tests.push({
      id: reg.nextId++,
      title: titleOrCond,
      titlePath: [...scope.titlePath, titleOrCond],
      file: reg.currentFile,
      line: callerLine(),
      skip: !!mode.skip || !!mode.fixme || scopeSkip,
      only: !!mode.only || scopeOnly,
      fixme: !!mode.fixme || scopeFixme,
      timeoutMs: mergedTimeoutMs(),
      useOptions: mergedUseOptions(),
      customFixtures,
      beforeEachHooks: allBeforeEach,
      afterEachHooks: allAfterEach,
      beforeAllHooks: allBeforeAll,
      afterAllHooks: allAfterAll,
      scopes,
      fn: fnOrReason
    });
  };
  const fnObj = register;
  const pushDescribe = (title, body, dMode) => {
    const reg = getRegistry();
    const parent = topScope();
    if (mode.only || dMode.only) {
      reg.hasOnly = true;
    }
    reg.scopeStack.push({
      scopeId: reg.nextScopeId++,
      titlePath: [...parent.titlePath, title],
      useOptions: {},
      beforeEachHooks: [],
      afterEachHooks: [],
      beforeAllHooks: [],
      afterAllHooks: [],
      skip: !!mode.skip || !!dMode.skip,
      only: !!mode.only || !!dMode.only,
      fixme: !!mode.fixme || !!dMode.fixme
    });
    try {
      body();
    } finally {
      reg.scopeStack.pop();
    }
  };
  const describeFn = (title, body) => pushDescribe(title, body, {});
  describeFn.skip = (title, body) => pushDescribe(title, body, { skip: true });
  describeFn.only = (title, body) => pushDescribe(title, body, { only: true });
  describeFn.fixme = (title, body) => pushDescribe(title, body, { fixme: true });
  fnObj.describe = describeFn;
  fnObj.beforeAll = (fn) => {
    topScope().beforeAllHooks.push(fn);
  };
  fnObj.afterAll = (fn) => {
    topScope().afterAllHooks.push(fn);
  };
  fnObj.beforeEach = (fn) => {
    topScope().beforeEachHooks.push(fn);
  };
  fnObj.afterEach = (fn) => {
    topScope().afterEachHooks.push(fn);
  };
  fnObj.use = (options) => {
    const scope = topScope();
    scope.useOptions = { ...scope.useOptions, ...options };
  };
  fnObj.setTimeout = (ms) => {
    const setter = globalThis.__playrightSetActiveTestTimeout;
    if (setter) {
      setter(ms);
    } else {
      topScope().timeoutMs = ms;
    }
  };
  fnObj.step = async (_title, body) => {
    return await body();
  };
  fnObj.extend = (fixtures) => {
    return buildTestFn({
      ...customFixtures,
      ...fixtures
    }, mode);
  };
  if (!mode.skip) {
    fnObj.skip = buildTestFn(customFixtures, { ...mode, skip: true });
  }
  if (!mode.only) {
    fnObj.only = buildTestFn(customFixtures, { ...mode, only: true });
  }
  if (!mode.fixme) {
    fnObj.fixme = buildTestFn(customFixtures, { ...mode, fixme: true });
  }
  return fnObj;
}
var test = buildTestFn({});

// src/worker.ts
function emitEvent(ev) {
  process.stdout.write(`__PR_EVENT__:${JSON.stringify(ev)}
`);
}
function slugify(parts) {
  return parts.join("-").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 80);
}
async function runWithFixtures(t, builtin, testInfo, timeoutMs) {
  const keys = Object.keys(t.customFixtures);
  const resolved = { ...builtin };
  let idx = 0;
  let primaryError = null;
  let timer = null;
  let rejectTimeout = null;
  const timeoutRace = new Promise((_resolve, reject) => {
    rejectTimeout = reject;
  });
  timeoutRace.catch(() => {});
  const armTimer = (ms) => {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
    if (ms > 0 && Number.isFinite(ms)) {
      timer = setTimeout(() => {
        rejectTimeout?.(new Error(`Test timeout of ${ms}ms exceeded.`));
      }, ms);
    }
  };
  armTimer(timeoutMs);
  const g = globalThis;
  g.__playrightSetActiveTestTimeout = armTimer;
  const invokeNext = async () => {
    if (idx < keys.length) {
      const k = keys[idx++];
      const def = t.customFixtures[k];
      let used = false;
      try {
        await def(resolved, async (val) => {
          used = true;
          resolved[k] = val;
          await invokeNext();
        }, testInfo);
      } catch (err) {
        if (primaryError === null)
          primaryError = err;
      }
      if (!used) {
        await invokeNext();
      }
      return;
    }
    try {
      await Promise.race([
        (async () => {
          for (const hook of t.beforeEachHooks) {
            await hook(resolved, testInfo);
          }
          await t.fn(resolved, testInfo);
        })(),
        timeoutRace
      ]);
    } catch (err) {
      if (primaryError === null)
        primaryError = err;
    } finally {
      if (timer) {
        clearTimeout(timer);
        timer = null;
      }
      delete g.__playrightSetActiveTestTimeout;
      for (const hook of t.afterEachHooks) {
        try {
          await hook(resolved, testInfo);
        } catch (hookErr) {
          if (primaryError === null)
            primaryError = hookErr;
        }
      }
    }
  };
  try {
    await Promise.race([invokeNext(), timeoutRace]);
  } catch (err) {
    if (primaryError === null)
      primaryError = err;
  } finally {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
    delete g.__playrightSetActiveTestTimeout;
  }
  if (primaryError !== null) {
    throw primaryError;
  }
}
async function main() {
  const rawJob = process.env.PLAYRIGHT_WORKER_JOB;
  if (!rawJob) {
    throw new Error("PLAYRIGHT_WORKER_JOB not set");
  }
  const job = JSON.parse(rawJob);
  let config = {};
  if (job.configPath) {
    const mod = await import(pathToFileURL(job.configPath).href);
    config = mod.default ?? mod;
  }
  const client = new DaemonSocketClient(job.socketPath);
  await client.connect();
  const grepRe = job.grep ? new RegExp(job.grep) : null;
  const hookFailures = [];
  try {
    const loadedSuites = [];
    for (const file of job.specFiles) {
      const absFile = path4.resolve(file);
      const reg = resetRegistry(absFile);
      await import(`${pathToFileURL(absFile).href}?t=${Date.now()}`);
      if ((job.forbidOnly || config.forbidOnly) && (reg.hasOnly || reg.tests.some((t) => t.only))) {
        throw new Error(`forbidOnly is enabled in configuration, but test.only / describe.only was found in ${absFile}`);
      }
      loadedSuites.push({ absFile, rawFile: file, reg });
    }
    for (const { absFile, rawFile: file, reg } of loadedSuites) {
      const fileLineFilter = job.lineFilters?.[absFile] ?? job.lineFilters?.[file] ?? job.lineFilter;
      const hasOnly = reg.tests.some((t) => t.only);
      const selected = reg.tests.filter((t) => {
        if (hasOnly && !t.only)
          return false;
        if (grepRe && !grepRe.test(t.titlePath.join(" ")))
          return false;
        if (typeof fileLineFilter === "number" && Math.abs(t.line - fileLineFilter) > 3) {
          return false;
        }
        return true;
      });
      if (selected.length === 0)
        continue;
      const baseReq = new APIRequestContextImpl(config.use?.baseURL ?? job.projectUse?.baseURL, config.use?.extraHTTPHeaders);
      const activeScopes = [];
      const failedScopeErrors = new Map;
      const closeScopesDownTo = async (targetLen) => {
        while (activeScopes.length > targetLen) {
          const closing = activeScopes.pop();
          for (const h of closing.afterAllHooks) {
            try {
              await h({ request: baseReq });
            } catch (hookErr) {
              hookFailures.push(hookErr);
            }
          }
        }
      };
      try {
        for (const t of selected) {
          const useOpts = {
            ...config.use ?? {},
            ...job.projectUse ?? {},
            ...t.useOptions
          };
          const engine = job.engineOverride ?? useOpts.engine ?? "chromium";
          const projectName = job.projectName ?? engine;
          if (t.skip) {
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
          let commonLen = 0;
          while (commonLen < activeScopes.length && commonLen < t.scopes.length && activeScopes[commonLen].id === t.scopes[commonLen].id) {
            commonLen++;
          }
          await closeScopesDownTo(commonLen);
          let scopeBeforeAllErr = null;
          for (let i = 0;i < commonLen; i++) {
            if (failedScopeErrors.has(t.scopes[i].id)) {
              scopeBeforeAllErr = failedScopeErrors.get(t.scopes[i].id);
              break;
            }
          }
          for (let i = commonLen;i < t.scopes.length; i++) {
            const entering = t.scopes[i];
            activeScopes.push(entering);
            if (scopeBeforeAllErr === null) {
              for (const h of entering.beforeAllHooks) {
                try {
                  await h({ request: baseReq });
                } catch (hookErr) {
                  scopeBeforeAllErr = hookErr;
                  failedScopeErrors.set(entering.id, hookErr);
                  break;
                }
              }
            } else {
              failedScopeErrors.set(entering.id, scopeBeforeAllErr);
            }
          }
          if (scopeBeforeAllErr !== null) {
            const errMsg = scopeBeforeAllErr instanceof Error ? scopeBeforeAllErr.message : String(scopeBeforeAllErr);
            emitEvent({
              type: "test_result",
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: "failed",
              durationMs: 0,
              errorMessage: errMsg,
              telemetryEvents: []
            });
            continue;
          }
          const maxAttempts = 1 + (job.retries ?? config.retries ?? 0);
          let finalEvent = null;
          for (let attempt = 0;attempt < maxAttempts; attempt++) {
            const started = Date.now();
            const slugParts = [path4.basename(absFile, ".ts"), ...t.titlePath, projectName];
            if (attempt > 0)
              slugParts.push(`retry${attempt}`);
            const outputDir = path4.join(job.resultsDir, slugify(slugParts));
            const testInfo = {
              title: t.title,
              titlePath: t.titlePath,
              file: absFile,
              line: t.line,
              retry: attempt,
              projectName,
              project: { name: projectName },
              outputDir,
              snapshotPath: (...segments) => path4.join(path4.dirname(absFile), useOpts.snapshotDir ?? "__screenshots__", path4.basename(absFile), ...segments)
            };
            const request = new APIRequestContextImpl(useOpts.baseURL, useOpts.extraHTTPHeaders);
            const expectCtx = {
              testInfo,
              engine,
              updateSnapshots: job.updateSnapshots,
              defaultExpectTimeout: config.expect?.timeout ?? 5000,
              snapshotDir: useOpts.snapshotDir ?? "__screenshots__",
              defaultVisualOpts: config.expect?.toMatchScreenshot,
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
            let failedErr = null;
            let skippedDynamic = false;
            let failureSomPath;
            let telemetryEvents = [];
            try {
              const leaseResp = await client.send("default", "lease_test_context", {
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
                as_profile: useOpts.as
              });
              sessionId = (leaseResp.data?.payload).session_id;
              const page = new PageImpl(client, job.socketPath, sessionId, {
                baseURL: useOpts.baseURL,
                actionTimeout: useOpts.actionTimeout,
                navigationTimeout: useOpts.navigationTimeout,
                settleMode: useOpts.settleMode
              });
              context = new BrowserContextImpl(page);
              if (useOpts.storageState !== undefined) {
                const configDir = job.configPath ? path4.dirname(job.configPath) : process.cwd();
                const rawState = typeof useOpts.storageState === "string" ? JSON.parse(await fs3.readFile(path4.resolve(configDir, useOpts.storageState), "utf8")) : useOpts.storageState;
                if (Array.isArray(rawState?.cookies) && rawState.cookies.length > 0) {
                  await context.addCookies(rawState.cookies);
                }
                if (Array.isArray(rawState?.origins) && rawState.origins.length > 0) {
                  const origins = rawState.origins.filter((o) => o && typeof o.origin === "string" && Array.isArray(o.localStorage) && o.localStorage.length > 0);
                  if (origins.length > 0) {
                    await client.send(sessionId, "context_seed_storage_origins", { origins });
                  }
                }
              }
              const effectiveTimeout = t.timeoutMs ?? config.timeout ?? 30000;
              await runWithFixtures(t, { page, context, request }, testInfo, effectiveTimeout);
            } catch (err) {
              if (err instanceof Error && err.message.startsWith("__PR_SKIP__:")) {
                skippedDynamic = true;
              } else {
                failedErr = err;
              }
            } finally {
              setActiveExpectContext(null);
              if (context) {
                try {
                  await context.close();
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
                  await fs3.mkdir(outputDir, { recursive: true });
                  failureSomPath = path4.join(outputDir, "failure-som.webp");
                }
                const relResp = await client.send(sessionId, "release_test_context", {
                  capture_failure_snap: failureSomPath
                });
                telemetryEvents = relResp.data?.payload ?? [];
              } catch {}
            }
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
                telemetryEvents: []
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
                durationMs,
                telemetryEvents: []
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
              durationMs,
              errorMessage: errMsg,
              locator: expectCtx.lastFailedLocator,
              expected: expectCtx.lastExpected ?? rpcErr?.expected,
              actual: expectCtx.lastActual ?? rpcErr?.actual,
              nearMatches: expectCtx.lastNearMatches ?? rpcErr?.nearMatches,
              failureSomPath,
              diffPaths: expectCtx.lastDiffPaths,
              telemetryEvents
            };
          }
          if (finalEvent) {
            emitEvent(finalEvent);
          }
        }
      } finally {
        await closeScopesDownTo(0);
      }
    }
    if (hookFailures.length > 0) {
      throw hookFailures[0];
    }
  } finally {
    client.close();
  }
}
main().catch((err) => {
  console.error(err);
  process.exit(1);
});
