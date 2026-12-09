import AppKit
import Carbon.HIToolbox
import CoreGraphics
import Darwin
import Foundation
import WebKit

private let kShmSlotCount = 4
private let kShmSlotBytes = 32 * 1024 * 1024 // 32 MB per slot (handles 4K/Retina full-page captures)

// MARK: - POSIX Shared Memory Frame Ring

final class ShmRing {
    struct Slot {
        let name: String
        let ptr: UnsafeMutableRawPointer
    }

    private var slots: [Slot] = []
    private var cursor: Int = 0
    private let srgbSpace = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()

    init(prefix: String) throws {
        for i in 0..<kShmSlotCount {
            let name = "\(prefix)_\(i)"
            _ = pr_shm_unlink(name)
            let fd = pr_shm_open(name, O_CREAT | O_EXCL | O_RDWR, 0o600)
            if fd < 0 {
                let err = errno
                cleanup()
                throw NSError(
                    domain: "ShmRing",
                    code: Int(err),
                    userInfo: [NSLocalizedDescriptionKey: "shm_open(\(name)) failed with errno=\(err)"]
                )
            }
            if ftruncate(fd, off_t(kShmSlotBytes)) != 0 {
                let err = errno
                close(fd)
                _ = pr_shm_unlink(name)
                cleanup()
                throw NSError(
                    domain: "ShmRing",
                    code: Int(err),
                    userInfo: [NSLocalizedDescriptionKey: "ftruncate(\(name)) failed with errno=\(err)"]
                )
            }
            let ptrOpt = mmap(nil, kShmSlotBytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)
            close(fd)
            guard let ptr = ptrOpt, ptr != MAP_FAILED else {
                let err = errno
                _ = pr_shm_unlink(name)
                cleanup()
                throw NSError(
                    domain: "ShmRing",
                    code: Int(err),
                    userInfo: [NSLocalizedDescriptionKey: "mmap(\(name)) failed with errno=\(err)"]
                )
            }
            slots.append(Slot(name: name, ptr: ptr))
        }
    }

    deinit {
        cleanup()
    }

    func cleanup() {
        for s in slots {
            munmap(s.ptr, kShmSlotBytes)
            _ = pr_shm_unlink(s.name)
        }
        slots.removeAll()
    }

    func writeCGImage(_ cgImage: CGImage, slotIdx requestedSlot: Int?, targetWidth: Int, targetHeight: Int) throws -> (Int, String, Int, Int, Int) {
        guard !slots.isEmpty else {
            throw NSError(domain: "ShmRing", code: 1, userInfo: [NSLocalizedDescriptionKey: "shm ring uninitialized"])
        }
        let slotIdx: Int
        if let req = requestedSlot, req >= 0, req < slots.count {
            slotIdx = req
        } else {
            slotIdx = cursor
            cursor = (cursor + 1) % slots.count
        }
        let slot = slots[slotIdx]

        let w = max(1, targetWidth)
        var h = max(1, targetHeight)
        if w * h * 4 > kShmSlotBytes {
            h = max(1, kShmSlotBytes / (w * 4))
        }
        let stride = w * 4
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue

        guard let ctx = CGContext(
            data: slot.ptr,
            width: w,
            height: h,
            bitsPerComponent: 8,
            bytesPerRow: stride,
            space: srgbSpace,
            bitmapInfo: bitmapInfo
        ) else {
            throw NSError(domain: "ShmRing", code: 2, userInfo: [NSLocalizedDescriptionKey: "CGContext creation failed"])
        }

        ctx.interpolationQuality = .high
        ctx.setFillColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0)
        ctx.fill(CGRect(x: 0, y: 0, width: w, height: h))
        ctx.draw(cgImage, in: CGRect(x: 0, y: 0, width: w, height: h))
        return (slotIdx, slot.name, w, h, stride)
    }
}

// MARK: - Offscreen Host Window & Page Wrapper

final class OffscreenHostWindow: NSWindow {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
    override var isKeyWindow: Bool { true }
    override var isMainWindow: Bool { true }
}

struct PendingRouteReply {
    let interceptId: String
    let replyHandler: @MainActor (Any?, String?) -> Void
}

enum PendingDialogHandler {
    case alert(() -> Void)
    case confirm((Bool) -> Void)
    case prompt(String?, (String?) -> Void)
}

@MainActor
final class WebKitPageHost: NSObject, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler, WKScriptMessageHandlerWithReply {
    let contextId: String
    let pageId: String
    let dataStore: WKWebsiteDataStore
    let controller: WKUserContentController
    let config: WKWebViewConfiguration
    let window: OffscreenHostWindow
    let webView: WKWebView
    let playrightWorld = WKContentWorld.world(name: "playright")

    var viewportWidth: Int
    var viewportHeight: Int
    var deviceScaleFactor: Double
    var rootContextId: String
    var userInitScripts: [String] = []
    var pendingStorageOrigins: [String: [[String: String]]] = [:]
    var extraHeaders: [String: String]
    var routePatterns: [String] = []
    var inFlight: [String: String] = [:]
    var pendingUploadURLs: [URL]?
    var frozen: Bool = false
    var allowPopups: Bool = false
    var popupQueue: [(String, String)] = []
    var interceptDialogs: Bool = false
    var sawNavigationActivity: Bool = false
    /// HTTP status of the last main-frame document response (0 when it was not HTTP).
    var lastDocumentStatus: Int = 0
    var isDisposed: Bool = false

    private struct PendingEval {
        let workItem: DispatchWorkItem
        let completion: (Result<String, Error>) -> Void
    }

    private weak var server: WebKitServer?
    weak var parentHost: WebKitPageHost?
    private var navCompletion: ((Result<(String, String), Error>) -> Void)?
    private var navTimeoutWorkItem: DispatchWorkItem?
    private var nextEvalId: UInt64 = 1
    private var pendingEvals: [UInt64: PendingEval] = [:]
    private var routeCounter: UInt64 = 1
    private var pendingRoutes: [String: PendingRouteReply] = [:]
    private var dialogCounter: UInt64 = 1
    private var pendingDialogs: [String: PendingDialogHandler] = [:]
    private var eventCounter: Int = 1

    init(
        contextId: String,
        pageId: String,
        width: Int,
        height: Int,
        deviceScaleFactor: Double,
        extraHeaders: [String: String],
        server: WebKitServer,
        sharedDataStore: WKWebsiteDataStore? = nil,
        injectedConfiguration: WKWebViewConfiguration? = nil
    ) {
        self.contextId = contextId
        self.rootContextId = contextId
        self.pageId = pageId
        self.viewportWidth = max(1, width)
        self.viewportHeight = max(1, height)
        self.deviceScaleFactor = max(1.0, deviceScaleFactor)
        self.extraHeaders = extraHeaders
        self.server = server

        if let injected = injectedConfiguration {
            self.config = injected
            self.dataStore = sharedDataStore ?? injected.websiteDataStore
            let freshCtrl = WKUserContentController()
            injected.userContentController = freshCtrl
            self.controller = freshCtrl
            self.config.preferences.javaScriptCanOpenWindowsAutomatically = true
            if #available(macOS 12.3, *) {
                self.config.preferences.isElementFullscreenEnabled = false
            }
        } else {
            self.dataStore = sharedDataStore ?? WKWebsiteDataStore.nonPersistent()
            self.controller = WKUserContentController()
            self.config = WKWebViewConfiguration()
            self.config.websiteDataStore = self.dataStore
            self.config.userContentController = self.controller
            self.config.preferences.javaScriptCanOpenWindowsAutomatically = true
            if #available(macOS 12.3, *) {
                self.config.preferences.isElementFullscreenEnabled = false
            }
        }

        let headedEnv = ProcessInfo.processInfo.environment["PLAYRIGHT_HEADED"] ?? ""
        let isHeaded = headedEnv == "1" || headedEnv.lowercased() == "true"
        let rect = NSRect(x: 0, y: 0, width: self.viewportWidth, height: self.viewportHeight)
        let styleMask: NSWindow.StyleMask = isHeaded ? [.titled, .miniaturizable, .resizable] : [.borderless]
        self.window = OffscreenHostWindow(
            contentRect: rect,
            styleMask: styleMask,
            backing: .buffered,
            defer: false
        )
        self.window.isReleasedWhenClosed = false
        if isHeaded {
            self.window.isOpaque = true
            self.window.alphaValue = 1.0
            self.window.hasShadow = true
            self.window.ignoresMouseEvents = false
            self.window.level = .normal
            self.window.title = "PlayRight WebKit · \(pageId)"
            self.window.center()
            self.window.orderFrontRegardless()
        } else {
            self.window.isOpaque = false
            self.window.alphaValue = 0.0
            self.window.hasShadow = false
            self.window.ignoresMouseEvents = true
            self.window.level = NSWindow.Level(rawValue: NSWindow.Level.normal.rawValue - 1)
            self.window.collectionBehavior = [.stationary, .ignoresCycle, .transient]
            self.window.orderBack(nil)
        }

        self.webView = WKWebView(
            frame: NSRect(x: 0, y: 0, width: self.viewportWidth, height: self.viewportHeight),
            configuration: self.config
        )
        self.window.contentView = self.webView
        self.window.makeFirstResponder(self.webView)
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: self.window)
        NotificationCenter.default.post(name: NSWindow.didBecomeMainNotification, object: self.window)

        super.init()

        self.controller.add(self, contentWorld: .page, name: "prTelemetry")
        self.controller.addScriptMessageHandler(self, contentWorld: .page, name: "prRoute")
        self.webView.navigationDelegate = self
        self.webView.uiDelegate = self
        rebuildUserScripts()
    }

    func dispose() {
        isDisposed = true
        failPendingEvals(reason: "page disposed")
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 2, userInfo: [NSLocalizedDescriptionKey: "page disposed"])))
        inFlight.removeAll()
        if let parent = parentHost {
            parent.popupQueue.removeAll { $0.0 == contextId }
            parentHost = nil
        }
        abortPendingRoutes(reason: "page closed")
        clearPendingDialogs()
        controller.removeAllUserScripts()
        controller.removeScriptMessageHandler(forName: "prTelemetry", contentWorld: .page)
        controller.removeScriptMessageHandler(forName: "prRoute", contentWorld: .page)
        webView.stopLoading()
        webView.navigationDelegate = nil
        webView.uiDelegate = nil
        webView.removeFromSuperview()
        window.close()
    }

    func setViewport(width: Int, height: Int, dpr: Double) {
        self.viewportWidth = max(1, width)
        self.viewportHeight = max(1, height)
        self.deviceScaleFactor = max(1.0, dpr)
        let frame = NSRect(x: 0, y: 0, width: self.viewportWidth, height: self.viewportHeight)
        window.setContentSize(NSSize(width: self.viewportWidth, height: self.viewportHeight))
        webView.frame = frame
        window.layoutIfNeeded()
    }

    private func abortPendingRoutes(reason: String) {
        guard !pendingRoutes.isEmpty else { return }
        let drained = pendingRoutes
        pendingRoutes.removeAll()
        for (_, pending) in drained {
            pending.replyHandler(["resolution": "abort", "error_reason": reason], nil)
        }
    }

    static func isNonBlankUrl(_ raw: String?) -> Bool {
        guard let u = raw, !u.isEmpty, u != "about:blank" else { return false }
        return true
    }

    static func normalizedOrigin(_ raw: String?) -> String? {
        guard let s = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !s.isEmpty,
              let comps = URLComponents(string: s),
              let scheme = comps.scheme?.lowercased(),
              let host = comps.host?.lowercased(),
              !host.isEmpty else {
            return nil
        }
        if let port = comps.port {
            if (scheme == "http" && port == 80) || (scheme == "https" && port == 443) {
                return "\(scheme)://\(host)"
            }
            return "\(scheme)://\(host):\(port)"
        }
        return "\(scheme)://\(host)"
    }

    func addInitScript(_ script: String) {
        userInitScripts.append(script)
        rebuildUserScripts()
    }

    func updateExtraHeaders(_ headers: [String: String]) {
        extraHeaders = headers
        rebuildUserScripts()
        let hdrJson = encodeJsonString(headers) ?? "{}"
        webView.evaluateJavaScript("window.__pr_extra_headers = \(hdrJson);", in: nil, in: .page, completionHandler: nil)
    }

    func updateRoutePatterns(_ patterns: [String]) {
        routePatterns = patterns
        if patterns.isEmpty {
            for (_, pending) in pendingRoutes {
                pending.replyHandler(["resolution": "continue"], nil)
            }
            pendingRoutes.removeAll()
        }
        rebuildUserScripts()
        let patJson = encodeJsonString(patterns) ?? "[]"
        webView.evaluateJavaScript("window.__pr_set_routes && window.__pr_set_routes(\(patJson));", in: nil, in: .page, completionHandler: nil)
    }

    func rebuildUserScripts() {
        controller.removeAllUserScripts()

        // 1. Isolated PlayRight world MutationObserver for Smart Settle
        let settleScript = """
        (() => {
          if (window.__pr_bootstrapped) return;
          window.__pr_bootstrapped = true;
          window.__pr_last_mutation = performance.now();
          const touch = () => { window.__pr_last_mutation = performance.now(); };
          const start = () => {
            const target = document.documentElement || document;
            if (!target || window.__pr_observer) return;
            const obs = new MutationObserver(touch);
            obs.observe(target, { childList: true, subtree: true, attributes: true, characterData: true });
            window.__pr_observer = obs;
          };
          if (document.documentElement) start();
          else document.addEventListener('DOMContentLoaded', start, { once: true });
        })();
        """
        controller.addUserScript(WKUserScript(source: settleScript, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: playrightWorld))

        // 2. Page-world telemetry, console capture, and fetch/XHR network & route interception bridge
        let patternsJson = encodeJsonString(routePatterns) ?? "[]"
        let headersJson = encodeJsonString(extraHeaders) ?? "{}"
        let pageBridge = """
        (() => {
          if (window.__pr_page_bridge) return;
          window.__pr_page_bridge = true;
          window.__pr_extra_headers = \(headersJson);

          const postTel = (payload) => {
            try { window.webkit.messageHandlers.prTelemetry.postMessage(payload); } catch (_) {}
          };

          const compilePattern = (pat) => {
            if (!pat || pat === '*' || pat === '**') return /^.*$/;
            let out = '';
            for (let i = 0; i < pat.length; i++) {
              const ch = pat[i];
              if (ch === '*') { out += '.*'; }
              else if (ch === '?') { out += '.'; }
              else if ('/.+^$()[]{}|\\\\'.includes(ch)) { out += '\\\\' + ch; }
              else { out += ch; }
            }
            return new RegExp('^' + out + '$');
          };

          window.__pr_route_regexes = [];
          window.__pr_set_routes = (list) => {
            window.__pr_route_regexes = (Array.isArray(list) ? list : []).map(compilePattern);
          };
          window.__pr_set_routes(\(patternsJson));

          const matchesRoute = (url) => {
            for (const re of window.__pr_route_regexes) {
              re.lastIndex = 0;
              if (re.test(url)) return true;
            }
            return false;
          };

          const fmtArgs = (args) => Array.from(args).map(a => {
            if (typeof a === 'string') return a;
            if (a instanceof Error) return a.stack || a.message;
            try { return JSON.stringify(a); } catch (_) { return String(a); }
          }).join(' ');

          for (const lvl of ['error', 'warn', 'info', 'log']) {
            const orig = console[lvl] ? console[lvl].bind(console) : () => {};
            console[lvl] = function(...args) {
              postTel({ type: 'console', level: lvl, message: fmtArgs(args) });
              return orig(...args);
            };
          }

          window.addEventListener('error', (e) => {
            const msg = e.error ? (e.error.stack || e.error.message || e.message) : (e.message || 'Uncaught error');
            postTel({ type: 'uncaught_error', message: String(msg) });
          });

          window.addEventListener('unhandledrejection', (e) => {
            const r = e.reason;
            const msg = r instanceof Error ? (r.stack || r.message) : String(r ?? 'Unhandled rejection');
            postTel({ type: 'uncaught_error', message: msg });
          });

          const b64ToBytes = (b64) => {
            const bin = atob(b64);
            const arr = new Uint8Array(bin.length);
            for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
            return arr;
          };

          let reqSeq = 1;
          const origFetch = window.fetch.bind(window);
          window.fetch = async function(input, init) {
            const id = 'f-' + (reqSeq++);
            const rawUrl = typeof input === 'string' ? input : (input instanceof URL ? input.href : (input?.url || ''));
            let resolvedUrl = rawUrl;
            try { resolvedUrl = new URL(rawUrl, window.location.href).href; } catch (_) {}
            const method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();

            const hdrs = {};
            const extra = window.__pr_extra_headers || {};
            for (const [k, v] of Object.entries(extra)) hdrs[k] = String(v);
            if (input && typeof input === 'object' && input.headers && typeof input.headers.forEach === 'function') {
              input.headers.forEach((v, k) => { hdrs[k] = v; });
            }
            if (init && init.headers) {
              if (init.headers instanceof Headers) {
                init.headers.forEach((v, k) => { hdrs[k] = v; });
              } else if (Array.isArray(init.headers)) {
                for (const [k, v] of init.headers) hdrs[String(k)] = String(v);
              } else {
                for (const [k, v] of Object.entries(init.headers)) hdrs[k] = String(v);
              }
            }

            let extractPostData = (body) => {
              if (typeof body === 'string') return body;
              if (body instanceof ArrayBuffer || ArrayBuffer.isView(body)) {
                try { return new TextDecoder().decode(body); } catch (_) { return null; }
              }
              return null;
            };
            let postData = init ? extractPostData(init.body) : null;

            if (matchesRoute(resolvedUrl)) {
              let routeRes = null;
              try {
                routeRes = await window.webkit.messageHandlers.prRoute.postMessage({
                  url: resolvedUrl,
                  method,
                  headers: hdrs,
                  post_data: postData,
                  resource_type: 'fetch'
                });
              } catch (bridgeErr) {
                throw new TypeError(bridgeErr?.message || 'Route bridge failed');
              }
              if (routeRes && routeRes.resolution === 'fulfill') {
                const bytes = routeRes.body_base64 ? b64ToBytes(routeRes.body_base64) : new Uint8Array(0);
                const rHdrs = new Headers(routeRes.headers || {});
                const resp = new Response(bytes, { status: Number(routeRes.status || 200), headers: rHdrs });
                if (resp.status >= 400) {
                  const txt = routeRes.body_base64 ? new TextDecoder().decode(bytes).slice(0, 512) : null;
                  postTel({ type: 'http_failure', method, url: resolvedUrl, status: resp.status, body_preview: txt });
                } else {
                  postTel({ type: 'http_request', method, url: resolvedUrl, status: resp.status });
                }
                return resp;
              }
              if (routeRes && routeRes.resolution === 'abort') {
                postTel({ type: 'request_failed', method, url: resolvedUrl, error_text: routeRes.error_reason || 'Aborted' });
                throw new TypeError(routeRes.error_reason || 'Aborted');
              }
              if (routeRes && routeRes.resolution === 'continue') {
                const nextUrl = routeRes.url || resolvedUrl;
                const nextInit = {
                  ...(init || {}),
                  method: routeRes.method || method,
                  headers: routeRes.headers || hdrs
                };
                if (routeRes.post_data_base64) {
                  nextInit.body = b64ToBytes(routeRes.post_data_base64);
                }
                return await origFetch(nextUrl, nextInit);
              }
            }

            const finalInit = { ...(init || {}) };
            if (Object.keys(hdrs).length > 0) {
              finalInit.headers = hdrs;
            }
            postTel({ type: 'fetch_start', id, method, url: resolvedUrl });
            try {
              const resp = await origFetch(input, finalInit);
              postTel({ type: 'fetch_end', id });
              if (resp.status >= 400) {
                let preview = null;
                try { preview = (await resp.clone().text()).slice(0, 512); } catch (_) {}
                postTel({ type: 'http_failure', method, url: resolvedUrl, status: resp.status, body_preview: preview });
              } else {
                postTel({ type: 'http_request', method, url: resolvedUrl, status: resp.status });
              }
              return resp;
            } catch (err) {
              postTel({ type: 'fetch_end', id });
              postTel({ type: 'request_failed', method, url: resolvedUrl, error_text: String(err) });
              throw err;
            }
          };

          const OrigXHR = window.XMLHttpRequest;
          const origOpen = OrigXHR.prototype.open;
          const origSend = OrigXHR.prototype.send;
          const origSetReqHeader = OrigXHR.prototype.setRequestHeader;
          OrigXHR.prototype.setRequestHeader = function(name, value) {
            if (!this.__pr_req_headers) this.__pr_req_headers = {};
            this.__pr_req_headers[String(name)] = String(value);
            return origSetReqHeader.call(this, name, value);
          };
          OrigXHR.prototype.open = function(method, url, ...rest) {
            this.__pr_method = String(method || 'GET').toUpperCase();
            this.__pr_async = rest.length === 0 ? true : rest[0] !== false;
            this.__pr_req_headers = {};
            try { this.__pr_url = new URL(String(url), window.location.href).href; }
            catch (_) { this.__pr_url = String(url); }
            return origOpen.call(this, method, url, ...rest);
          };
          OrigXHR.prototype.send = function(body) {
            const id = 'x-' + (reqSeq++);
            const method = this.__pr_method || 'GET';
            const url = this.__pr_url || '';
            const extra = window.__pr_extra_headers || {};
            const reqHeaders = { ...extra, ...(this.__pr_req_headers || {}) };
            const postData = typeof body === 'string' ? body : null;

            if (this.__pr_async !== false && matchesRoute(url)) {
              const xhr = this;
              const emitEvt = (name) => {
                try { xhr.dispatchEvent(new Event(name)); } catch (_) {}
                const handler = xhr['on' + name];
                if (typeof handler === 'function') {
                  try { handler.call(xhr, new Event(name)); } catch (_) {}
                }
              };
              window.webkit.messageHandlers.prRoute.postMessage({
                url,
                method,
                headers: reqHeaders,
                post_data: postData,
                resource_type: 'xhr'
              }).then((routeRes) => {
                if (routeRes && routeRes.resolution === 'fulfill') {
                  const bytes = routeRes.body_base64 ? b64ToBytes(routeRes.body_base64) : new Uint8Array(0);
                  const txt = new TextDecoder().decode(bytes);
                  const status = Number(routeRes.status || 200);
                  const hdrObj = routeRes.headers || {};
                  const rawHeaders = Object.entries(hdrObj).map(([k, v]) => `${k}: ${v}`).join('\\r\\n');
                  let parsedResp = txt;
                  if (xhr.responseType === 'arraybuffer') parsedResp = bytes.buffer;
                  else if (xhr.responseType === 'blob') parsedResp = new Blob([bytes]);
                  else if (xhr.responseType === 'json') { try { parsedResp = JSON.parse(txt); } catch (_) { parsedResp = null; } }
                  Object.defineProperty(xhr, 'readyState', { configurable: true, value: 4 });
                  Object.defineProperty(xhr, 'status', { configurable: true, value: status });
                  Object.defineProperty(xhr, 'statusText', { configurable: true, value: String(status) });
                  Object.defineProperty(xhr, 'responseText', { configurable: true, value: txt });
                  Object.defineProperty(xhr, 'response', { configurable: true, value: parsedResp });
                  xhr.getAllResponseHeaders = () => rawHeaders;
                  xhr.getResponseHeader = (k) => {
                    const lk = String(k).toLowerCase();
                    for (const [hk, hv] of Object.entries(hdrObj)) {
                      if (hk.toLowerCase() === lk) return String(hv);
                    }
                    return null;
                  };
                  if (status >= 400) {
                    postTel({ type: 'http_failure', method, url, status, body_preview: txt.slice(0, 512) });
                  } else {
                    postTel({ type: 'http_request', method, url, status });
                  }
                  emitEvt('readystatechange');
                  emitEvt('load');
                  emitEvt('loadend');
                  return;
                }
                if (routeRes && routeRes.resolution === 'abort') {
                  postTel({ type: 'request_failed', method, url, error_text: routeRes.error_reason || 'Aborted' });
                  Object.defineProperty(xhr, 'readyState', { configurable: true, value: 4 });
                  Object.defineProperty(xhr, 'status', { configurable: true, value: 0 });
                  emitEvt('readystatechange');
                  emitEvt('error');
                  emitEvt('loadend');
                  return;
                }
                const nextUrl = routeRes?.url || url;
                const nextMethod = routeRes?.method || method;
                if (routeRes?.url || routeRes?.method) {
                  origOpen.call(xhr, nextMethod, nextUrl, true);
                }
                const merged = routeRes?.headers || reqHeaders;
                for (const [k, v] of Object.entries(merged)) {
                  if (!xhr.__pr_req_headers || !(k in xhr.__pr_req_headers) || (routeRes?.headers && k in routeRes.headers)) {
                    try { origSetReqHeader.call(xhr, k, String(v)); } catch (_) {}
                  }
                }
                const nextBody = routeRes?.post_data_base64 ? b64ToBytes(routeRes.post_data_base64) : body;
                origSend.call(xhr, nextBody);
              }).catch(() => {
                Object.defineProperty(xhr, 'readyState', { configurable: true, value: 4 });
                Object.defineProperty(xhr, 'status', { configurable: true, value: 0 });
                emitEvt('readystatechange');
                emitEvt('error');
                emitEvt('loadend');
              });
              return;
            }

            for (const [k, v] of Object.entries(extra)) {
              if (!this.__pr_req_headers || !(k in this.__pr_req_headers)) {
                try { origSetReqHeader.call(this, k, String(v)); } catch (_) {}
              }
            }
            postTel({ type: 'fetch_start', id, method, url });
            this.addEventListener('loadend', () => {
              postTel({ type: 'fetch_end', id });
              if (this.status >= 400) {
                const txt = typeof this.responseText === 'string' ? this.responseText.slice(0, 512) : null;
                postTel({ type: 'http_failure', method, url, status: this.status, body_preview: txt });
              } else if (this.status > 0) {
                postTel({ type: 'http_request', method, url, status: this.status });
              } else {
                postTel({ type: 'request_failed', method, url, error_text: 'XHR failed' });
              }
            }, { once: true });
            return origSend.call(this, body);
          };
        })();
        """
        controller.addUserScript(WKUserScript(source: pageBridge, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))

        for s in userInitScripts {
            controller.addUserScript(WKUserScript(source: s, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }

        if !pendingStorageOrigins.isEmpty, let seedJson = encodeJsonString(pendingStorageOrigins) {
            let seedJs = """
            (() => {
              try {
                const map = \(seedJson);
                const items = map[window.location.origin];
                if (Array.isArray(items)) {
                  for (const it of items) {
                    if (it && typeof it.name === 'string') {
                      window.localStorage.setItem(it.name, String(it.value ?? ''));
                    }
                  }
                }
              } catch (_) {}
            })();
            """
            controller.addUserScript(WKUserScript(source: seedJs, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
    }

    // MARK: - Navigation

    func navigate(urlStr: String, timeoutMs: Int, completion: @escaping (Result<(String, String), Error>) -> Void) {
        clearPendingDialogs()
        if urlStr == "about:blank" {
            completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded navigation"])))
            navCompletion = completion
            scheduleNavTimeout(timeoutMs)
            webView.loadHTMLString("", baseURL: nil)
            return
        }
        guard let url = URL(string: urlStr) else {
            completion(.failure(NSError(domain: "WebKitPage", code: 4, userInfo: [NSLocalizedDescriptionKey: "invalid URL: \(urlStr)"])))
            return
        }
        var req = URLRequest(url: url, timeoutInterval: max(5.0, Double(timeoutMs) / 1000.0))
        for (k, v) in extraHeaders {
            req.setValue(v, forHTTPHeaderField: k)
        }
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded navigation"])))
        inFlight.removeAll()
        navCompletion = completion
        scheduleNavTimeout(timeoutMs)
        webView.load(req)
    }

    func goBack(timeoutMs: Int, completion: @escaping (Result<(String, String), Error>) -> Void) {
        clearPendingDialogs()
        if webView.canGoBack {
            completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded"])))
            navCompletion = completion
            scheduleNavTimeout(timeoutMs)
            webView.goBack()
        } else {
            webView.evaluateJavaScript("history.back()", in: nil, in: .page) { _ in
                completion(.success((self.webView.url?.absoluteString ?? "about:blank", self.webView.title ?? "")))
            }
        }
    }

    func goForward(timeoutMs: Int, completion: @escaping (Result<(String, String), Error>) -> Void) {
        clearPendingDialogs()
        if webView.canGoForward {
            completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded"])))
            navCompletion = completion
            scheduleNavTimeout(timeoutMs)
            webView.goForward()
        } else {
            webView.evaluateJavaScript("history.forward()", in: nil, in: .page) { _ in
                completion(.success((self.webView.url?.absoluteString ?? "about:blank", self.webView.title ?? "")))
            }
        }
    }

    func reload(timeoutMs: Int, completion: @escaping (Result<(String, String), Error>) -> Void) {
        clearPendingDialogs()
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded"])))
        inFlight.removeAll()
        navCompletion = completion
        scheduleNavTimeout(timeoutMs)
        webView.reload()
    }

    private func scheduleNavTimeout(_ timeoutMs: Int) {
        navTimeoutWorkItem?.cancel()
        let item = DispatchWorkItem { [weak self] in
            self?.completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 5, userInfo: [NSLocalizedDescriptionKey: "navigation timed out"])))
        }
        navTimeoutWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(max(100, timeoutMs)), execute: item)
    }

    private func completePendingNavigation(_ result: Result<(String, String), Error>) {
        navTimeoutWorkItem?.cancel()
        navTimeoutWorkItem = nil
        guard let cb = navCompletion else { return }
        navCompletion = nil
        cb(result)
    }

    // MARK: - WKNavigationDelegate

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        if Self.isNonBlankUrl(webView.url?.absoluteString) {
            sawNavigationActivity = true
            if let origin = Self.normalizedOrigin(webView.url?.absoluteString) {
                server?.consumePendingStorageOrigin(rootContextId: rootContextId, origin: origin)
            }
        }
        inFlight.removeAll()
        abortPendingRoutes(reason: "navigation committed")
        failPendingEvals(reason: "navigation committed during JS evaluation")
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        inFlight.removeAll()
        abortPendingRoutes(reason: "WebContent process terminated")
        clearPendingDialogs()
        failPendingEvals(reason: "WebContent process terminated during JS evaluation")
        server?.emitEvent(event: "target_crashed", pageId: pageId, payload: ["reason": "WebContent process terminated"])
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 6, userInfo: [NSLocalizedDescriptionKey: "WebContent process terminated"])))
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        let finalUrl = webView.url?.absoluteString ?? "about:blank"
        if Self.isNonBlankUrl(finalUrl) {
            sawNavigationActivity = true
        }
        let title = webView.title ?? ""
        server?.emitEvent(event: "frame_navigated", pageId: pageId, payload: ["url": finalUrl])
        completePendingNavigation(.success((finalUrl, title)))
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        sawNavigationActivity = true
        completePendingNavigation(.failure(error))
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        sawNavigationActivity = true
        completePendingNavigation(.failure(error))
    }

    func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction, decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        if Self.isNonBlankUrl(navigationAction.request.url?.absoluteString) {
            sawNavigationActivity = true
        }
        if navigationAction.targetFrame == nil && !allowPopups {
            if let reqUrl = navigationAction.request.url,
               !reqUrl.absoluteString.isEmpty,
               reqUrl.absoluteString != "about:blank" {
                webView.load(navigationAction.request)
            }
            decisionHandler(.cancel)
            return
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView, decidePolicyFor navigationResponse: WKNavigationResponse, decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void) {
        if navigationResponse.isForMainFrame {
            lastDocumentStatus = (navigationResponse.response as? HTTPURLResponse)?.statusCode ?? 0
        }
        if let http = navigationResponse.response as? HTTPURLResponse, http.statusCode >= 400 {
            let url = http.url?.absoluteString ?? ""
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": [
                    "type": "http_failure",
                    "method": "GET",
                    "url": url,
                    "status": http.statusCode,
                    "body_preview": NSNull()
                ]
            ])
        }
        decisionHandler(.allow)
    }

    // MARK: - WKUIDelegate

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration, for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        if !allowPopups {
            if let reqUrl = navigationAction.request.url,
               !reqUrl.absoluteString.isEmpty,
               reqUrl.absoluteString != "about:blank" {
                webView.load(navigationAction.request)
            }
            return nil
        }
        let req = navigationAction.request
        if let child = server?.createPopupHost(parent: self, configuration: configuration) {
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(50)) { [weak child] in
                guard let c = child, !c.isDisposed, !c.sawNavigationActivity else { return }
                let curUrl = c.webView.url?.absoluteString ?? ""
                if !c.webView.isLoading && (curUrl.isEmpty || curUrl == "about:blank"),
                   let reqUrl = req.url,
                   !reqUrl.absoluteString.isEmpty,
                   reqUrl.absoluteString != "about:blank" {
                    c.webView.load(req)
                }
            }
            return child.webView
        }
        return nil
    }

    func webViewDidClose(_ webView: WKWebView) {
        server?.disposeContextRecursive(contextId: contextId)
    }

    func webView(_ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters, initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor ([URL]?) -> Void) {
        let urls = pendingUploadURLs
        pendingUploadURLs = nil
        completionHandler(urls)
    }

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String, initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor () -> Void) {
        server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
            "kind": ["type": "dialog", "dialog_type": "alert", "message": message]
        ])
        if interceptDialogs {
            let did = "wk-dlg-\(dialogCounter)"
            dialogCounter += 1
            pendingDialogs[did] = .alert(completionHandler)
            server?.emitEvent(event: "dialog_opened", pageId: pageId, payload: [
                "dialog_id": did,
                "dialog_type": "alert",
                "message": message,
                "default_value": NSNull()
            ])
        } else {
            completionHandler()
        }
    }

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String, initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor (Bool) -> Void) {
        server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
            "kind": ["type": "dialog", "dialog_type": "confirm", "message": message]
        ])
        if interceptDialogs {
            let did = "wk-dlg-\(dialogCounter)"
            dialogCounter += 1
            pendingDialogs[did] = .confirm(completionHandler)
            server?.emitEvent(event: "dialog_opened", pageId: pageId, payload: [
                "dialog_id": did,
                "dialog_type": "confirm",
                "message": message,
                "default_value": NSNull()
            ])
        } else {
            completionHandler(false)
        }
    }

    func webView(_ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String, defaultText: String?, initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor (String?) -> Void) {
        server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
            "kind": ["type": "dialog", "dialog_type": "prompt", "message": prompt]
        ])
        if interceptDialogs {
            let did = "wk-dlg-\(dialogCounter)"
            dialogCounter += 1
            pendingDialogs[did] = .prompt(defaultText, completionHandler)
            server?.emitEvent(event: "dialog_opened", pageId: pageId, payload: [
                "dialog_id": did,
                "dialog_type": "prompt",
                "message": prompt,
                "default_value": defaultText ?? NSNull()
            ])
        } else {
            completionHandler(nil)
        }
    }

    func clearPendingDialogs() {
        let items = pendingDialogs
        pendingDialogs.removeAll()
        for (_, pending) in items {
            switch pending {
            case .alert(let cb): cb()
            case .confirm(let cb): cb(false)
            case .prompt(_, let cb): cb(nil)
            }
        }
    }

    func resolveDialog(dialogId: String, accept: Bool, promptText: String?) {
        guard let pending = pendingDialogs.removeValue(forKey: dialogId) else { return }
        switch pending {
        case .alert(let cb): cb()
        case .confirm(let cb): cb(accept)
        case .prompt(let defVal, let cb):
            if accept {
                cb(promptText ?? defVal ?? "")
            } else {
                cb(nil)
            }
        }
    }

    // MARK: - WKScriptMessageHandler (Telemetry + Route Interception)

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        guard message.name == "prTelemetry", let dict = message.body as? [String: Any] else { return }
        let kindType = dict["type"] as? String ?? ""
        switch kindType {
        case "fetch_start":
            if let id = dict["id"] as? String, let method = dict["method"] as? String, let url = dict["url"] as? String {
                inFlight[id] = "\(method) \(url)"
            }
        case "fetch_end":
            if let id = dict["id"] as? String {
                inFlight.removeValue(forKey: id)
            }
        case "console":
            let lvl = dict["level"] as? String ?? "info"
            let msg = dict["message"] as? String ?? ""
            let mapped: [String: Any] = switch lvl {
            case "error": ["type": "console_error", "message": msg]
            case "warn": ["type": "console_warn", "message": msg]
            default: ["type": "console_info", "level": lvl, "message": msg]
            }
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": mapped])
        case "uncaught_error":
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": ["type": "uncaught_error", "message": dict["message"] as? String ?? "Error"]
            ])
        case "http_failure":
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": [
                    "type": "http_failure",
                    "method": dict["method"] as? String ?? "GET",
                    "url": dict["url"] as? String ?? "",
                    "status": dict["status"] as? Int ?? 500,
                    "body_preview": dict["body_preview"] ?? NSNull()
                ]
            ])
        case "http_request":
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": [
                    "type": "http_request",
                    "method": dict["method"] as? String ?? "GET",
                    "url": dict["url"] as? String ?? "",
                    "status": dict["status"] as? Int ?? 200
                ]
            ])
        case "request_failed":
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": [
                    "type": "request_failed",
                    "method": dict["method"] as? String ?? "GET",
                    "url": dict["url"] as? String ?? "",
                    "error_text": dict["error_text"] as? String ?? "failed"
                ]
            ])
        default:
            break
        }
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage, replyHandler: @escaping @MainActor (Any?, String?) -> Void) {
        guard message.name == "prRoute", let dict = message.body as? [String: Any] else {
            replyHandler(["resolution": "continue"], nil)
            return
        }
        let iid = "wk-route-\(routeCounter)"
        routeCounter += 1
        pendingRoutes[iid] = PendingRouteReply(interceptId: iid, replyHandler: replyHandler)

        let payload: [String: Any] = [
            "intercept_id": iid,
            "url": dict["url"] as? String ?? "",
            "method": dict["method"] as? String ?? "GET",
            "resource_type": dict["resource_type"] as? String ?? "fetch",
            "headers": dict["headers"] as? [String: String] ?? [:],
            "post_data": dict["post_data"] ?? NSNull()
        ]
        server?.emitEvent(event: "route_intercepted", pageId: pageId, payload: payload)
    }

    func resolveRouteIntercept(interceptId: String, resolution: [String: Any]) {
        guard let pending = pendingRoutes.removeValue(forKey: interceptId) else { return }
        pending.replyHandler(resolution, nil)
    }

    // MARK: - JavaScript Execution

    private func formatJsError(_ err: Error) -> Error {
        let ns = err as NSError
        if let msg = ns.userInfo["WKJavaScriptExceptionMessage"] as? String, !msg.isEmpty {
            let line = (ns.userInfo["WKJavaScriptExceptionLineNumber"] as? Int).map { " (line \($0))" } ?? ""
            return NSError(domain: "WebKitJS", code: ns.code, userInfo: [NSLocalizedDescriptionKey: "\(msg)\(line)"])
        }
        return err
    }

    private func isJsSyntaxError(_ err: Error) -> Bool {
        let ns = err as NSError
        let msg = (ns.userInfo["WKJavaScriptExceptionMessage"] as? String) ?? err.localizedDescription
        return msg.contains("SyntaxError")
            || msg.contains("Unexpected token")
            || msg.contains("Unexpected identifier")
            || msg.contains("Unexpected EOF")
    }

    private func completePendingEval(id: UInt64, result: Result<String, Error>) {
        guard let entry = pendingEvals.removeValue(forKey: id) else { return }
        entry.workItem.cancel()
        entry.completion(result)
    }

    private func failPendingEvals(reason: String) {
        guard !pendingEvals.isEmpty else { return }
        let snapshot = pendingEvals
        pendingEvals.removeAll()
        let err = NSError(domain: "WebKitJS", code: 2, userInfo: [NSLocalizedDescriptionKey: reason])
        for (_, entry) in snapshot {
            entry.workItem.cancel()
            entry.completion(.failure(err))
        }
    }

    func evalScript(_ script: String, awaitPromise: Bool, worldName: String, timeoutMs: Int = 20000, completion: @escaping (Result<String, Error>) -> Void) {
        let evalId = nextEvalId
        nextEvalId += 1
        let item = DispatchWorkItem { [weak self] in
            let err = NSError(domain: "WebKitJS", code: 3, userInfo: [NSLocalizedDescriptionKey: "JavaScript evaluation timed out"])
            self?.completePendingEval(id: evalId, result: .failure(err))
        }
        pendingEvals[evalId] = PendingEval(workItem: item, completion: completion)
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(max(250, timeoutMs)), execute: item)

        let finish: (Result<String, Error>) -> Void = { [weak self] res in
            self?.completePendingEval(id: evalId, result: res)
        }

        let world: WKContentWorld = (worldName == "playright") ? playrightWorld : .page
        if !awaitPromise {
            webView.evaluateJavaScript(script, in: nil, in: world) { res in
                switch res {
                case .success(let val):
                    finish(.success(serializeAnyToJson(val)))
                case .failure(let err):
                    finish(.failure(self.formatJsError(err)))
                }
            }
            return
        }

        let wrapped = "return await (\(script));"
        webView.callAsyncJavaScript(wrapped, arguments: [:], in: nil, in: world) { res in
            switch res {
            case .success(let val):
                finish(.success(serializeAnyToJson(val)))
            case .failure(let err):
                if self.isJsSyntaxError(err) {
                    guard self.pendingEvals[evalId] != nil else { return }
                    self.webView.callAsyncJavaScript(script, arguments: [:], in: nil, in: world) { res2 in
                        switch res2 {
                        case .success(let val2):
                            finish(.success(serializeAnyToJson(val2)))
                        case .failure(let err2):
                            finish(.failure(self.formatJsError(err2)))
                        }
                    }
                } else {
                    finish(.failure(self.formatJsError(err)))
                }
            }
        }
    }

    // MARK: - Native NSEvent Synthesis (isTrusted === true)

    func mouseMove(x: Double, y: Double) {
        let pt = webView.convert(NSPoint(x: x, y: y), to: nil)
        let ts = ProcessInfo.processInfo.systemUptime
        eventCounter += 1
        if let drg = NSEvent.mouseEvent(
            with: .otherMouseDragged,
            location: pt,
            modifierFlags: [],
            timestamp: ts,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: 0,
            pressure: 0.0
        ) {
            webView.otherMouseDragged(with: drg)
        }
        if let mv = NSEvent.mouseEvent(
            with: .mouseMoved,
            location: pt,
            modifierFlags: [],
            timestamp: ts + 0.002,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: 0,
            pressure: 0.0
        ) {
            webView.mouseMoved(with: mv)
        }
    }

    func mouseClick(x: Double, y: Double, button: String, clickCount: Int) {
        let pt = webView.convert(NSPoint(x: x, y: y), to: nil)
        let ts = ProcessInfo.processInfo.systemUptime
        window.makeFirstResponder(webView)
        mouseMove(x: x, y: y)

        let (downType, upType): (NSEvent.EventType, NSEvent.EventType) = switch button {
        case "right": (.rightMouseDown, .rightMouseUp)
        case "middle": (.otherMouseDown, .otherMouseUp)
        default: (.leftMouseDown, .leftMouseUp)
        }

        for i in 1...max(1, clickCount) {
            eventCounter += 1
            if let down = NSEvent.mouseEvent(
                with: downType,
                location: pt,
                modifierFlags: [],
                timestamp: ts + Double(i - 1) * 0.015,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: eventCounter,
                clickCount: i,
                pressure: 1.0
            ) {
                switch downType {
                case .rightMouseDown: webView.rightMouseDown(with: down)
                case .otherMouseDown: webView.otherMouseDown(with: down)
                default: webView.mouseDown(with: down)
                }
            }
            eventCounter += 1
            if let up = NSEvent.mouseEvent(
                with: upType,
                location: pt,
                modifierFlags: [],
                timestamp: ts + Double(i - 1) * 0.015 + 0.008,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: eventCounter,
                clickCount: i,
                pressure: 0.0
            ) {
                switch upType {
                case .rightMouseUp: webView.rightMouseUp(with: up)
                case .otherMouseUp: webView.otherMouseUp(with: up)
                default: webView.mouseUp(with: up)
                }
            }
        }
    }

    func mouseDrag(sx: Double, sy: Double, tx: Double, ty: Double, steps: Int) {
        let startPt = webView.convert(NSPoint(x: sx, y: sy), to: nil)
        let endPt = webView.convert(NSPoint(x: tx, y: ty), to: nil)
        let ts = ProcessInfo.processInfo.systemUptime
        window.makeFirstResponder(webView)
        mouseMove(x: sx, y: sy)

        eventCounter += 1
        if let down = NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: startPt,
            modifierFlags: [],
            timestamp: ts + 0.005,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: 1,
            pressure: 1.0
        ) {
            webView.mouseDown(with: down)
        }

        let count = max(2, steps)
        for i in 1...count {
            let frac = Double(i) / Double(count)
            let ix = sx + (tx - sx) * frac
            let iy = sy + (ty - sy) * frac
            let ipt = webView.convert(NSPoint(x: ix, y: iy), to: nil)
            if let dragged = NSEvent.mouseEvent(
                with: .leftMouseDragged,
                location: ipt,
                modifierFlags: [],
                timestamp: ts + 0.005 + Double(i) * 0.006,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: eventCounter,
                clickCount: 1,
                pressure: 1.0
            ) {
                webView.mouseDragged(with: dragged)
            }
        }

        if let up = NSEvent.mouseEvent(
            with: .leftMouseUp,
            location: endPt,
            modifierFlags: [],
            timestamp: ts + 0.005 + Double(count + 1) * 0.006,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: 1,
            pressure: 0.0
        ) {
            webView.mouseUp(with: up)
        }
    }

    func insertText(_ text: String) {
        window.makeFirstResponder(webView)
        webView.insertText(text)
    }

    func keyPress(_ chord: String) {
        window.makeFirstResponder(webView)
        let parts = chord.split(separator: "+").map(String.init)
        var mods: NSEvent.ModifierFlags = []
        let base = parts.last ?? chord
        if parts.count > 1 {
            for mod in parts.dropLast() {
                switch mod.lowercased() {
                case "meta", "cmd", "command": mods.insert(.command)
                case "control", "ctrl": mods.insert(.control)
                case "alt", "option": mods.insert(.option)
                case "shift": mods.insert(.shift)
                default: break
                }
            }
        }

        let (keyCode, chars, unmod) = mapMacKey(base)
        if chars == base.lowercased() && base.count == 1 && base.first?.isUppercase == true {
            mods.insert(.shift)
        }
        let ts = ProcessInfo.processInfo.systemUptime
        let pt = NSPoint(x: Double(viewportWidth) * 0.5, y: Double(viewportHeight) * 0.5)

        if let down = NSEvent.keyEvent(
            with: .keyDown,
            location: pt,
            modifierFlags: mods,
            timestamp: ts,
            windowNumber: window.windowNumber,
            context: nil,
            characters: chars,
            charactersIgnoringModifiers: unmod,
            isARepeat: false,
            keyCode: keyCode
        ) {
            webView.keyDown(with: down)
        }
        if let up = NSEvent.keyEvent(
            with: .keyUp,
            location: pt,
            modifierFlags: mods,
            timestamp: ts + 0.006,
            windowNumber: window.windowNumber,
            context: nil,
            characters: chars,
            charactersIgnoringModifiers: unmod,
            isARepeat: false,
            keyCode: keyCode
        ) {
            webView.keyUp(with: up)
        }
    }

    func flushIPC(_ completion: @escaping @MainActor () -> Void) {
        var done = false
        let finish: @MainActor () -> Void = {
            guard !done else { return }
            done = true
            completion()
        }
        let timer = DispatchWorkItem {
            finish()
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(250), execute: timer)
        webView.evaluateJavaScript("0", in: nil, in: .page) { _ in
            timer.cancel()
            finish()
        }
    }

    // MARK: - Snapshot Capture to POSIX SHM

    func captureRgba(fullPage: Bool, slotIdx: Int?, ring: ShmRing, completion: @escaping (Result<[String: Any], Error>) -> Void) {
        let baseW = viewportWidth
        let baseH = viewportHeight
        let dpr = deviceScaleFactor

        let captureRect = { (capH: Int, onDone: (@MainActor () -> Void)?) in
            let maxCssH = min(capH, max(baseH, Int(Double(kShmSlotBytes / (Int(Double(baseW) * dpr) * 4)) / dpr)))
            let snapshotCfg = WKSnapshotConfiguration()
            snapshotCfg.rect = CGRect(x: 0, y: 0, width: baseW, height: maxCssH)
            snapshotCfg.snapshotWidth = NSNumber(value: Int((Double(baseW) * dpr).rounded()))
            snapshotCfg.afterScreenUpdates = true

            self.webView.takeSnapshot(with: snapshotCfg) { image, error in
                defer { onDone?() }
                if let error = error {
                    completion(.failure(error))
                    return
                }
                guard let image = image,
                      let cgImage = image.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
                    completion(.failure(NSError(domain: "WebKitPage", code: 6, userInfo: [NSLocalizedDescriptionKey: "empty snapshot CGImage"])))
                    return
                }
                let tw = Int((Double(baseW) * dpr).rounded())
                let th = Int((Double(maxCssH) * dpr).rounded())
                do {
                    let (actualSlot, shmName, w, h, stride) = try ring.writeCGImage(cgImage, slotIdx: slotIdx, targetWidth: tw, targetHeight: th)
                    completion(.success([
                        "slot": actualSlot,
                        "shm_name": shmName,
                        "width": w,
                        "height": h,
                        "stride": stride,
                        "css_width": baseW,
                        "css_height": maxCssH
                    ]))
                } catch {
                    completion(.failure(error))
                }
            }
        }

        if fullPage {
            webView.evaluateJavaScript(
                "Math.max(document.documentElement?.scrollHeight || 0, document.body?.scrollHeight || 0, window.innerHeight || 0)",
                in: nil,
                in: playrightWorld
            ) { res in
                let scrollH = (try? res.get() as? NSNumber)?.intValue ?? baseH
                let targetH = max(baseH, scrollH)
                let resized = targetH > baseH
                if resized {
                    self.webView.frame = NSRect(x: 0, y: 0, width: baseW, height: targetH)
                    self.window.setContentSize(NSSize(width: baseW, height: targetH))
                    self.webView.layoutSubtreeIfNeeded()
                }
                captureRect(targetH) {
                    if resized {
                        self.webView.frame = NSRect(x: 0, y: 0, width: baseW, height: baseH)
                        self.window.setContentSize(NSSize(width: baseW, height: baseH))
                    }
                }
            }
        } else {
            captureRect(baseH, nil)
        }
    }
}

// MARK: - Key Mapping

private func mapMacKey(_ token: String) -> (UInt16, String, String) {
    switch token {
    case "Enter", "Return": return (UInt16(kVK_Return), "\r", "\r")
    case "Tab": return (UInt16(kVK_Tab), "\t", "\t")
    case "Escape", "Esc": return (UInt16(kVK_Escape), "\u{1b}", "\u{1b}")
    case "Backspace": return (UInt16(kVK_Delete), "\u{08}", "\u{08}")
    case "Delete": return (UInt16(kVK_ForwardDelete), "\u{7f}", "\u{7f}")
    case "Space", " ": return (UInt16(kVK_Space), " ", " ")
    case "ArrowUp": return (UInt16(kVK_UpArrow), "\u{F700}", "\u{F700}")
    case "ArrowDown": return (UInt16(kVK_DownArrow), "\u{F701}", "\u{F701}")
    case "ArrowLeft": return (UInt16(kVK_LeftArrow), "\u{F702}", "\u{F702}")
    case "ArrowRight": return (UInt16(kVK_RightArrow), "\u{F703}", "\u{F703}")
    case "Home": return (UInt16(kVK_Home), "\u{F729}", "\u{F729}")
    case "End": return (UInt16(kVK_End), "\u{F72B}", "\u{F72B}")
    case "PageUp": return (UInt16(kVK_PageUp), "\u{F72C}", "\u{F72C}")
    case "PageDown": return (UInt16(kVK_PageDown), "\u{F72D}", "\u{F72D}")
    default:
        let lower = token.lowercased()
        let codeMap: [String: UInt16] = [
            "a": UInt16(kVK_ANSI_A), "b": UInt16(kVK_ANSI_B), "c": UInt16(kVK_ANSI_C),
            "d": UInt16(kVK_ANSI_D), "e": UInt16(kVK_ANSI_E), "f": UInt16(kVK_ANSI_F),
            "g": UInt16(kVK_ANSI_G), "h": UInt16(kVK_ANSI_H), "i": UInt16(kVK_ANSI_I),
            "j": UInt16(kVK_ANSI_J), "k": UInt16(kVK_ANSI_K), "l": UInt16(kVK_ANSI_L),
            "m": UInt16(kVK_ANSI_M), "n": UInt16(kVK_ANSI_N), "o": UInt16(kVK_ANSI_O),
            "p": UInt16(kVK_ANSI_P), "q": UInt16(kVK_ANSI_Q), "r": UInt16(kVK_ANSI_R),
            "s": UInt16(kVK_ANSI_S), "t": UInt16(kVK_ANSI_T), "u": UInt16(kVK_ANSI_U),
            "v": UInt16(kVK_ANSI_V), "w": UInt16(kVK_ANSI_W), "x": UInt16(kVK_ANSI_X),
            "y": UInt16(kVK_ANSI_Y), "z": UInt16(kVK_ANSI_Z),
            "0": UInt16(kVK_ANSI_0), "1": UInt16(kVK_ANSI_1), "2": UInt16(kVK_ANSI_2),
            "3": UInt16(kVK_ANSI_3), "4": UInt16(kVK_ANSI_4), "5": UInt16(kVK_ANSI_5),
            "6": UInt16(kVK_ANSI_6), "7": UInt16(kVK_ANSI_7), "8": UInt16(kVK_ANSI_8),
            "9": UInt16(kVK_ANSI_9), "/": UInt16(kVK_ANSI_Slash), "-": UInt16(kVK_ANSI_Minus),
            "=": UInt16(kVK_ANSI_Equal), ".": UInt16(kVK_ANSI_Period), ",": UInt16(kVK_ANSI_Comma)
        ]
        return (codeMap[lower] ?? 0, token, lower)
    }
}

// MARK: - JSON Helpers

private func sanitizeForJson(_ value: Any?) -> Any {
    guard let val = value, !(val is NSNull) else { return NSNull() }
    if let b = val as? NSNumber, CFGetTypeID(b) == CFBooleanGetTypeID() {
        return b
    }
    if let n = val as? NSNumber {
        let d = n.doubleValue
        if d.isNaN || d.isInfinite { return NSNull() }
        return n
    }
    if let s = val as? String { return s }
    if let arr = val as? [Any] { return arr.map { sanitizeForJson($0) } }
    if let dict = val as? [String: Any] {
        var out: [String: Any] = [:]
        for (k, v) in dict {
            out[k] = sanitizeForJson(v)
        }
        return out
    }
    if let url = val as? URL { return url.absoluteString }
    return String(describing: val)
}

private func serializeAnyToJson(_ value: Any?) -> String {
    let clean = sanitizeForJson(value)
    if clean is NSNull { return "null" }
    if let arr = clean as? [Any] ?? (clean as? [String: Any]).map({ [$0] }) {
        if let d = try? JSONSerialization.data(withJSONObject: clean),
           let s = String(data: d, encoding: .utf8) {
            return s
        }
        _ = arr
    }
    if let d = try? JSONSerialization.data(withJSONObject: [clean]),
       let wrapped = String(data: d, encoding: .utf8),
       wrapped.count >= 2 {
        return String(wrapped.dropFirst().dropLast())
    }
    return "null"
}

private func encodeJsonString(_ value: Any) -> String? {
    guard let data = try? JSONSerialization.data(withJSONObject: value) else { return nil }
    return String(data: data, encoding: .utf8)
}

// MARK: - Thread-Safe Client Connection Wrapper

final class ClientConnection: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32
    private var closed = false

    init(fd: Int32) {
        self.fd = fd
    }

    func sendFrame(_ data: Data) {
        let len = UInt32(data.count)
        var framed = Data(capacity: 4 + data.count)
        framed.append(UInt8((len >> 24) & 0xff))
        framed.append(UInt8((len >> 16) & 0xff))
        framed.append(UInt8((len >> 8) & 0xff))
        framed.append(UInt8(len & 0xff))
        framed.append(data)

        lock.lock()
        defer { lock.unlock() }
        if closed || fd < 0 { return }
        framed.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var sent = 0
            while sent < framed.count {
                let n = Darwin.write(fd, base.advanced(by: sent), framed.count - sent)
                if n <= 0 {
                    if n < 0 && errno == EINTR { continue }
                    break
                }
                sent += n
            }
        }
    }

    func closeOnce() {
        lock.lock()
        defer { lock.unlock() }
        if !closed && fd >= 0 {
            Darwin.close(fd)
            fd = -1
            closed = true
        }
    }
}

// MARK: - Socket RPC Server

@MainActor
final class WebKitServer {
    private let socketPath: String
    private let shmRing: ShmRing
    private var serverFd: Int32 = -1
    private var activeClient: ClientConnection?

    private var contexts: [String: WebKitPageHost] = [:]
    private var pages: [String: WebKitPageHost] = [:]
    private var nextId: UInt64 = 1

    init(socketPath: String, shmRing: ShmRing) {
        self.socketPath = socketPath
        self.shmRing = shmRing
    }

    func start() throws {
        unlink(socketPath)
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw NSError(domain: "Socket", code: Int(errno), userInfo: [NSLocalizedDescriptionKey: "socket() failed"])
        }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = Array(socketPath.utf8CString)
        guard bytes.count <= maxLen else {
            close(fd)
            throw NSError(domain: "Socket", code: 1, userInfo: [NSLocalizedDescriptionKey: "socket path too long"])
        }
        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: maxLen) { dst in
                for i in 0..<bytes.count { dst[i] = bytes[i] }
            }
        }

        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                Darwin.bind(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard bindRc == 0 else {
            let err = errno
            close(fd)
            throw NSError(domain: "Socket", code: Int(err), userInfo: [NSLocalizedDescriptionKey: "bind(\(socketPath)) failed: errno=\(err)"])
        }
        chmod(socketPath, 0o600)
        guard listen(fd, 16) == 0 else {
            let err = errno
            close(fd)
            throw NSError(domain: "Socket", code: Int(err), userInfo: [NSLocalizedDescriptionKey: "listen() failed: errno=\(err)"])
        }
        self.serverFd = fd

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.acceptLoop(listenFd: fd)
        }
    }

    private nonisolated func acceptLoop(listenFd: Int32) {
        while true {
            var sa = sockaddr_un()
            var len = socklen_t(MemoryLayout<sockaddr_un>.size)
            let clientFd = withUnsafeMutablePointer(to: &sa) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { p in
                    accept(listenFd, p, &len)
                }
            }
            if clientFd < 0 {
                if errno == EINTR { continue }
                break
            }
            var sigpipe: Int32 = 1
            setsockopt(clientFd, SOL_SOCKET, SO_NOSIGPIPE, &sigpipe, socklen_t(MemoryLayout<Int32>.size))

            let conn = ClientConnection(fd: clientFd)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self.activeClient = conn
                }
            }
            readClientLoop(conn: conn, clientFd: clientFd)
            conn.closeOnce()
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if self.activeClient === conn {
                        self.activeClient = nil
                    }
                }
            }
        }
    }

    private nonisolated func readExact(fd: Int32, count: Int) -> Data? {
        var buf = Data(count: count)
        var offset = 0
        while offset < count {
            let n = buf.withUnsafeMutableBytes { raw in
                Darwin.read(fd, raw.baseAddress!.advanced(by: offset), count - offset)
            }
            if n == 0 { return nil }
            if n < 0 {
                if errno == EINTR { continue }
                return nil
            }
            offset += n
        }
        return buf
    }

    private nonisolated func readClientLoop(conn: ClientConnection, clientFd: Int32) {
        while let hdr = readExact(fd: clientFd, count: 4) {
            let len = Int(hdr[0]) << 24 | Int(hdr[1]) << 16 | Int(hdr[2]) << 8 | Int(hdr[3])
            if len <= 0 || len > 64 * 1024 * 1024 { break }
            guard let payload = readExact(fd: clientFd, count: len) else { break }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self.handleFrame(payload, client: conn)
                }
            }
        }
    }

    func sendOk(id: UInt64, result: Any, to conn: ClientConnection) {
        let msg: [String: Any] = ["id": id, "ok": true, "result": sanitizeForJson(result)]
        if let data = try? JSONSerialization.data(withJSONObject: msg) {
            conn.sendFrame(data)
        }
    }

    func sendErr(id: UInt64, message: String, to conn: ClientConnection) {
        let msg: [String: Any] = ["id": id, "ok": false, "error": message]
        if let data = try? JSONSerialization.data(withJSONObject: msg) {
            conn.sendFrame(data)
        }
    }

    func emitEvent(event: String, pageId: String, payload: [String: Any]) {
        guard let conn = activeClient else { return }
        let msg: [String: Any] = [
            "id": 0,
            "event": event,
            "page_id": pageId,
            "payload": sanitizeForJson(payload)
        ]
        if let data = try? JSONSerialization.data(withJSONObject: msg) {
            conn.sendFrame(data)
        }
    }

    func createPopupHost(parent: WebKitPageHost, configuration: WKWebViewConfiguration) -> WebKitPageHost {
        let idNum = nextId
        nextId += 1
        let ctxId = "wk-ctx-\(idNum)"
        let pageId = "wk-page-\(idNum)"
        let host = WebKitPageHost(
            contextId: ctxId,
            pageId: pageId,
            width: parent.viewportWidth,
            height: parent.viewportHeight,
            deviceScaleFactor: parent.deviceScaleFactor,
            extraHeaders: parent.extraHeaders,
            server: self,
            sharedDataStore: parent.dataStore,
            injectedConfiguration: configuration
        )
        if !parent.userInitScripts.isEmpty || !parent.pendingStorageOrigins.isEmpty {
            host.userInitScripts = parent.userInitScripts
            host.pendingStorageOrigins = parent.pendingStorageOrigins
            host.rebuildUserScripts()
        }
        host.rootContextId = parent.rootContextId
        host.parentHost = parent
        host.allowPopups = parent.allowPopups
        while parent.popupQueue.count >= 16 {
            let (oldCtxId, _) = parent.popupQueue.removeFirst()
            disposeContextRecursive(contextId: oldCtxId)
        }
        contexts[ctxId] = host
        pages[pageId] = host
        parent.popupQueue.append((ctxId, pageId))
        return host
    }

    func consumePendingStorageOrigin(rootContextId: String, origin: String) {
        for h in contexts.values where !h.isDisposed && h.rootContextId == rootContextId {
            if h.pendingStorageOrigins.removeValue(forKey: origin) != nil {
                h.rebuildUserScripts()
            }
        }
    }

    @discardableResult
    func disposeContextRecursive(contextId ctxId: String) -> Bool {
        guard let host = contexts.removeValue(forKey: ctxId) else {
            return false
        }
        pages.removeValue(forKey: host.pageId)
        let queuedPopups = host.popupQueue
        host.popupQueue.removeAll()
        for (childCtxId, _) in queuedPopups {
            disposeContextRecursive(contextId: childCtxId)
        }
        host.dispose()
        return true
    }

    func handleFrame(_ data: Data, client clientFd: ClientConnection) {
        guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let op = obj["op"] as? String else {
            return
        }
        let reqId = (obj["id"] as? NSNumber)?.uint64Value ?? 0
        let params = obj["params"] as? [String: Any] ?? [:]

        switch op {
        case "ping":
            sendOk(id: reqId, result: ["alive": true, "version": 1], to: clientFd)

        case "shutdown":
            for (_, host) in contexts {
                host.dispose()
            }
            contexts.removeAll()
            pages.removeAll()
            sendOk(id: reqId, result: ["shutting_down": true], to: clientFd)
            shmRing.cleanup()
            unlink(socketPath)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.03) {
                exit(0)
            }

        case "create_context":
            let idNum = nextId
            nextId += 1
            let ctxId = "wk-ctx-\(idNum)"
            let pageId = "wk-page-\(idNum)"
            let w = (params["width"] as? NSNumber)?.intValue ?? 1280
            let h = (params["height"] as? NSNumber)?.intValue ?? 800
            let dpr = (params["device_scale_factor"] as? NSNumber)?.doubleValue ?? 1.0
            let hdrs = params["extra_headers"] as? [String: String] ?? [:]
            let host = WebKitPageHost(
                contextId: ctxId,
                pageId: pageId,
                width: w,
                height: h,
                deviceScaleFactor: dpr,
                extraHeaders: hdrs,
                server: self
            )
            contexts[ctxId] = host
            pages[pageId] = host
            sendOk(id: reqId, result: ["context_id": ctxId, "page_id": pageId], to: clientFd)

        case "dispose_context":
            guard let ctxId = params["context_id"] as? String else {
                sendOk(id: reqId, result: ["disposed": false], to: clientFd)
                return
            }
            let disposed = disposeContextRecursive(contextId: ctxId)
            sendOk(id: reqId, result: ["disposed": disposed], to: clientFd)

        case "set_cookies":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let cookiesArr = params["cookies"] as? [[String: Any]] ?? []
            let store = host.dataStore.httpCookieStore
            let group = DispatchGroup()
            var setCount = 0
            for c in cookiesArr {
                guard let name = c["name"] as? String,
                      let value = c["value"] as? String,
                      let domain = c["domain"] as? String else { continue }
                let path = (c["path"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? "/"
                var props: [HTTPCookiePropertyKey: Any] = [
                    .name: name,
                    .value: value,
                    .domain: domain,
                    .path: path
                ]
                if let exp = (c["expires"] as? NSNumber)?.doubleValue, exp > 0 {
                    props[.expires] = Date(timeIntervalSince1970: exp)
                }
                if (c["secure"] as? Bool) == true {
                    props[.secure] = "TRUE"
                }
                if (c["http_only"] as? Bool) == true {
                    props[HTTPCookiePropertyKey("HttpOnly")] = "TRUE"
                }
                if let ss = c["same_site"] as? String {
                    switch ss.lowercased() {
                    case "strict": props[.sameSitePolicy] = HTTPCookieStringPolicy.sameSiteStrict
                    case "lax": props[.sameSitePolicy] = HTTPCookieStringPolicy.sameSiteLax
                    case "none": props[.sameSitePolicy] = HTTPCookieStringPolicy(rawValue: "None")
                    default: break
                    }
                }
                if let cookie = HTTPCookie(properties: props) {
                    setCount += 1
                    group.enter()
                    store.setCookie(cookie) { group.leave() }
                }
            }
            group.notify(queue: .main) {
                self.sendOk(id: reqId, result: ["count": setCount], to: clientFd)
            }

        case "get_cookies":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            host.dataStore.httpCookieStore.getAllCookies { list in
                let serialized: [[String: Any]] = list.map { c in
                    var ss: Any = NSNull()
                    if let pol = c.sameSitePolicy {
                        switch pol.rawValue.lowercased() {
                        case "strict": ss = "Strict"
                        case "lax": ss = "Lax"
                        case "none":
                            if c.isSecure {
                                ss = "None"
                            }
                        default: ss = pol.rawValue
                        }
                    }
                    return [
                        "name": c.name,
                        "value": c.value,
                        "domain": c.domain,
                        "path": c.path,
                        "expires": c.expiresDate?.timeIntervalSince1970 ?? NSNull(),
                        "http_only": c.isHTTPOnly,
                        "secure": c.isSecure,
                        "same_site": ss
                    ]
                }
                self.sendOk(id: reqId, result: ["cookies": serialized], to: clientFd)
            }

        case "clear_cookies":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let store = host.dataStore.httpCookieStore
            store.getAllCookies { list in
                let group = DispatchGroup()
                for c in list {
                    group.enter()
                    store.delete(c) { group.leave() }
                }
                group.notify(queue: .main) {
                    self.sendOk(id: reqId, result: ["cleared": list.count], to: clientFd)
                }
            }

        case "create_child_page":
            guard let ctxId = params["context_id"] as? String, let parent = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let idNum = nextId
            nextId += 1
            let childCtxId = "wk-ctx-\(idNum)"
            let childPageId = "wk-page-\(idNum)"
            let childHost = WebKitPageHost(
                contextId: childCtxId,
                pageId: childPageId,
                width: parent.viewportWidth,
                height: parent.viewportHeight,
                deviceScaleFactor: parent.deviceScaleFactor,
                extraHeaders: parent.extraHeaders,
                server: self,
                sharedDataStore: parent.dataStore
            )
            if !parent.userInitScripts.isEmpty || !parent.pendingStorageOrigins.isEmpty {
                childHost.userInitScripts = parent.userInitScripts
                childHost.pendingStorageOrigins = parent.pendingStorageOrigins
                childHost.rebuildUserScripts()
            }
            childHost.rootContextId = parent.rootContextId
            childHost.parentHost = parent
            childHost.allowPopups = parent.allowPopups
            contexts[childCtxId] = childHost
            pages[childPageId] = childHost
            sendOk(id: reqId, result: ["context_id": childCtxId, "page_id": childPageId], to: clientFd)

        case "claim_popup":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            if !page.popupQueue.isEmpty {
                let (cId, pId) = page.popupQueue.removeFirst()
                sendOk(id: reqId, result: ["found": true, "context_id": cId, "page_id": pId], to: clientFd)
            } else {
                sendOk(id: reqId, result: ["found": false], to: clientFd)
            }

        case "add_init_script":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId],
                  let script = params["script"] as? String else {
                sendErr(id: reqId, message: "invalid add_init_script args", to: clientFd)
                return
            }
            let root = host.rootContextId
            for h in contexts.values where !h.isDisposed && h.rootContextId == root {
                h.addInitScript(script)
            }
            sendOk(id: reqId, result: ["added": true], to: clientFd)

        case "add_page_init_script":
            guard let page = pageFor(params), let script = params["script"] as? String else {
                sendErr(id: reqId, message: "invalid add_page_init_script args", to: clientFd)
                return
            }
            page.addInitScript(script)
            sendOk(id: reqId, result: ["added": true], to: clientFd)

        case "seed_storage_origins":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId],
                  let rawOrigins = params["origins"] as? [[String: Any]] else {
                sendErr(id: reqId, message: "invalid seed_storage_origins args", to: clientFd)
                return
            }
            var parsed: [String: [[String: String]]] = [:]
            for item in rawOrigins {
                guard let rawOrig = item["origin"] as? String else { continue }
                let normOrig = WebKitPageHost.normalizedOrigin(rawOrig) ?? rawOrig
                let entries = item["localStorage"] as? [[String: Any]] ?? []
                var cleanEntries: [[String: String]] = []
                for e in entries {
                    if let name = e["name"] as? String {
                        let val = (e["value"] as? String) ?? String(describing: e["value"] ?? "")
                        cleanEntries.append(["name": name, "value": val])
                    }
                }
                if !cleanEntries.isEmpty {
                    parsed[normOrig, default: []].append(contentsOf: cleanEntries)
                }
            }
            let root = host.rootContextId
            for h in contexts.values where !h.isDisposed && h.rootContextId == root {
                for (orig, ents) in parsed {
                    h.pendingStorageOrigins[orig, default: []].append(contentsOf: ents)
                }
                h.rebuildUserScripts()
            }
            sendOk(id: reqId, result: ["seeded": parsed.count], to: clientFd)

        case "set_extra_headers":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let hdrs = params["headers"] as? [String: String] ?? [:]
            let root = host.rootContextId
            for h in contexts.values where !h.isDisposed && h.rootContextId == root {
                h.updateExtraHeaders(hdrs)
            }
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "navigate":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let url = params["url"] as? String ?? "about:blank"
            let timeout = (params["timeout_ms"] as? NSNumber)?.intValue ?? 10000
            page.navigate(urlStr: url, timeoutMs: timeout) { res in
                switch res {
                case .success(let (finalUrl, title)):
                    self.sendOk(id: reqId, result: ["final_url": finalUrl, "title": title], to: clientFd)
                case .failure(let err):
                    self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "document_status":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            sendOk(id: reqId, result: ["status": page.lastDocumentStatus], to: clientFd)

        case "go_back":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let timeout = (params["timeout_ms"] as? NSNumber)?.intValue ?? 5000
            page.goBack(timeoutMs: timeout) { res in
                switch res {
                case .success(let (u, t)): self.sendOk(id: reqId, result: ["url": u, "title": t], to: clientFd)
                case .failure(let err): self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "go_forward":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let timeout = (params["timeout_ms"] as? NSNumber)?.intValue ?? 5000
            page.goForward(timeoutMs: timeout) { res in
                switch res {
                case .success(let (u, t)): self.sendOk(id: reqId, result: ["url": u, "title": t], to: clientFd)
                case .failure(let err): self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "reload":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let timeout = (params["timeout_ms"] as? NSNumber)?.intValue ?? 5000
            page.reload(timeoutMs: timeout) { res in
                switch res {
                case .success(let (u, t)): self.sendOk(id: reqId, result: ["url": u, "title": t], to: clientFd)
                case .failure(let err): self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "set_viewport":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let w = (params["width"] as? NSNumber)?.intValue ?? page.viewportWidth
            let h = (params["height"] as? NSNumber)?.intValue ?? page.viewportHeight
            let dpr = (params["device_scale_factor"] as? NSNumber)?.doubleValue ?? page.deviceScaleFactor
            page.setViewport(width: w, height: h, dpr: dpr)
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "set_lifecycle_state":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let state = params["state"] as? String ?? "active"
            let freeze = (state == "frozen")
            page.frozen = freeze
            page.webView.isHidden = freeze
            if #available(macOS 12.0, *), freeze {
                page.webView.pauseAllMediaPlayback(completionHandler: nil)
            }
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "current_url_title":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let u = page.webView.url?.absoluteString ?? "about:blank"
            let t = page.webView.title ?? ""
            sendOk(id: reqId, result: ["url": u, "title": t, "is_loading": page.webView.isLoading], to: clientFd)

        case "eval":
            guard let page = pageFor(params), let script = params["script"] as? String else {
                sendErr(id: reqId, message: "invalid eval args", to: clientFd)
                return
            }
            let awaitPromise = (params["await_promise"] as? Bool) ?? false
            let world = params["world"] as? String ?? "page"
            let timeoutMs = (params["timeout_ms"] as? NSNumber)?.intValue ?? (awaitPromise ? 20000 : 2500)
            page.evalScript(script, awaitPromise: awaitPromise, worldName: world, timeoutMs: timeoutMs) { res in
                switch res {
                case .success(let jsonStr):
                    self.sendOk(id: reqId, result: ["value_json": jsonStr], to: clientFd)
                case .failure(let err):
                    self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "settle_probe":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let pending = Array(page.inFlight.values)
            page.evalScript("({ last: window.__pr_last_mutation || 0, now: performance.now() })", awaitPromise: false, worldName: "playright", timeoutMs: 300) { res in
                switch res {
                case .success(let jsonStr):
                    self.sendOk(id: reqId, result: ["pending": pending, "timing_json": jsonStr], to: clientFd)
                case .failure:
                    self.sendOk(id: reqId, result: ["pending": pending, "timing_json": "{\"last\":0,\"now\":1000}"], to: clientFd)
                }
            }

        case "mouse_move":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let x = (params["x"] as? NSNumber)?.doubleValue ?? 0
            let y = (params["y"] as? NSNumber)?.doubleValue ?? 0
            page.mouseMove(x: x, y: y)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "mouse_click":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let x = (params["x"] as? NSNumber)?.doubleValue ?? 0
            let y = (params["y"] as? NSNumber)?.doubleValue ?? 0
            let btn = params["button"] as? String ?? "left"
            let count = (params["click_count"] as? NSNumber)?.intValue ?? 1
            page.mouseClick(x: x, y: y, button: btn, clickCount: count)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "mouse_drag":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let sx = (params["sx"] as? NSNumber)?.doubleValue ?? 0
            let sy = (params["sy"] as? NSNumber)?.doubleValue ?? 0
            let tx = (params["tx"] as? NSNumber)?.doubleValue ?? 0
            let ty = (params["ty"] as? NSNumber)?.doubleValue ?? 0
            let steps = (params["steps"] as? NSNumber)?.intValue ?? 10
            page.mouseDrag(sx: sx, sy: sy, tx: tx, ty: ty, steps: steps)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "set_dialog_interception":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let enabled = (params["enabled"] as? Bool) ?? false
            page.interceptDialogs = enabled
            if !enabled {
                page.clearPendingDialogs()
            }
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "resolve_dialog":
            guard let page = pageFor(params), let did = params["dialog_id"] as? String else {
                sendErr(id: reqId, message: "invalid resolve_dialog args", to: clientFd)
                return
            }
            let accept = (params["accept"] as? Bool) ?? false
            let promptText = params["prompt_text"] as? String
            page.resolveDialog(dialogId: did, accept: accept, promptText: promptText)
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "insert_text":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let text = params["text"] as? String ?? ""
            page.insertText(text)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "key_press":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let key = params["key_chord"] as? String ?? ""
            page.keyPress(key)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "set_allow_popups":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            page.allowPopups = (params["enabled"] as? Bool) ?? false
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "prepare_file_upload":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let files = params["files"] as? [String] ?? []
            page.pendingUploadURLs = files.isEmpty ? nil : files.map { URL(fileURLWithPath: $0) }
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "capture_rgba":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let fullPage = (params["full_page"] as? Bool) ?? false
            let slotIdx = (params["slot"] as? NSNumber)?.intValue
            page.captureRgba(fullPage: fullPage, slotIdx: slotIdx, ring: shmRing) { res in
                switch res {
                case .success(let info):
                    self.sendOk(id: reqId, result: info, to: clientFd)
                case .failure(let err):
                    self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "set_fetch_patterns":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let pats = params["patterns"] as? [String] ?? []
            page.updateRoutePatterns(pats)
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "resolve_route_intercept":
            guard let page = pageFor(params),
                  let iid = params["intercept_id"] as? String,
                  let resDict = params["resolution"] as? [String: Any] else {
                sendErr(id: reqId, message: "invalid resolve_route_intercept args", to: clientFd)
                return
            }
            page.resolveRouteIntercept(interceptId: iid, resolution: resDict)
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "apply_emulation":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            if let cs = params["color_scheme"] as? String {
                let appearance: NSAppearance?
                switch cs.lowercased() {
                case "dark": appearance = NSAppearance(named: .darkAqua)
                case "light": appearance = NSAppearance(named: .aqua)
                default: appearance = nil
                }
                // "system" clears a previous override (appearance = nil follows the system).
                if appearance != nil || cs.lowercased() == "system" {
                    // Set on the view too: an offscreen window does not always propagate a
                    // later appearance change to an already-loaded page.
                    page.window.appearance = appearance
                    page.webView.appearance = appearance
                    page.webView.needsDisplay = true
                    page.webView.displayIfNeeded()
                }
            }
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        default:
            sendErr(id: reqId, message: "unknown op: \(op)", to: clientFd)
        }
    }

    private func pageFor(_ params: [String: Any]) -> WebKitPageHost? {
        guard let pid = params["page_id"] as? String else { return nil }
        return pages[pid]
    }
}

// MARK: - Parent Process Watchdog & Entrypoint

private func unlinkAllShmSlots(prefix: String) {
    for i in 0..<kShmSlotCount {
        _ = pr_shm_unlink("\(prefix)_\(i)")
    }
}

private func startParentWatchdog(parentPid: pid_t, shmPrefix: String, socketPath: String) {
    guard parentPid > 1 else { return }
    let q = DispatchQueue(label: "pr.wk.watchdog", qos: .utility)
    let kq = kqueue()
    guard kq >= 0 else { return }

    var kev = Darwin.kevent(
        ident: UInt(parentPid),
        filter: Int16(EVFILT_PROC),
        flags: UInt16(EV_ADD | EV_ONESHOT),
        fflags: UInt32(NOTE_EXIT),
        data: 0,
        udata: nil
    )
    let rc = kevent(kq, &kev, 1, nil, 0, nil)
    if rc < 0 || getppid() == 1 || kill(parentPid, 0) != 0 {
        unlinkAllShmSlots(prefix: shmPrefix)
        unlink(socketPath)
        _exit(0)
    }
    q.async {
        var out = Darwin.kevent()
        while true {
            let n = kevent(kq, nil, 0, &out, 1, nil)
            if n < 0 && errno == EINTR {
                continue
            }
            break
        }
        unlinkAllShmSlots(prefix: shmPrefix)
        unlink(socketPath)
        _exit(0)
    }
}

private func parseArgs() -> (String, pid_t, String) {
    var socketPath = "/tmp/playright-webkit.sock"
    var parentPid: pid_t = getppid()
    var shmPrefix = "/prwk_\(getpid())"
    let args = CommandLine.arguments
    var i = 1
    while i < args.count {
        switch args[i] {
        case "--socket":
            if i + 1 < args.count { socketPath = args[i + 1]; i += 1 }
        case "--parent-pid":
            if i + 1 < args.count { parentPid = pid_t(Int32(args[i + 1]) ?? getppid()); i += 1 }
        case "--shm-prefix":
            if i + 1 < args.count { shmPrefix = args[i + 1]; i += 1 }
        default:
            break
        }
        i += 1
    }
    return (socketPath, parentPid, shmPrefix)
}

@MainActor
func runApp() {
    let app = NSApplication.shared
    let headedEnv = ProcessInfo.processInfo.environment["PLAYRIGHT_HEADED"] ?? ""
    let isHeaded = headedEnv == "1" || headedEnv.lowercased() == "true"
    app.setActivationPolicy(isHeaded ? .accessory : .prohibited)

    let (socketPath, parentPid, shmPrefix) = parseArgs()
    do {
        let shmRing = try ShmRing(prefix: shmPrefix)
        startParentWatchdog(parentPid: parentPid, shmPrefix: shmPrefix, socketPath: socketPath)

        signal(SIGPIPE, SIG_IGN)
        let server = WebKitServer(socketPath: socketPath, shmRing: shmRing)
        try server.start()
        app.run()
    } catch {
        fputs("playright-webkit fatal: \(error.localizedDescription)\n", stderr)
        exit(1)
    }
}

MainActor.assumeIsolated {
    runApp()
}
