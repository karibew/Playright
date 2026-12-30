import AppKit
import Carbon.HIToolbox
import CoreGraphics
import Darwin
import Foundation
import Network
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

    func writeCGImage(_ cgImage: CGImage, slotIdx requestedSlot: Int?, targetWidth: Int, targetHeight: Int, omitBackground: Bool = false) throws -> (Int, String, Int, Int, Int) {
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

        let is1to1 = cgImage.width == w && cgImage.height == h
        ctx.interpolationQuality = is1to1 ? .none : .high
        let rect = CGRect(x: 0, y: 0, width: w, height: h)
        let alphaInfo = cgImage.alphaInfo
        let isOpaqueImage = alphaInfo == .none
            || alphaInfo == .noneSkipFirst
            || alphaInfo == .noneSkipLast
        if omitBackground {
            ctx.setBlendMode(.copy)
            ctx.draw(cgImage, in: rect)
            Self.unpremultiplyRgbaInPlace(slot.ptr, pixelCount: w * h)
        } else if isOpaqueImage {
            // Opaque full-frame CGImage overwrites every pixel; skip the redundant white fill.
            ctx.setBlendMode(.copy)
            ctx.draw(cgImage, in: rect)
        } else {
            ctx.setFillColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0)
            ctx.fill(rect)
            ctx.draw(cgImage, in: rect)
        }
        return (slotIdx, slot.name, w, h, stride)
    }

    /// Stitch vertically tiled snapshots into a single POSIX SHM slot without resizing the host
    /// `WKWebView` / `NSWindow`. Each tile provides its CSS Y offset from the top of the document,
    /// its CSS height, and the captured `CGImage`.
    func writeTiledCGImages(
        _ tiles: [(cssY: Int, cssHeight: Int, image: CGImage)],
        totalCssWidth: Int,
        totalCssHeight: Int,
        dpr: Double,
        slotIdx requestedSlot: Int?,
        omitBackground: Bool = false
    ) throws -> (Int, String, Int, Int, Int) {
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

        let w = max(1, Int((Double(totalCssWidth) * dpr).rounded()))
        var h = max(1, Int((Double(totalCssHeight) * dpr).rounded()))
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
        let fullRect = CGRect(x: 0, y: 0, width: w, height: h)
        if omitBackground {
            ctx.clear(fullRect)
        } else {
            ctx.setFillColor(red: 1.0, green: 1.0, blue: 1.0, alpha: 1.0)
            ctx.fill(fullRect)
        }

        for tile in tiles {
            let topPx = Int((Double(tile.cssY) * dpr).rounded())
            let botPx = min(h, Int((Double(tile.cssY + tile.cssHeight) * dpr).rounded()))
            let tilePxH = botPx - topPx
            guard tilePxH > 0, topPx < h else { continue }
            // CGContext origin is bottom-left; document row 0 sits at y = h.
            let cgY = h - botPx
            ctx.draw(tile.image, in: CGRect(x: 0, y: cgY, width: w, height: tilePxH))
        }

        if omitBackground {
            Self.unpremultiplyRgbaInPlace(slot.ptr, pixelCount: w * h)
        }
        return (slotIdx, slot.name, w, h, stride)
    }

    private static func unpremultiplyRgbaInPlace(_ ptr: UnsafeMutableRawPointer, pixelCount: Int) {
        // CGContext only supports premultiplied alpha; unpremultiply semi-transparent
        // pixels in-place so the RGBA8 SHM buffer carries straight alpha for PNG encoding.
        let bytes = ptr.assumingMemoryBound(to: UInt8.self)
        let count = pixelCount * 4
        var i = 0
        while i < count {
            let a = bytes[i + 3]
            if a > 0 && a < 255 {
                let ai = Int(a)
                bytes[i] = UInt8(min(255, (Int(bytes[i]) * 255 + ai / 2) / ai))
                bytes[i + 1] = UInt8(min(255, (Int(bytes[i + 1]) * 255 + ai / 2) / ai))
                bytes[i + 2] = UInt8(min(255, (Int(bytes[i + 2]) * 255 + ai / 2) / ai))
            }
            i += 4
        }
    }
}

// MARK: - Offscreen Host Window & Page Wrapper

final class OffscreenHostWindow: NSWindow {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
    override var isKeyWindow: Bool { true }
    override var isMainWindow: Bool { true }
}

/// Headless-safe `WKWebView` subclass that suppresses AppKit's native right-click context menu
/// so `button: 'right'` delivers DOM `mousedown`/`contextmenu`/`mouseup` without entering a
/// native menu session that swallows subsequent clicks.
final class PlayRightWebView: WKWebView {
    override func willOpenMenu(_ menu: NSMenu, with event: NSEvent) {
        menu.removeAllItems()
        menu.cancelTrackingWithoutAnimation()
        RunLoop.main.perform(inModes: [.eventTracking, .common]) {
            menu.cancelTrackingWithoutAnimation()
        }
        CFRunLoopWakeUp(CFRunLoopGetMain())
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        nil
    }
}

struct PendingRouteReply {
    let interceptId: String
    let replyHandler: @MainActor (Any?, String?) -> Void
    /// Where the request came from, for the CORS check on a fulfilled response: the origin of
    /// the issuing frame, its URL, whether it is the main frame, the credentials mode claimed.
    var frameOrigin: String = ""
    var requestUrl: String = ""
    var isMainFrame: Bool = true
    var credentials: String = "same-origin"
}

/// An in-flight request of a cross-origin frame: counted for settling only for a short while.
struct UntrustedFlight {
    let origin: String
    let at: Date
}

/// A subframe running the low-trust bridge, to push route patterns to.
struct LowTrustFrame {
    let frame: WKFrameInfo
    let origin: String
}

/// Live metadata for a frame tracked by `WebKitPageHost` (main frame, same-origin or cross-origin subframe).
struct TrackedWebKitFrame {
    let frameId: String
    let parentFrameId: String?
    var name: String
    var url: String
    var docId: String
    var frameInfo: WKFrameInfo?
    let isMain: Bool
    let order: Int
}

/// Who sent a bridge message: the main frame (token'd) or a subframe (identified by its frame).
struct MessageSender {
    /// nil for the main frame.
    let origin: String?
    /// A subframe whose origin differs from the top document's.
    let crossOrigin: Bool
}

enum PendingDialogHandler {
    case alert(() -> Void)
    case confirm((Bool) -> Void)
    case prompt(String?, (String?) -> Void)
}

@MainActor
final class WebKitPageHost: NSObject, WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate, WKScriptMessageHandler, WKScriptMessageHandlerWithReply {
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
    /// Locale/timezone emulation script: always the first user script, so a clock or any other
    /// init script added later wraps the emulated `Date`/`Intl` rather than the system ones.
    var emulationScript: String?
    /// Emulated BCP-47 locale (used to synthesize `Accept-Language` on HTTP requests).
    var emulatedLocale: String?
    /// Media feature emulation script (`prefers-reduced-motion`, `forced-colors`, `prefers-contrast`).
    var mediaEmulationScript: String?
    /// Custom User-Agent string applied to `WKWebView.customUserAgent` (propagated to children/popups).
    let customUserAgent: String?
    /// Desktop WebKit touch & mobile emulation flags (propagated to children/popups).
    let hasTouch: Bool
    let isMobile: Bool
    /// Context offline emulation flag (`navigator.onLine` + loopback request blocking).
    var isOffline: Bool = false
    /// Monotonic main-frame document request ID counter for loopback/non-proxied telemetry identity.
    var nextDocReqSeq: UInt64 = 1
    var pendingDocRequestId: String? = nil
    var pendingDocRedirectFromId: String? = nil
    var pendingDocRequestUrl: String? = nil
    var pendingDocRequestMethod: String = "GET"
    /// Main-frame navigation action staged during an in-flight provisional navigation while
    /// awaiting `didReceiveServerRedirectForProvisionalNavigation` (or a new provisional load).
    var stagedDocAction: (url: String, method: String, headers: [String: String])? = nil
    /// Monotonic counter incremented on explicit main-frame navigations to discard stale async
    /// `decidePolicyFor navigationAction` cookie-snapshot callbacks.
    var mainNavGeneration: UInt64 = 0
    /// URLs whose most recent main-frame HTTP response carried `Cache-Control: no-store`,
    /// used to decide whether a BFCache history restore should reload from origin.
    var noStoreHistoryUrls: Set<String> = []
    /// Pre-request cookie snapshots for in-flight bridge `fetch`/`XHR` requests keyed by `request_id`.
    enum BridgeCookieSnap {
        case pending([(String?) -> Void])
        case ready(String?)
    }
    var bridgeCookieSnaps: [String: BridgeCookieSnap] = [:]
    var bridgeCookieSnapOrder: [String] = []
    /// Per-origin granted permissions (`"*"` = all origins, or normalized `"scheme://host[:port]"`).
    var grantedPermissions: [String: Set<String>] = [:]
    var pendingStorageOrigins: [String: [[String: String]]] = [:]
    var extraHeaders: [String: String]
    var pageExtraHeaders: [String: String] = [:]
    var routePatterns: [String] = []
    var inFlight: [String: String] = [:]
    var pendingUploadURLs: [URL]?
    var pendingUploadGen: UInt64 = 0
    var triggeredUploadGen: UInt64? = nil
    var frozen: Bool = false
    var allowPopups: Bool = false
    var popupQueue: [(String, String)] = []
    var interceptDialogs: Bool = false
    var sawNavigationActivity: Bool = false
    /// HTTP status of the last main-frame document response (0 when it was not HTTP).
    var lastDocumentStatus: Int = 0
    /// True when the in-flight navigation received a main-frame HTTPURLResponse (false for
    /// history boundary, same-document `#hash`/`pushState`, BFCache restore, or non-HTTP).
    var navReceivedHttpResponse: Bool = false
    /// Active WKNavigation for the current `navCompletion`, so stale `NSURLErrorCancelled` (-999)
    /// callbacks from a previously superseded load (e.g. after `waitUntil: 'commit'`) never fail
    /// the newly started navigation.
    var activeNavigation: WKNavigation? = nil
    /// True once `didCommit` fired for the in-flight navigation (false for same-document moves).
    var navDidCommit: Bool = false
    /// Last main-frame navigation request headers (for loopback/HTTPS telemetry enrichment).
    var lastMainFrameRequestHeaders: [String: String] = [:]
    /// True while a `goBack()` / `goForward()` call is awaiting completion.
    var pendingHistoryNav: Bool = false
    var isDisposed: Bool = false
    /// Name of the bridge's non-enumerable `window` property (random per page).
    /// Secret that every call into the bridge, and every message out of it, carries.
    /// The live main-frame document's token. Every document gets a fresh one (`nextToken` is
    /// what the next document is injected with); a token from a document that is gone is refused.
    /// Follows `webView.url` for same-document changes (History API, fragments).
    var urlObservation: NSKeyValueObservation?
    /// Follows `webView.isLoading` to detect same-document history moves that finish without `didFinish`.
    var loadingObservation: NSKeyValueObservation?
    var bridgeToken: String = WebKitPageHost.newToken()
    var nextToken: String = ""
    var issuedTokens: [String] = []
    /// True from the start of a main-frame provisional navigation until it commits, fails or turns
    /// into a download: the web view may then show the URL being requested, which `page.url()`
    /// must not report.
    var provisionalNavigationInFlight = false
    /// Timestamp of a main-frame `beforeunload` signal from the page bridge, closing the brief
    /// WebContent -> UIProcess IPC gap before `decidePolicyFor` / `didStartProvisionalNavigation`.
    var navStartingAt: Date? = nil
    /// A popup (a fresh realm cannot be proven for its first document): no header state in it.
    let isPopup: Bool
    let ignoreHttpsErrors: Bool
    let javascriptEnabled: Bool
    let acceptDownloads: Bool
    /// True when `WKWebsiteDataStore.proxyConfigurations` is configured (macOS 14+), so the
    /// Rust loopback proxy handles headers, routing, and network telemetry natively.
    let nativeProxyActive: Bool
    static func newToken() -> String {
        UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased() + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
    }
    let bridgeKey: String = "__pr_" + UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()

    private struct PendingEval {
        let workItem: DispatchWorkItem
        let completion: (Result<Any, Error>) -> Void
    }

    private weak var server: WebKitServer?
    weak var parentHost: WebKitPageHost?
    private var navCompletion: ((Result<(String, String), Error>) -> Void)?
    private var navTimeoutWorkItem: DispatchWorkItem?
    private var nextEvalId: UInt64 = 1
    private var pendingEvals: [UInt64: PendingEval] = [:]
    /// `response_body` requests waiting for the bridge's answer, by request number.
    var pendingBodies: [Int: (String) -> Void] = [:]
    /// Third-party frames running the low-trust bridge (to push route patterns to), and the
    /// frame origin of each pending route request from one.
    var lowTrustFrames: [LowTrustFrame] = []
    /// Live frames of this page (always includes `"main"` plus any attached subframes).
    var trackedFrames: [String: TrackedWebKitFrame] = [:]
    var nextTrackedFrameSeq: Int = 1
    /// Per-frame pending `navigate_frame` targets with timestamps (expired after `pendingFrameNavTtl`).
    var pendingFrameNavs: [String: Date] = [:]
    static let pendingFrameNavTtl: TimeInterval = 10.0
    static let maxTrackedSubframes: Int = 256
    var routeOrigins: [String: String] = [:]
    /// When each third-party frame's in-flight request started: such a request counts for settling
    /// only for a short while, so a frame that never finishes one cannot stall the page.
    var untrustedSince: [String: UntrustedFlight] = [:]
    /// Per cross-origin frame origin: when its settle budget started and its latest request.
    /// A frame counts for settling for `untrustedSettleWindow` in total, however many requests it
    /// chains, until it has been idle that long.
    var untrustedWindows: [String: (start: Date, last: Date)] = [:]
    static let untrustedSettleWindow: TimeInterval = 2
    private var nextBodyNo = 1

    /// Asks the page bridge for a kept response body. The answer arrives as a token'd message
    /// (no promise is awaited in the page's realm); `completion` gets its JSON text.
    func requestBody(id: String, completion: @escaping (String) -> Void) {
        let no = nextBodyNo
        nextBodyNo += 1
        let unavailable = "{\"unavailable\":true}"
        var done = false
        let finish: (String) -> Void = { [weak self] json in
            if done { return }
            done = true
            self?.pendingBodies.removeValue(forKey: no)
            completion(json)
        }
        pendingBodies[no] = finish
        DispatchQueue.main.asyncAfter(deadline: .now() + 20) { finish(unavailable) }
        guard let idJson = encodeJsonString([id]) else { finish(unavailable); return }
        let script = "(window['\(bridgeKey)'] ? (window['\(bridgeKey)'].getBody('\(bridgeToken)', \(no), \(idJson)[0]), true) : false)"
        webView.evaluateJavaScript(script, in: nil, in: .page) { res in
            if case .success(let v) = res, (v as? Bool) == true { return }
            finish(unavailable)
        }
    }
    private var routeCounter: UInt64 = 1
    private var pendingRoutes: [String: PendingRouteReply] = [:]
    private var dialogCounter: UInt64 = 1
    private var pendingDialogs: [String: PendingDialogHandler] = [:]
    private var prExposedBindings: Set<String> = []
    private var bindingScripts: [String] = []
    private var bindingCounter: UInt64 = 1
    private var pendingBindings: [String: @MainActor (Any?, String?) -> Void] = [:]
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
        injectedConfiguration: WKWebViewConfiguration? = nil,
        ignoreHttpsErrors: Bool = false,
        javascriptEnabled: Bool = true,
        acceptDownloads: Bool = true,
        customUserAgent: String? = nil,
        hasTouch: Bool = false,
        isMobile: Bool = false,
        offline: Bool = false,
        proxyPort: Int? = nil,
        proxyUsername: String? = nil,
        proxyPassword: String? = nil,
        inheritedNativeProxyActive: Bool = false
    ) {
        self.contextId = contextId
        self.rootContextId = contextId
        self.pageId = pageId
        self.viewportWidth = max(1, width)
        self.viewportHeight = max(1, height)
        self.deviceScaleFactor = max(1.0, deviceScaleFactor)
        self.extraHeaders = extraHeaders
        self.isPopup = injectedConfiguration != nil
        self.ignoreHttpsErrors = ignoreHttpsErrors
        self.javascriptEnabled = javascriptEnabled
        self.acceptDownloads = acceptDownloads
        self.customUserAgent = customUserAgent
        self.hasTouch = hasTouch
        self.isMobile = isMobile
        self.isOffline = offline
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
            self.nativeProxyActive = inheritedNativeProxyActive
        } else {
            self.dataStore = sharedDataStore ?? WKWebsiteDataStore.nonPersistent()
            if #available(macOS 14.0, *),
               sharedDataStore == nil,
               let port = proxyPort,
               port > 0, port <= 65535,
               let nwPort = NWEndpoint.Port(rawValue: UInt16(port)) {
                let endpoint = NWEndpoint.hostPort(host: .ipv4(.loopback), port: nwPort)
                var proxyConfig = ProxyConfiguration(httpCONNECTProxy: endpoint)
                proxyConfig.allowFailover = false
                proxyConfig.excludedDomains = []
                if let user = proxyUsername, let pass = proxyPassword {
                    proxyConfig.applyCredential(username: user, password: pass)
                }
                self.dataStore.proxyConfigurations = [proxyConfig]
                self.nativeProxyActive = true
            } else {
                self.nativeProxyActive = inheritedNativeProxyActive
            }
            self.controller = WKUserContentController()
            self.config = WKWebViewConfiguration()
            self.config.websiteDataStore = self.dataStore
            self.config.userContentController = self.controller
            self.config.preferences.javaScriptCanOpenWindowsAutomatically = true
            if #available(macOS 12.3, *) {
                self.config.preferences.isElementFullscreenEnabled = false
            }
        }
        self.config.defaultWebpagePreferences.allowsContentJavaScript = javascriptEnabled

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

        self.webView = PlayRightWebView(
            frame: NSRect(x: 0, y: 0, width: self.viewportWidth, height: self.viewportHeight),
            configuration: self.config
        )
        if let ua = customUserAgent {
            self.webView.customUserAgent = ua
        }
        self.window.contentView = self.webView
        self.window.makeFirstResponder(self.webView)
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: self.window)
        NotificationCenter.default.post(name: NSWindow.didBecomeMainNotification, object: self.window)

        super.init()

        self.controller.add(self, contentWorld: .page, name: "prTelemetry")
        self.controller.addScriptMessageHandler(self, contentWorld: .page, name: "prRoute")
        self.controller.addScriptMessageHandler(self, contentWorld: .page, name: "prBinding")
        self.controller.add(self, contentWorld: self.playrightWorld, name: "prFrame")
        self.trackedFrames["main"] = TrackedWebKitFrame(
            frameId: "main",
            parentFrameId: nil,
            name: "",
            url: "about:blank",
            docId: "main",
            frameInfo: nil,
            isMain: true,
            order: 0
        )
        self.webView.navigationDelegate = self
        self.webView.uiDelegate = self
        // Same-document changes (History API, fragments) never reach the navigation delegate:
        // `page.url()` follows them through the web view's URL. While a document loads, its URL
        // is reported at commit instead (the web view shows a provisional URL until then).
        urlObservation = webView.observe(\.url, options: [.new]) { [weak self] _, _ in
            MainActor.assumeIsolated {
                guard let self = self, !self.provisionalNavigationInFlight else { return }
                self.reportCurrentUrl()
                if self.pendingHistoryNav {
                    DispatchQueue.main.async { [weak self] in
                        MainActor.assumeIsolated {
                            guard let self = self, self.pendingHistoryNav, !self.provisionalNavigationInFlight, !self.webView.isLoading else { return }
                            let u = self.webView.url?.absoluteString ?? "about:blank"
                            let t = self.webView.title ?? ""
                            self.trackedFrames["main"]?.url = u
                            self.completePendingNavigation(.success((u, t)))
                        }
                    }
                }
            }
        }
        loadingObservation = webView.observe(\.isLoading, options: [.new]) { [weak self] _, _ in
            MainActor.assumeIsolated {
                guard let self = self, self.pendingHistoryNav, !self.provisionalNavigationInFlight, !self.webView.isLoading else { return }
                DispatchQueue.main.async { [weak self] in
                    MainActor.assumeIsolated {
                        guard let self = self, self.pendingHistoryNav, !self.provisionalNavigationInFlight, !self.webView.isLoading else { return }
                        let u = self.webView.url?.absoluteString ?? "about:blank"
                        let t = self.webView.title ?? ""
                        self.trackedFrames["main"]?.url = u
                        self.completePendingNavigation(.success((u, t)))
                    }
                }
            }
        }
        nextToken = bridgeToken
        issuedTokens = [bridgeToken]
        rebuildUserScripts()
    }

    static func acceptLanguageHeader(for locale: String) -> String {
        let trimmed = locale
            .components(separatedBy: .newlines)
            .joined()
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        if trimmed.contains(",") || trimmed.contains(";") {
            return trimmed
        }
        let normalized = trimmed.replacingOccurrences(of: "_", with: "-")
        if let dashIdx = normalized.firstIndex(of: "-") {
            let base = String(normalized[..<dashIdx])
            if !base.isEmpty && base.lowercased() != normalized.lowercased() {
                return "\(normalized),\(base);q=0.9"
            }
        }
        return normalized
    }

    /// Case-insensitively merges `overlay` headers on top of `base` headers.
    static func mergeHeaderDicts(_ base: [String: String], overlay: [String: String]) -> [String: String] {
        guard !overlay.isEmpty else { return base }
        var merged = base
        for (k, v) in overlay {
            let lower = k.lowercased()
            for existingKey in merged.keys where existingKey.lowercased() == lower {
                merged.removeValue(forKey: existingKey)
            }
            merged[k] = v
        }
        return merged
    }

    /// Context + page extra headers merged with an emulated `Accept-Language` (unless overridden explicitly).
    var effectiveExtraHeaders: [String: String] {
        var merged = Self.mergeHeaderDicts(extraHeaders, overlay: pageExtraHeaders)
        if let loc = emulatedLocale, !loc.isEmpty {
            let hasAcceptLang = merged.keys.contains { $0.lowercased() == "accept-language" }
            if !hasAcceptLang {
                let headerVal = Self.acceptLanguageHeader(for: loc)
                if !headerVal.isEmpty {
                    merged["Accept-Language"] = headerVal
                }
            }
        }
        return merged
    }

    /// Extra headers as the bridge sees them (popups omit context `extraHeaders`, keeping page headers + emulated `Accept-Language`).
    /// When `nativeProxyActive` is true, plain `http://` requests bypass the JS wrapper so only `https://` uses this.
    var bridgeHeaders: [String: String] {
        if isPopup {
            var merged = pageExtraHeaders
            if let loc = emulatedLocale, !loc.isEmpty {
                let hasAcceptLang = merged.keys.contains { $0.lowercased() == "accept-language" }
                if !hasAcceptLang {
                    let headerVal = Self.acceptLanguageHeader(for: loc)
                    if !headerVal.isEmpty {
                        merged["Accept-Language"] = headerVal
                    }
                }
            }
            return merged
        }
        return effectiveExtraHeaders
    }

    func hasPermission(_ name: String, forOrigin origin: String) -> Bool {
        if let star = grantedPermissions["*"], star.contains(name) {
            return true
        }
        if let scoped = grantedPermissions[origin], scoped.contains(name) {
            return true
        }
        return false
    }

    func buildTouchMobileScript() -> String {
        let touchFlag = hasTouch ? "true" : "false"
        let mobileFlag = isMobile ? "true" : "false"
        return """
        (() => {
          'use strict';
          const G = globalThis;
          const REG = Symbol.for('playright.touchMobileEmulation');
          if (G[REG]) return;
          const hasTouch = \(touchFlag);
          const isMobile = \(mobileFlag);
          Object.defineProperty(G, REG, {
            value: { hasTouch, isMobile },
            configurable: true,
            writable: false,
            enumerable: false,
          });
          if (hasTouch) {
            try {
              const navProto = G.Navigator && G.Navigator.prototype;
              Object.defineProperty(navProto || G.navigator, 'maxTouchPoints', {
                get() { return 5; },
                configurable: true,
                enumerable: true,
              });
            } catch (_) {
              try {
                Object.defineProperty(G.navigator, 'maxTouchPoints', {
                  get() { return 5; },
                  configurable: true,
                  enumerable: true,
                });
              } catch (_) {}
            }
            if (!('ontouchstart' in G)) {
              try {
                Object.defineProperty(G, 'ontouchstart', {
                  value: null,
                  writable: true,
                  configurable: true,
                  enumerable: true,
                });
              } catch (_) {}
            }
          }
          const coarse = hasTouch || isMobile;
          const noHover = isMobile;
          if (typeof G.matchMedia === 'function') {
            const prevMatchMedia = G.matchMedia.bind(G);
            const TRUE_EXPR = '(min-width: 0px)';
            const FALSE_EXPR = '(max-width: 0px)';
            const HAS_RE = /\\(\\s*(?:any-)?(?:pointer|hover)\\s*:\\s*[a-z-]+\\s*\\)/i;
            const FEATURE_RE = /\\(\\s*(any-pointer|pointer|any-hover|hover)\\s*:\\s*([a-z-]+)\\s*\\)/gi;
            const evalFeat = (name, val) => {
              const k = name.toLowerCase();
              const v = val.toLowerCase();
              if (k === 'pointer' || k === 'any-pointer') {
                if (v === 'coarse') return coarse;
                if (v === 'fine') return !coarse;
                if (v === 'none') return false;
              }
              if (k === 'hover' || k === 'any-hover') {
                if (v === 'none') return noHover;
                if (v === 'hover') return !noHover;
              }
              return null;
            };
            const rewrite = (q) => String(q).replace(FEATURE_RE, (full, name, val) => {
              const res = evalFeat(name, val);
              if (res === null) return full;
              return res ? TRUE_EXPR : FALSE_EXPR;
            });
            const wrapped = function matchMedia(query) {
              const qStr = String(query);
              if (!HAS_RE.test(qStr)) return prevMatchMedia(qStr);
              const origMedia = prevMatchMedia(qStr).media;
              const inner = prevMatchMedia(rewrite(qStr));
              const listeners = new Set();
              let onchangeFn = null;
              return {
                get media() { return origMedia; },
                get matches() { return inner.matches; },
                get onchange() { return onchangeFn; },
                set onchange(fn) { onchangeFn = typeof fn === 'function' ? fn : null; },
                addEventListener(type, fn) { if (type === 'change' && typeof fn === 'function') listeners.add(fn); },
                removeEventListener(type, fn) { if (type === 'change') listeners.delete(fn); },
                addListener(fn) { if (typeof fn === 'function') listeners.add(fn); },
                removeListener(fn) { listeners.delete(fn); },
                dispatchEvent(ev) {
                  if (ev && ev.type === 'change') {
                    if (typeof onchangeFn === 'function') { try { onchangeFn.call(this, ev); } catch (_) {} }
                    for (const fn of Array.from(listeners)) { try { fn.call(this, ev); } catch (_) {} }
                  }
                  return true;
                },
              };
            };
            try {
              Object.defineProperty(G, 'matchMedia', {
                value: wrapped,
                writable: true,
                configurable: true,
                enumerable: false,
              });
            } catch (_) {}
          }
        })();
        """
    }

    func buildOfflineScript(dispatchEvent: Bool) -> String {
        let nextOffline = isOffline ? "true" : "false"
        let shouldDispatch = dispatchEvent ? "true" : "false"
        return """
        (() => {
          'use strict';
          const G = globalThis;
          const REG = Symbol.for('playright.offline');
          const nextOffline = \(nextOffline);
          const shouldDispatch = \(shouldDispatch);
          let state = G[REG];
          if (!state) {
            state = { offline: false };
            try {
              const navProto = G.Navigator && G.Navigator.prototype;
              const origDesc = navProto ? Object.getOwnPropertyDescriptor(navProto, 'onLine') : null;
              const origGet = origDesc && origDesc.get;
              Object.defineProperty(navProto || G.navigator, 'onLine', {
                configurable: true,
                enumerable: true,
                get() {
                  if (state.offline) return false;
                  return origGet ? origGet.call(this) : true;
                },
              });
            } catch (_) {
              try {
                Object.defineProperty(G.navigator, 'onLine', {
                  configurable: true,
                  enumerable: true,
                  get() { return !state.offline; },
                });
              } catch (_) {}
            }
            Object.defineProperty(G, REG, {
              value: state,
              configurable: true,
              writable: false,
              enumerable: false,
            });
          }
          const prev = state.offline;
          state.offline = nextOffline;
          if (shouldDispatch && prev !== nextOffline) {
            try {
              G.dispatchEvent(new Event(nextOffline ? 'offline' : 'online'));
            } catch (_) {}
          }
        })();
        """
    }

    func initialEmulationScript() -> String? {
        var parts: [String] = []
        if hasTouch || isMobile {
            parts.append(buildTouchMobileScript())
        }
        if isOffline {
            parts.append(buildOfflineScript(dispatchEvent: false))
        }
        return parts.isEmpty ? nil : parts.joined(separator: "\n")
    }

    func buildPermissionsScript() -> String {
        let serializable: [String: [String]] = grantedPermissions.mapValues { Array($0).sorted() }
        let grantsJson = encodeJsonString(serializable) ?? "{}"
        return """
        (() => {
          'use strict';
          const G = globalThis;
          const REG = Symbol.for('playright.permissions');
          const nextGrants = \(grantsJson);
          const prior = G[REG];
          if (prior) {
            prior.set(nextGrants);
            return;
          }
          let grants = {};
          const tracked = [];
          const isGranted = (name) => {
            if (!name) return false;
            const star = grants['*'];
            if (Array.isArray(star) && star.includes(name)) return true;
            const orig = (G.location && G.location.origin) || '';
            if (orig && orig !== 'null') {
              const list = grants[orig];
              if (Array.isArray(list) && list.includes(name)) return true;
            }
            return false;
          };
          const makeStatus = (rawName, permName, fallbackState) => {
            const listeners = new Set();
            let onchangeFn = null;
            const currentState = () => (isGranted(permName) ? 'granted' : fallbackState);
            const st = { lastState: currentState() };
            const statusObj = {
              get name() { return rawName; },
              get state() { return currentState(); },
              get onchange() { return onchangeFn; },
              set onchange(fn) { onchangeFn = typeof fn === 'function' ? fn : null; },
              addEventListener(type, fn) { if (type === 'change' && typeof fn === 'function') listeners.add(fn); },
              removeEventListener(type, fn) { if (type === 'change') listeners.delete(fn); },
              dispatchEvent(ev) {
                if (ev && ev.type === 'change') {
                  if (typeof onchangeFn === 'function') { try { onchangeFn.call(statusObj, ev); } catch (_) {} }
                  for (const fn of Array.from(listeners)) { try { fn.call(statusObj, ev); } catch (_) {} }
                }
                return true;
              },
            };
            if (typeof WeakRef === 'function') {
              tracked.push({ ref: new WeakRef(statusObj), st, currentState });
            }
            return statusObj;
          };
          if (G.navigator && G.navigator.permissions && typeof G.navigator.permissions.query === 'function') {
            const permsObj = G.navigator.permissions;
            const origQuery = permsObj.query.bind(permsObj);
            const permsProto = Object.getPrototypeOf(permsObj);
            const queryFn = function query(desc) {
              const rawName = desc && typeof desc.name === 'string' ? desc.name : '';
              const permName = rawName === 'midi' && desc && desc.sysex ? 'midi-sysex' : rawName;
              if (isGranted(permName)) {
                return Promise.resolve(makeStatus(rawName, permName, 'prompt'));
              }
              return origQuery(desc);
            };
            try {
              Object.defineProperty(permsProto, 'query', {
                value: queryFn, writable: true, configurable: true, enumerable: false,
              });
            } catch (_) {
              try {
                Object.defineProperty(permsObj, 'query', {
                  value: queryFn, writable: true, configurable: true, enumerable: false,
                });
              } catch (_) {}
            }
          }
          if (typeof G.Notification === 'function') {
            try {
              const origPermDesc = Object.getOwnPropertyDescriptor(G.Notification, 'permission');
              if (origPermDesc && origPermDesc.configurable) {
                Object.defineProperty(G.Notification, 'permission', {
                  configurable: true,
                  enumerable: true,
                  get() {
                    if (isGranted('notifications')) return 'granted';
                    return origPermDesc.get ? origPermDesc.get.call(this) : 'default';
                  },
                });
              }
              const origReq = G.Notification.requestPermission;
              if (typeof origReq === 'function') {
                Object.defineProperty(G.Notification, 'requestPermission', {
                  configurable: true,
                  writable: true,
                  enumerable: false,
                  value: function requestPermission(cb) {
                    if (isGranted('notifications')) {
                      if (typeof cb === 'function') { try { cb('granted'); } catch (_) {} }
                      return Promise.resolve('granted');
                    }
                    return origReq.apply(this, arguments);
                  },
                });
              }
            } catch (_) {}
          }
          Object.defineProperty(G, REG, {
            configurable: true,
            writable: true,
            enumerable: false,
            value: {
              set(g) {
                grants = g && typeof g === 'object' ? g : {};
                for (let i = tracked.length - 1; i >= 0; i--) {
                  const e = tracked[i];
                  const obj = e.ref.deref();
                  if (!obj) { tracked.splice(i, 1); continue; }
                  const ns = e.currentState();
                  if (ns !== e.st.lastState) {
                    e.st.lastState = ns;
                    obj.dispatchEvent(new Event('change'));
                  }
                }
              },
            },
          });
          G[REG].set(nextGrants);
        })();
        """
    }

    func resetInFlight() {
        inFlight.removeAll()
        untrustedSince.removeAll()
        untrustedWindows.removeAll()
        navStartingAt = nil
    }

    /// A main-frame navigation started: the document it commits is injected with a new token.
    func rotateToken() {
        let t = Self.newToken()
        nextToken = t
        issuedTokens.append(t)
        while issuedTokens.count > 32, let i = issuedTokens.firstIndex(where: { $0 != bridgeToken && $0 != t }) {
            issuedTokens.remove(at: i)
        }
        rebuildUserScripts()
    }

    /// The document that holds `token` announced itself: it is the live one, the others' tokens
    /// stop being accepted, and it gets the current header and route state.
    func activateDocument(token: String) {
        bridgeToken = token
        let hdrJson = encodeJsonString(bridgeHeaders) ?? "{}"
        let patJson = encodeJsonString(routePatterns) ?? "[]"
        let offVal = isOffline ? "true" : "false"
        webView.evaluateJavaScript("window['\(bridgeKey)'] && (window['\(bridgeKey)'].setHeaders('\(token)', \(hdrJson)), window['\(bridgeKey)'].setRoutes('\(token)', \(patJson)), window['\(bridgeKey)'].setOffline('\(token)', \(offVal)));", in: nil, in: .page, completionHandler: nil)
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        provisionalNavigationInFlight = true
        navStartingAt = nil
        rotateToken()
        if pendingDocRequestId == nil, let staged = stagedDocAction {
            stagedDocAction = nil
            if let curUrl = webView.url?.absoluteString, staged.url == curUrl {
                _ = emitMainFrameDocRequestStarted(
                    urlStr: staged.url,
                    method: staged.method,
                    reqHdrs: staged.headers,
                    redirFrom: nil
                )
            }
        }
    }

    /// `request` with the context's extra headers added, or nil when it has them all (or is not a
    /// plain http(s) GET).
    /// True when `to` is the current document's URL with only the fragment differing (or added).
    static func isFragmentOnlyChange(from: URL?, to: URL?) -> Bool {
        guard let from = from, let to = to, to.fragment != nil,
              var a = URLComponents(url: from, resolvingAgainstBaseURL: false),
              var b = URLComponents(url: to, resolvingAgainstBaseURL: false) else { return false }
        a.fragment = nil
        b.fragment = nil
        return a.string == b.string
    }

    /// Apple's `nw_proxy_config` always bypasses bare loopback hosts (`127.0.0.0/8`, `localhost`,
    /// `::1`). Those (and `https://`) stay on the JS/WKNavigationDelegate fallback while all other
    /// `http://` hosts (including `*.localhost`) flow through the native per-context proxy.
    static func isLoopbackHost(_ rawHost: String) -> Bool {
        var h = rawHost.lowercased()
        if h.hasPrefix("[") && h.hasSuffix("]") {
            h = String(h.dropFirst().dropLast())
        }
        while h.hasSuffix(".") {
            h.removeLast()
        }
        if h == "localhost" || h == "::1" {
            return true
        }
        let ipv4Candidate: String
        if h.hasPrefix("::ffff:") {
            let tail = String(h.dropFirst("::ffff:".count))
            if tail.hasPrefix("7f") && tail.contains(":") {
                return true
            }
            ipv4Candidate = tail
        } else {
            ipv4Candidate = h
        }
        let parts = ipv4Candidate.split(separator: ".", omittingEmptySubsequences: false)
        if parts.count == 4,
           let a = UInt8(parts[0]), a == 127,
           UInt8(parts[1]) != nil,
           UInt8(parts[2]) != nil,
           UInt8(parts[3]) != nil {
            return true
        }
        return false
    }

    func isNativeProxiedHttp(_ url: URL) -> Bool {
        guard nativeProxyActive, url.scheme?.lowercased() == "http",
              let host = url.host, !host.isEmpty else { return false }
        return !Self.isLoopbackHost(host)
    }

    func isNativeProxiedHttpString(_ raw: String) -> Bool {
        guard nativeProxyActive, let url = URL(string: raw) else { return false }
        return isNativeProxiedHttp(url)
    }

    func requestWithExtraHeaders(_ request: URLRequest) -> URLRequest? {
        let headers = effectiveExtraHeaders
        guard !headers.isEmpty,
              let url = request.url,
              let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https",
              !isNativeProxiedHttp(url),
              (request.httpMethod ?? "GET") == "GET" else { return nil }
        let userSetAcceptLang = extraHeaders.keys.contains { $0.lowercased() == "accept-language" }
            || pageExtraHeaders.keys.contains { $0.lowercased() == "accept-language" }
        var out = request
        var changed = false
        for (k, v) in headers {
            let isEmulatedAcceptLang = emulatedLocale != nil && !userSetAcceptLang && k.lowercased() == "accept-language"
            if request.value(forHTTPHeaderField: k) == nil || (isEmulatedAcceptLang && request.value(forHTTPHeaderField: k) != v) {
                out.setValue(v, forHTTPHeaderField: k)
                changed = true
            }
        }
        return changed ? out : nil
    }

    // MARK: - Downloads

    /// Downloads in flight: id, source URL, suggested name.
    var activeDownloads: [ObjectIdentifier: (id: String, url: String, name: String, dest: URL)] = [:]
    var downloadsById: [String: WKDownload] = [:]
    /// `download="name"` of clicked anchors, by absolute URL.
    var downloadNameHints: [String: String] = [:]

    /// Stored in a directory private to the root context, removed with it (never ~/Downloads).
    var downloadDir: URL {
        if let root = ProcessInfo.processInfo.environment["PLAYRIGHT_DOWNLOAD_ROOT"] {
            return URL(fileURLWithPath: root, isDirectory: true).appendingPathComponent(rootContextId)
        }
        return FileManager.default.temporaryDirectory
            .appendingPathComponent("playright-downloads")
            .appendingPathComponent(String(ProcessInfo.processInfo.processIdentifier))
            .appendingPathComponent(rootContextId)
    }

    func emitDownload(id: String, url: String, name: String, state: String, path: String? = nil, error: String? = nil) {
        var kind: [String: Any] = [
            "type": "download", "download_id": id, "url": url,
            "suggested_filename": name, "state": state,
        ]
        if let path { kind["path"] = path }
        if let error { kind["error"] = error }
        server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": kind])
    }

    func registerDownload(_ download: WKDownload, fallbackURL: URL?) {
        download.delegate = self
        let id = UUID().uuidString
        let url = download.originalRequest?.url?.absoluteString ?? fallbackURL?.absoluteString ?? ""
        activeDownloads[ObjectIdentifier(download)] = (id, url, "download", downloadDir.appendingPathComponent(id))
        downloadsById[id] = download
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        registerDownload(download, fallbackURL: navigationAction.request.url)
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        registerDownload(download, fallbackURL: navigationResponse.response.url)
        if navigationResponse.isForMainFrame {
            provisionalNavigationInFlight = false
            clearPendingDocTracking()
            reportCurrentUrl()
            server?.emitEvent(event: "navigation_ended", pageId: pageId, payload: [:])
        }
    }

    func download(_ download: WKDownload, decideDestinationUsing response: URLResponse, suggestedFilename: String, completionHandler: @escaping @MainActor (URL?) -> Void) {
        guard acceptDownloads, let entry = activeDownloads[ObjectIdentifier(download)] else {
            if let entry = activeDownloads.removeValue(forKey: ObjectIdentifier(download)) {
                downloadsById.removeValue(forKey: entry.id)
            }
            completionHandler(nil)
            return
        }
        try? FileManager.default.createDirectory(at: downloadDir, withIntermediateDirectories: true)
        let name = Self.safeDownloadName(downloadNameHints[entry.url].flatMap { $0.isEmpty ? nil : $0 } ?? suggestedFilename)
        activeDownloads[ObjectIdentifier(download)] = (entry.id, entry.url, name, entry.dest)
        emitDownload(id: entry.id, url: entry.url, name: name, state: "started")
        completionHandler(entry.dest)
    }

    func downloadDidFinish(_ download: WKDownload) {
        guard let entry = activeDownloads.removeValue(forKey: ObjectIdentifier(download)) else { return }
        downloadsById.removeValue(forKey: entry.id)
        emitDownload(id: entry.id, url: entry.url, name: entry.name, state: "completed", path: entry.dest.path)
    }

    func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
        guard let entry = activeDownloads.removeValue(forKey: ObjectIdentifier(download)) else { return }
        downloadsById.removeValue(forKey: entry.id)
        let ns = error as NSError
        let canceled = ns.domain == NSURLErrorDomain && ns.code == NSURLErrorCancelled
        emitDownload(id: entry.id, url: entry.url, name: entry.name, state: canceled ? "canceled" : "failed",
                     error: canceled ? "canceled" : ns.localizedDescription)
    }

    func download(_ download: WKDownload, didReceive challenge: URLAuthenticationChallenge, completionHandler: @escaping @MainActor (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        if ignoreHttpsErrors,
           challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
           let trust = challenge.protectionSpace.serverTrust {
            completionHandler(.useCredential, URLCredential(trust: trust))
            return
        }
        completionHandler(.performDefaultHandling, nil)
    }

    func cancelDownload(id: String) -> Bool {
        guard let d = downloadsById[id] else { return false }
        // `WKDownload.cancel` does not report through the delegate: report it here.
        if let entry = activeDownloads.removeValue(forKey: ObjectIdentifier(d)) {
            downloadsById.removeValue(forKey: id)
            emitDownload(id: entry.id, url: entry.url, name: entry.name, state: "canceled", error: "canceled")
        }
        d.cancel { _ in }
        return true
    }

    func dispose() {
        urlObservation?.invalidate()
        urlObservation = nil
        loadingObservation?.invalidate()
        loadingObservation = nil
        isDisposed = true
        clearPendingDocTracking()
        bridgeCookieSnaps.removeAll()
        bridgeCookieSnapOrder.removeAll()
        noStoreHistoryUrls.removeAll()
        // Downloads still running are cancelled before their directory goes.
        for (_, d) in downloadsById { d.cancel { _ in } }
        downloadsById.removeAll()
        activeDownloads.removeAll()
        downloadNameHints.removeAll()
        resetInFlight()
        if rootContextId == contextId {
            try? FileManager.default.removeItem(at: downloadDir)
            // The helper's own directory goes once its last context is gone (only if empty).
            _ = rmdir(downloadDir.deletingLastPathComponent().path)
        }
        for (_, finish) in pendingBodies { finish("{\"unavailable\":true}") }
        failPendingEvals(reason: "page disposed")
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 2, userInfo: [NSLocalizedDescriptionKey: "page disposed"])))
        resetInFlight()
        if let parent = parentHost {
            parent.popupQueue.removeAll { $0.0 == contextId }
            parentHost = nil
        }
        abortPendingRoutes(reason: "page closed")
        abortPendingBindings(reason: "page closed")
        clearPendingDialogs()
        controller.removeAllUserScripts()
        controller.removeScriptMessageHandler(forName: "prTelemetry", contentWorld: .page)
        controller.removeScriptMessageHandler(forName: "prRoute", contentWorld: .page)
        controller.removeScriptMessageHandler(forName: "prBinding", contentWorld: .page)
        controller.removeScriptMessageHandler(forName: "prFrame", contentWorld: playrightWorld)
        clearSubframes(emitDetached: false)
        trackedFrames.removeAll()
        webView.stopLoading()
        webView.navigationDelegate = nil
        webView.uiDelegate = nil
        webView.removeFromSuperview()
        window.close()
    }

    func setViewport(width: Int, height: Int, dpr: Double) {
        let prevDpr = self.deviceScaleFactor
        self.viewportWidth = max(1, width)
        self.viewportHeight = max(1, height)
        self.deviceScaleFactor = max(1.0, dpr)
        let frame = NSRect(x: 0, y: 0, width: self.viewportWidth, height: self.viewportHeight)
        window.setContentSize(NSSize(width: self.viewportWidth, height: self.viewportHeight))
        webView.frame = frame
        window.layoutIfNeeded()
        if abs(self.deviceScaleFactor - prevDpr) > 0.001 || abs(self.deviceScaleFactor - 1.0) > 0.001 {
            rebuildUserScripts()
            if abs(self.deviceScaleFactor - 1.0) > 0.001 {
                let dprJs = "try { Object.defineProperty(window, 'devicePixelRatio', { configurable: true, get: function() { return \(self.deviceScaleFactor); } }); } catch (_) {}"
                webView.evaluateJavaScript(dprJs, completionHandler: nil)
            } else {
                webView.evaluateJavaScript("try { delete window.devicePixelRatio; } catch (_) {}", completionHandler: nil)
            }
        }
    }

    private func abortPendingRoutes(reason: String) {
        guard !pendingRoutes.isEmpty else { return }
        let drained = pendingRoutes
        pendingRoutes.removeAll()
        routeOrigins.removeAll()
        for (_, pending) in drained {
            pending.replyHandler(Self.jsonReply(["resolution": "abort", "error_reason": reason]), nil)
        }
    }

    private func abortPendingBindings(reason: String) {
        guard !pendingBindings.isEmpty else { return }
        let drained = pendingBindings
        pendingBindings.removeAll()
        let reply = Self.jsonReply(["error": reason])
        for (_, handler) in drained {
            handler(reply, nil)
        }
    }

    static func jsonStringLiteral(_ s: String) -> String {
        if let data = try? JSONEncoder().encode(s), let out = String(data: data, encoding: .utf8) {
            return out
        }
        return "\"\""
    }

    static func bindingWrapperSource(name: String) -> String {
        let nameJson = jsonStringLiteral(name)
        return """
        (() => {
          const __name = \(nameJson);
          const __encodeArg = (v) => (v === undefined ? { __pr_undef: true } : v);
          globalThis[__name] = function(...args) {
            let payload;
            try {
              payload = JSON.stringify({
                name: __name,
                args: args.map(__encodeArg),
                isMainFrame: window === window.top,
                frameUrl: String(window.location ? window.location.href : ''),
                frameName: String(window.name || '')
              });
            } catch (e) {
              return Promise.reject(e instanceof Error ? e : new Error(String(e)));
            }
            const mh = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.prBinding;
            if (!mh) {
              return Promise.reject(new Error('PlayRight WebKit binding bridge unavailable'));
            }
            return mh.postMessage(payload).then((raw) => {
              const res = typeof raw === 'string' ? JSON.parse(raw) : raw;
              if (res && res.error !== undefined && res.error !== null) {
                const err = new Error(String(res.error));
                if (res.error_stack) err.stack = String(res.error_stack);
                throw err;
              }
              return res && res.has_result ? res.result : undefined;
            });
          };
        })();
        """
    }

    func exposeBinding(name: String, completion: @escaping @MainActor (Result<Void, Error>) -> Void) {
        if prExposedBindings.contains(name) {
            completion(.failure(NSError(
                domain: "WebKitPage",
                code: 10,
                userInfo: [NSLocalizedDescriptionKey: "Function \"\(name)\" has been already registered"]
            )))
            return
        }
        prExposedBindings.insert(name)
        let wrapperJs = Self.bindingWrapperSource(name: name)
        bindingScripts.append(wrapperJs)
        rebuildUserScripts()
        webView.evaluateJavaScript(wrapperJs + "\ntrue;", in: nil, in: .page) { _ in
            completion(.success(()))
        }
    }

    func resolveBinding(callId: String, hasResult: Bool, result: Any?, error: String?, errorStack: String?) {
        guard let handler = pendingBindings.removeValue(forKey: callId) else { return }
        var obj: [String: Any] = ["has_result": hasResult]
        if let err = error {
            obj["error"] = err
        }
        if let stack = errorStack {
            obj["error_stack"] = stack
        }
        if hasResult {
            obj["result"] = result ?? NSNull()
        }
        handler(Self.jsonReply(obj), nil)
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
        let hdrJson = encodeJsonString(bridgeHeaders) ?? "{}"
        webView.evaluateJavaScript("window['\(bridgeKey)'] && window['\(bridgeKey)'].setHeaders('\(bridgeToken)', \(hdrJson));", in: nil, in: .page, completionHandler: nil)
    }

    func updatePageExtraHeaders(_ headers: [String: String]) {
        pageExtraHeaders = headers
        rebuildUserScripts()
        let hdrJson = encodeJsonString(bridgeHeaders) ?? "{}"
        webView.evaluateJavaScript("window['\(bridgeKey)'] && window['\(bridgeKey)'].setHeaders('\(bridgeToken)', \(hdrJson));", in: nil, in: .page, completionHandler: nil)
    }

    func updateRoutePatterns(_ patterns: [String]) {
        routePatterns = patterns
        if patterns.isEmpty {
            for (_, pending) in pendingRoutes {
                pending.replyHandler(Self.jsonReply(["resolution": "continue"]), nil)
            }
            pendingRoutes.removeAll()
        routeOrigins.removeAll()
        }
        rebuildUserScripts()
        let patJson = encodeJsonString(patterns) ?? "[]"
        webView.evaluateJavaScript("window['\(bridgeKey)'] && window['\(bridgeKey)'].setRoutes('\(bridgeToken)', \(patJson));", in: nil, in: .page, completionHandler: nil)
        // Third-party frames: their handle takes the empty token (it only ever configures its own realm).
        for entry in lowTrustFrames {
            let frame = entry.frame
            // Ends in `true`: an older WebKit refuses a completion value it cannot serialise (undefined).
            webView.evaluateJavaScript("window['\(bridgeKey)'] ? (window['\(bridgeKey)'].setRoutes('', \(patJson)), true) : false;", in: frame, in: .page) { [weak self] res in
                if case .failure(let err) = res, !Self.isUnsupportedResultType(err) { self?.lowTrustFrames.removeAll { $0.frame === frame } }
            }
        }
    }

    func rebuildUserScripts() {
        controller.removeAllUserScripts()

        if let emu = emulationScript {
            controller.addUserScript(WKUserScript(source: emu, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
        if let mediaEmu = mediaEmulationScript {
            controller.addUserScript(WKUserScript(source: mediaEmu, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
        if hasTouch || isMobile {
            controller.addUserScript(WKUserScript(source: buildTouchMobileScript(), injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
        if isOffline {
            controller.addUserScript(WKUserScript(source: buildOfflineScript(dispatchEvent: false), injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
        if abs(self.deviceScaleFactor - 1.0) > 0.001 {
            let dprJs = "try { Object.defineProperty(window, 'devicePixelRatio', { configurable: true, get: function() { return \(self.deviceScaleFactor); } }); } catch (_) {}"
            controller.addUserScript(WKUserScript(source: dprJs, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
        if !grantedPermissions.isEmpty {
            controller.addUserScript(WKUserScript(source: buildPermissionsScript(), injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }

        // 1. Isolated PlayRight world bootstrap + pre-installed locator runtime (single source of
        // truth passed from Rust `playright-engine` on startup `ping`).
        if let bootstrapJs = server?.playrightBootstrapJs, !bootstrapJs.isEmpty {
            controller.addUserScript(WKUserScript(source: bootstrapJs, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: playrightWorld))
        }

        // 1a-frames. Isolated-world frame lifecycle reporter (runs in every frame, including cross-origin iframes).
        let frameTrackerScript = """
        (() => {
          try {
            const mh = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.prFrame;
            if (!mh) return;
            const isMain = (window === window.top);
            if (isMain) return;
            const docId = Math.random().toString(36).slice(2) + '-' + Date.now().toString(36);
            try { window.__pr_doc_id = docId; } catch (_) {}
            const getParentInfo = () => {
              let parentDocId = '';
              let parentUrl = '';
              try {
                if (window.parent && window.parent !== window.top) {
                  try { parentDocId = String(window.parent.__pr_doc_id || ''); } catch (_) {}
                  try { parentUrl = String(window.parent.location.href || ''); } catch (_) {}
                  if (!parentUrl) {
                    try { parentUrl = String(document.referrer || ''); } catch (_) {}
                  }
                }
              } catch (_) {}
              return { parentDocId, parentUrl };
            };
            const getName = () => {
              try { if (window.name) return String(window.name); } catch (_) {}
              try {
                const fe = window.frameElement;
                if (fe) return String(fe.getAttribute('name') || fe.id || '');
              } catch (_) {}
              return '';
            };
            const send = (ev) => {
              try {
                const p = getParentInfo();
                mh.postMessage({
                  event: ev,
                  docId: docId,
                  parentDocId: p.parentDocId,
                  parentUrl: p.parentUrl,
                  name: getName(),
                  url: String(location.href || ''),
                  isMain: false
                });
              } catch (_) {}
            };
            send('attached');
            if (document.readyState !== 'loading') {
              send('navigated');
            } else {
              window.addEventListener('DOMContentLoaded', () => send('navigated'), { once: true });
            }
            window.addEventListener('hashchange', () => send('navigated'));
            window.addEventListener('popstate', () => send('navigated'));
            window.addEventListener('pagehide', (e) => {
              if (!e.persisted) send('detached');
            });
          } catch (_) {}
        })();
        """
        controller.addUserScript(WKUserScript(source: frameTrackerScript, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: playrightWorld))

        // 1b. Page-world synchronous password-toggle & shadow-host tracker (single source of truth
        // passed from Rust `playright-engine` on startup `ping`).
        if let secretTrackJs = server?.mainWorldSecretTrackJs, !secretTrackJs.isEmpty {
            controller.addUserScript(WKUserScript(source: secretTrackJs, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }

        // 2. Page-world telemetry, console capture, and fetch/XHR network & route interception bridge
        let patternsJson = encodeJsonString(routePatterns) ?? "[]"
        let headersJson = encodeJsonString(bridgeHeaders) ?? "{}"
        // The token and header state go into the top-level document only; every subframe gets the
        // low-trust variant (it returns at once in a main frame).
        controller.addUserScript(WKUserScript(source: pageBridgeSource(trusted: true, patternsJson: patternsJson, headersJson: headersJson), injectionTime: .atDocumentStart, forMainFrameOnly: true, in: .page))
        controller.addUserScript(WKUserScript(source: pageBridgeSource(trusted: false, patternsJson: patternsJson, headersJson: headersJson), injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))

        for s in userInitScripts {
            controller.addUserScript(WKUserScript(source: s, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page))
        }
        for s in bindingScripts {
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

    /// The page bridge. `trusted`: the main frame and frames of the top document's origin (carry
    /// the page token and the extra-header state). Otherwise a low-trust variant for the other
    /// frames: same fetch/XHR wrappers, routing and telemetry, but no token and no header state,
    /// so nothing secret ever enters those realms; the daemon authenticates their messages by
    /// frame origin instead.
    func pageBridgeSource(trusted: Bool, patternsJson: String, headersJson: String) -> String {
        let buttonsJS = """
          // WebKit reads `MouseEvent.buttons` from the system's pressed-button state (the real
          // pointer, not the synthesized events): track trusted presses and report them instead.
          try {
            let held = 0;
            const bit = (b) => (b === 0 ? 1 : b === 1 ? 4 : b === 2 ? 2 : 0);
            const track = (e) => {
              if (!e.isTrusted) return;
              if (e.type === 'mousedown' || e.type === 'pointerdown') held |= bit(e.button);
              else if (e.type === 'mouseup' || e.type === 'pointerup') held &= ~bit(e.button);
              else held = 0;
            };
            for (const t of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'dragend', 'drop']) {
              window.addEventListener(t, track, true);
            }
            const desc = Object.getOwnPropertyDescriptor(MouseEvent.prototype, 'buttons');
            if (desc && desc.get) {
              Object.defineProperty(MouseEvent.prototype, 'buttons', {
                configurable: true, enumerable: true,
                get() { const v = desc.get.call(this); return this.isTrusted ? held : v; },
              });
            }
          } catch (_) {}

        """
        return """
        (() => {
          \(trusted ? "" : "if (window === window.top) return;")
          // Everything the bridge relies on is captured here, before any page script runs, so a
          // page that later patches a built-in (Object.entries, TextDecoder, btoa, Map, Promise
          // statics, String/Headers/Response prototypes ...) cannot observe or alter what the
          // bridge reads (header values, bodies) or writes.
          const BRIDGE_KEY = '\(bridgeKey)';
          const TOKEN = '\(trusted ? nextToken : "")';
          const uncurry = (f) => Function.prototype.call.bind(f);
          const getter = (proto, name) => uncurry(Object.getOwnPropertyDescriptor(proto, name).get);
          const apply = Reflect.apply;
          const Str = String, Num = Number, isArray = Array.isArray, isView = ArrayBuffer.isView;
          const ObjectEntries = Object.entries, ObjectKeys = Object.keys, ObjectCreate = Object.create;
          const ObjectFreeze = Object.freeze, defProp = Object.defineProperty;
          const MapC = Map, PromiseC = Promise, U8 = Uint8Array, TDC = TextDecoder, ABuf = ArrayBuffer, USP = URLSearchParams;
          const fromCC = String.fromCharCode, btoaF = btoa, atobF = atob;
          const URLC = URL, RegExpC = RegExp;
          const urlHref = getter(URL.prototype, 'href');
          const urlHostname = getter(URL.prototype, 'hostname');
          const reExec = uncurry(RegExp.prototype.exec);
          const sCharCodeAt = uncurry(String.prototype.charCodeAt);
          const TypedArrayProto = Object.getPrototypeOf(Uint8Array.prototype);
          const u8Length = getter(TypedArrayProto, 'length'), u8ByteLength = getter(TypedArrayProto, 'byteLength');
          const abByteLength = getter(ArrayBuffer.prototype, 'byteLength');
          const xhrWithCredentials = getter(XMLHttpRequest.prototype, 'withCredentials');
          const setT = setTimeout, clearT = clearTimeout;
          const mapGet = uncurry(MapC.prototype.get), mapSet = uncurry(MapC.prototype.set);
          const mapDelete = uncurry(MapC.prototype.delete), mapKeys = uncurry(MapC.prototype.keys);
          const mapSize = getter(MapC.prototype, 'size');
          const iterNext = uncurry(Object.getPrototypeOf(new MapC().keys()).next);
          const sLower = uncurry(String.prototype.toLowerCase), sSlice = uncurry(String.prototype.slice);
          const sTrim = uncurry(String.prototype.trim), sIndexOf = uncurry(String.prototype.indexOf);
          const sTest = (re, str) => reExec(re, str) !== null;
          const u8Subarray = uncurry(U8.prototype.subarray), u8Set = uncurry(U8.prototype.set);
          const tdDecode = uncurry(TDC.prototype.decode), uspToString = uncurry(USP.prototype.toString);
          const headersForEach = uncurry(Headers.prototype.forEach), headerGet = uncurry(Headers.prototype.get);
          const respHeaders = getter(Response.prototype, 'headers'), respBody = getter(Response.prototype, 'body');
          const respStatus = getter(Response.prototype, 'status'), respStatusText = getter(Response.prototype, 'statusText');
          const respClone = uncurry(Response.prototype.clone);
          const rsGetReader = uncurry(ReadableStream.prototype.getReader);
          const rdRead = uncurry(ReadableStreamDefaultReader.prototype.read);
          const rdCancel = uncurry(ReadableStreamDefaultReader.prototype.cancel);
          const HeadersC = Headers, ResponseC = Response;
          const wmC = WeakMap, wmGet = uncurry(wmC.prototype.get), wmSet = uncurry(wmC.prototype.set);
          const promiseResolve = PromiseC.resolve.bind(PromiseC), promiseReject = PromiseC.reject.bind(PromiseC);
          const promiseThen = uncurry(PromiseC.prototype.then);
          const jsonParse = JSON.parse, jsonStringify = JSON.stringify;
          const sUpper = uncurry(String.prototype.toUpperCase), abSlice = uncurry(ABuf.prototype.slice);
          const EventC = Event;
          const ErrorC = Error, NodeC = typeof Node === 'function' ? Node : null;
          const isFiniteNum = Number.isFinite;
          const sSplit = uncurry(String.prototype.split);
          const etAdd = uncurry(EventTarget.prototype.addEventListener), etDispatch = uncurry(EventTarget.prototype.dispatchEvent);
          const xhrProto = XMLHttpRequest.prototype;
          const xhrStatus = getter(xhrProto, 'status'), xhrStatusText = getter(xhrProto, 'statusText');
          const xhrResponseText = getter(xhrProto, 'responseText'), xhrResponse = getter(xhrProto, 'response');
          const xhrResponseType = getter(xhrProto, 'responseType'), xhrReadyState = getter(xhrProto, 'readyState');
          const xhrAllHeaders = uncurry(xhrProto.getAllResponseHeaders);
          const xhrOpenFn = xhrProto.open, xhrSendFn = uncurry(xhrProto.send), xhrSetHeaderRaw = uncurry(xhrProto.setRequestHeader);
          // Objects that hold or point at a secret (header values, the token) have no prototype:
          // no accessor a page put on Object.prototype can run against them.
          const NP = () => ObjectCreate(null);
          let extraHeadersState = \(trusted ? headersJson : "{}");
          const docNonce = Math.random().toString(36).slice(2, 10) + Date.now().toString(36);
          // Native messages carry the per-page secret: the daemon drops any other (a page script
          // can call window.webkit.messageHandlers too).
          let telPost = () => {}, routePostRaw = () => promiseResolve('{"resolution":"continue"}');
          try {
            const th = window.webkit.messageHandlers.prTelemetry;
            telPost = th.postMessage.bind(th);
            const rh = window.webkit.messageHandlers.prRoute;
            routePostRaw = rh.postMessage.bind(rh);
          } catch (_) {}
          const seal = (payload) => {
            const o = NP();
            const es = ObjectEntries(payload);
            for (let i = 0; i < es.length; i++) o[es[i][0]] = es[i][1];
            o.__t = TOKEN;
            return o;
          };
          const postTel = (payload) => {
            try { telPost(seal(payload)); } catch (_) {}
          };
          const routePost = (payload) => routePostRaw(seal(payload));

          \(buttonsJS)
          // The token and the header state exist only in the top-level document's variant
          // (injected for the main frame alone). Every subframe, same-origin or not, runs the
          // low-trust variant: no token, no header state, authenticated by its frame instead.
          \(trusted ? "postTel({ type: 'doc_hello' }); etAdd(window, 'pageshow', (e) => { if (e.isTrusted && e.persisted) postTel({ type: 'doc_hello' }); }); etAdd(window, 'beforeunload', () => postTel({ type: 'nav_starting' }), true);" : "postTel({ type: 'lt_hello' });")

          // `<a download="name">`: the name is not visible to the native side when a download
          // is reissued with extra headers, so tell it before the navigation happens.
          document.addEventListener('click', (e) => {
            try {
              if (!e.isTrusted) return;
              const a = e.target && e.target.closest ? e.target.closest('a[download]') : null;
              const name = a ? a.getAttribute('download') : null;
              if (a && name) postTel({ type: 'download_hint', url: a.href, name });
            } catch (_) {}
          }, true);

          // ---- network detail for request.headers(), postData(), response.headers() ... ----
          // Bounded: telemetry is also returned in reports.
          const MAX_HEADERS = 100, MAX_HEADER_VALUE = 4096, MAX_POST = 65536, MAX_BODY = 8 * 1024 * 1024;
          const BODY_BUDGET = 32 * 1024 * 1024, BODY_ENTRIES = 64;
          const CAPTURE_IDLE_MS = 1500, CAPTURE_TOTAL_MS = 2000;
          // Header maps are null-prototype: a setter a page put on Object.prototype never fires.
          const newMap = () => ObjectCreate(null);
          const capObj = (o) => {
            const out = newMap();
            if (!o) return out;
            const es = ObjectEntries(o);
            for (let i = 0; i < es.length && i < MAX_HEADERS; i++) {
              out[sLower(Str(es[i][0]))] = sSlice(Str(es[i][1]), 0, MAX_HEADER_VALUE);
            }
            return out;
          };
          const copyInto = (dst, src) => {
            if (!src) return dst;
            const es = ObjectEntries(src);
            for (let i = 0; i < es.length; i++) dst[Str(es[i][0])] = Str(es[i][1]);
            return dst;
          };
          const headersToObj = (h) => {
            const o = newMap();
            try { headersForEach(h, (v, k) => { o[k] = v; }); } catch (_) {}
            return o;
          };
          const parseRawHeaders = (raw) => {
            const o = newMap();
            const text = Str(raw || '');
            let start = 0;
            for (let at = 0; at <= text.length; at++) {
              const c = at < text.length ? sCharCodeAt(text, at) : 10;
              if (c !== 10 && c !== 13) continue;
              const line = sSlice(text, start, at);
              start = at + 1;
              const i = sIndexOf(line, ':');
              if (i > 0) o[sTrim(sSlice(line, 0, i))] = sTrim(sSlice(line, i + 1));
            }
            return o;
          };
          const toB64 = (buf) => {
            const bytes = new U8(buf);
            const n = u8Length(bytes);
            let bin = '';
            // The chunk is the argument list itself (an array-like): one char code per byte.
            for (let i = 0; i < n; i += 0x2000) bin += apply(fromCC, null, u8Subarray(bytes, i, i + 0x2000));
            return btoaF(bin);
          };

          // Kept bodies, oldest first. An entry holds either a promise (a body being read) or a
          // thunk (encoded on demand); `cancel` stops a read still going.
          const bodies = new MapC();
          let bodyBytes = 0;
          const dropBody = (id) => {
            const e = mapGet(bodies, id);
            if (!e) return;
            mapDelete(bodies, id);
            bodyBytes -= e.size;
            if (e.cancel) { try { e.cancel(); } catch (_) {} }
          };
          const evictBodies = () => {
            while (mapSize(bodies) > BODY_ENTRIES || bodyBytes > BODY_BUDGET) {
              const first = iterNext(mapKeys(bodies));
              if (first.done) break;
              dropBody(first.value);
            }
          };
          // Ids carry a per-document nonce: an id from another document or frame never resolves
          // to a different body.
          const mkEntry = (p, thunk, size, cancel) => {
            const e = NP();
            e.p = p; e.thunk = thunk; e.size = size || 0; e.cancel = cancel;
            return e;
          };
          // A kept body / flag as a null-prototype object (it is handed to a promise, whose
          // resolution looks up `then` on it).
          const mkRes = (body, base64, flag) => {
            const o = NP();
            if (body !== undefined && body !== null) { o.body = body; o.base64 = base64; }
            if (flag) o[flag] = true;
            return o;
          };
          const keepBody = (id, entry) => {
            mapSet(bodies, id, entry);
            bodyBytes += entry.size;
            evictBodies();
            return id;
          };
          const settled = (id, value, size) => {
            const e = mapGet(bodies, id);
            if (!e) return value;
            bodyBytes += size - e.size;
            e.size = size;
            evictBodies();
            return value;
          };
          const fatalOpts = NP();
          fatalOpts.fatal = true;
          const decodeBody = (buf) => {
            try { return mkRes(tdDecode(new TDC('utf-8', fatalOpts), buf), false); }
            catch (_) { return mkRes(toB64(buf), true); }
          };
          const isLiveStream = (ct) => sTest(/^(text\\/event-stream|multipart\\/x-mixed-replace|audio\\/|video\\/)/i, ct);
          // Reads a clone chunk by chunk in the background (never awaited by fetch()). Bounded:
          // by size (MAX_BODY), by idleness and by total time; the reader is cancelled at each
          // bound, which also releases the tee'd stream. Event and live media streams of unknown
          // length are not kept at all.
          const keepResponseBody = (id, resp) => {
            try {
              const hs = respHeaders(resp);
              const ct = Str(headerGet(hs, 'content-type') || '');
              if (sTest(/^(text\\/event-stream|multipart\\/x-mixed-replace)/i, ct)) return undefined;
              const lenHdr = headerGet(hs, 'content-length');
              const len = lenHdr == null ? NaN : Num(lenHdr);
              if (len > MAX_BODY) return keepBody(id, mkEntry(promiseResolve(mkRes(null, false, 'tooLarge'))));
              if (!respBody(resp)) return keepBody(id, mkEntry(promiseResolve(mkRes('', false))));
              if (len !== len && isLiveStream(ct)) return undefined;
              const reader = rsGetReader(respBody(respClone(resp)));
              let stop = false, timer = 0, deadline = 0;
              const cancel = () => { stop = true; try { rdCancel(reader); } catch (_) {} };
              const rearm = () => { clearT(timer); timer = setT(cancel, CAPTURE_IDLE_MS); };
              const entry = mkEntry(undefined, undefined, 0, cancel);
              keepBody(id, entry);
              let resolveP;
              entry.p = new PromiseC((res) => { resolveP = res; });
              let chunks = NP(), n = 0, total = 0, finished = false;
              const finish = (value, size) => {
                if (finished) return;
                finished = true;
                clearT(timer); clearT(deadline);
                resolveP(settled(id, value, size));
              };
              deadline = setT(cancel, CAPTURE_TOTAL_MS);
              rearm();
              const pump = () => {
                let rp;
                try { rp = rdRead(reader); } catch (_) { finish(mkRes(null, false, 'unavailable'), 0); return; }
                promiseThen(rp, (r) => {
                  if (stop) { finish(mkRes(null, false, 'unavailable'), 0); return; }
                  if (r.done) {
                    const all = new U8(total);
                    let off = 0;
                    for (let i = 0; i < n; i++) { u8Set(all, chunks[i], off); off += u8ByteLength(chunks[i]); }
                    finish(decodeBody(all), total * 2);
                    return;
                  }
                  const got = u8ByteLength(r.value);
                  total += got;
                  if (total > MAX_BODY) { cancel(); finish(mkRes(null, false, 'tooLarge'), 0); return; }
                  chunks[n++] = r.value;
                  // A body still being read counts against the budget as its bytes arrive (the
                  // entry may be evicted by this very call, which cancels the read).
                  if (mapGet(bodies, id) === entry) { entry.size += got; bodyBytes += got; evictBodies(); }
                  if (stop) { finish(mkRes(null, false, 'unavailable'), 0); return; }
                  rearm();
                  pump();
                }, () => finish(mkRes(null, false, 'unavailable'), 0));
              };
              pump();
              return id;
            } catch (_) { return undefined; }
          };
          // A body already in memory (XHR): checked against the cap now, encoded only on demand.
          const keepLazyBody = (id, size, thunk) => {
            if (size > MAX_BODY) return keepBody(id, mkEntry(promiseResolve(mkRes(null, false, 'tooLarge'))));
            return keepBody(id, mkEntry(undefined, thunk, size * 2));
          };
          // The daemon asks for a body by message, not by awaiting a promise in the page's realm
          // (a page can patch what `await` consults): the answer comes back through the token'd
          // native channel, as JSON text.
          const replyBody = (no, value) => {
            const o = NP();
            o.type = 'body_result';
            o.no = no;
            o.json = jsonStringify(value);
            postTel(o);
          };
          const startBody = (no, id) => {
            const e = mapGet(bodies, Str(id));
            if (!e) { replyBody(no, mkRes(null, false, 'unavailable')); return; }
            if (!e.p) {
              try { e.p = promiseResolve(e.thunk()); } catch (_) { e.p = promiseResolve(mkRes(null, false, 'unavailable')); }
            }
            promiseThen(e.p, (v) => replyBody(no, v), () => replyBody(no, mkRes(null, false, 'unavailable')));
          };
          const postDataOf = (body) => {
            if (typeof body === 'string') return sSlice(body, 0, MAX_POST);
            if (body instanceof USP) return sSlice(uspToString(body), 0, MAX_POST);
            if (body instanceof ABuf || isView(body)) {
              try { return sSlice(tdDecode(new TDC(), body), 0, MAX_POST); } catch (_) { return null; }
            }
            return null;
          };
          const autoContentType = (body) => {
            if (typeof body === 'string') return 'text/plain;charset=UTF-8';
            if (body instanceof USP) return 'application/x-www-form-urlencoded;charset=UTF-8';
            return null;
          };
          const withAutoType = (hdrs, body) => {
            const out = copyInto(newMap(), hdrs);
            const t = autoContentType(body);
            if (t) {
              const ks = ObjectKeys(out);
              let has = false;
              for (let i = 0; i < ks.length; i++) if (sLower(ks[i]) === 'content-type') has = true;
              if (!has) out['content-type'] = t;
            }
            return out;
          };
          const reportRequestStart = (id, method, url, resourceType, reqHeaders, postData, redirectedFrom, credentials) => {
            const payload = NP();
            payload.type = 'request_started';
            payload.request_id = id;
            payload.method = method;
            payload.url = url;
            payload.resource_type = resourceType;
            payload.request_headers = capObj(reqHeaders);
            payload.post_data = postData == null ? null : sSlice(Str(postData), 0, MAX_POST);
            if (redirectedFrom) payload.redirected_from_request_id = redirectedFrom;
            if (credentials) payload.credentials = credentials;
            postTel(payload);
          };
          const reportHttp = (id, method, url, status, statusText, reqHeaders, postData, respHdrs, preview, redirectedFrom, credentials, fulfilled) => {
            const base = NP();
            base.type = status >= 400 ? 'http_failure' : 'http_request';
            base.method = method;
            base.url = url;
            base.status = status;
            base.status_text = Str(statusText || '');
            base.request_headers = capObj(reqHeaders);
            base.response_headers = capObj(respHdrs);
            base.post_data = postData == null ? null : sSlice(Str(postData), 0, MAX_POST);
            base.request_id = id || null;
            base.credentials = credentials || 'same-origin';
            base.fulfilled = fulfilled === true;
            if (redirectedFrom) base.redirected_from_request_id = redirectedFrom;
            if (status >= 400) base.body_preview = preview == null ? null : preview;
            postTel(base);
          };
          // Not awaited by fetch(): the telemetry of a >= 400 response waits (bounded) for the
          // body preview, the others go out at once.
          const reportFetchResponse = (id, method, url, resp, reqHeaders, postData, knownBytes, redirectedFrom, credentials, fulfilled) => {
            try {
              const bodyId = knownBytes !== undefined
                ? keepLazyBody(id, u8ByteLength(knownBytes), () => decodeBody(knownBytes))
                : keepResponseBody(id, resp);
              const status = respStatus(resp), statusText = respStatusText(resp);
              const send = (preview) => reportHttp(id, method, url, status, statusText, reqHeaders, postData, headersToObj(respHeaders(resp)), preview, redirectedFrom, credentials, fulfilled);
              if (status < 400 || !bodyId) { send(null); return; }
              const e = mapGet(bodies, bodyId);
              if (e && !e.p && e.thunk) {
                try { e.p = promiseResolve(e.thunk()); } catch (_) {}
              }
              let done = false, timer = 0;
              const once = (preview) => { if (done) return; done = true; clearT(timer); send(preview); };
              timer = setT(() => once(null), 1500);
              if (e && e.p) {
                promiseThen(e.p, (b) => once(b && typeof b.body === 'string' && !b.base64 ? sSlice(b.body, 0, 512) : null), () => once(null));
              } else once(null);
            } catch (_) {}
          };

          const compilePattern = (pat) => {
            if (!pat || pat === '*' || pat === '**') return /^.*$/;
            let out = '';
            for (let i = 0; i < pat.length; i++) {
              const ch = pat[i];
              if (ch === '*') { out += '.*'; }
              else if (ch === '?') { out += '.'; }
              else if (sIndexOf('/.+^$()[]{}|\\\\', ch) >= 0) { out += '\\\\' + ch; }
              else { out += ch; }
            }
            return new RegExpC('^' + out + '$');
          };

          extraHeadersState = copyInto(newMap(), extraHeadersState);
          let isOfflineState = \(isOffline ? "true" : "false");

          // Route patterns live in this closure (a page could otherwise empty or edit them).
          let routeRegexes = [];
          const setRoutes = (list) => {
            const next = [];
            if (isArray(list)) for (let i = 0; i < list.length; i++) next[next.length] = compilePattern(Str(list[i]));
            routeRegexes = next;
          };
          setRoutes(\(patternsJson));

          const matchesRoute = (url) => {
            for (let i = 0; i < routeRegexes.length; i++) {
              const re = routeRegexes[i];
              re.lastIndex = 0;
              if (sTest(re, url)) return true;
            }
            return false;
          };

          // The daemon's handle: one non-configurable, non-writable property under a random name.
          // Every call must carry the per-page secret, which only the daemon's own scripts know:
          // a page that finds the name (own-property enumeration) still gets nothing from it.
          const handleObj = NP();
          handleObj.setHeaders = (t, h) => {
            if (t !== TOKEN) return;
            extraHeadersState = copyInto(newMap(), h);
          };
          handleObj.setRoutes = (t, list) => {
            if (t !== TOKEN) return;
            setRoutes(list);
          };
          handleObj.setOffline = (t, off) => {
            if (t !== TOKEN) return;
            isOfflineState = !!off;
          };
          handleObj.getBody = (t, no, id) => {
            \(trusted ? "/* trusted-source-marker-7f3a */" : "/* low-trust */")
            if (t === TOKEN) startBody(no, id);
          };
          const handle = ObjectFreeze(handleObj);
          const handleDesc = NP();
          handleDesc.value = handle; handleDesc.enumerable = false; handleDesc.configurable = false; handleDesc.writable = false;
          defProp(window, BRIDGE_KEY, handleDesc);

          const fmtVal = (v, depth) => {
            if (v === null) return 'null';
            if (v === undefined) return 'undefined';
            const t = typeof v;
            if (t === 'string') return depth > 0 ? ("'" + v + "'") : v;
            if (t !== 'object') return Str(v);
            if (v instanceof ErrorC) return v.stack || v.message;
            if (depth > 2) return Array.isArray(v) ? '[Array]' : '[Object]';
            try {
              if (Array.isArray(v)) {
                return '[' + v.slice(0, 20).map(x => fmtVal(x, depth + 1)).join(', ') + (v.length > 20 ? ', …' : '') + ']';
              }
              const keys = Object.keys(v);
              return '{' + keys.slice(0, 20).map(k => k + ': ' + fmtVal(v[k], depth + 1)).join(', ') + (keys.length > 20 ? ', …' : '') + '}';
            } catch (_) {
              try { return jsonStringify(v); } catch (_2) { return Str(v); }
            }
          };
          const fmtArgs = (args) => Array.from(args).map(a => fmtVal(a, 0)).join(' ');

          const serializeConsoleArg = (a) => {
            if (a === undefined) {
              return { preview: 'undefined', unserializable: false };
            }
            if (a === null) {
              return { value: null, preview: 'null', unserializable: false };
            }
            const t = typeof a;
            if (t === 'string') {
              const capped = a.length > 65536 ? sSlice(a, 0, 65536) : a;
              return { value: capped, preview: capped.length > 1024 ? sSlice(capped, 0, 1024) : capped, unserializable: false };
            }
            if (t === 'boolean') {
              return { value: a, preview: Str(a), unserializable: false };
            }
            if (t === 'number') {
              if (!isFiniteNum(a)) {
                return { preview: Str(a), unserializable: true };
              }
              return { value: a, preview: Str(a), unserializable: false };
            }
            if (t === 'function' || t === 'symbol' || t === 'bigint') {
              let p = t;
              try { p = Str(a); } catch (_) {}
              return { preview: p.length > 1024 ? sSlice(p, 0, 1024) : p, unserializable: true };
            }
            if (a instanceof ErrorC) {
              let p = 'Error';
              try { p = Str(a.stack || a.message || a); } catch (_) {}
              return { preview: p.length > 1024 ? sSlice(p, 0, 1024) : p, unserializable: true };
            }
            if (NodeC && a instanceof NodeC) {
              let p = 'Node';
              try { p = a.nodeName ? '<' + sLower(Str(a.nodeName)) + '>' : Str(a); } catch (_) {}
              return { preview: p, unserializable: true };
            }
            let preview = 'Object';
            try {
              const s = jsonStringify(a);
              if (typeof s === 'string' && s.length <= 65536) {
                return {
                  value: jsonParse(s),
                  preview: s.length > 512 ? sSlice(s, 0, 512) : s,
                  unserializable: false,
                };
              }
              if (typeof s === 'string') {
                preview = sSlice(s, 0, 512);
              }
            } catch (_) {
              try { preview = Str(a); } catch (__) {}
            }
            return { preview: preview.length > 1024 ? sSlice(preview, 0, 1024) : preview, unserializable: true };
          };

          const parseCallerLocation = (stack) => {
            if (typeof stack !== 'string' || !stack) return null;
            const lines = sSplit(stack, '\\n');
            for (let i = 1; i < lines.length; i++) {
              const line = sTrim(lines[i]);
              if (!line || line === '[native code]') continue;
              let loc = line;
              const atIdx = sIndexOf(loc, '@');
              if (atIdx !== -1) {
                const before = sSlice(loc, 0, atIdx);
                if (sIndexOf(before, '://') === -1) {
                  loc = sSlice(loc, atIdx + 1);
                }
              }
              const m = reExec(/^(.*):(\\d+):(\\d+)$/, loc);
              if (m) {
                const url = m[1] || '';
                const lineNo = Num(m[2]);
                const colNo = Num(m[3]);
                return {
                  url: url === '[native code]' ? '' : url,
                  line_number: lineNo > 0 ? lineNo - 1 : 0,
                  column_number: colNo > 0 ? colNo - 1 : 0,
                };
              }
              const m2 = reExec(/^(.*):(\\d+)$/, loc);
              if (m2) {
                const url = m2[1] || '';
                const lineNo = Num(m2[2]);
                return {
                  url: url === '[native code]' ? '' : url,
                  line_number: lineNo > 0 ? lineNo - 1 : 0,
                  column_number: 0,
                };
              }
            }
            return null;
          };

          for (const lvl of ['error', 'warn', 'info', 'log', 'debug']) {
            const orig = console[lvl] ? console[lvl].bind(console) : () => {};
            console[lvl] = function(...args) {
              let loc = null;
              try { loc = parseCallerLocation((new ErrorC()).stack); } catch (_) {}
              const sArgs = [];
              const n = args.length > 64 ? 64 : args.length;
              for (let i = 0; i < n; i++) sArgs[i] = serializeConsoleArg(args[i]);
              const tel = { type: 'console', level: lvl, message: fmtArgs(args), args: sArgs };
              if (loc) tel.location = loc;
              postTel(tel);
              return orig(...args);
            };
          }

          window.addEventListener('error', (e) => {
            const err = e.error;
            const msg = err
              ? (err.message ? `${err.name || 'Error'}: ${err.message}` : (e.message || err.stack || 'Uncaught error'))
              : (e.message || 'Uncaught error');
            postTel({ type: 'uncaught_error', message: String(msg) });
          });

          window.addEventListener('unhandledrejection', (e) => {
            const r = e.reason;
            const msg = r instanceof Error
              ? (r.message ? `${r.name || 'Error'}: ${r.message}` : (r.stack || 'Unhandled rejection'))
              : String(r ?? 'Unhandled rejection');
            postTel({ type: 'uncaught_error', message: msg });
          });

          const NATIVE_HTTP_PROXY = \(nativeProxyActive ? "true" : "false");
          const isLoopbackHostname = (raw) => {
            let h = sLower(Str(raw || ''));
            if (sSlice(h, 0, 1) === '[' && sSlice(h, -1) === ']') h = sSlice(h, 1, -1);
            while (sSlice(h, -1) === '.') h = sSlice(h, 0, -1);
            if (h === 'localhost' || h === '::1') return true;
            let ip4 = h;
            if (sSlice(h, 0, 7) === '::ffff:') {
              const tail = sSlice(h, 7);
              if (sSlice(tail, 0, 2) === '7f' && sIndexOf(tail, ':') >= 0) return true;
              ip4 = tail;
            }
            const parts = sSplit(ip4, '.');
            if (parts.length === 4 && parts[0] === '127') {
              for (let i = 1; i < 4; i++) {
                if (!sTest(/^(?:0|[1-9]\\d{0,2})$/, parts[i]) || Num(parts[i]) > 255) return false;
              }
              return true;
            }
            return false;
          };
          const isPlainHttp = (u) => {
            if (typeof u !== 'string' || sSlice(sLower(u), 0, 7) !== 'http://') return false;
            try {
              const h = urlHostname(new URLC(u));
              return !isLoopbackHostname(h);
            } catch {
              return false;
            }
          };

          const b64ToBytes = (b64) => {
            const bin = atobF(b64);
            const arr = new U8(bin.length);
            for (let i = 0; i < bin.length; i++) arr[i] = sCharCodeAt(bin, i);
            return arr;
          };

          // Native replies are JSON text (a promise resolved with an object would run any
          // `then` a page put on Object.prototype against it): parsed and copied into
          // null-prototype objects, so reading a key that is absent never reaches the page.
          const sealDeep = (v) => {
            if (v === null || typeof v !== 'object' || isArray(v)) return v;
            const o = NP();
            const ks = ObjectKeys(v);
            for (let i = 0; i < ks.length; i++) o[ks[i]] = sealDeep(v[ks[i]]);
            return o;
          };
          const parseReply = (text) => {
            try { return sealDeep(jsonParse(Str(text))); } catch (_) { return NP(); }
          };
          const askRoute = (payload, onReply, onError) => {
            let p;
            try { p = routePost(payload); } catch (e) { onError(e); return; }
            promiseThen(p, (text) => onReply(parseReply(text)), onError);
          };
          // A RequestInit that can only be read through its own properties.
          const copyInit = (init) => {
            const out = NP();
            if (init && typeof init === 'object') {
              const ks = ObjectKeys(init);
              for (let i = 0; i < ks.length; i++) out[ks[i]] = init[ks[i]];
            }
            return out;
          };
          const respInit = (status, headers) => {
            const o = NP();
            o.status = status;
            o.headers = headers;
            return o;
          };

          // The request's credentials mode, as the browser would apply it (a subframe's claim is
          // not trusted by the native side, which decides what a fulfilled response may expose).
          const credOf = (init, input) => {
            let c;
            try {
              c = init ? init.credentials : undefined;
              if (c === undefined && input && typeof input === 'object') c = input.credentials;
            } catch (_) {}
            return c === 'include' || c === 'omit' ? c : 'same-origin';
          };
          let reqSeq = 1;
          const mapAbortReason = (raw) => {
            const r = Str(raw || 'Aborted');
            if (r === 'Aborted') return 'net::ERR_ABORTED';
            if (r === 'AccessDenied') return 'net::ERR_ACCESS_DENIED';
            if (r === 'AddressUnreachable') return 'net::ERR_ADDRESS_UNREACHABLE';
            if (r === 'BlockedByClient') return 'net::ERR_BLOCKED_BY_CLIENT';
            if (r === 'BlockedByResponse') return 'net::ERR_BLOCKED_BY_RESPONSE';
            if (r === 'ConnectionAborted') return 'net::ERR_CONNECTION_ABORTED';
            if (r === 'ConnectionClosed') return 'net::ERR_CONNECTION_CLOSED';
            if (r === 'ConnectionFailed') return 'net::ERR_CONNECTION_FAILED';
            if (r === 'ConnectionRefused') return 'net::ERR_CONNECTION_REFUSED';
            if (r === 'ConnectionReset') return 'net::ERR_CONNECTION_RESET';
            if (r === 'InternetDisconnected') return 'net::ERR_INTERNET_DISCONNECTED';
            if (r === 'NameNotResolved') return 'net::ERR_NAME_NOT_RESOLVED';
            if (r === 'TimedOut') return 'net::ERR_TIMED_OUT';
            if (r === 'Failed') return 'net::ERR_FAILED';
            return r;
          };
          const origFetch = window.fetch.bind(window);
          window.fetch = function fetch(input, init) {
            return new PromiseC((resolve, reject) => {
              try { runFetch(input, init, resolve, reject); } catch (e) { reject(e); }
            });
          };
          const runFetch = (input, init, resolve, reject) => {
            const rawUrl = typeof input === 'string' ? input : (input instanceof URLC ? urlHref(input) : (input?.url || ''));
            let resolvedUrl = rawUrl;
            try { resolvedUrl = urlHref(new URLC(rawUrl, window.location.href)); } catch (_) {}
            if (NATIVE_HTTP_PROXY && isPlainHttp(resolvedUrl)) {
              let p;
              try { p = origFetch(input, init); } catch (e) { reject(e); return; }
              promiseThen(p, resolve, reject);
              return;
            }
            const id = 'f-' + docNonce + '-' + (reqSeq++);
            const method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();

            const hdrs = newMap();
            copyInto(hdrs, extraHeadersState);
            if (input && typeof input === 'object' && input.headers && typeof input.headers.forEach === 'function') {
              input.headers.forEach((v, k) => { hdrs[k] = v; });
            }
            if (init && init.headers) {
              if (init.headers instanceof HeadersC) {
                headersForEach(init.headers, (v, k) => { hdrs[k] = v; });
              } else if (isArray(init.headers)) {
                for (let i = 0; i < init.headers.length; i++) hdrs[Str(init.headers[i][0])] = Str(init.headers[i][1]);
              } else {
                copyInto(hdrs, init.headers);
              }
            }
            let postData = init ? postDataOf(init.body) : null;

            const fetchCred = credOf(init, input);
            const isDataUrl = (u) => sSlice(sLower(Str(u || '')), 0, 5) === 'data:';
            const isLocalScheme = (u) => isDataUrl(u) || sSlice(sLower(Str(u || '')), 0, 5) === 'blob:';
            // The request itself, with `url` and a null-prototype init whose headers are `hdrs`.
            const send = (url, initObj, m, reportUrl, reportHeaders, post) => {
              const emit = !isDataUrl(reportUrl);
              if (isOfflineState && !isLocalScheme(reportUrl)) {
                if (emit) {
                  reportRequestStart(id, m, reportUrl, 'fetch', reportHeaders, post, undefined, fetchCred);
                  postTel({ type: 'request_failed', request_id: id, method: m, url: reportUrl, error_text: 'net::ERR_INTERNET_DISCONNECTED', request_headers: capObj(reportHeaders), post_data: post });
                }
                reject(new TypeError('net::ERR_INTERNET_DISCONNECTED'));
                return;
              }
              if (emit) {
                postTel({ type: 'fetch_start', id, method: m, url: reportUrl });
                reportRequestStart(id, m, reportUrl, 'fetch', reportHeaders, post, undefined, fetchCred);
              }
              let p;
              try { p = origFetch(url, initObj); } catch (e) { p = promiseReject(e); }
              promiseThen(p, (resp) => {
                if (emit) {
                  let finalUrl = reportUrl;
                  let wasRedirected = false;
                  try {
                    if (resp && typeof resp.url === 'string' && resp.url) finalUrl = resp.url;
                    if (resp && resp.redirected) wasRedirected = true;
                  } catch (_) {}
                  const strippedReportUrl = sSplit(Str(reportUrl), '#')[0];
                  if (wasRedirected && finalUrl !== strippedReportUrl) {
                    const redirHdrs = newMap();
                    redirHdrs['location'] = finalUrl;
                    reportHttp(id, m, strippedReportUrl, 302, 'Found', reportHeaders, post, redirHdrs, null, undefined, fetchCred, false);
                    const finalId = 'f-' + docNonce + '-' + (reqSeq++);
                    reportRequestStart(finalId, m, finalUrl, 'fetch', reportHeaders, null, id, fetchCred);
                    reportFetchResponse(finalId, m, finalUrl, resp, reportHeaders, null, undefined, id, fetchCred, false);
                  } else {
                    reportFetchResponse(id, m, finalUrl, resp, reportHeaders, post, undefined, undefined, fetchCred, false);
                  }
                }
                resolve(resp);
                // Settle after the page's microtasks (`await fetch(...)`) have had one macrotask
                // to start a follow-up request, DOM mutation, or `location.assign(...)`.
                if (emit) setT(() => postTel({ type: 'fetch_end', id }), 25);
              }, (err) => {
                if (emit) postTel({ type: 'request_failed', request_id: id, method: m, url: reportUrl, error_text: Str(err), request_headers: capObj(reportHeaders), post_data: post });
                reject(err);
                if (emit) setT(() => postTel({ type: 'fetch_end', id }), 25);
              });
            };
            const plain = () => {
              const finalInit = copyInit(init);
              if (ObjectKeys(hdrs).length > 0) finalInit.headers = hdrs;
              send(input, finalInit, method, resolvedUrl, withAutoType(hdrs, init ? init.body : undefined), postData);
            };

            if (!matchesRoute(resolvedUrl)) { plain(); return; }
            const payload = { url: resolvedUrl, method, headers: hdrs, post_data: postData, resource_type: 'fetch', credentials: fetchCred };
            askRoute(payload, (rr) => {
              if (rr.resolution === 'fulfill') {
                const bytes = rr.body_base64 ? b64ToBytes(rr.body_base64) : new U8(0);
                const resp = new ResponseC(bytes, respInit(Num(rr.status || 200), new HeadersC(rr.headers || newMap())));
                reportRequestStart(id, method, resolvedUrl, 'fetch', hdrs, postData, undefined, fetchCred);
                reportFetchResponse(id, method, resolvedUrl, resp, hdrs, postData, bytes, undefined, fetchCred, true);
                resolve(resp);
              } else if (rr.resolution === 'abort') {
                const mappedErr = mapAbortReason(rr.error_reason);
                reportRequestStart(id, method, resolvedUrl, 'fetch', hdrs, postData, undefined, fetchCred);
                postTel({ type: 'request_failed', request_id: id, method, url: resolvedUrl, error_text: mappedErr, request_headers: capObj(hdrs), post_data: postData });
                reject(new TypeError(mappedErr));
              } else if (rr.resolution === 'continue') {
                const nextUrl = rr.url || resolvedUrl;
                const nextInit = copyInit(init);
                nextInit.method = rr.method || method;
                nextInit.headers = rr.headers || hdrs;
                if (rr.post_data_base64) nextInit.body = b64ToBytes(rr.post_data_base64);
                const nextMethod = Str(nextInit.method || method).toUpperCase();
                const nextPost = rr.post_data_base64 ? postDataOf(nextInit.body) : postData;
                let abs = nextUrl;
                try { abs = urlHref(new URLC(nextUrl, window.location.href)); } catch (_) {}
                send(nextUrl, nextInit, nextMethod, abs, withAutoType(nextInit.headers || newMap(), nextInit.body), nextPost);
              } else {
                plain();
              }
            }, (bridgeErr) => reject(new TypeError((bridgeErr && bridgeErr.message) || 'Route bridge failed')));
          };

          const attachXhrTelemetry = (xhr, id, method, url, reqHeaders, postData) => {
            if (sSlice(sLower(Str(url || '')), 0, 5) === 'data:') return;
            let xcred = 'same-origin';
            try { if (xhrWithCredentials(xhr)) xcred = 'include'; } catch (_) {}
            postTel({ type: 'fetch_start', id, method, url });
            reportRequestStart(id, method, url, 'xhr', reqHeaders, postData, undefined, xcred);
            // The body is copied as soon as the response is complete (readyState 4, before the
            // page's `load` handler runs): what the page holds afterwards (`xhr.response`, which it
            // can edit) does not decide what body() returns.
            let snap;
            const takeSnap = () => {
              if (snap) return;
              try { if (xhrReadyState(xhr) !== 4) return; } catch (_) { return; }
              snap = NP();
              try {
                const rt = xhrResponseType(xhr);
                if (rt === '' || rt === 'text') snap.text = xhrResponseText(xhr);
                else if (rt === 'json') snap.json = jsonStringify(xhrResponse(xhr));
                else if (rt === 'arraybuffer') {
                  const ab = xhrResponse(xhr);
                  if (ab) {
                    snap.size = abByteLength(ab);
                    if (snap.size <= MAX_BODY) snap.copy = abSlice(ab, 0);
                  }
                }
              } catch (_) {}
            };
            etAdd(xhr, 'readystatechange', takeSnap);
            const onEnd = () => {
              postTel({ type: 'fetch_end', id });
              takeSnap();
              // The state is read through the prototype's own getters: an XHR instance a page
              // dressed up (own `status`, `responseText` ...) does not decide what is reported.
              const status = xhrStatus(xhr);
              if (status > 0) {
                const text = snap && typeof snap.text === 'string' ? snap.text : null;
                const preview = status >= 400 && text !== null ? sSlice(text, 0, 512) : null;
                let finalUrl = url;
                try { if (typeof xhr.responseURL === 'string' && xhr.responseURL) finalUrl = xhr.responseURL; } catch (_) {}
                const strippedUrl = sSplit(Str(url), '#')[0];
                const redirected = finalUrl !== strippedUrl;
                const targetId = redirected ? ('x-' + docNonce + '-' + (reqSeq++)) : id;
                if (text !== null) {
                  keepLazyBody(targetId, text.length, () => mkRes(text, false));
                } else if (snap && typeof snap.json === 'string') {
                  const jtxt = snap.json;
                  keepLazyBody(targetId, jtxt.length, () => mkRes(jtxt, false));
                } else if (snap && snap.size !== undefined) {
                  const copy = snap.copy;
                  if (copy) keepLazyBody(targetId, snap.size, () => mkRes(toB64(copy), true));
                  else keepLazyBody(targetId, snap.size, null);
                }
                if (redirected) {
                  const redirHdrs = newMap();
                  redirHdrs['location'] = finalUrl;
                  reportHttp(id, method, strippedUrl, 302, 'Found', reqHeaders, postData, redirHdrs, null, undefined, xcred, false);
                  reportRequestStart(targetId, method, finalUrl, 'xhr', reqHeaders, null, id, xcred);
                  reportHttp(targetId, method, finalUrl, status, xhrStatusText(xhr), reqHeaders, null, parseRawHeaders(xhrAllHeaders(xhr)), preview, id, xcred, false);
                } else {
                  reportHttp(id, method, finalUrl, status, xhrStatusText(xhr), reqHeaders, postData, parseRawHeaders(xhrAllHeaders(xhr)), preview, undefined, xcred, false);
                }
              } else {
                postTel({ type: 'request_failed', request_id: id, method, url, error_text: 'XHR failed', request_headers: capObj(reqHeaders), post_data: postData });
              }
            };
            const opts = NP();
            opts.once = true;
            etAdd(xhr, 'loadend', onEnd, opts);
          };

          // Per-XHR state lives here, not as properties a page could read off the object.
          const xhrState = new wmC();
          const stateOf = (x) => {
            let st = wmGet(xhrState, x);
            if (!st) {
              st = NP();
              st.method = 'GET'; st.url = ''; st.async = true; st.headers = newMap();
              wmSet(xhrState, x, st);
            }
            return st;
          };
          XMLHttpRequest.prototype.setRequestHeader = function setRequestHeader(name, value) {
            stateOf(this).headers[Str(name)] = Str(value);
            return xhrSetHeaderRaw(this, name, value);
          };
          XMLHttpRequest.prototype.open = function open(method, url) {
            const st = stateOf(this);
            st.method = sUpper(Str(method || 'GET'));
            st.async = arguments.length < 3 ? true : arguments[2] !== false;
            st.headers = newMap();
            try { st.url = urlHref(new URLC(Str(url), window.location.href)); }
            catch (_) { st.url = Str(url); }
            return apply(xhrOpenFn, this, arguments);
          };
          XMLHttpRequest.prototype.send = function send(body) {
            const xhr = this;
            const st = stateOf(xhr);
            const url = st.url || '';
            if (NATIVE_HTTP_PROXY && isPlainHttp(url)) {
              return xhrSendFn(xhr, body);
            }
            const id = 'x-' + docNonce + '-' + (reqSeq++);
            const method = st.method || 'GET';
            const reqHeaders = copyInto(copyInto(newMap(), extraHeadersState), st.headers);
            const postData = postDataOf(body);

            if (st.async !== false && matchesRoute(url)) {
              const emitEvt = (name) => {
                try { etDispatch(xhr, new EventC(name)); } catch (_) {}
                const handler = xhr['on' + name];
                if (typeof handler === 'function') {
                  try { handler.call(xhr, new EventC(name)); } catch (_) {}
                }
              };
              const fail = () => {
                defProp(xhr, 'readyState', { configurable: true, value: 4 });
                defProp(xhr, 'status', { configurable: true, value: 0 });
                emitEvt('readystatechange');
                emitEvt('error');
                emitEvt('loadend');
              };
              let xcred = 'same-origin';
              try { if (xhrWithCredentials(xhr)) xcred = 'include'; } catch (_) {}
              askRoute({ url, method, headers: reqHeaders, post_data: postData, resource_type: 'xhr', credentials: xcred }, (rr) => {
                if (rr.resolution === 'fulfill') {
                  const b64 = rr.body_base64 ? Str(rr.body_base64) : '';
                  const bytes = b64 ? b64ToBytes(b64) : new U8(0);
                  const txt = tdDecode(new TDC(), bytes);
                  const status = Num(rr.status || 200);
                  const hdrObj = rr.headers || newMap();
                  const hdrEntries = ObjectEntries(hdrObj);
                  let rawHeaders = '';
                  for (let i = 0; i < hdrEntries.length; i++) rawHeaders += (i ? '\\r\\n' : '') + hdrEntries[i][0] + ': ' + hdrEntries[i][1];
                  const rt = xhrResponseType(xhr);
                  let parsedResp = txt;
                  if (rt === 'arraybuffer') parsedResp = abSlice(bytes.buffer, 0);
                  else if (rt === 'blob') parsedResp = new Blob([bytes]);
                  else if (rt === 'json') { try { parsedResp = jsonParse(txt); } catch (_) { parsedResp = null; } }
                  defProp(xhr, 'readyState', { configurable: true, value: 4 });
                  defProp(xhr, 'status', { configurable: true, value: status });
                  defProp(xhr, 'statusText', { configurable: true, value: Str(status) });
                  defProp(xhr, 'responseText', { configurable: true, value: txt });
                  defProp(xhr, 'response', { configurable: true, value: parsedResp });
                  xhr.getAllResponseHeaders = () => rawHeaders;
                  xhr.getResponseHeader = (k) => {
                    const lk = sLower(Str(k));
                    for (let i = 0; i < hdrEntries.length; i++) {
                      if (sLower(hdrEntries[i][0]) === lk) return Str(hdrEntries[i][1]);
                    }
                    return null;
                  };
                  reportRequestStart(id, method, url, 'xhr', reqHeaders, postData, undefined, xcred);
                  keepLazyBody(id, u8ByteLength(bytes), () => mkRes(b64, true));
                  reportHttp(id, method, url, status, '', reqHeaders, postData, hdrObj, sSlice(txt, 0, 512), undefined, xcred, true);
                  emitEvt('readystatechange');
                  emitEvt('load');
                  emitEvt('loadend');
                  return;
                }
                if (rr.resolution === 'abort') {
                  const mappedErr = mapAbortReason(rr.error_reason);
                  reportRequestStart(id, method, url, 'xhr', reqHeaders, postData);
                  postTel({ type: 'request_failed', request_id: id, method, url, error_text: mappedErr, request_headers: capObj(reqHeaders), post_data: postData });
                  fail();
                  return;
                }
                const nextUrl = rr.url || url;
                const nextMethod = rr.method || method;
                if (rr.url || rr.method) apply(xhrOpenFn, xhr, [nextMethod, nextUrl, true]);
                const merged = rr.headers || reqHeaders;
                const mEntries = ObjectEntries(merged);
                for (let i = 0; i < mEntries.length; i++) {
                  const k = mEntries[i][0];
                  if (!(k in st.headers) || (rr.headers && k in rr.headers)) {
                    try { xhrSetHeaderRaw(xhr, k, Str(mEntries[i][1])); } catch (_) {}
                  }
                }
                const nextBody = rr.post_data_base64 ? b64ToBytes(rr.post_data_base64) : body;
                attachXhrTelemetry(xhr, id, nextMethod, nextUrl, withAutoType(merged, nextBody), rr.post_data_base64 ? postDataOf(nextBody) : postData);
                xhrSendFn(xhr, nextBody);
              }, fail);
              return;
            }

            const xEntries = ObjectEntries(extraHeadersState);
            for (let i = 0; i < xEntries.length; i++) {
              if (!(xEntries[i][0] in st.headers)) {
                try { xhrSetHeaderRaw(xhr, xEntries[i][0], Str(xEntries[i][1])); } catch (_) {}
              }
            }
            if (isOfflineState && sSlice(sLower(Str(url || '')), 0, 5) !== 'data:' && sSlice(sLower(Str(url || '')), 0, 5) !== 'blob:') {
              reportRequestStart(id, method, url, 'xhr', reqHeaders, postData);
              postTel({ type: 'request_failed', request_id: id, method, url, error_text: 'net::ERR_INTERNET_DISCONNECTED', request_headers: capObj(reqHeaders), post_data: postData });
              defProp(xhr, 'readyState', { configurable: true, value: 4 });
              defProp(xhr, 'status', { configurable: true, value: 0 });
              try { etDispatch(xhr, new EventC('readystatechange')); } catch (_) {}
              try { etDispatch(xhr, new EventC('error')); } catch (_) {}
              try { etDispatch(xhr, new EventC('loadend')); } catch (_) {}
              return;
            }
            attachXhrTelemetry(xhr, id, method, url, withAutoType(reqHeaders, body), postData);
            return xhrSendFn(xhr, body);
          };
        })();
        """
    }

    // MARK: - Navigation

    func navigate(urlStr: String, referer: String? = nil, timeoutMs: Int, completion: @escaping (Result<(String, String), Error>) -> Void) {
        clearPendingDialogs()
        if let ref = referer, ref.unicodeScalars.contains(where: { $0.value == 0x0d || $0.value == 0x0a || $0.value == 0x00 }) {
            completion(.failure(NSError(domain: "WebKitPage", code: 4, userInfo: [NSLocalizedDescriptionKey: "invalid referer header: must not contain CR, LF, or NUL characters"])))
            return
        }
        if urlStr == "about:blank" {
            completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded navigation"])))
            if webView.isLoading {
                webView.stopLoading()
            }
            mainNavGeneration &+= 1
            clearPendingDocTracking()
            navReceivedHttpResponse = false
            navDidCommit = false
            pendingHistoryNav = false
            navCompletion = completion
            scheduleNavTimeout(timeoutMs)
            activeNavigation = webView.loadHTMLString("", baseURL: nil)
            return
        }
        guard let url = URL(string: urlStr) else {
            completion(.failure(NSError(domain: "WebKitPage", code: 4, userInfo: [NSLocalizedDescriptionKey: "invalid URL: \(urlStr)"])))
            return
        }
        var req = URLRequest(url: url, timeoutInterval: max(5.0, Double(timeoutMs) / 1000.0))
        if !isNativeProxiedHttp(url) {
            for (k, v) in effectiveExtraHeaders {
                req.setValue(v, forHTTPHeaderField: k)
            }
        }
        if let ref = referer, !ref.isEmpty {
            req.setValue(ref, forHTTPHeaderField: "Referer")
        }
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded navigation"])))
        if webView.isLoading {
            webView.stopLoading()
        }
        mainNavGeneration &+= 1
        resetInFlight()
        navReceivedHttpResponse = false
        navDidCommit = false
        pendingHistoryNav = false
        navCompletion = completion
        scheduleNavTimeout(timeoutMs)
        activeNavigation = webView.load(req)
    }

    private func runHistoryMove(
        canMove: Bool,
        timeoutMs: Int,
        invoke: () -> WKNavigation?,
        completion: @escaping (Result<(String, String, Bool), Error>) -> Void
    ) {
        clearPendingDialogs()
        guard canMove else {
            completion(.success((webView.url?.absoluteString ?? "about:blank", webView.title ?? "", false)))
            return
        }
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded"])))
        if webView.isLoading {
            webView.stopLoading()
        }
        mainNavGeneration &+= 1
        let navGen = mainNavGeneration
        let deadline = Date().addingTimeInterval(Double(max(100, timeoutMs)) / 1000.0)
        navReceivedHttpResponse = false
        navDidCommit = false
        pendingHistoryNav = true
        navCompletion = { [weak self] res in
            guard let self = self else {
                completion(.failure(NSError(domain: "WebKitPage", code: 7, userInfo: [NSLocalizedDescriptionKey: "page disposed"])))
                return
            }
            switch res {
            case .success(let (u, t)):
                if self.navReceivedHttpResponse {
                    completion(.success((u, t, true)))
                    return
                }
                let isHttp = u.hasPrefix("http://") || u.hasPrefix("https://")
                // macOS WKWebView keeps BackForwardCache enabled unconditionally for `http://`
                // pages (even with `Cache-Control: no-store`). Only force a reload from origin when
                // online and the landed entry originally carried `Cache-Control: no-store`, so
                // cacheable pages preserve BFCache (`pageshow.persisted === true` / `null` response).
                if self.navDidCommit && isHttp && !self.isOffline && self.noStoreHistoryUrls.contains(u) {
                    let remMs = max(200, Int(deadline.timeIntervalSinceNow * 1000.0))
                    self.mainNavGeneration &+= 1
                    self.resetInFlight()
                    self.clearPendingDocTracking()
                    self.navReceivedHttpResponse = false
                    self.navDidCommit = false
                    self.pendingHistoryNav = false
                    self.navCompletion = { [weak self] reloadRes in
                        switch reloadRes {
                        case .success(let (ru, rt)):
                            completion(.success((ru, rt, self?.navReceivedHttpResponse ?? false)))
                        case .failure(let err):
                            completion(.failure(err))
                        }
                    }
                    self.scheduleNavTimeout(remMs)
                    self.activeNavigation = self.webView.reloadFromOrigin()
                    return
                }
                completion(.success((u, t, false)))
            case .failure(let err):
                completion(.failure(err))
            }
        }
        scheduleNavTimeout(timeoutMs)
        let nav = invoke()
        activeNavigation = nav
        if nav == nil {
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self = self, self.pendingHistoryNav, self.mainNavGeneration == navGen else { return }
                    let u = self.webView.url?.absoluteString ?? "about:blank"
                    let t = self.webView.title ?? ""
                    self.trackedFrames["main"]?.url = u
                    self.completePendingNavigation(.success((u, t)))
                }
            }
        }
    }

    func goBack(timeoutMs: Int, completion: @escaping (Result<(String, String, Bool), Error>) -> Void) {
        runHistoryMove(canMove: webView.canGoBack, timeoutMs: timeoutMs, invoke: { webView.goBack() }, completion: completion)
    }

    func goForward(timeoutMs: Int, completion: @escaping (Result<(String, String, Bool), Error>) -> Void) {
        runHistoryMove(canMove: webView.canGoForward, timeoutMs: timeoutMs, invoke: { webView.goForward() }, completion: completion)
    }

    func reload(timeoutMs: Int, completion: @escaping (Result<(String, String), Error>) -> Void) {
        clearPendingDialogs()
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 3, userInfo: [NSLocalizedDescriptionKey: "superseded"])))
        if webView.isLoading {
            webView.stopLoading()
        }
        mainNavGeneration &+= 1
        clearPendingDocTracking()
        resetInFlight()
        navReceivedHttpResponse = false
        navDidCommit = false
        pendingHistoryNav = false
        navCompletion = completion
        scheduleNavTimeout(timeoutMs)
        activeNavigation = webView.reload()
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
        pendingHistoryNav = false
        activeNavigation = nil
        guard let cb = navCompletion else { return }
        navCompletion = nil
        cb(result)
    }

    // MARK: - WKNavigationDelegate

    private func clearPendingDocTracking(keepStaged: Bool = false) {
        pendingDocRequestId = nil
        pendingDocRedirectFromId = nil
        pendingDocRequestUrl = nil
        pendingDocRequestMethod = "GET"
        if !keepStaged {
            stagedDocAction = nil
        }
    }

    @discardableResult
    private func emitMainFrameDocRequestStarted(
        urlStr: String,
        method: String,
        reqHdrs: [String: String],
        redirFrom: String?
    ) -> String {
        lastMainFrameRequestHeaders = reqHdrs
        let minted = "wk-doc-\(nextDocReqSeq)"
        nextDocReqSeq += 1
        pendingDocRequestId = minted
        pendingDocRedirectFromId = redirFrom
        pendingDocRequestUrl = urlStr
        pendingDocRequestMethod = method
        var kind: [String: Any] = [
            "type": "request_started",
            "method": Self.clip(method, 16),
            "url": Self.clip(urlStr, 4096),
            "resource_type": "document",
            "request_headers": reqHdrs,
            "request_id": minted,
        ]
        if let rfrom = redirFrom {
            kind["redirected_from_request_id"] = rfrom
        }
        server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": kind])
        return minted
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        provisionalNavigationInFlight = false
        clearPendingDocTracking()
        navDidCommit = true
        downloadNameHints.removeAll()
        if Self.isNonBlankUrl(webView.url?.absoluteString) {
            sawNavigationActivity = true
            if let origin = Self.normalizedOrigin(webView.url?.absoluteString) {
                server?.consumePendingStorageOrigin(rootContextId: rootContextId, origin: origin)
            }
        }
        resetInFlight()
        bridgeCookieSnaps.removeAll()
        bridgeCookieSnapOrder.removeAll()
        abortPendingRoutes(reason: "navigation committed")
        abortPendingBindings(reason: "navigation committed")
        // Clear subframes belonging to the outgoing main document.
        clearSubframes(emitDetached: true)
        if let mainUrl = webView.url?.absoluteString {
            trackedFrames["main"]?.url = mainUrl
        }
        // Before failing the evaluations: an input action's epilogue waits on one of them.
        server?.emitEvent(event: "navigation_committed", pageId: pageId, payload: ["url": webView.url?.absoluteString ?? "about:blank"])
        failPendingEvals(reason: "navigation committed during JS evaluation")
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        provisionalNavigationInFlight = false
        clearPendingDocTracking()
        resetInFlight()
        abortPendingRoutes(reason: "WebContent process terminated")
        abortPendingBindings(reason: "WebContent process terminated")
        clearSubframes(emitDetached: true)
        clearPendingDialogs()
        failPendingEvals(reason: "WebContent process terminated during JS evaluation")
        server?.emitEvent(event: "target_crashed", pageId: pageId, payload: ["reason": "WebContent process terminated"])
        completePendingNavigation(.failure(NSError(domain: "WebKitPage", code: 6, userInfo: [NSLocalizedDescriptionKey: "WebContent process terminated"])))
    }

    /// Reports the main frame's URL to the daemon, unless a document is loading (its URL is then
    /// reported at commit) or the page is gone.
    func reportCurrentUrl() {
        guard !isDisposed, !webView.isLoading, let url = webView.url?.absoluteString else { return }
        let prevUrl = trackedFrames["main"]?.url
        trackedFrames["main"]?.url = url
        server?.emitEvent(event: "url_changed", pageId: pageId, payload: ["url": url])
        if prevUrl != url {
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": [
                    "type": "frame_navigated",
                    "frame_id": "main",
                    "name": "",
                    "url": url
                ]
            ])
        }
    }

    func webView(_ webView: WKWebView, didReceiveServerRedirectForProvisionalNavigation navigation: WKNavigation!) {
        let staged = stagedDocAction
        stagedDocAction = nil
        let nextUrl = staged?.url ?? webView.url?.absoluteString ?? ""
        let prevId = pendingDocRequestId
        let prevUrl = pendingDocRequestUrl ?? ""
        let prevRedirFrom = pendingDocRedirectFromId
        let prevMethod = pendingDocRequestMethod
        let prevHeaders = lastMainFrameRequestHeaders

        if let prevId = prevId {
            if !prevUrl.isEmpty && !isNativeProxiedHttpString(prevUrl) {
                var respHeaders: [String: String] = [:]
                if !nextUrl.isEmpty {
                    respHeaders["location"] = Self.clip(nextUrl, 4096)
                }
                var redirKind: [String: Any] = [
                    "type": "http_request",
                    "method": Self.clip(prevMethod, 16),
                    "url": Self.clip(prevUrl, 4096),
                    "status": 302,
                    "status_text": "Found",
                    "request_id": prevId,
                    "request_headers": prevHeaders,
                    "response_headers": respHeaders,
                ]
                if let prevFrom = prevRedirFrom {
                    redirKind["redirected_from_request_id"] = prevFrom
                }
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                    "kind": redirKind
                ])
            }
        }

        if !nextUrl.isEmpty,
           (nextUrl.hasPrefix("http://") || nextUrl.hasPrefix("https://")),
           !isNativeProxiedHttpString(nextUrl) {
            let nextMethod = staged?.method ?? "GET"
            let nextHeaders = staged?.headers ?? prevHeaders
            _ = emitMainFrameDocRequestStarted(
                urlStr: nextUrl,
                method: nextMethod,
                reqHdrs: nextHeaders,
                redirFrom: prevId
            )
        } else {
            clearPendingDocTracking()
        }
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        if let expected = activeNavigation, let nav = navigation, nav !== expected {
            return
        }
        provisionalNavigationInFlight = false
        clearPendingDocTracking()
        let finalUrl = webView.url?.absoluteString ?? "about:blank"
        if Self.isNonBlankUrl(finalUrl) {
            sawNavigationActivity = true
        }
        trackedFrames["main"]?.url = finalUrl
        let title = webView.title ?? ""
        server?.emitEvent(event: "frame_navigated", pageId: pageId, payload: ["url": finalUrl])
        server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
            "kind": [
                "type": "frame_navigated",
                "frame_id": "main",
                "name": "",
                "url": finalUrl
            ]
        ])
        completePendingNavigation(.success((finalUrl, title)))
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        let nsErr = error as NSError
        let isCancelled = nsErr.domain == NSURLErrorDomain && nsErr.code == NSURLErrorCancelled
        if isCancelled {
            if pendingHistoryNav && activeNavigation == nil {
                return
            }
            if let expected = activeNavigation, let nav = navigation, nav !== expected {
                return
            }
        }
        provisionalNavigationInFlight = false
        clearPendingDocTracking()
        sawNavigationActivity = true
        completePendingNavigation(.failure(error))
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        let nsErr = error as NSError
        let isCancelled = nsErr.domain == NSURLErrorDomain && nsErr.code == NSURLErrorCancelled
        if isCancelled {
            if pendingHistoryNav && activeNavigation == nil {
                return
            }
            if let expected = activeNavigation, let nav = navigation, nav !== expected {
                return
            }
        }
        provisionalNavigationInFlight = false
        clearPendingDocTracking(keepStaged: isCancelled)
        sawNavigationActivity = true
        // The page stays on its document: report its URL again before `navigation_ended` releases
        // the action, and once more on the next turn in case WebKit had not put it back yet.
        reportCurrentUrl()
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated { self?.reportCurrentUrl() }
        }
        server?.emitEvent(event: "navigation_ended", pageId: pageId, payload: [:])
        completePendingNavigation(.failure(error))
    }

    func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction, preferences: WKWebpagePreferences, decisionHandler: @escaping @MainActor (WKNavigationActionPolicy, WKWebpagePreferences) -> Void) {
        preferences.allowsContentJavaScript = javascriptEnabled
        // Extra HTTP headers also apply to a link the user clicks (the page bridge only covers
        // fetch/XHR) and non-proxied reloads when forward history won't be truncated: reissue the
        // request with them, as a download if it was one.
        // Left to WebKit: fragment-only links (re-issuing would reload the page and lose the
        // scroll/`hashchange`), modifier or non-primary clicks (WebKit numbers the buttons 1 left, 2 right, 4 middle) (new tab, download, context menu).
        let isLinkExtraHeaderRewrite = navigationAction.navigationType == .linkActivated
            && navigationAction.buttonNumber <= 1
            && navigationAction.modifierFlags.intersection([.command, .control, .option, .shift]).isEmpty
        let isReloadExtraHeaderRewrite = navigationAction.navigationType == .reload && !webView.canGoForward
        if !isOffline,
           (isLinkExtraHeaderRewrite || isReloadExtraHeaderRewrite),
           navigationAction.targetFrame?.isMainFrame ?? false,
           !Self.isFragmentOnlyChange(from: webView.url, to: navigationAction.request.url),
           var mutated = requestWithExtraHeaders(navigationAction.request) {
            if isReloadExtraHeaderRewrite {
                mutated.cachePolicy = .reloadIgnoringLocalCacheData
            }
            decisionHandler(.cancel, preferences)
            if navigationAction.shouldPerformDownload {
                if acceptDownloads {
                    webView.startDownload(using: mutated) { [weak self] download in
                        self?.registerDownload(download, fallbackURL: mutated.url)
                    }
                }
            } else {
                server?.emitEvent(event: "navigation_requested", pageId: pageId, payload: [:])
                let reissued = webView.load(mutated)
                if navCompletion != nil {
                    activeNavigation = reissued
                }
            }
            return
        }
        // `<a download>` (also blob: URLs).
        if navigationAction.shouldPerformDownload {
            decisionHandler(acceptDownloads ? .download : .cancel, preferences)
            return
        }
        if Self.isNonBlankUrl(navigationAction.request.url?.absoluteString) {
            sawNavigationActivity = true
        }
        if navigationAction.targetFrame == nil && !allowPopups {
            if let reqUrl = navigationAction.request.url,
               !reqUrl.absoluteString.isEmpty,
               reqUrl.absoluteString != "about:blank" {
                webView.load(navigationAction.request)
            }
            decisionHandler(.cancel, preferences)
            return
        }
        // Playwright's signal barrier waits for a main-frame navigation an input action started.
        // A fragment-only change stays in the document: WebKit never reports it as a commit.
        let isFragment = Self.isFragmentOnlyChange(from: webView.url, to: navigationAction.request.url)
        let isMainFrameAction = navigationAction.targetFrame?.isMainFrame ?? false
        if isMainFrameAction, !isFragment {
            server?.emitEvent(event: "navigation_requested", pageId: pageId, payload: [:])
        }
        if !isFragment,
           let url = navigationAction.request.url,
           let urlStr = navigationAction.request.url?.absoluteString,
           (urlStr.hasPrefix("http://") || urlStr.hasPrefix("https://")),
           !isNativeProxiedHttp(url) {
            let reqHdrs = Self.clampHeaders(navigationAction.request.allHTTPHeaderFields)
            let method = navigationAction.request.httpMethod ?? "GET"
            if isMainFrameAction {
                if isOffline {
                    let redirFrom: String?
                    if provisionalNavigationInFlight {
                        redirFrom = pendingDocRequestId
                    } else {
                        clearPendingDocTracking()
                        redirFrom = nil
                    }
                    let rid = emitMainFrameDocRequestStarted(
                        urlStr: urlStr,
                        method: method,
                        reqHdrs: reqHdrs,
                        redirFrom: redirFrom
                    )
                    let failKind: [String: Any] = [
                        "type": "request_failed",
                        "method": Self.clip(method, 16),
                        "url": Self.clip(urlStr, 4096),
                        "error_text": "net::ERR_INTERNET_DISCONNECTED",
                        "request_headers": reqHdrs,
                        "request_id": rid,
                    ]
                    server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": failKind])
                    clearPendingDocTracking()
                    server?.emitEvent(event: "navigation_ended", pageId: pageId, payload: [:])
                    completePendingNavigation(.failure(NSError(
                        domain: "WebKitPage",
                        code: NSURLErrorNotConnectedToInternet,
                        userInfo: [NSLocalizedDescriptionKey: "net::ERR_INTERNET_DISCONNECTED"]
                    )))
                    decisionHandler(.cancel, preferences)
                    return
                }
                let gen = mainNavGeneration
                let siteUrl = webView.url
                let isSafeMethod = method.uppercased() == "GET" || method.uppercased() == "HEAD"
                let hasCookieHdr = reqHdrs.keys.contains { $0.lowercased() == "cookie" }
                let finalizeMainAction: ([String: String]) -> Void = { [weak self] finalHdrs in
                    guard let self = self, !self.isDisposed, gen == self.mainNavGeneration else {
                        decisionHandler(.cancel, preferences)
                        return
                    }
                    if self.provisionalNavigationInFlight && !self.isOffline {
                        // During an in-flight provisional navigation, WKWebView invokes
                        // `decidePolicyFor navigationAction` for a server redirect target *before*
                        // `didReceiveServerRedirectForProvisionalNavigation`. Stage the incoming
                        // action without overwriting the active hop (`pendingDocRequestId`), so
                        // `didReceiveServerRedirectForProvisionalNavigation` closes the previous
                        // hop with a 302 `http_request` and opens the redirected hop linked via
                        // `redirected_from_request_id`.
                        self.stagedDocAction = (url: urlStr, method: method, headers: finalHdrs)
                    } else {
                        let redirFrom: String?
                        if self.provisionalNavigationInFlight {
                            redirFrom = self.pendingDocRequestId
                        } else {
                            self.clearPendingDocTracking()
                            redirFrom = nil
                        }
                        _ = self.emitMainFrameDocRequestStarted(
                            urlStr: urlStr,
                            method: method,
                            reqHdrs: finalHdrs,
                            redirFrom: redirFrom
                        )
                    }
                    decisionHandler(.allow, preferences)
                }
                if !hasCookieHdr {
                    var decisionSettled = false
                    let settleDecision: ([String: String]) -> Void = { finalHdrs in
                        guard !decisionSettled else { return }
                        decisionSettled = true
                        finalizeMainAction(finalHdrs)
                    }
                    DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(300)) {
                        MainActor.assumeIsolated {
                            settleDecision(reqHdrs)
                        }
                    }
                    dataStore.httpCookieStore.getAllCookies { [weak self] cookies in
                        MainActor.assumeIsolated {
                            guard let self = self, !self.isDisposed, gen == self.mainNavGeneration else {
                                settleDecision(reqHdrs)
                                return
                            }
                            var enrichedHdrs = reqHdrs
                            if let cookieHdr = Self.matchingCookieHeader(
                                cookies: cookies,
                                for: url,
                                siteUrl: siteUrl,
                                isTopLevelNavigation: true,
                                isSafeMethod: isSafeMethod
                            ) {
                                enrichedHdrs["cookie"] = Self.clip(cookieHdr, 4096)
                            }
                            settleDecision(enrichedHdrs)
                        }
                    }
                    return
                }
                finalizeMainAction(reqHdrs)
                return
            } else {
                var kind: [String: Any] = [
                    "type": "request_started",
                    "method": Self.clip(method, 16),
                    "url": Self.clip(urlStr, 4096),
                    "resource_type": "document",
                    "request_headers": reqHdrs,
                ]
                if let frameOrigin = navigationAction.targetFrame.flatMap({ $0.isMainFrame ? nil : Self.originString($0.securityOrigin) }) {
                    kind["frame_origin"] = frameOrigin
                }
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": kind])
                if isOffline {
                    let failKind: [String: Any] = [
                        "type": "request_failed",
                        "method": Self.clip(method, 16),
                        "url": Self.clip(urlStr, 4096),
                        "error_text": "net::ERR_INTERNET_DISCONNECTED",
                        "request_headers": reqHdrs,
                    ]
                    server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": failKind])
                    decisionHandler(.cancel, preferences)
                    return
                }
            }
        } else if isMainFrameAction, !isFragment {
            stagedDocAction = nil
        }
        decisionHandler(.allow, preferences)
    }

    func webView(_ webView: WKWebView, decidePolicyFor navigationResponse: WKNavigationResponse, decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void) {
        if navigationResponse.isForMainFrame {
            if let http = navigationResponse.response as? HTTPURLResponse {
                lastDocumentStatus = http.statusCode
                navReceivedHttpResponse = true
                if let urlStr = http.url?.absoluteString, !urlStr.isEmpty {
                    let cc = (http.value(forHTTPHeaderField: "Cache-Control") ?? "").lowercased()
                    if cc.contains("no-store") {
                        if noStoreHistoryUrls.count >= 64, let first = noStoreHistoryUrls.first {
                            noStoreHistoryUrls.remove(first)
                        }
                        noStoreHistoryUrls.insert(urlStr)
                    } else {
                        noStoreHistoryUrls.remove(urlStr)
                    }
                }
            } else {
                lastDocumentStatus = 0
            }
        }
        if let http = navigationResponse.response as? HTTPURLResponse {
            let url = http.url?.absoluteString ?? ""
            if !url.isEmpty && !isNativeProxiedHttpString(url) {
                var respHeaders: [String: String] = [:]
                for (k, v) in http.allHeaderFields {
                    respHeaders[String(describing: k).lowercased()] = String(describing: v)
                }
                // `lastMainFrameRequestHeaders` already contains the pre-request cookie snapshot
                // captured in `decidePolicyFor navigationAction` before the request was sent, so
                // telemetry emits synchronously before `decisionHandler` with zero race against
                // `didFinish` and zero leakage of this response's own `Set-Cookie`.
                let baseReqHeaders = navigationResponse.isForMainFrame ? lastMainFrameRequestHeaders : [:]
                let docReqId = navigationResponse.isForMainFrame ? pendingDocRequestId : nil
                let docRedirFrom = navigationResponse.isForMainFrame ? pendingDocRedirectFromId : nil
                let docMethod = navigationResponse.isForMainFrame ? pendingDocRequestMethod : "GET"
                if navigationResponse.isForMainFrame {
                    clearPendingDocTracking()
                }
                let statusCode = http.statusCode
                let statusText = HTTPURLResponse.localizedString(forStatusCode: statusCode)
                let clippedUrl = Self.clip(url, 4096)
                let clippedMethod = Self.clip(docMethod, 16)
                let clampedRespHeaders = Self.clampHeaders(respHeaders)
                var reqKind: [String: Any] = [
                    "type": "http_request",
                    "method": clippedMethod,
                    "url": clippedUrl,
                    "status": statusCode,
                    "status_text": statusText,
                    "request_headers": baseReqHeaders,
                    "response_headers": clampedRespHeaders,
                ]
                if let rid = docReqId { reqKind["request_id"] = rid }
                if let rfrom = docRedirFrom { reqKind["redirected_from_request_id"] = rfrom }
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                    "kind": reqKind
                ])
                if statusCode >= 400 {
                    var failKind: [String: Any] = [
                        "type": "http_failure",
                        "method": clippedMethod,
                        "url": url,
                        "status": statusCode,
                        "request_headers": baseReqHeaders,
                        "body_preview": NSNull()
                    ]
                    if let rid = docReqId { failKind["request_id"] = rid }
                    if let rfrom = docRedirFrom { failKind["redirected_from_request_id"] = rfrom }
                    server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                        "kind": failKind
                    ])
                    server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                        "kind": [
                            "type": "console_error",
                            "message": "Failed to load resource: the server responded with a status of \(statusCode)"
                        ]
                    ])
                }
            }
        }
        // 204 / 205: no document to show. A browser stays on the page; without this the response,
        // having no displayable type, would become an empty download.
        if navigationResponse.isForMainFrame,
           let http = navigationResponse.response as? HTTPURLResponse,
           http.statusCode == 204 || http.statusCode == 205 {
            decisionHandler(.cancel)
            return
        }
        // `Content-Disposition: attachment`, or a type the web view cannot display: a download.
        if let http = navigationResponse.response as? HTTPURLResponse,
           let disp = http.value(forHTTPHeaderField: "Content-Disposition"),
           disp.lowercased().hasPrefix("attachment") {
            decisionHandler(acceptDownloads ? .download : .cancel)
            return
        }
        if !navigationResponse.canShowMIMEType {
            decisionHandler(acceptDownloads ? .download : .cancel)
            return
        }
        decisionHandler(.allow)
    }

    func webView(_ webView: WKWebView, didReceive challenge: URLAuthenticationChallenge, completionHandler: @escaping @MainActor (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        if ignoreHttpsErrors,
           challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
           let trust = challenge.protectionSpace.serverTrust {
            completionHandler(.useCredential, URLCredential(trust: trust))
            return
        }
        completionHandler(.performDefaultHandling, nil)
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
        // `window.close()`: an input action waiting for this page's navigation stops waiting.
        server?.emitEvent(event: "navigation_ended", pageId: pageId, payload: [:])
        server?.disposeContextRecursive(contextId: contextId)
    }

    func webView(_ webView: WKWebView, runOpenPanelWith parameters: WKOpenPanelParameters, initiatedByFrame frame: WKFrameInfo, completionHandler: @escaping @MainActor ([URL]?) -> Void) {
        let urls = pendingUploadURLs
        pendingUploadURLs = nil
        if urls != nil {
            triggeredUploadGen = pendingUploadGen
        }
        completionHandler(urls)
    }

    func webView(_ webView: WKWebView, requestMediaCapturePermissionFor origin: WKSecurityOrigin, initiatedByFrame frame: WKFrameInfo, type: WKMediaCaptureType, decisionHandler: @escaping @MainActor (WKPermissionDecision) -> Void) {
        let originStr = Self.originString(origin)
        let granted: Bool
        switch type {
        case .camera:
            granted = hasPermission("camera", forOrigin: originStr)
        case .microphone:
            granted = hasPermission("microphone", forOrigin: originStr)
        case .cameraAndMicrophone:
            granted = hasPermission("camera", forOrigin: originStr) && hasPermission("microphone", forOrigin: originStr)
        @unknown default:
            granted = false
        }
        decisionHandler(granted ? .grant : .prompt)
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

    static func clip(_ s: String, _ n: Int) -> String {
        s.unicodeScalars.count > n ? String(String.UnicodeScalarView(s.unicodeScalars.prefix(n))) : s
    }

    /// A header map from a message: bounded count, name and value length (a subframe is not
    /// trusted to have bounded it).
    static func clampHeaders(_ v: Any?) -> [String: String] {
        guard let d = v as? [String: Any] else { return [:] }
        var out: [String: String] = [:]
        for (k, val) in d.prefix(100) {
            guard let sv = val as? String else { continue }
            out[clip(k, 256)] = clip(sv, 4096)
        }
        return out
    }

    /// `scheme://host[:port]` of a security origin (default ports omitted); `null` when opaque.
    static func originString(_ o: WKSecurityOrigin) -> String {
        let scheme = o.protocol.lowercased(), host = o.host.lowercased()
        if scheme.isEmpty || host.isEmpty { return "null" }
        let p = o.port
        if p == 0 || (scheme == "http" && p == 80) || (scheme == "https" && p == 443) { return "\(scheme)://\(host)" }
        return "\(scheme)://\(host):\(p)"
    }

    /// Normalize a caller-supplied origin string to `scheme://host[:port]` (lowercase scheme/host,
    /// no trailing slash, default `:80`/`:443` omitted) so it matches `location.origin` and `originString`.
    static func normalizeOrigin(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        if let comps = URLComponents(string: trimmed),
           let rawScheme = comps.scheme, !rawScheme.isEmpty,
           let rawHost = comps.host, !rawHost.isEmpty {
            let scheme = rawScheme.lowercased()
            let lowerHost = rawHost.lowercased()
            let host = (lowerHost.contains(":") && !lowerHost.hasPrefix("[")) ? "[\(lowerHost)]" : lowerHost
            if let port = comps.port,
               port != 0,
               !(scheme == "http" && port == 80),
               !(scheme == "https" && port == 443) {
                return "\(scheme)://\(host):\(port)"
            }
            return "\(scheme)://\(host)"
        }
        var fallback = trimmed
        while fallback.hasSuffix("/") {
            fallback.removeLast()
        }
        return fallback
    }

    private func pruneExpiredPendingFrameNavs() {
        let now = Date()
        pendingFrameNavs = pendingFrameNavs.filter { now.timeIntervalSince($0.value) < Self.pendingFrameNavTtl }
    }

    private func clearSubframes(emitDetached: Bool) {
        pendingFrameNavs.removeAll()
        let oldSubframes = trackedFrames.values.filter { !$0.isMain }.map { $0.frameId }
        for fid in oldSubframes {
            trackedFrames.removeValue(forKey: fid)
            if emitDetached {
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                    "kind": ["type": "frame_detached", "frame_id": fid]
                ])
            }
        }
    }

    private func enforceTrackedFramesCap() {
        while trackedFrames.values.filter({ !$0.isMain }).count >= Self.maxTrackedSubframes {
            guard let oldest = trackedFrames.values.filter({ !$0.isMain }).min(by: { $0.order < $1.order }) else {
                break
            }
            trackedFrames.removeValue(forKey: oldest.frameId)
            pendingFrameNavs.removeValue(forKey: oldest.frameId)
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": ["type": "frame_detached", "frame_id": oldest.frameId]
            ])
        }
    }

    func handleFrameMessage(_ message: WKScriptMessage, dict: [String: Any]) {
        guard !isDisposed else { return }
        let ev = dict["event"] as? String ?? ""
        let docId = Self.clip(dict["docId"] as? String ?? "", 64)
        let parentDocId = Self.clip(dict["parentDocId"] as? String ?? "", 64)
        let parentUrl = Self.clip(dict["parentUrl"] as? String ?? "", 4096)
        let name = Self.clip(dict["name"] as? String ?? "", 256)
        let url = Self.clip(dict["url"] as? String ?? "", 4096)
        let info = message.frameInfo
        if info.isMainFrame {
            trackedFrames["main"]?.url = url
            return
        }

        func resolveParentFrameId() -> String {
            if !parentDocId.isEmpty,
               let byDoc = trackedFrames.values.first(where: { !$0.isMain && $0.docId == parentDocId }) {
                return byDoc.frameId
            }
            if !parentUrl.isEmpty,
               let byUrl = trackedFrames.values.first(where: { !$0.isMain && $0.url == parentUrl }) {
                return byUrl.frameId
            }
            return "main"
        }
        let resolvedParentId = resolveParentFrameId()

        pruneExpiredPendingFrameNavs()

        // Locate existing tracked entry by per-document `docId` (stable across all messages
        // from the same document even though WebKit mints fresh WKFrameInfo wrappers), or
        // exact WKFrameInfo identity, or (for incoming navigations only) an active pending
        // `navigate_frame` target. Never collide two distinct live sibling iframes sharing `name`.
        func findFrameId(matchPendingNav: Bool) -> String? {
            if !docId.isEmpty,
               let byDoc = trackedFrames.values.first(where: { !$0.isMain && $0.docId == docId }) {
                return byDoc.frameId
            }
            if let byRef = trackedFrames.values.first(where: { !$0.isMain && $0.frameInfo === info }) {
                return byRef.frameId
            }
            if matchPendingNav && !pendingFrameNavs.isEmpty {
                let pendingEntries = pendingFrameNavs
                    .filter { trackedFrames[$0.key] != nil }
                    .sorted { $0.value < $1.value }
                if !name.isEmpty,
                   let byName = pendingEntries.first(where: { trackedFrames[$0.key]?.name == name }) {
                    return byName.key
                }
                if let first = pendingEntries.first {
                    return first.key
                }
            }
            return nil
        }

        switch ev {
        case "attached":
            if let existingId = findFrameId(matchPendingNav: true) {
                pendingFrameNavs.removeValue(forKey: existingId)
                trackedFrames[existingId]?.frameInfo = info
                if !docId.isEmpty { trackedFrames[existingId]?.docId = docId }
                if !name.isEmpty { trackedFrames[existingId]?.name = name }
                if !url.isEmpty { trackedFrames[existingId]?.url = url }
            } else {
                enforceTrackedFramesCap()
                let order = nextTrackedFrameSeq
                nextTrackedFrameSeq += 1
                let fid = "wk-frame-\(order)"
                trackedFrames[fid] = TrackedWebKitFrame(
                    frameId: fid,
                    parentFrameId: resolvedParentId,
                    name: name,
                    url: url,
                    docId: docId,
                    frameInfo: info,
                    isMain: false,
                    order: order
                )
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                    "kind": [
                        "type": "frame_attached",
                        "frame_id": fid,
                        "parent_frame_id": resolvedParentId,
                        "name": name,
                        "url": url
                    ]
                ])
            }
        case "navigated":
            let fid: String
            if let existingId = findFrameId(matchPendingNav: true) {
                pendingFrameNavs.removeValue(forKey: existingId)
                fid = existingId
                trackedFrames[fid]?.frameInfo = info
                if !docId.isEmpty { trackedFrames[fid]?.docId = docId }
                if !name.isEmpty { trackedFrames[fid]?.name = name }
                trackedFrames[fid]?.url = url
            } else {
                enforceTrackedFramesCap()
                let order = nextTrackedFrameSeq
                nextTrackedFrameSeq += 1
                fid = "wk-frame-\(order)"
                trackedFrames[fid] = TrackedWebKitFrame(
                    frameId: fid,
                    parentFrameId: resolvedParentId,
                    name: name,
                    url: url,
                    docId: docId,
                    frameInfo: info,
                    isMain: false,
                    order: order
                )
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                    "kind": [
                        "type": "frame_attached",
                        "frame_id": fid,
                        "parent_frame_id": resolvedParentId,
                        "name": name,
                        "url": url
                    ]
                ])
            }
            let effectiveParentId = trackedFrames[fid]?.parentFrameId ?? resolvedParentId
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: [
                "kind": [
                    "type": "frame_navigated",
                    "frame_id": fid,
                    "parent_frame_id": effectiveParentId,
                    "name": trackedFrames[fid]?.name ?? name,
                    "url": url
                ]
            ])
        case "detached":
            guard let fid = findFrameId(matchPendingNav: false) else { return }
            // If `navigate_frame` is actively navigating this frame, keep it for the incoming document.
            if pendingFrameNavs[fid] != nil { return }
            let oldDocId = trackedFrames[fid]?.docId ?? ""
            // Defer briefly so an in-place navigation (pagehide followed immediately by attached)
            // doesn't spuriously emit frame_detached.
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(80)) { [weak self] in
                MainActor.assumeIsolated {
                    guard let self = self, !self.isDisposed else { return }
                    if self.pendingFrameNavs[fid] != nil { return }
                    guard let cur = self.trackedFrames[fid], cur.docId == oldDocId else { return }
                    self.trackedFrames.removeValue(forKey: fid)
                    self.server?.emitEvent(event: "telemetry", pageId: self.pageId, payload: [
                        "kind": ["type": "frame_detached", "frame_id": fid]
                    ])
                }
            }
        default:
            break
        }
    }

    func listFramesPayload() -> [[String: Any]] {
        let currentUrl = trackedFrames["main"]?.url ?? "about:blank"
        trackedFrames["main"]?.url = webView.url?.absoluteString ?? currentUrl
        let sorted = trackedFrames.values.sorted { $0.order < $1.order }
        return sorted.map { f in
            var obj: [String: Any] = [
                "frame_id": f.frameId,
                "name": f.name,
                "url": f.url,
                "is_main": f.isMain,
                "detached": false
            ]
            if let p = f.parentFrameId {
                obj["parent_frame_id"] = p
            }
            return obj
        }
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        if message.name == "prFrame", let dict = message.body as? [String: Any] {
            handleFrameMessage(message, dict: dict)
            return
        }
        guard message.name == "prTelemetry", let dict = message.body as? [String: Any] else { return }
        let kindType = clipType(dict["type"])
        // A document announcing itself: its token (one this page issued) makes it the live one.
        if kindType == "doc_hello" {
            if message.frameInfo.isMainFrame, let t = dict["__t"] as? String, issuedTokens.contains(t) { activateDocument(token: t) }
            return
        }
        guard let sender = Self.authenticate(self, message, dict) else { return }
        // A subframe: authenticated by its frame (no token), confined to its own namespace, tagged.
        let origin = sender.origin
        let cross = sender.crossOrigin
        let ns = origin.map { "\($0)|" } ?? ""
        if origin != nil, ["download_hint", "body_result", "nav_starting"].contains(kindType) { return }
        switch kindType {
        case "nav_starting":
            navStartingAt = Date()
        case "lt_hello":
            guard let o = origin else { break }
            // Bounded per origin (a frame may only displace its own origin's entries) and in total.
            if lowTrustFrames.filter({ $0.origin == o }).count >= 16 {
                if let i = lowTrustFrames.firstIndex(where: { $0.origin == o }) { lowTrustFrames.remove(at: i) }
            } else if lowTrustFrames.count >= 64 {
                break
            }
            lowTrustFrames.append(LowTrustFrame(frame: message.frameInfo, origin: o))
        case "fetch_start":
            if let id = dict["id"] as? String, let method = dict["method"] as? String, let url = dict["url"] as? String {
                if isNativeProxiedHttpString(url) { break }
                let key = ns + Self.clip(id, 128)
                let now = Date()
                if cross, let o = origin {
                    // Cross-origin: per origin and in total, never displacing a trusted entry.
                    let mine = untrustedSince.filter { $0.value.origin == o }
                    if mine.count >= 64, let oldest = mine.min(by: { $0.value.at < $1.value.at }) {
                        inFlight.removeValue(forKey: oldest.key)
                        untrustedSince.removeValue(forKey: oldest.key)
                    }
                    if untrustedSince.count >= 128 { break }
                    if let w = untrustedWindows[o], now.timeIntervalSince(w.last) < Self.untrustedSettleWindow {
                        untrustedWindows[o] = (w.start, now)
                    } else {
                        if untrustedWindows.count >= 128, let idle = untrustedWindows.first(where: { e in !untrustedSince.values.contains { $0.origin == e.key } }) {
                            untrustedWindows.removeValue(forKey: idle.key)
                        }
                        if untrustedWindows.count < 128 { untrustedWindows[o] = (now, now) }
                    }
                    untrustedSince[key] = UntrustedFlight(origin: o, at: now)
                } else {
                    // Trusted class (main frame, same-origin subframes): bounded on its own.
                    if origin != nil {
                        let mine = inFlight.keys.filter { $0.hasPrefix(ns) && untrustedSince[$0] == nil }
                        if mine.count >= 64, let oldest = mine.first { inFlight.removeValue(forKey: oldest) }
                    }
                    if inFlight.count - untrustedSince.count >= 256, let victim = inFlight.keys.first(where: { untrustedSince[$0] == nil }) {
                        inFlight.removeValue(forKey: victim)
                    }
                }
                inFlight[key] = "\(Self.clip(method, 16)) \(Self.clip(url, 2048))"
            }
        case "fetch_end":
            if let id = dict["id"] as? String {
                let key = ns + Self.clip(id, 128)
                inFlight.removeValue(forKey: key)
                untrustedSince.removeValue(forKey: key)
            }
        case "console":
            let lvl = Self.clip(dict["level"] as? String ?? "info", 16)
            let msg = Self.clip(dict["message"] as? String ?? "", 8192)
            let mapped: [String: Any] = switch lvl {
            case "error": ["type": "console_error", "message": msg]
            case "warn": ["type": "console_warn", "message": msg]
            default: ["type": "console_info", "level": lvl, "message": msg]
            }
            var tagged = mapped
            if let o = origin { tagged["frame_origin"] = o }
            if let rawArgs = dict["args"] as? [Any], !rawArgs.isEmpty {
                var cleanArgs: [[String: Any]] = []
                cleanArgs.reserveCapacity(min(rawArgs.count, 64))
                for item in rawArgs.prefix(64) {
                    guard let entry = item as? [String: Any] else { continue }
                    var out: [String: Any] = [:]
                    if let p = entry["preview"] as? String {
                        out["preview"] = Self.clip(p, 1024)
                    }
                    let isUnserializable = (entry["unserializable"] as? Bool) ?? false
                    if isUnserializable {
                        out["unserializable"] = true
                    } else if let val = entry["value"] {
                        let safeVal: Any = if let strVal = val as? String {
                            Self.clip(strVal, 65536)
                        } else {
                            val
                        }
                        if JSONSerialization.isValidJSONObject(["v": safeVal]) {
                            out["value"] = safeVal
                        } else {
                            out["unserializable"] = true
                        }
                    }
                    cleanArgs.append(out)
                }
                if !cleanArgs.isEmpty {
                    tagged["args"] = cleanArgs
                }
            }
            if let locDict = dict["location"] as? [String: Any] {
                let url = Self.clip(locDict["url"] as? String ?? "", 4096)
                let line = max(0, (locDict["line_number"] as? NSNumber)?.intValue ?? 0)
                let col = max(0, (locDict["column_number"] as? NSNumber)?.intValue ?? 0)
                tagged["location"] = [
                    "url": url,
                    "line_number": line,
                    "column_number": col,
                ]
            }
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": tagged])
        case "uncaught_error":
            var k: [String: Any] = ["type": "uncaught_error", "message": Self.clip(dict["message"] as? String ?? "Error", 8192)]
            if let o = origin { k["frame_origin"] = o }
            server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": k])
        case "download_hint":
            // Only a main-frame click counts, a handful at a time.
            if message.frameInfo.isMainFrame, let url = dict["url"] as? String, let name = dict["name"] as? String {
                if downloadNameHints.count >= 64, let oldest = downloadNameHints.keys.first { downloadNameHints.removeValue(forKey: oldest) }
                downloadNameHints[url] = String(name.prefix(1024))
            }
        case "body_result":
            if message.frameInfo.isMainFrame, let no = (dict["no"] as? NSNumber)?.intValue, let json = dict["json"] as? String {
                pendingBodies[no]?(json)
            }
        case "http_failure", "http_request", "request_failed", "request_started":
            if let u = dict["url"] as? String, isNativeProxiedHttpString(u) { break }
            var kind: [String: Any] = [
                "type": kindType,
                "method": Self.clip(dict["method"] as? String ?? "GET", 16),
                "url": Self.clip(dict["url"] as? String ?? "", 4096),
            ]
            switch kindType {
            case "http_failure":
                kind["status"] = (dict["status"] as? NSNumber)?.intValue ?? 500
                kind["body_preview"] = (dict["body_preview"] as? String).map { Self.clip($0, 512) } ?? NSNull()
            case "http_request":
                kind["status"] = (dict["status"] as? NSNumber)?.intValue ?? 200
            case "request_started":
                if let rt = dict["resource_type"] as? String { kind["resource_type"] = Self.clip(rt, 32) }
            default:
                kind["error_text"] = Self.clip(dict["error_text"] as? String ?? "failed", 1024)
            }
            // Request/response details gathered by the page bridge, re-bounded here.
            let clampedReqHeaders = Self.clampHeaders(dict["request_headers"])
            kind["request_headers"] = clampedReqHeaders
            if kindType != "request_started" {
                kind["response_headers"] = Self.clampHeaders(dict["response_headers"])
                if let v = dict["status_text"] as? String { kind["status_text"] = Self.clip(v, 256) }
            }
            if let v = dict["post_data"] as? String { kind["post_data"] = Self.clip(v, 65536) }
            if let v = dict["request_id"] as? String { kind["request_id"] = Self.clip(v, 128) }
            if let v = dict["redirected_from_request_id"] as? String, !v.isEmpty {
                kind["redirected_from_request_id"] = Self.clip(v, 128)
            }
            if let o = origin { kind["frame_origin"] = o }
            let emitFailureConsoleError: () -> Void = { [weak self] in
                guard let self = self, kindType == "http_failure" else { return }
                let stCode = (dict["status"] as? NSNumber)?.intValue ?? 500
                let clippedUrl = Self.clip(dict["url"] as? String ?? "", 4096)
                var errKind: [String: Any] = [
                    "type": "console_error",
                    "message": "Failed to load resource: the server responded with a status of \(stCode)",
                    "location": [
                        "url": clippedUrl,
                        "line_number": 0,
                        "column_number": 0,
                    ],
                ]
                if let o = origin { errKind["frame_origin"] = o }
                self.server?.emitEvent(event: "telemetry", pageId: self.pageId, payload: ["kind": errKind])
            }
            let hasCookieHeader = clampedReqHeaders.keys.contains { $0.lowercased() == "cookie" }
            let credentialsMode = (dict["credentials"] as? String) ?? "same-origin"
            let isFulfilled = (dict["fulfilled"] as? Bool) ?? false
            let bridgeReqId = (dict["request_id"] as? String).map { Self.clip($0, 128) }
            let reqMethod = (dict["method"] as? String) ?? "GET"
            let isSafeMethod = reqMethod.uppercased() == "GET" || reqMethod.uppercased() == "HEAD"

            let canEnrichCookie: Bool = {
                guard !hasCookieHeader,
                      !isFulfilled,
                      origin == nil,
                      credentialsMode != "omit",
                      let reqUrlStr = dict["url"] as? String,
                      let reqUrl = URL(string: reqUrlStr),
                      let scheme = reqUrl.scheme?.lowercased(),
                      (scheme == "http" || scheme == "https") else {
                    return false
                }
                if credentialsMode == "include" {
                    return true
                }
                return Self.normalizedOrigin(reqUrlStr) == Self.normalizedOrigin(webView.url?.absoluteString)
            }()

            if kindType == "request_started" {
                if canEnrichCookie,
                   let reqId = bridgeReqId,
                   let reqUrlStr = dict["url"] as? String,
                   let reqUrl = URL(string: reqUrlStr) {
                    while bridgeCookieSnapOrder.count >= 128 {
                        let oldest = bridgeCookieSnapOrder.removeFirst()
                        bridgeCookieSnaps.removeValue(forKey: oldest)
                    }
                    bridgeCookieSnapOrder.append(reqId)
                    bridgeCookieSnaps[reqId] = .pending([])
                    let siteUrl = webView.url
                    let finishSnap: (String?) -> Void = { [weak self] cookieHdr in
                        guard let self = self, !self.isDisposed else { return }
                        if case .pending(let waiters) = self.bridgeCookieSnaps[reqId] {
                            if waiters.isEmpty {
                                self.bridgeCookieSnaps[reqId] = .ready(cookieHdr)
                            } else {
                                self.bridgeCookieSnaps.removeValue(forKey: reqId)
                                for cb in waiters { cb(cookieHdr) }
                            }
                        }
                    }
                    DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(300)) {
                        MainActor.assumeIsolated {
                            finishSnap(nil)
                        }
                    }
                    dataStore.httpCookieStore.getAllCookies { cookies in
                        MainActor.assumeIsolated {
                            let cookieHdr = Self.matchingCookieHeader(
                                cookies: cookies,
                                for: reqUrl,
                                siteUrl: siteUrl,
                                isTopLevelNavigation: false,
                                isSafeMethod: isSafeMethod
                            )
                            finishSnap(cookieHdr)
                        }
                    }
                }
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": kind])
            } else if kindType == "request_failed" {
                if let reqId = bridgeReqId {
                    bridgeCookieSnaps.removeValue(forKey: reqId)
                }
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": kind])
            } else if (kindType == "http_request" || kindType == "http_failure"),
                      canEnrichCookie,
                      let reqUrlStr = dict["url"] as? String,
                      let reqUrl = URL(string: reqUrlStr) {
                let capturedKind = kind
                let emitWithCookie: (String?) -> Void = { [weak self] cookieHdr in
                    guard let self = self, !self.isDisposed else { return }
                    var enriched = capturedKind
                    if let cookieHdr = cookieHdr {
                        var hdrs = clampedReqHeaders
                        hdrs["cookie"] = Self.clip(cookieHdr, 4096)
                        enriched["request_headers"] = hdrs
                    }
                    self.server?.emitEvent(event: "telemetry", pageId: self.pageId, payload: ["kind": enriched])
                    emitFailureConsoleError()
                }
                if let reqId = bridgeReqId, let snap = bridgeCookieSnaps[reqId] {
                    switch snap {
                    case .ready(let cookieHdr):
                        bridgeCookieSnaps.removeValue(forKey: reqId)
                        emitWithCookie(cookieHdr)
                    case .pending(var waiters):
                        waiters.append(emitWithCookie)
                        bridgeCookieSnaps[reqId] = .pending(waiters)
                    }
                } else {
                    let siteUrl = webView.url
                    var emitted = false
                    let emitOnce: (String?) -> Void = { cookieHdr in
                        guard !emitted else { return }
                        emitted = true
                        emitWithCookie(cookieHdr)
                    }
                    DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(300)) {
                        MainActor.assumeIsolated {
                            emitOnce(nil)
                        }
                    }
                    dataStore.httpCookieStore.getAllCookies { cookies in
                        MainActor.assumeIsolated {
                            let cookieHdr = Self.matchingCookieHeader(
                                cookies: cookies,
                                for: reqUrl,
                                siteUrl: siteUrl,
                                isTopLevelNavigation: false,
                                isSafeMethod: isSafeMethod
                            )
                            emitOnce(cookieHdr)
                        }
                    }
                }
            } else {
                if let reqId = bridgeReqId {
                    bridgeCookieSnaps.removeValue(forKey: reqId)
                }
                server?.emitEvent(event: "telemetry", pageId: pageId, payload: ["kind": kind])
                emitFailureConsoleError()
            }
        default:
            break
        }
    }

    private static func siteKey(for rawHost: String) -> String {
        var h = rawHost.lowercased()
        if h.hasPrefix("[") && h.hasSuffix("]") {
            h = String(h.dropFirst().dropLast())
        }
        while h.hasSuffix(".") {
            h.removeLast()
        }
        if h.contains(":") {
            return h
        }
        let parts = h.split(separator: ".", omittingEmptySubsequences: false)
        if parts.count == 4 && parts.allSatisfy({ UInt8($0) != nil }) {
            return h
        }
        if parts.count >= 2 {
            return parts.suffix(2).joined(separator: ".")
        }
        return h
    }

    private static func isSameSite(requestUrl: URL, siteUrl: URL?) -> Bool {
        guard let site = siteUrl,
              let siteHost = site.host, !siteHost.isEmpty,
              let reqHost = requestUrl.host, !reqHost.isEmpty else {
            return true
        }
        let siteScheme = site.scheme?.lowercased() ?? ""
        let reqScheme = requestUrl.scheme?.lowercased() ?? ""
        if !siteScheme.isEmpty && !reqScheme.isEmpty && siteScheme != reqScheme {
            return false
        }
        return siteKey(for: reqHost) == siteKey(for: siteHost)
    }

    /// Formats the `Cookie` header value that WKWebView's cookie store sends for `url`
    /// (filtering by domain, path, secure flag, expiration, and SameSite policy per RFC 6265bis).
    static func matchingCookieHeader(
        cookies: [HTTPCookie],
        for url: URL,
        siteUrl: URL? = nil,
        isTopLevelNavigation: Bool = true,
        isSafeMethod: Bool = true
    ) -> String? {
        guard let host = url.host?.lowercased(), !host.isEmpty else { return nil }
        let isSecure = (url.scheme?.lowercased() == "https")
        let reqPath = url.path.isEmpty ? "/" : url.path
        let sameSite = isSameSite(requestUrl: url, siteUrl: siteUrl)
        let now = Date()
        var pairs: [String] = []
        for c in cookies {
            if c.isSecure && !isSecure { continue }
            if let exp = c.expiresDate, exp <= now { continue }
            if !sameSite {
                let pol = c.sameSitePolicy?.rawValue.lowercased() ?? "lax"
                switch pol {
                case "strict":
                    continue
                case "none":
                    if !c.isSecure { continue }
                default: // "lax" (and RFC 6265bis default when unspecified)
                    if !(isTopLevelNavigation && isSafeMethod) { continue }
                }
            }
            let rawDom = c.domain.lowercased()
            let dom = rawDom.hasPrefix(".") ? String(rawDom.dropFirst()) : rawDom
            let hostMatches = (host == dom) || (rawDom.hasPrefix(".") && host.hasSuffix("." + dom))
            if !hostMatches { continue }
            let cPath = c.path.isEmpty ? "/" : c.path
            let pathMatches: Bool
            if cPath == "/" {
                pathMatches = true
            } else if reqPath == cPath {
                pathMatches = true
            } else if reqPath.hasPrefix(cPath) {
                pathMatches = cPath.hasSuffix("/") || reqPath.dropFirst(cPath.count).first == "/"
            } else {
                pathMatches = false
            }
            if !pathMatches { continue }
            pairs.append("\(c.name)=\(c.value)")
        }
        return pairs.isEmpty ? nil : pairs.joined(separator: "; ")
    }

    private func clipType(_ v: Any?) -> String { Self.clip((v as? String) ?? "", 32) }

    /// nil: rejected. The main frame must carry the live document's token; a subframe (same
    /// origin or not) carries the empty one and is identified by its frame. The token never
    /// exists in a subframe, and a subframe cannot pass for the main frame.
    static func authenticate(_ page: WebKitPageHost, _ message: WKScriptMessage, _ dict: [String: Any]) -> MessageSender? {
        let token = dict["__t"] as? String
        if message.frameInfo.isMainFrame {
            return token == page.bridgeToken ? MessageSender(origin: nil, crossOrigin: false) : nil
        }
        guard token == "" else { return nil }
        let o = originString(message.frameInfo.securityOrigin)
        return MessageSender(origin: o, crossOrigin: !page.isSameOriginAsTop(message))
    }

    private func handleBindingMessage(_ message: WKScriptMessage, replyHandler: @escaping @MainActor (Any?, String?) -> Void) {
        guard let raw = message.body as? String,
              raw.utf8.count <= 2 * 1024 * 1024,
              let data = raw.data(using: .utf8),
              let parsed = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let name = parsed["name"] as? String,
              prExposedBindings.contains(name) else {
            replyHandler(Self.jsonReply(["error": "Unknown exposed binding"]), nil)
            return
        }
        if pendingBindings.count >= 1024 {
            replyHandler(Self.jsonReply(["error": "Too many pending exposed binding calls"]), nil)
            return
        }
        let callId = "wk-bind-\(bindingCounter)"
        bindingCounter += 1
        pendingBindings[callId] = replyHandler
        let args = parsed["args"] as? [Any] ?? []
        // Authoritatively use WKFrameInfo so an untrusted subframe cannot spoof main-frame identity.
        let isMainFrame = message.frameInfo.isMainFrame
        let infoUrl = message.frameInfo.request.url?.absoluteString ?? ""
        let rawUrl = !infoUrl.isEmpty ? infoUrl : ((parsed["frameUrl"] as? String) ?? "")
        let frameUrl = Self.clip(rawUrl, 4096)
        let frameName = Self.clip((parsed["frameName"] as? String) ?? "", 256)
        let payload: [String: Any] = [
            "call_id": callId,
            "name": name,
            "args": args,
            "is_main_frame": isMainFrame,
            "frame_url": frameUrl,
            "frame_name": frameName,
        ]
        server?.emitEvent(event: "binding_called", pageId: pageId, payload: payload)
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage, replyHandler: @escaping @MainActor (Any?, String?) -> Void) {
        if message.name == "prBinding" {
            handleBindingMessage(message, replyHandler: replyHandler)
            return
        }
        guard message.name == "prRoute", let dict = message.body as? [String: Any],
              let sender = Self.authenticate(self, message, dict) else {
            replyHandler(Self.jsonReply(["resolution": "continue"]), nil)
            return
        }
        if let rawUrl = dict["url"] as? String, isNativeProxiedHttpString(rawUrl) {
            replyHandler(Self.jsonReply(["resolution": "continue"]), nil)
            return
        }
        let origin = sender.origin
        // Subframes: bounded per origin and in total, so the main frame keeps room.
        if let o = origin {
            if routeOrigins.values.filter({ $0 == o }).count >= 256 || routeOrigins.count >= 512 {
                replyHandler(Self.jsonReply(["resolution": "continue"]), nil)
                return
            }
        }
        if pendingRoutes.count >= 1024 {
            // A page flooding requests: the overflow goes through unrouted.
            replyHandler(Self.jsonReply(["resolution": "continue"]), nil)
            return
        }
        let iid = "wk-route-\(routeCounter)"
        routeCounter += 1
        let url = Self.clip(dict["url"] as? String ?? "", 8192)
        let credentials = Self.clip(dict["credentials"] as? String ?? "same-origin", 16)
        pendingRoutes[iid] = PendingRouteReply(
            interceptId: iid, replyHandler: replyHandler,
            frameOrigin: Self.originString(message.frameInfo.securityOrigin), requestUrl: url,
            isMainFrame: origin == nil, credentials: credentials)
        if let o = origin { routeOrigins[iid] = o }

        let payload: [String: Any] = [
            "intercept_id": iid,
            "url": url,
            "method": Self.clip(dict["method"] as? String ?? "GET", 16),
            "resource_type": Self.clip(dict["resource_type"] as? String ?? "fetch", 16),
            "headers": Self.clampHeaders(dict["headers"]),
            "post_data": (dict["post_data"] as? String).map { Self.clip($0, 65536) } ?? NSNull()
        ]
        var tagged = payload
        if let o = origin { tagged["frame_origin"] = o }
        server?.emitEvent(event: "route_intercepted", pageId: pageId, payload: tagged)
    }

    /// Route replies go to the page as JSON text: a promise settled with an object makes the
    /// page's realm look up `then` on it, which a page can hook to read what the reply holds.
    static func jsonReply(_ obj: [String: Any]) -> String {
        guard JSONSerialization.isValidJSONObject(obj),
              let data = try? JSONSerialization.data(withJSONObject: obj),
              let text = String(data: data, encoding: .utf8) else { return "{\"resolution\":\"continue\"}" }
        return text
    }

    /// A subframe of the top document's own origin.
    func isSameOriginAsTop(_ message: WKScriptMessage) -> Bool {
        guard let top = Self.normalizedOrigin(webView.url?.absoluteString) else { return false }
        return Self.originString(message.frameInfo.securityOrigin) == top
    }

    /// Whether a fulfilled response may be handed to the frame that issued the request, as the
    /// browser's CORS check would decide. Same-origin requests and non-HTTP URLs pass. A
    /// cross-origin response needs `Access-Control-Allow-Origin` naming the frame's origin (or
    /// `*`, only for a main-frame request that is not credentialed), and for a credentialed
    /// request `Access-Control-Allow-Credentials: true`. A subframe's claim that its request is
    /// not credentialed is not believed (the response may have been fetched with the context's
    /// cookies), so `*` is not enough for it.
    static func corsAllows(_ pending: PendingRouteReply, headers: [String: Any]) -> Bool {
        guard let reqOrigin = normalizedOrigin(pending.requestUrl) else { return true }
        if reqOrigin == pending.frameOrigin { return true }
        var allow: String?, creds: String?
        for (k, v) in headers {
            guard let sv = v as? String else { continue }
            switch k.lowercased() {
            case "access-control-allow-origin": allow = sv.trimmingCharacters(in: .whitespaces)
            case "access-control-allow-credentials": creds = sv.trimmingCharacters(in: .whitespaces).lowercased()
            default: break
            }
        }
        guard let a = allow else { return false }
        let credentialed = pending.credentials == "include" || !pending.isMainFrame
        if a == "*" { return !credentialed }
        guard a == pending.frameOrigin else { return false }
        return credentialed ? creds == "true" : true
    }

    /// Safe file name from an untrusted one (`<a download>`, a Content-Disposition): the part
    /// after the last separator, no control or bidi-control characters, no leading dots, never
    /// empty, `.` or `..`, at most 255 bytes. Works on Unicode scalars: a separator followed by
    /// a combining mark is one `Character`, which a Character-wise split would not see.
    static func safeDownloadName(_ raw: String) -> String {
        // Normalize macOS NFD decomposed filenames (e.g. from WKDownload / APFS) to NFC.
        var scalars = Array(raw.precomposedStringWithCanonicalMapping.unicodeScalars)
        let separators: Set<UInt32> = [0x2F, 0x5C, 0x2044, 0x2215, 0x29F8, 0xFF0F, 0xFF3C]
        if let i = scalars.lastIndex(where: { separators.contains($0.value) }) { scalars = Array(scalars[(i + 1)...]) }
        func bad(_ v: UInt32) -> Bool {
            v < 0x20 || (0x7f...0x9f).contains(v) || v == 0x061C || v == 0x200E || v == 0x200F
                || (0x202A...0x202E).contains(v) || (0x2066...0x2069).contains(v) || v == 0x2028 || v == 0x2029
        }
        scalars = scalars.filter { !bad($0.value) }
        func isSpace(_ u: Unicode.Scalar) -> Bool { u.properties.isWhitespace }
        func tidy(_ a: [Unicode.Scalar]) -> [Unicode.Scalar] {
            var x = a
            while let f = x.first, isSpace(f) || f == "." { x.removeFirst() }
            while let l = x.last, isSpace(l) || l == "." { x.removeLast() }
            return x
        }
        scalars = tidy(scalars)
        var out = String.UnicodeScalarView()
        var bytes = 0
        for u in scalars {
            let n = String(u).utf8.count
            if bytes + n > 255 { break }
            out.append(u)
            bytes += n
        }
        // The truncation can leave a trailing dot or space, or nothing worth keeping.
        let name = String(String.UnicodeScalarView(tidy(Array(out))))
        if name.isEmpty || name == "." || name == ".." { return "download" }
        return name
    }

    func resolveRouteIntercept(interceptId: String, resolution: [String: Any]) {
        guard let pending = pendingRoutes.removeValue(forKey: interceptId) else { return }
        routeOrigins.removeValue(forKey: interceptId)
        if (resolution["resolution"] as? String) == "fulfill",
           !Self.corsAllows(pending, headers: resolution["headers"] as? [String: Any] ?? [:]) {
            pending.replyHandler(Self.jsonReply(["resolution": "abort", "error_reason": "Failed to fetch (blocked by CORS policy: no matching Access-Control-Allow-Origin)"]), nil)
            return
        }
        pending.replyHandler(Self.jsonReply(resolution), nil)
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

    private func completePendingEval(id: UInt64, result: Result<Any, Error>) {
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

    /// `WKError.javaScriptResultTypeIsUnsupported`: the script's value (a Response, a node, a
    /// function, undefined on an older WebKit) cannot be serialised. The script itself ran; the
    /// caller gets `undefined`, as Playwright returns for a value it cannot serialise.
    static func isUnsupportedResultType(_ err: Error) -> Bool {
        let ns = err as NSError
        return ns.domain == WKError.errorDomain && ns.code == WKError.Code.javaScriptResultTypeIsUnsupported.rawValue
    }

    func evalScript(_ script: String, awaitPromise: Bool, worldName: String, frame: WKFrameInfo? = nil, timeoutMs: Int = 20000, completion: @escaping (Result<Any, Error>) -> Void) {
        let evalId = nextEvalId
        nextEvalId += 1
        let item = DispatchWorkItem { [weak self] in
            let err = NSError(domain: "WebKitJS", code: 3, userInfo: [NSLocalizedDescriptionKey: "JavaScript evaluation timed out"])
            self?.completePendingEval(id: evalId, result: .failure(err))
        }
        pendingEvals[evalId] = PendingEval(workItem: item, completion: completion)
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(max(250, timeoutMs)), execute: item)

        let finish: (Result<Any, Error>) -> Void = { [weak self] res in
            self?.completePendingEval(id: evalId, result: res)
        }

        let world: WKContentWorld = (worldName == "playright") ? playrightWorld : .page
        if !awaitPromise {
            webView.evaluateJavaScript(script, in: frame, in: world) { res in
                switch res {
                case .success(let val):
                    finish(.success(sanitizeForJson(val)))
                case .failure(let err):
                    if Self.isUnsupportedResultType(err) { finish(.success(NSNull())) }
                    else { finish(.failure(self.formatJsError(err))) }
                }
            }
            return
        }

        let wrapped = "return await (\(script));"
        webView.callAsyncJavaScript(wrapped, arguments: [:], in: frame, in: world) { res in
            switch res {
            case .success(let val):
                finish(.success(sanitizeForJson(val)))
            case .failure(let err):
                if Self.isUnsupportedResultType(err) {
                    finish(.success(NSNull()))
                } else if self.isJsSyntaxError(err) {
                    guard self.pendingEvals[evalId] != nil else { return }
                    self.webView.callAsyncJavaScript(script, arguments: [:], in: frame, in: world) { res2 in
                        switch res2 {
                        case .success(let val2):
                            finish(.success(sanitizeForJson(val2)))
                        case .failure(let err2):
                            if Self.isUnsupportedResultType(err2) { finish(.success(NSNull())) }
                            else { finish(.failure(self.formatJsError(err2))) }
                        }
                    }
                } else {
                    finish(.failure(self.formatJsError(err)))
                }
            }
        }
    }

    // MARK: - Native NSEvent Synthesis (isTrusted === true)

    /// Last pointer position and the buttons held by `mouse_down` (until `mouse_up`).
    var mouseX: Double = 0
    var mouseY: Double = 0
    var heldMouseButtons: [String] = []
    /// Modifier keys held, by `keyboard.down` or `set_modifiers`; key and mouse events carry them.
    var heldModifiers: NSEvent.ModifierFlags = []

    /// Press and release modifier keys so that `heldModifiers` becomes exactly `names`. Like
    /// Playwright, both walk Alt, Control, Meta, Shift in that order.
    func setModifiers(_ names: [String]) {
        var target: NSEvent.ModifierFlags = []
        for n in names {
            switch n.lowercased() {
            case "meta", "cmd", "command", "controlormeta": target.insert(.command)
            case "control", "ctrl": target.insert(.control)
            case "alt", "option": target.insert(.option)
            case "shift": target.insert(.shift)
            default: break
            }
        }
        let table: [(NSEvent.ModifierFlags, UInt16)] = [
            (.option, UInt16(kVK_Option)), (.control, UInt16(kVK_Control)),
            (.command, UInt16(kVK_Command)), (.shift, UInt16(kVK_Shift)),
        ]
        window.makeFirstResponder(webView)
        let pt = NSPoint(x: Double(viewportWidth) * 0.5, y: Double(viewportHeight) * 0.5)
        for (flag, code) in table {
            let want = target.contains(flag)
            if want == heldModifiers.contains(flag) { continue }
            if want { heldModifiers.insert(flag) } else { heldModifiers.remove(flag) }
            if let ev = NSEvent.keyEvent(
                with: want ? .keyDown : .keyUp, location: pt, modifierFlags: heldModifiers,
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, characters: "", charactersIgnoringModifiers: "", isARepeat: false, keyCode: code
            ) {
                if want { webView.keyDown(with: ev) } else { webView.keyUp(with: ev) }
            }
        }
    }

    func mouseMove(x: Double, y: Double) {
        mouseX = x
        mouseY = y
        let pt = webView.convert(NSPoint(x: x, y: y), to: nil)
        let ts = ProcessInfo.processInfo.systemUptime
        eventCounter += 1
        // A move while a button is held is a drag: `buttons` is only set on the dragged events.
        if let held = heldMouseButtons.first {
            let dragType: NSEvent.EventType = switch held {
            case "right": .rightMouseDragged
            case "middle": .otherMouseDragged
            default: .leftMouseDragged
            }
            if let drg = NSEvent.mouseEvent(
                with: dragType,
                location: pt,
                modifierFlags: heldModifiers,
                timestamp: ts,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: eventCounter,
                clickCount: 1,
                pressure: 1.0
            ) {
                switch dragType {
                case .rightMouseDragged: webView.rightMouseDragged(with: drg)
                case .otherMouseDragged: webView.otherMouseDragged(with: drg)
                default: webView.mouseDragged(with: drg)
                }
            }
            return
        }
        // WebKit only dispatches a DOM mousemove for the dragged event (not for a bare mouseMoved
        // from an unfocused host). The event's own button reaches the DOM on some WebKit versions
        // (older ones), so it is the left button, whose DOM `button` is the 0 of a plain move.
        if let drg = NSEvent.mouseEvent(
            with: .leftMouseDragged,
            location: pt,
            modifierFlags: heldModifiers,
            timestamp: ts,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: 0,
            pressure: 0.0
        ) {
            webView.mouseDragged(with: drg)
        }
        if let mv = NSEvent.mouseEvent(
            with: .mouseMoved,
            location: pt,
            modifierFlags: heldModifiers,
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

    /// `page.mouse.move(x, y, { steps })`: evenly spaced moves from the last position. Each step
    /// waits for the page to process the previous one, or WebKit coalesces them into one.
    func mouseMoveSteps(x: Double, y: Double, steps: Int, completion: @escaping @MainActor () -> Void) {
        let n = max(1, steps)
        let fx = mouseX
        let fy = mouseY
        func step(_ i: Int) {
            let frac = Double(i) / Double(n)
            mouseMove(x: fx + (x - fx) * frac, y: fy + (y - fy) * frac)
            flushIPC {
                if i < n { step(i + 1) } else { completion() }
            }
        }
        step(1)
    }

    func mouseButtonEvent(down: Bool, button: String, clickCount: Int) {
        let pt = webView.convert(NSPoint(x: mouseX, y: mouseY), to: nil)
        let ts = ProcessInfo.processInfo.systemUptime
        window.makeFirstResponder(webView)
        let type: NSEvent.EventType
        switch (button, down) {
        case ("right", true): type = .rightMouseDown
        case ("right", false): type = .rightMouseUp
        case ("middle", true): type = .otherMouseDown
        case ("middle", false): type = .otherMouseUp
        case (_, true): type = .leftMouseDown
        default: type = .leftMouseUp
        }
        if down {
            if !heldMouseButtons.contains(button) { heldMouseButtons.append(button) }
        } else {
            heldMouseButtons.removeAll { $0 == button }
        }
        eventCounter += 1
        guard let ev = NSEvent.mouseEvent(
            with: type,
            location: pt,
            modifierFlags: heldModifiers,
            timestamp: ts,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: max(1, clickCount),
            pressure: down ? 1.0 : 0.0
        ) else { return }
        switch type {
        case .rightMouseDown: webView.rightMouseDown(with: ev)
        case .rightMouseUp: webView.rightMouseUp(with: ev)
        case .otherMouseDown: webView.otherMouseDown(with: ev)
        case .otherMouseUp: webView.otherMouseUp(with: ev)
        case .leftMouseUp: webView.mouseUp(with: ev)
        default: webView.mouseDown(with: ev)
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
                modifierFlags: heldModifiers,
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
                modifierFlags: heldModifiers,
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
            modifierFlags: heldModifiers,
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
                modifierFlags: heldModifiers,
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
            modifierFlags: heldModifiers,
            timestamp: ts + 0.005 + Double(count + 1) * 0.006,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: eventCounter,
            clickCount: 1,
            pressure: 0.0
        ) {
            webView.mouseUp(with: up)
        }
        mouseX = tx
        mouseY = ty
    }

    func insertText(_ text: String) {
        window.makeFirstResponder(webView)
        webView.insertText(text)
    }

    private func modifierFlagForKey(_ key: String) -> (NSEvent.ModifierFlags, UInt16)? {
        switch key.lowercased() {
        case "shift", "shiftleft": return (.shift, UInt16(kVK_Shift))
        case "shiftright": return (.shift, UInt16(kVK_RightShift))
        case "control", "ctrl", "controlleft": return (.control, UInt16(kVK_Control))
        case "controlright": return (.control, UInt16(kVK_RightControl))
        case "alt", "option", "altleft": return (.option, UInt16(kVK_Option))
        case "altright": return (.option, UInt16(kVK_RightOption))
        case "meta", "cmd", "command", "metaleft", "controlormeta": return (.command, UInt16(kVK_Command))
        case "metaright": return (.command, UInt16(kVK_RightCommand))
        default: return nil
        }
    }

    func keyDown(_ key: String) {
        window.makeFirstResponder(webView)
        let ts = ProcessInfo.processInfo.systemUptime
        let pt = NSPoint(x: Double(viewportWidth) * 0.5, y: Double(viewportHeight) * 0.5)
        if let (flag, modKeyCode) = modifierFlagForKey(key) {
            heldModifiers.insert(flag)
            if let ev = NSEvent.keyEvent(
                with: .flagsChanged,
                location: pt,
                modifierFlags: heldModifiers,
                timestamp: ts,
                windowNumber: window.windowNumber,
                context: nil,
                characters: "",
                charactersIgnoringModifiers: "",
                isARepeat: false,
                keyCode: modKeyCode
            ) {
                webView.flagsChanged(with: ev)
            }
            return
        }
        var mods = heldModifiers
        var (keyCode, chars, unmod) = mapMacKey(key)
        if mods.contains(.shift) && chars.count == 1 && chars == chars.lowercased() {
            chars = chars.uppercased()
        } else if chars == key.lowercased() && key.count == 1 && key.first?.isUppercase == true {
            mods.insert(.shift)
        }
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
            // Headless AppKit helper has no NSMenu Edit menu, so Command+A must invoke
            // `selectAll:` directly on `webView`. Never invoke `copy:`/`cut:`/`paste:` here:
            // AppKit clipboard selectors touch the host's `NSPasteboard.general`, violating
            // headless context isolation and risking host clipboard exfiltration/corruption.
            if mods.contains(.command) && !mods.contains(.control) && !mods.contains(.option) {
                let lower = unmod.lowercased()
                if lower == "a" && !mods.contains(.shift) {
                    NSApp.sendAction(#selector(NSText.selectAll(_:)), to: webView, from: nil)
                }
            }
        }
    }

    func keyUp(_ key: String) {
        window.makeFirstResponder(webView)
        let ts = ProcessInfo.processInfo.systemUptime
        let pt = NSPoint(x: Double(viewportWidth) * 0.5, y: Double(viewportHeight) * 0.5)
        if let (flag, modKeyCode) = modifierFlagForKey(key) {
            heldModifiers.remove(flag)
            if let ev = NSEvent.keyEvent(
                with: .flagsChanged,
                location: pt,
                modifierFlags: heldModifiers,
                timestamp: ts,
                windowNumber: window.windowNumber,
                context: nil,
                characters: "",
                charactersIgnoringModifiers: "",
                isARepeat: false,
                keyCode: modKeyCode
            ) {
                webView.flagsChanged(with: ev)
            }
            return
        }
        var mods = heldModifiers
        var (keyCode, chars, unmod) = mapMacKey(key)
        if mods.contains(.shift) && chars.count == 1 && chars == chars.lowercased() {
            chars = chars.uppercased()
        } else if chars == key.lowercased() && key.count == 1 && key.first?.isUppercase == true {
            mods.insert(.shift)
        }
        if let up = NSEvent.keyEvent(
            with: .keyUp,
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
            webView.keyUp(with: up)
        }
    }

    func keyPress(_ chord: String) {
        window.makeFirstResponder(webView)
        let modsRaw: Substring
        let base: String
        if chord == "+" {
            modsRaw = ""
            base = "+"
        } else if chord.hasSuffix("++") {
            modsRaw = chord.dropLast(2)
            base = "+"
        } else if let idx = chord.lastIndex(of: "+") {
            modsRaw = chord[..<idx]
            base = String(chord[chord.index(after: idx)...])
        } else {
            modsRaw = ""
            base = chord
        }
        var mods: NSEvent.ModifierFlags = heldModifiers
        for mod in modsRaw.split(separator: "+") {
            if let (flag, _) = modifierFlagForKey(String(mod)) {
                mods.insert(flag)
            }
        }

        var (keyCode, chars, unmod) = mapMacKey(base)
        if mods.contains(.shift) && chars.count == 1 && chars == chars.lowercased() {
            chars = chars.uppercased()
        } else if chars == base.lowercased() && base.count == 1 && base.first?.isUppercase == true {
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
            // Headless AppKit helper has no NSMenu Edit menu, so Command+A must invoke
            // `selectAll:` directly on `webView`. Never invoke `copy:`/`cut:`/`paste:` here:
            // AppKit clipboard selectors touch the host's `NSPasteboard.general`, violating
            // headless context isolation and risking host clipboard exfiltration/corruption.
            if mods.contains(.command) && !mods.contains(.control) && !mods.contains(.option) {
                let lower = unmod.lowercased()
                if lower == "a" && !mods.contains(.shift) {
                    NSApp.sendAction(#selector(NSText.selectAll(_:)), to: webView, from: nil)
                }
            }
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
        // Playwright: press = down + up, so a modifier pressed this way ends released.
        if let (flag, _) = modifierFlagForKey(base) { heldModifiers.remove(flag) }
    }

    /// Runs `done` once WebKit handed every queued mouse and key event to the page: it sends
    /// them one at a time, each after the page acknowledged the previous one, so a reply to an
    /// evaluation can otherwise overtake the end of a click. Older WebKit without these
    /// testing hooks: at once.
    func afterPendingInputEvents(_ done: @escaping @MainActor () -> Void) {
        var finished = false
        let finish: @MainActor () -> Void = {
            guard !finished else { return }
            finished = true
            done()
        }
        let timer = DispatchWorkItem {
            finish()
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(250), execute: timer)
        runAfterPendingEvents("_doAfterProcessingAllPendingMouseEvents:") { [weak self] in
            guard let self = self else { timer.cancel(); finish(); return }
            self.runAfterPendingEvents("_doAfterProcessingAllPendingKeyEvents:") {
                timer.cancel()
                finish()
            }
        }
    }

    private func runAfterPendingEvents(_ selectorName: String, _ next: @escaping @MainActor () -> Void) {
        let sel = NSSelectorFromString(selectorName)
        guard webView.responds(to: sel) else { next(); return }
        let block: @convention(block) () -> Void = {
            MainActor.assumeIsolated { next() }
        }
        webView.perform(sel, with: unsafeBitCast(block, to: AnyObject.self))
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

    func captureRgba(fullPage: Bool, omitBackground: Bool = false, slotIdx: Int?, ring: ShmRing, completion: @escaping (Result<[String: Any], Error>) -> Void) {
        let baseW = viewportWidth
        let baseH = viewportHeight
        let dpr = deviceScaleFactor

        let captureSingle = { (capH: Int, onDone: (@MainActor () -> Void)?) in
            let pixelW = max(1, Int((Double(baseW) * dpr).rounded()))
            let maxCssH = min(capH, max(baseH, Int(Double(kShmSlotBytes / (pixelW * 4)) / dpr)))
            let snapshotCfg = WKSnapshotConfiguration()
            snapshotCfg.rect = CGRect(x: 0, y: 0, width: baseW, height: maxCssH)
            snapshotCfg.snapshotWidth = NSNumber(value: pixelW)
            snapshotCfg.afterScreenUpdates = true

            let prevDrawsBackground: Bool?
            if omitBackground {
                prevDrawsBackground = (self.webView.value(forKey: "drawsBackground") as? Bool) ?? true
                self.webView.setValue(false, forKey: "drawsBackground")
            } else {
                prevDrawsBackground = nil
            }

            self.webView.takeSnapshot(with: snapshotCfg) { image, error in
                defer {
                    if let prev = prevDrawsBackground {
                        self.webView.setValue(prev, forKey: "drawsBackground")
                    }
                    onDone?()
                }
                if let error = error {
                    completion(.failure(error))
                    return
                }
                guard let image = image,
                      let cgImage = image.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
                    completion(.failure(NSError(domain: "WebKitPage", code: 6, userInfo: [NSLocalizedDescriptionKey: "empty snapshot CGImage"])))
                    return
                }
                let tw = pixelW
                let th = Int((Double(maxCssH) * dpr).rounded())
                do {
                    let (actualSlot, shmName, w, h, stride) = try ring.writeCGImage(
                        cgImage,
                        slotIdx: slotIdx,
                        targetWidth: tw,
                        targetHeight: th,
                        omitBackground: omitBackground
                    )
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

        guard fullPage else {
            captureSingle(baseH, nil)
            return
        }

        // Query document scrollHeight and current scroll offsets without resizing webView.frame
        // or window content size (avoiding spurious resize/ResizeObserver events and 100vh stretching).
        let metricsJs = """
        [
            Math.max(document.documentElement?.scrollHeight || 0, document.body?.scrollHeight || 0, window.innerHeight || 0),
            window.scrollX || window.pageXOffset || 0,
            window.scrollY || window.pageYOffset || 0
        ]
        """
        webView.evaluateJavaScript(metricsJs, in: nil, in: playrightWorld) { [weak self] res in
            guard let self = self, !self.isDisposed else {
                completion(.failure(NSError(domain: "WebKitPage", code: 7, userInfo: [NSLocalizedDescriptionKey: "page disposed during fullPage capture"])))
                return
            }
            let arr = (try? res.get() as? [NSNumber]) ?? []
            let scrollH = arr.count >= 1 ? arr[0].intValue : baseH
            let origScrollX = arr.count >= 2 ? arr[1].doubleValue : 0
            let origScrollY = arr.count >= 3 ? arr[2].doubleValue : 0

            let pixelW = max(1, Int((Double(baseW) * dpr).rounded()))
            let maxPixelH = max(1, kShmSlotBytes / (pixelW * 4))
            let targetH = max(baseH, scrollH)
            let maxCssH = min(targetH, max(baseH, Int(Double(maxPixelH) / dpr)))

            if maxCssH <= baseH {
                captureSingle(maxCssH, nil)
                return
            }

            let prevDrawsBackground: Bool?
            if omitBackground {
                prevDrawsBackground = (self.webView.value(forKey: "drawsBackground") as? Bool) ?? true
                self.webView.setValue(false, forKey: "drawsBackground")
            } else {
                prevDrawsBackground = nil
            }

            var tiles: [(cssY: Int, cssHeight: Int, image: CGImage)] = []
            let restoreAndFinish: @MainActor (Result<[String: Any], Error>) -> Void = { result in
                if let prev = prevDrawsBackground {
                    self.webView.setValue(prev, forKey: "drawsBackground")
                }
                if !self.isDisposed {
                    self.webView.evaluateJavaScript(
                        "window.scrollTo(\(origScrollX), \(origScrollY))",
                        in: nil,
                        in: self.playrightWorld
                    ) { _ in
                        completion(result)
                    }
                } else {
                    completion(result)
                }
            }

            @MainActor func captureTile(atY y: Int) {
                if self.isDisposed {
                    restoreAndFinish(.failure(NSError(domain: "WebKitPage", code: 7, userInfo: [NSLocalizedDescriptionKey: "page disposed during fullPage capture"])))
                    return
                }
                if y >= maxCssH {
                    do {
                        let (actualSlot, shmName, w, h, stride) = try ring.writeTiledCGImages(
                            tiles,
                            totalCssWidth: baseW,
                            totalCssHeight: maxCssH,
                            dpr: dpr,
                            slotIdx: slotIdx,
                            omitBackground: omitBackground
                        )
                        restoreAndFinish(.success([
                            "slot": actualSlot,
                            "shm_name": shmName,
                            "width": w,
                            "height": h,
                            "stride": stride,
                            "css_width": baseW,
                            "css_height": maxCssH
                        ]))
                    } catch {
                        restoreAndFinish(.failure(error))
                    }
                    return
                }

                let tileCssH = min(baseH, maxCssH - y)
                let scrollJs = """
                return await new Promise(resolve => {
                    window.scrollTo(\(origScrollX), \(y));
                    let done = false;
                    const finish = () => {
                        if (done) return;
                        done = true;
                        resolve(window.scrollY || window.pageYOffset || 0);
                    };
                    requestAnimationFrame(finish);
                    setTimeout(finish, 50);
                });
                """
                self.webView.callAsyncJavaScript(
                    scrollJs,
                    arguments: [:],
                    in: nil,
                    in: self.playrightWorld
                ) { scrollRes in
                    if self.isDisposed {
                        restoreAndFinish(.failure(NSError(domain: "WebKitPage", code: 7, userInfo: [NSLocalizedDescriptionKey: "page disposed during fullPage capture"])))
                        return
                    }
                    let actualScrollY = (try? scrollRes.get() as? NSNumber)?.doubleValue ?? Double(y)
                    // When scrolling near the bottom of the document, window.scrollY clamps to
                    // (scrollHeight - viewportHeight); offset the snapshot rect inside the viewport
                    // so the bottom partial tile captures the exact remaining document slice.
                    let rawOffset = Double(y) - actualScrollY
                    let viewportOffsetY = max(0.0, min(Double(baseH - tileCssH), rawOffset))

                    let snapshotCfg = WKSnapshotConfiguration()
                    snapshotCfg.rect = CGRect(x: 0, y: viewportOffsetY, width: Double(baseW), height: Double(tileCssH))
                    snapshotCfg.snapshotWidth = NSNumber(value: pixelW)
                    snapshotCfg.afterScreenUpdates = true

                    self.webView.takeSnapshot(with: snapshotCfg) { image, error in
                        if let error = error {
                            restoreAndFinish(.failure(error))
                            return
                        }
                        guard let image = image,
                              let cgImage = image.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
                            restoreAndFinish(.failure(NSError(domain: "WebKitPage", code: 6, userInfo: [NSLocalizedDescriptionKey: "empty tiled snapshot CGImage"])))
                            return
                        }
                        tiles.append((cssY: y, cssHeight: tileCssH, image: cgImage))
                        captureTile(atY: y + tileCssH)
                    }
                }
            }

            captureTile(atY: 0)
        }
    }
}

// MARK: - Key Mapping

private let kVK_UnknownKeyCode: UInt16 = 0xFFFF

private func mapMacKey(_ token: String) -> (UInt16, String, String) {
    switch token {
    // Control & navigation keys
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
    case "Insert", "Help": return (UInt16(kVK_Help), "\u{F727}", "\u{F727}")
    case "ContextMenu": return (0x6E, "", "")
    case "CapsLock": return (UInt16(kVK_CapsLock), "", "")
    case "Clear": return (UInt16(kVK_ANSI_KeypadClear), "\u{F739}", "\u{F739}")

    // Function keys (F1-F20)
    case "F1": return (UInt16(kVK_F1), "\u{F704}", "\u{F704}")
    case "F2": return (UInt16(kVK_F2), "\u{F705}", "\u{F705}")
    case "F3": return (UInt16(kVK_F3), "\u{F706}", "\u{F706}")
    case "F4": return (UInt16(kVK_F4), "\u{F707}", "\u{F707}")
    case "F5": return (UInt16(kVK_F5), "\u{F708}", "\u{F708}")
    case "F6": return (UInt16(kVK_F6), "\u{F709}", "\u{F709}")
    case "F7": return (UInt16(kVK_F7), "\u{F70A}", "\u{F70A}")
    case "F8": return (UInt16(kVK_F8), "\u{F70B}", "\u{F70B}")
    case "F9": return (UInt16(kVK_F9), "\u{F70C}", "\u{F70C}")
    case "F10": return (UInt16(kVK_F10), "\u{F70D}", "\u{F70D}")
    case "F11": return (UInt16(kVK_F11), "\u{F70E}", "\u{F70E}")
    case "F12": return (UInt16(kVK_F12), "\u{F70F}", "\u{F70F}")
    case "F13": return (UInt16(kVK_F13), "\u{F710}", "\u{F710}")
    case "F14": return (UInt16(kVK_F14), "\u{F711}", "\u{F711}")
    case "F15": return (UInt16(kVK_F15), "\u{F712}", "\u{F712}")
    case "F16": return (UInt16(kVK_F16), "\u{F713}", "\u{F713}")
    case "F17": return (UInt16(kVK_F17), "\u{F714}", "\u{F714}")
    case "F18": return (UInt16(kVK_F18), "\u{F715}", "\u{F715}")
    case "F19": return (UInt16(kVK_F19), "\u{F716}", "\u{F716}")
    case "F20": return (UInt16(kVK_F20), "\u{F717}", "\u{F717}")

    // Numpad keys
    case "Numpad0": return (UInt16(kVK_ANSI_Keypad0), "0", "0")
    case "Numpad1": return (UInt16(kVK_ANSI_Keypad1), "1", "1")
    case "Numpad2": return (UInt16(kVK_ANSI_Keypad2), "2", "2")
    case "Numpad3": return (UInt16(kVK_ANSI_Keypad3), "3", "3")
    case "Numpad4": return (UInt16(kVK_ANSI_Keypad4), "4", "4")
    case "Numpad5": return (UInt16(kVK_ANSI_Keypad5), "5", "5")
    case "Numpad6": return (UInt16(kVK_ANSI_Keypad6), "6", "6")
    case "Numpad7": return (UInt16(kVK_ANSI_Keypad7), "7", "7")
    case "Numpad8": return (UInt16(kVK_ANSI_Keypad8), "8", "8")
    case "Numpad9": return (UInt16(kVK_ANSI_Keypad9), "9", "9")
    case "NumpadAdd": return (UInt16(kVK_ANSI_KeypadPlus), "+", "+")
    case "NumpadSubtract": return (UInt16(kVK_ANSI_KeypadMinus), "-", "-")
    case "NumpadMultiply": return (UInt16(kVK_ANSI_KeypadMultiply), "*", "*")
    case "NumpadDivide": return (UInt16(kVK_ANSI_KeypadDivide), "/", "/")
    case "NumpadDecimal": return (UInt16(kVK_ANSI_KeypadDecimal), ".", ".")
    case "NumpadEnter": return (UInt16(kVK_ANSI_KeypadEnter), "\r", "\r")
    case "NumpadEqual": return (UInt16(kVK_ANSI_KeypadEquals), "=", "=")

    // DOM code aliases for US-QWERTY punctuation & alphanumeric keys
    case "Minus": return (UInt16(kVK_ANSI_Minus), "-", "-")
    case "Equal": return (UInt16(kVK_ANSI_Equal), "=", "=")
    case "BracketLeft": return (UInt16(kVK_ANSI_LeftBracket), "[", "[")
    case "BracketRight": return (UInt16(kVK_ANSI_RightBracket), "]", "]")
    case "Backslash": return (UInt16(kVK_ANSI_Backslash), "\\", "\\")
    case "Semicolon": return (UInt16(kVK_ANSI_Semicolon), ";", ";")
    case "Quote": return (UInt16(kVK_ANSI_Quote), "'", "'")
    case "Backquote": return (UInt16(kVK_ANSI_Grave), "`", "`")
    case "Comma": return (UInt16(kVK_ANSI_Comma), ",", ",")
    case "Period": return (UInt16(kVK_ANSI_Period), ".", ".")
    case "Slash": return (UInt16(kVK_ANSI_Slash), "/", "/")

    // Shifted US-QWERTY punctuation (preserves physical keyCode & unshifted base char)
    case "!": return (UInt16(kVK_ANSI_1), "!", "1")
    case "@": return (UInt16(kVK_ANSI_2), "@", "2")
    case "#": return (UInt16(kVK_ANSI_3), "#", "3")
    case "$": return (UInt16(kVK_ANSI_4), "$", "4")
    case "%": return (UInt16(kVK_ANSI_5), "%", "5")
    case "^": return (UInt16(kVK_ANSI_6), "^", "6")
    case "&": return (UInt16(kVK_ANSI_7), "&", "7")
    case "*": return (UInt16(kVK_ANSI_8), "*", "8")
    case "(": return (UInt16(kVK_ANSI_9), "(", "9")
    case ")": return (UInt16(kVK_ANSI_0), ")", "0")
    case "_": return (UInt16(kVK_ANSI_Minus), "_", "-")
    case "+": return (UInt16(kVK_ANSI_Equal), "+", "=")
    case "{": return (UInt16(kVK_ANSI_LeftBracket), "{", "[")
    case "}": return (UInt16(kVK_ANSI_RightBracket), "}", "]")
    case "|": return (UInt16(kVK_ANSI_Backslash), "|", "\\")
    case ":": return (UInt16(kVK_ANSI_Semicolon), ":", ";")
    case "\"": return (UInt16(kVK_ANSI_Quote), "\"", "'")
    case "<": return (UInt16(kVK_ANSI_Comma), "<", ",")
    case ">": return (UInt16(kVK_ANSI_Period), ">", ".")
    case "?": return (UInt16(kVK_ANSI_Slash), "?", "/")
    case "~": return (UInt16(kVK_ANSI_Grave), "~", "`")

    default:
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
            "9": UInt16(kVK_ANSI_9),
            "-": UInt16(kVK_ANSI_Minus), "=": UInt16(kVK_ANSI_Equal),
            "[": UInt16(kVK_ANSI_LeftBracket), "]": UInt16(kVK_ANSI_RightBracket),
            "\\": UInt16(kVK_ANSI_Backslash), ";": UInt16(kVK_ANSI_Semicolon),
            "'": UInt16(kVK_ANSI_Quote), "`": UInt16(kVK_ANSI_Grave),
            ",": UInt16(kVK_ANSI_Comma), ".": UInt16(kVK_ANSI_Period),
            "/": UInt16(kVK_ANSI_Slash)
        ]
        // Support DOM KeyA-KeyZ and Digit0-Digit9 codes (e.g. "KeyA" -> 'a', "Digit5" -> '5').
        if token.count == 4 && token.hasPrefix("Key") {
            let ch = String(token.dropFirst(3)).lowercased()
            if let code = codeMap[ch] {
                return (code, ch, ch)
            }
        }
        if token.count == 6 && token.hasPrefix("Digit") {
            let ch = String(token.dropFirst(5))
            if let code = codeMap[ch] {
                return (code, ch, ch)
            }
        }
        let lower = token.lowercased()
        // Never fall back to 0x00 (kVK_ANSI_A); use 0xFFFF so unmapped keys cannot alias Cmd+A.
        return (codeMap[lower] ?? kVK_UnknownKeyCode, token, lower)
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

private func encodeJsonString(_ value: Any) -> String? {
    guard let data = try? JSONSerialization.data(withJSONObject: value) else { return nil }
    return String(data: data, encoding: .utf8)
}

// MARK: - Thread-Safe Client Connection Wrapper

final class ClientConnection: @unchecked Sendable {
    private let stateLock = NSLock()
    private let writeQueue = DispatchQueue(label: "com.playright.webkit.uds-writer", qos: .userInitiated)
    private var rawFd: Int32
    private var closing = false
    private var closeScheduled = false

    init(fd: Int32) {
        self.rawFd = fd
    }

    deinit {
        if rawFd >= 0 {
            Darwin.close(rawFd)
            rawFd = -1
        }
    }

    func sendFrame(_ data: Data) {
        stateLock.lock()
        let isClosed = closing || rawFd < 0
        stateLock.unlock()
        if isClosed { return }

        let len = UInt32(data.count)
        var framed = Data(capacity: 4 + data.count)
        framed.append(UInt8((len >> 24) & 0xff))
        framed.append(UInt8((len >> 16) & 0xff))
        framed.append(UInt8((len >> 8) & 0xff))
        framed.append(UInt8(len & 0xff))
        framed.append(data)

        // Dispatch onto the dedicated serial write queue so @MainActor never blocks on Darwin.write
        // and frames are emitted strictly in order without interleaving.
        writeQueue.async { [self] in
            self.writeAllOnQueue(framed)
        }
    }

    private func writeAllOnQueue(_ framed: Data) {
        stateLock.lock()
        let fd = rawFd
        let isClosing = closing
        stateLock.unlock()
        if isClosing || fd < 0 { return }

        var writeFailed = false
        framed.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var sent = 0
            while sent < framed.count {
                stateLock.lock()
                let stop = closing || rawFd < 0
                stateLock.unlock()
                if stop { return }

                let n = Darwin.write(fd, base.advanced(by: sent), framed.count - sent)
                if n > 0 {
                    sent += n
                    continue
                }
                if n < 0 {
                    let err = errno
                    if err == EINTR {
                        continue
                    }
                    if err == EAGAIN || err == EWOULDBLOCK {
                        var pfd = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
                        let prc = Darwin.poll(&pfd, 1, 1000)
                        if prc < 0 {
                            if errno == EINTR { continue }
                            writeFailed = true
                            break
                        }
                        if prc > 0 && (pfd.revents & Int16(POLLERR | POLLHUP | POLLNVAL)) != 0 {
                            writeFailed = true
                            break
                        }
                        continue
                    }
                }
                writeFailed = true
                break
            }
        }

        // On fatal write error (including partial-frame failure), mark closing and shut down the
        // socket so no subsequent frame can corrupt the stream and the reader loop exits promptly
        // to invoke closeOnce() for the final Darwin.close(fd).
        if writeFailed {
            let fdToShutdown: Int32
            stateLock.lock()
            closing = true
            fdToShutdown = rawFd
            stateLock.unlock()
            if fdToShutdown >= 0 {
                Darwin.shutdown(fdToShutdown, SHUT_RDWR)
            }
        }
    }

    func closeOnce() {
        let fdToShutdown: Int32
        stateLock.lock()
        if closeScheduled {
            stateLock.unlock()
            return
        }
        closeScheduled = true
        let needShutdown = !closing
        closing = true
        fdToShutdown = needShutdown ? rawFd : -1
        stateLock.unlock()

        if fdToShutdown >= 0 {
            Darwin.shutdown(fdToShutdown, SHUT_RDWR)
        }
        writeQueue.async { [self] in
            self.finishCloseOnQueue()
        }
    }

    private func finishCloseOnQueue() {
        stateLock.lock()
        let fdToClose = rawFd
        rawFd = -1
        closing = true
        stateLock.unlock()
        if fdToClose >= 0 {
            Darwin.close(fdToClose)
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

    /// Canonical bootstrap scripts pushed from Rust `playright-engine` on `ping`.
    var playrightBootstrapJs: String = "(() => { if (!window.__pr_bootstrapped) { window.__pr_bootstrapped = true; window.__pr_last_mutation = performance.now(); } })();"
    var mainWorldSecretTrackJs: String = ""
    var settleProbeJs: String = "({ last: window.__pr_last_mutation || 0, now: performance.now(), anims: 0 })"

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

    func sendOkPreSanitized(id: UInt64, result: Any, to conn: ClientConnection) {
        let msg: [String: Any] = ["id": id, "ok": true, "result": result]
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
            injectedConfiguration: configuration,
            ignoreHttpsErrors: parent.ignoreHttpsErrors,
            javascriptEnabled: parent.javascriptEnabled,
            acceptDownloads: parent.acceptDownloads,
            customUserAgent: parent.customUserAgent,
            hasTouch: parent.hasTouch,
            isMobile: parent.isMobile,
            offline: parent.isOffline,
            inheritedNativeProxyActive: parent.nativeProxyActive
        )
        host.emulatedLocale = parent.emulatedLocale
        host.emulationScript = parent.emulationScript
        host.grantedPermissions = parent.grantedPermissions
        if !parent.userInitScripts.isEmpty || !parent.pendingStorageOrigins.isEmpty
            || host.emulationScript != nil || !host.grantedPermissions.isEmpty || host.emulatedLocale != nil {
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
        if let initJs = host.initialEmulationScript() {
            host.webView.evaluateJavaScript(initJs, in: nil, in: .page, completionHandler: nil)
        }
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
            if let js = params["playright_bootstrap_js"] as? String, !js.isEmpty {
                playrightBootstrapJs = js
            }
            if let js = params["main_world_secret_track_js"] as? String {
                mainWorldSecretTrackJs = js
            }
            if let js = params["settle_probe_js"] as? String, !js.isEmpty {
                settleProbeJs = js
            }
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
            let h = (params["height"] as? NSNumber)?.intValue ?? 720
            let dpr = (params["device_scale_factor"] as? NSNumber)?.doubleValue ?? 1.0
            let hdrs = params["extra_headers"] as? [String: String] ?? [:]
            let ignoreHttps = (params["ignore_https_errors"] as? Bool) ?? false
            let jsEnabled = (params["javascript_enabled"] as? Bool) ?? true
            let acceptDownloads = (params["accept_downloads"] as? Bool) ?? true
            let customUserAgent = params["user_agent"] as? String
            let hasTouch = (params["has_touch"] as? Bool) ?? false
            let isMobile = (params["is_mobile"] as? Bool) ?? false
            let offline = (params["offline"] as? Bool) ?? false
            let proxyPort = (params["proxy_port"] as? NSNumber)?.intValue
            let proxyUsername = params["proxy_username"] as? String
            let proxyPassword = params["proxy_password"] as? String
            let host = WebKitPageHost(
                contextId: ctxId,
                pageId: pageId,
                width: w,
                height: h,
                deviceScaleFactor: dpr,
                extraHeaders: hdrs,
                server: self,
                ignoreHttpsErrors: ignoreHttps,
                javascriptEnabled: jsEnabled,
                acceptDownloads: acceptDownloads,
                customUserAgent: customUserAgent,
                hasTouch: hasTouch,
                isMobile: isMobile,
                offline: offline,
                proxyPort: proxyPort,
                proxyUsername: proxyUsername,
                proxyPassword: proxyPassword
            )
            contexts[ctxId] = host
            pages[pageId] = host
            let replyResult: [String: Any] = [
                "context_id": ctxId,
                "page_id": pageId,
                "native_proxy_active": host.nativeProxyActive,
            ]
            if let initJs = host.initialEmulationScript() {
                host.webView.evaluateJavaScript(initJs, in: nil, in: .page) { _ in
                    self.sendOk(id: reqId, result: replyResult, to: clientFd)
                }
            } else {
                sendOk(id: reqId, result: replyResult, to: clientFd)
            }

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
            var setCount = 0
            // One cookie at a time, in order: a batch such as [delete X, set X] must end with X set.
            func step(_ i: Int) {
                if i >= cookiesArr.count {
                    self.sendOk(id: reqId, result: ["count": setCount], to: clientFd)
                    return
                }
                let c = cookiesArr[i]
                guard let name = c["name"] as? String,
                      let value = c["value"] as? String,
                      let domain = c["domain"] as? String else { step(i + 1); return }
                let path = (c["path"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? "/"
                // An expired cookie (`Max-Age=0`, `expires` in the past) deletes the cookie with
                // that exact name + path + domain (a leading dot aside), as in every other engine.
                // `-1` is a session cookie.
                if let exp = (c["expires"] as? NSNumber)?.doubleValue, exp >= 0, exp <= Date().timeIntervalSince1970 {
                    let norm = { (d: String) -> String in (d.hasPrefix(".") ? String(d.dropFirst()) : d).lowercased() }
                    let bare = norm(domain)
                    store.getAllCookies { existing in
                        let doomed = existing.filter { $0.name == name && $0.path == path && norm($0.domain) == bare }
                        if doomed.isEmpty { step(i + 1); return }
                        let inner = DispatchGroup()
                        for cookie in doomed { inner.enter(); store.delete(cookie) { inner.leave() } }
                        inner.notify(queue: .main) { step(i + 1) }
                    }
                    return
                }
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
                    store.setCookie(cookie) { step(i + 1) }
                } else {
                    step(i + 1)
                }
            }
            step(0)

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
            let targets = params["cookies"] as? [[String: Any]]
            store.getAllCookies { list in
                let doomed: [HTTPCookie]
                if let targets = targets {
                    var targetKeys = Set<String>()
                    for t in targets {
                        if let n = t["name"] as? String,
                           let d = t["domain"] as? String,
                           let p = t["path"] as? String {
                            targetKeys.insert("\(n)\0\(d)\0\(p)")
                        }
                    }
                    doomed = list.filter { targetKeys.contains("\($0.name)\0\($0.domain)\0\($0.path)") }
                } else {
                    doomed = list
                }
                let group = DispatchGroup()
                for c in doomed {
                    group.enter()
                    store.delete(c) { group.leave() }
                }
                group.notify(queue: .main) {
                    self.sendOk(id: reqId, result: ["cleared": doomed.count], to: clientFd)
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
                sharedDataStore: parent.dataStore,
                ignoreHttpsErrors: parent.ignoreHttpsErrors,
                javascriptEnabled: parent.javascriptEnabled,
                acceptDownloads: parent.acceptDownloads,
                customUserAgent: parent.customUserAgent,
                hasTouch: parent.hasTouch,
                isMobile: parent.isMobile,
                offline: parent.isOffline,
                inheritedNativeProxyActive: parent.nativeProxyActive
            )
            childHost.emulatedLocale = parent.emulatedLocale
            childHost.emulationScript = parent.emulationScript
            childHost.grantedPermissions = parent.grantedPermissions
            if !parent.userInitScripts.isEmpty || !parent.pendingStorageOrigins.isEmpty
                || childHost.emulationScript != nil || !childHost.grantedPermissions.isEmpty || childHost.emulatedLocale != nil {
                childHost.userInitScripts = parent.userInitScripts
                childHost.pendingStorageOrigins = parent.pendingStorageOrigins
                childHost.rebuildUserScripts()
            }
            childHost.rootContextId = parent.rootContextId
            childHost.parentHost = parent
            childHost.allowPopups = parent.allowPopups
            contexts[childCtxId] = childHost
            pages[childPageId] = childHost
            let childReply: [String: Any] = ["context_id": childCtxId, "page_id": childPageId]
            if let initJs = childHost.initialEmulationScript() {
                childHost.webView.evaluateJavaScript(initJs, in: nil, in: .page) { _ in
                    self.sendOk(id: reqId, result: childReply, to: clientFd)
                }
            } else {
                sendOk(id: reqId, result: childReply, to: clientFd)
            }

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

        case "expose_binding":
            guard let page = pageFor(params), let name = params["name"] as? String else {
                sendErr(id: reqId, message: "invalid expose_binding args", to: clientFd)
                return
            }
            page.exposeBinding(name: name) { res in
                switch res {
                case .success:
                    self.sendOk(id: reqId, result: ["exposed": true], to: clientFd)
                case .failure(let err):
                    self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "resolve_binding":
            guard let page = pageFor(params), let callId = params["call_id"] as? String else {
                sendErr(id: reqId, message: "invalid resolve_binding args", to: clientFd)
                return
            }
            let hasResult = (params["has_result"] as? Bool) ?? false
            let result = params["result"]
            let error = params["error"] as? String
            let errorStack = params["error_stack"] as? String
            page.resolveBinding(
                callId: callId,
                hasResult: hasResult,
                result: result,
                error: error,
                errorStack: errorStack
            )
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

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

        case "set_page_extra_headers":
            guard let page = pageFor(params) else {
                sendErr(id: reqId, message: "page not found", to: clientFd)
                return
            }
            let hdrs = params["headers"] as? [String: String] ?? [:]
            page.updatePageExtraHeaders(hdrs)
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "navigate":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let url = params["url"] as? String ?? "about:blank"
            let referer = params["referer"] as? String
            let timeout = (params["timeout_ms"] as? NSNumber)?.intValue ?? 10000
            page.navigate(urlStr: url, referer: referer, timeoutMs: timeout) { res in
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
                case .success(let (u, t, navigated)): self.sendOk(id: reqId, result: ["url": u, "title": t, "navigated": navigated], to: clientFd)
                case .failure(let err): self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "go_forward":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let timeout = (params["timeout_ms"] as? NSNumber)?.intValue ?? 5000
            page.goForward(timeoutMs: timeout) { res in
                switch res {
                case .success(let (u, t, navigated)): self.sendOk(id: reqId, result: ["url": u, "title": t, "navigated": navigated], to: clientFd)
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
            let run = {
                page.evalScript(script, awaitPromise: awaitPromise, worldName: world, timeoutMs: timeoutMs) { res in
                    switch res {
                    case .success(let val):
                        self.sendOkPreSanitized(id: reqId, result: ["value": val], to: clientFd)
                    case .failure(let err):
                        self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                    }
                }
            }
            // `after_input`: once the page received every input event sent so far (an evaluation
            // can otherwise overtake the end of a click).
            if (params["after_input"] as? Bool) ?? false { page.afterPendingInputEvents(run) } else { run() }

        case "list_frames":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            sendOk(id: reqId, result: ["frames": page.listFramesPayload()], to: clientFd)

        case "eval_in_frame":
            guard let page = pageFor(params),
                  let frameId = params["frame_id"] as? String,
                  let script = params["script"] as? String else {
                sendErr(id: reqId, message: "invalid eval_in_frame args", to: clientFd)
                return
            }
            let awaitPromise = (params["await_promise"] as? Bool) ?? false
            let timeoutMs = (params["timeout_ms"] as? NSNumber)?.intValue ?? (awaitPromise ? 20000 : 2500)
            let targetFrameInfo: WKFrameInfo?
            if frameId == "main" {
                targetFrameInfo = nil
            } else if let tracked = page.trackedFrames[frameId], let info = tracked.frameInfo {
                targetFrameInfo = info
            } else {
                sendErr(id: reqId, message: "frame '\(frameId)' was detached or not found", to: clientFd)
                return
            }
            page.evalScript(script, awaitPromise: awaitPromise, worldName: "page", frame: targetFrameInfo, timeoutMs: timeoutMs) { res in
                switch res {
                case .success(let val):
                    self.sendOkPreSanitized(id: reqId, result: ["value": val], to: clientFd)
                case .failure(let err):
                    self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "navigate_frame":
            guard let page = pageFor(params),
                  let frameId = params["frame_id"] as? String,
                  let urlStr = params["url"] as? String else {
                sendErr(id: reqId, message: "invalid navigate_frame args", to: clientFd)
                return
            }
            let referer = params["referer"] as? String
            if let ref = referer, ref.unicodeScalars.contains(where: { $0.value == 0x0d || $0.value == 0x0a || $0.value == 0x00 }) {
                sendErr(id: reqId, message: "invalid referer header: must not contain CR, LF, or NUL characters", to: clientFd)
                return
            }
            if frameId == "main" {
                guard let url = URL(string: urlStr) else {
                    sendErr(id: reqId, message: "invalid URL '\(urlStr)'", to: clientFd)
                    return
                }
                var req = page.requestWithExtraHeaders(URLRequest(url: url)) ?? URLRequest(url: url)
                if let ref = referer, !ref.isEmpty {
                    req.setValue(ref, forHTTPHeaderField: "Referer")
                }
                page.webView.load(req)
                sendOk(id: reqId, result: ["url": urlStr], to: clientFd)
                return
            }
            guard let tracked = page.trackedFrames[frameId], let info = tracked.frameInfo else {
                sendErr(id: reqId, message: "frame '\(frameId)' was detached or not found", to: clientFd)
                return
            }
            guard let urlJson = encodeJsonString([urlStr]),
                  urlJson.count >= 2 else {
                sendErr(id: reqId, message: "failed to encode URL", to: clientFd)
                return
            }
            page.pendingFrameNavs[frameId] = Date()
            let navJs = "window.location.href = (\(urlJson))[0];"
            page.webView.evaluateJavaScript(navJs, in: info, in: .page) { res in
                switch res {
                case .success:
                    self.sendOk(id: reqId, result: ["url": urlStr], to: clientFd)
                case .failure(let err):
                    if WebKitPageHost.isUnsupportedResultType(err) {
                        self.sendOk(id: reqId, result: ["url": urlStr], to: clientFd)
                    } else {
                        page.pendingFrameNavs.removeValue(forKey: frameId)
                        self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                    }
                }
            }

        case "response_body":
            guard let page = pageFor(params), let bodyId = params["request_id"] as? String,
                  let idJson = encodeJsonString([bodyId]) else {
                sendErr(id: reqId, message: "invalid response_body args", to: clientFd)
                return
            }
            _ = idJson
            page.requestBody(id: bodyId) { jsonStr in
                self.sendOk(id: reqId, result: ["value_json": jsonStr], to: clientFd)
            }

        case "settle_probe":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            page.afterPendingInputEvents {
                let now = Date()
                var pending = page.inFlight.filter { (k, _) in
                    if let f = page.untrustedSince[k] {
                        guard let w = page.untrustedWindows[f.origin] else { return false }
                        return now.timeIntervalSince(w.start) < WebKitPageHost.untrustedSettleWindow
                    }
                    return true
                }.map { $0.value }
                let navStarting = page.navStartingAt.map { now.timeIntervalSince($0) < 1.0 } ?? false
                if page.provisionalNavigationInFlight || page.webView.isLoading || navStarting {
                    let loadingUrl = page.webView.url?.absoluteString ?? "document"
                    pending.append("NAV \(WebKitPageHost.clip(loadingUrl, 2048))")
                }
                page.evalScript(self.settleProbeJs, awaitPromise: false, worldName: "playright", timeoutMs: 300) { res in
                    switch res {
                    case .success(let val):
                        self.sendOkPreSanitized(id: reqId, result: ["pending": pending, "timing": val], to: clientFd)
                    case .failure:
                        // The page did not answer: the Rust side reports it not settled (after the
                        // user's ignore patterns, which must not hide it) and retries.
                        self.sendOkPreSanitized(id: reqId, result: ["pending": pending, "probe_failed": true, "timing": ["last": 0, "now": 0, "anims": 0]], to: clientFd)
                    }
                }
            }

        case "mouse_move":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let x = (params["x"] as? NSNumber)?.doubleValue ?? 0
            let y = (params["y"] as? NSNumber)?.doubleValue ?? 0
            if let steps = (params["steps"] as? NSNumber)?.intValue, steps > 1 {
                page.mouseMoveSteps(x: x, y: y, steps: steps) { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }
            } else {
                page.mouseMove(x: x, y: y)
                page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }
            }

        case "cancel_download":
            guard let page = pageFor(params), let did = params["download_id"] as? String else {
                sendErr(id: reqId, message: "invalid cancel_download args", to: clientFd)
                return
            }
            if page.cancelDownload(id: did) {
                sendOk(id: reqId, result: ["ok": true], to: clientFd)
            } else {
                sendErr(id: reqId, message: "download not in progress: \(did)", to: clientFd)
            }

        case "set_modifiers":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            page.setModifiers((params["modifiers"] as? [String]) ?? [])
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "held_modifiers":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            var names: [String] = []
            if page.heldModifiers.contains(.option) { names.append("Alt") }
            if page.heldModifiers.contains(.control) { names.append("Control") }
            if page.heldModifiers.contains(.command) { names.append("Meta") }
            if page.heldModifiers.contains(.shift) { names.append("Shift") }
            sendOk(id: reqId, result: ["modifiers": names], to: clientFd)

        case "mouse_position":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            sendOk(id: reqId, result: ["x": page.mouseX, "y": page.mouseY], to: clientFd)

        case "mouse_wheel":
            guard let page = pageFor(params),
                  let wheelShimJs = params["wheel_shim_js"] as? String else {
                sendErr(id: reqId, message: "invalid mouse_wheel args", to: clientFd)
                return
            }
            let dx = (params["delta_x"] as? NSNumber)?.doubleValue ?? 0
            let dy = (params["delta_y"] as? NSNumber)?.doubleValue ?? 0
            var mods: [String] = []
            if page.heldModifiers.contains(.option) { mods.append("Alt") }
            if page.heldModifiers.contains(.control) { mods.append("Control") }
            if page.heldModifiers.contains(.command) { mods.append("Meta") }
            if page.heldModifiers.contains(.shift) { mods.append("Shift") }
            let wheelArgs: [Any] = [page.mouseX, page.mouseY, dx, dy, mods]
            let argsJson = encodeJsonString(wheelArgs) ?? "[0,0,0,0,[]]"
            let script = "(\(wheelShimJs))(..." + argsJson + ")"
            page.evalScript(script, awaitPromise: false, worldName: "playright", timeoutMs: 10_000) { res in
                switch res {
                case .success:
                    self.sendOk(id: reqId, result: ["ok": true], to: clientFd)
                case .failure(let err):
                    self.sendErr(id: reqId, message: err.localizedDescription, to: clientFd)
                }
            }

        case "mouse_down", "mouse_up":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let btn = params["button"] as? String ?? "left"
            let count = (params["click_count"] as? NSNumber)?.intValue ?? 1
            page.mouseButtonEvent(down: op == "mouse_down", button: btn, clickCount: count)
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

        case "key_down":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let key = params["key"] as? String ?? ""
            page.keyDown(key)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "key_up":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let key = params["key"] as? String ?? ""
            page.keyUp(key)
            page.flushIPC { self.sendOk(id: reqId, result: ["ok": true], to: clientFd) }

        case "input_epilogue":
            // An input action's barrier (see `NavigationSignals`): every event delivered, then a
            // zero-delay timer of the page's own, armed after the one WebKit uses to start the
            // navigation of a form submission or `location.assign()`. Navigation signals the
            // action caused are written before this reply. A page blocked by a dialog does not
            // answer: the daemon stops waiting when the dialog is reported.
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            page.afterPendingInputEvents {
                page.evalScript("new Promise((r) => setTimeout(r, 0))", awaitPromise: true, worldName: "playright", timeoutMs: 30000) { _ in
                    // A navigation committing meanwhile fails the evaluation: that is an answer too.
                    self.sendOk(id: reqId, result: ["ok": true], to: clientFd)
                }
            }

        case "set_allow_popups":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            page.allowPopups = (params["enabled"] as? Bool) ?? false
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "prepare_file_upload":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let files = params["files"] as? [String] ?? []
            let gen = (params["gen"] as? NSNumber)?.uint64Value ?? 0
            page.pendingUploadGen = gen
            page.triggeredUploadGen = nil
            page.pendingUploadURLs = files.isEmpty ? nil : files.map { URL(fileURLWithPath: $0) }
            sendOk(id: reqId, result: ["ok": true], to: clientFd)

        case "upload_panel_status":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let expectedGen = (params["gen"] as? NSNumber)?.uint64Value
            let triggered: Bool
            if let expectedGen = expectedGen {
                triggered = page.triggeredUploadGen == expectedGen
            } else {
                triggered = page.triggeredUploadGen != nil
            }
            var res: [String: Any] = ["triggered": triggered]
            if let trigGen = page.triggeredUploadGen {
                res["gen"] = trigGen
            }
            sendOk(id: reqId, result: res, to: clientFd)

        case "capture_rgba":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            let fullPage = (params["full_page"] as? Bool) ?? false
            let omitBackground = (params["omit_background"] as? Bool) ?? false
            let slotIdx = (params["slot"] as? NSNumber)?.intValue
            page.captureRgba(fullPage: fullPage, omitBackground: omitBackground, slotIdx: slotIdx, ring: shmRing) { res in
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
            if let tz = params["timezone_id"] as? String, TimeZone(identifier: tz) == nil {
                sendErr(id: reqId, message: "Invalid timezone ID: \(tz)", to: clientFd)
                return
            }
            var scriptsChanged = false
            if let loc = params["locale"] as? String {
                page.emulatedLocale = loc.isEmpty ? nil : loc
                scriptsChanged = true
            }
            if let emu = params["emulation_script"] as? String {
                // Installed for every later document and frame, and applied to the current one
                // (the script is idempotent: it only updates the configuration the second time).
                page.emulationScript = emu
                scriptsChanged = true
            }
            if scriptsChanged {
                page.rebuildUserScripts()
            }
            if let loc = params["locale"] as? String, !loc.isEmpty {
                let hdrJson = encodeJsonString(page.bridgeHeaders) ?? "{}"
                page.webView.evaluateJavaScript(
                    "window['\(page.bridgeKey)'] && window['\(page.bridgeKey)'].setHeaders('\(page.bridgeToken)', \(hdrJson));",
                    in: nil,
                    in: .page,
                    completionHandler: nil
                )
            }
            if let emu = params["emulation_script"] as? String {
                page.webView.evaluateJavaScript(emu, in: nil, in: .page, completionHandler: nil)
            }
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

        case "emulate_media":
            guard let page = pageFor(params) else { sendErr(id: reqId, message: "page not found", to: clientFd); return }
            if (params["media_updated"] as? Bool) == true {
                if let m = params["media"] as? String, !m.isEmpty {
                    page.webView.mediaType = m
                } else {
                    page.webView.mediaType = nil
                }
                page.webView.needsDisplay = true
                page.webView.displayIfNeeded()
            }
            if let cs = params["color_scheme"] as? String {
                let appearance: NSAppearance?
                switch cs.lowercased() {
                case "dark": appearance = NSAppearance(named: .darkAqua)
                case "light": appearance = NSAppearance(named: .aqua)
                default: appearance = nil
                }
                if appearance != nil || cs.lowercased() == "system" {
                    page.window.appearance = appearance
                    page.webView.appearance = appearance
                    page.webView.needsDisplay = true
                    page.webView.displayIfNeeded()
                }
            }
            let persistScript = (params["persist_media_emulation_script"] as? Bool) ?? false
            if let mediaScript = params["media_emulation_script"] as? String {
                page.mediaEmulationScript = persistScript ? mediaScript : nil
                page.rebuildUserScripts()
                page.webView.evaluateJavaScript(mediaScript, in: nil, in: .page) { _ in
                    self.sendOk(id: reqId, result: ["ok": true], to: clientFd)
                }
            } else {
                if !persistScript && page.mediaEmulationScript != nil {
                    page.mediaEmulationScript = nil
                    page.rebuildUserScripts()
                }
                sendOk(id: reqId, result: ["ok": true], to: clientFd)
            }

        case "grant_permissions":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let perms = params["permissions"] as? [String] ?? []
            let originKey: String
            if let orig = params["origin"] as? String {
                let normalized = WebKitPageHost.normalizeOrigin(orig)
                originKey = normalized.isEmpty ? "*" : normalized
            } else {
                originKey = "*"
            }
            let group = DispatchGroup()
            for h in contexts.values where !h.isDisposed && h.rootContextId == host.rootContextId {
                var set = h.grantedPermissions[originKey] ?? Set<String>()
                for p in perms {
                    set.insert(p)
                }
                h.grantedPermissions[originKey] = set
                h.rebuildUserScripts()
                let script = h.buildPermissionsScript()
                group.enter()
                h.webView.evaluateJavaScript(script, in: nil, in: .page) { _ in
                    group.leave()
                }
            }
            group.notify(queue: .main) {
                self.sendOk(id: reqId, result: ["ok": true], to: clientFd)
            }

        case "clear_permissions":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let group = DispatchGroup()
            for h in contexts.values where !h.isDisposed && h.rootContextId == host.rootContextId {
                h.grantedPermissions.removeAll()
                h.rebuildUserScripts()
                let script = h.buildPermissionsScript()
                group.enter()
                h.webView.evaluateJavaScript(script, in: nil, in: .page) { _ in
                    group.leave()
                }
            }
            group.notify(queue: .main) {
                self.sendOk(id: reqId, result: ["ok": true], to: clientFd)
            }

        case "set_offline":
            guard let ctxId = params["context_id"] as? String, let host = contexts[ctxId] else {
                sendErr(id: reqId, message: "context not found", to: clientFd)
                return
            }
            let offline = (params["offline"] as? Bool) ?? false
            let offVal = offline ? "true" : "false"
            let group = DispatchGroup()
            for h in contexts.values where !h.isDisposed && h.rootContextId == host.rootContextId {
                let changed = (h.isOffline != offline)
                h.isOffline = offline
                h.rebuildUserScripts()
                let offlineScript = h.buildOfflineScript(dispatchEvent: changed)
                let bridgeJs = "window['\(h.bridgeKey)'] && window['\(h.bridgeKey)'].setOffline('\(h.bridgeToken)', \(offVal));"
                let script = bridgeJs + "\n" + offlineScript
                group.enter()
                h.webView.evaluateJavaScript(script, in: nil, in: .page) { _ in
                    group.leave()
                }
                let frameScript = "window['\(h.bridgeKey)'] && window['\(h.bridgeKey)'].setOffline('', \(offVal));\n" + offlineScript + "\ntrue;"
                for entry in h.lowTrustFrames {
                    let frame = entry.frame
                    group.enter()
                    h.webView.evaluateJavaScript(frameScript, in: frame, in: .page) { [weak h] res in
                        if case .failure(let err) = res, !WebKitPageHost.isUnsupportedResultType(err) {
                            h?.lowTrustFrames.removeAll { $0.frame === frame }
                        }
                        group.leave()
                    }
                }
            }
            group.notify(queue: .main) {
                self.sendOk(id: reqId, result: ["ok": true], to: clientFd)
            }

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
