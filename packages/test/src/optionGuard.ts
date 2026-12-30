/**
 * Runtime option validation so PlayRight NEVER silently ignores an unknown or unsupported
 * option passed to a public API method.
 *
 * Every key listed here MUST be genuinely implemented end-to-end and every entry MUST be
 * invoked via `assertSupportedOptions('<entry>', ...)` (enforced by `api_parity_surface.test.mjs`).
 */

export const SUPPORTED_OPTIONS = {
  'browserType.launch': [
    'headless',
    'channel',
    'executablePath',
    'args',
    'devtools',
    'env',
    'timeout',
    'slowMo',
    'ignoreDefaultArgs',
    'proxy',
  ],
  'request.newContext': [
    'baseURL',
    'extraHTTPHeaders',
    'ignoreHTTPSErrors',
    'storageState',
    'timeout',
    'proxy',
    'httpCredentials',
    'userAgent',
    'maxRedirects',
    'failOnStatusCode',
    'clientCertificates',
  ],
  'browser.newContext': [
    'engine',
    'defaultBrowserType',
    'viewport',
    'deviceScaleFactor',
    'colorScheme',
    'reducedMotion',
    'forcedColors',
    'contrast',
    'locale',
    'timezoneId',
    'offline',
    'geolocation',
    'userAgent',
    'isMobile',
    'hasTouch',
    'httpCredentials',
    'javaScriptEnabled',
    'permissions',
    'acceptDownloads',
    'proxy',
    'extraHTTPHeaders',
    'ignoreHTTPSErrors',
    'storageState',
    'baseURL',
    'recordVideo',
    'recordHar',
    'actionTimeout',
    'navigationTimeout',
    'as',
    'serviceWorkers',
    'bypassCSP',
    'strictSelectors',
  ],
  'context.clearCookies': ['name', 'domain', 'path'],
  'context.grantPermissions': ['origin'],
  'context.route': ['times'],
  'context.routeFromHAR': ['url', 'notFound', 'update', 'updateMode', 'updateContent'],
  'context.storageState': ['path', 'indexedDB'],
  'clock.install': ['time'],
  'page.route': ['times'],
  'page.routeFromHAR': ['url', 'notFound', 'update', 'updateMode', 'updateContent'],
  'page.goto': ['waitUntil', 'timeout', 'referer'],
  'page.reload': ['waitUntil', 'timeout'],
  'page.goBack': ['waitUntil', 'timeout'],
  'page.goForward': ['waitUntil', 'timeout'],
  'page.setContent': ['waitUntil', 'timeout'],
  'page.emulateMedia': ['media', 'colorScheme', 'reducedMotion', 'forcedColors', 'contrast'],
  'page.waitForURL': ['timeout', 'waitUntil'],
  'page.waitForSelector': ['state', 'timeout', 'strict'],
  'page.waitForRequest': ['timeout'],
  'page.waitForResponse': ['timeout'],
  'page.screenshot': [
    'path',
    'fullPage',
    'type',
    'quality',
    'clip',
    'omitBackground',
    'animations',
    'mask',
    'maskColor',
    'caret',
    'scale',
    'style',
    'timeout',
  ],
  'frame.goto': ['waitUntil', 'timeout', 'referer'],
  'frame.waitForSelector': ['state', 'timeout', 'strict'],
  'route.fulfill': ['status', 'headers', 'contentType', 'body', 'json', 'response'],
  'route.continue': ['url', 'method', 'headers', 'postData'],
  'route.fallback': ['url', 'method', 'headers', 'postData'],
  'route.fetch': ['url', 'method', 'headers', 'postData', 'maxRedirects', 'timeout'],
  'locator.filter': ['hasText', 'hasNotText', 'has', 'hasNot', 'visible'],
  'locator.getByRole': [
    'checked',
    'disabled',
    'exact',
    'expanded',
    'includeHidden',
    'level',
    'name',
    'pressed',
    'selected',
  ],
  'locator.getByText': ['exact'],
  'locator.getByLabel': ['exact'],
  'locator.getByPlaceholder': ['exact'],
  'locator.getByAltText': ['exact'],
  'locator.getByTitle': ['exact'],
  'locator.click': [
    'button',
    'clickCount',
    'delay',
    'force',
    'modifiers',
    'noWaitAfter',
    'position',
    'timeout',
    'trial',
  ],
  'locator.dblclick': [
    'button',
    'delay',
    'force',
    'modifiers',
    'noWaitAfter',
    'position',
    'timeout',
    'trial',
  ],
  'locator.hover': ['force', 'modifiers', 'noWaitAfter', 'position', 'timeout', 'trial'],
  'locator.tap': ['force', 'modifiers', 'noWaitAfter', 'position', 'timeout', 'trial'],
  'locator.check': ['force', 'noWaitAfter', 'position', 'timeout', 'trial'],
  'locator.uncheck': ['force', 'noWaitAfter', 'position', 'timeout', 'trial'],
  'locator.setChecked': ['force', 'noWaitAfter', 'position', 'timeout', 'trial'],
  'locator.fill': ['force', 'noWaitAfter', 'timeout'],
  'locator.clear': ['timeout'],
  'locator.press': ['noWaitAfter', 'timeout'],
  'locator.pressSequentially': ['delay', 'timeout'],
  'locator.type': ['delay', 'noWaitAfter', 'timeout'],
  'locator.selectOption': ['force', 'noWaitAfter', 'timeout'],
  'locator.setInputFiles': ['noWaitAfter', 'timeout'],
  'locator.focus': ['timeout'],
  'locator.blur': ['timeout'],
  'locator.selectText': ['force', 'timeout'],
  'locator.scrollIntoViewIfNeeded': ['timeout'],
  'locator.dispatchEvent': ['timeout'],
  'locator.waitFor': ['state', 'timeout'],
  'locator.screenshot': [
    'path',
    'type',
    'quality',
    'omitBackground',
    'animations',
    'mask',
    'maskColor',
    'caret',
    'scale',
    'style',
    'timeout',
  ],
  'locator.dragTo': [
    'force',
    'noWaitAfter',
    'sourcePosition',
    'targetPosition',
    'timeout',
    'trial',
  ],
  'expect.toBeVisible': ['visible', 'timeout'],
  'expect.toBeHidden': ['timeout'],
  'expect.toBeEnabled': ['enabled', 'timeout'],
  'expect.toBeDisabled': ['timeout'],
  'expect.toBeChecked': ['checked', 'timeout'],
  'expect.toBeFocused': ['timeout'],
  'expect.toBeAttached': ['attached', 'timeout'],
  'expect.toBeEditable': ['editable', 'timeout'],
  'expect.toBeEmpty': ['timeout'],
  'expect.toBeInViewport': ['ratio', 'timeout'],
  'expect.toHaveText': ['ignoreCase', 'useInnerText', 'timeout'],
  'expect.toContainText': ['ignoreCase', 'useInnerText', 'timeout'],
  'expect.toHaveAttribute': ['ignoreCase', 'timeout'],
  'expect.toHaveClass': ['timeout'],
  'expect.toContainClass': ['timeout'],
  'expect.toHaveCount': ['timeout'],
  'expect.toHaveValue': ['timeout'],
  'expect.toHaveValues': ['timeout'],
  'expect.toHaveId': ['timeout'],
  'expect.toHaveCSS': ['timeout'],
  'expect.toHaveAccessibleName': ['ignoreCase', 'timeout'],
  'expect.toHaveAccessibleDescription': ['ignoreCase', 'timeout'],
  'expect.toHaveAccessibleErrorMessage': ['ignoreCase', 'timeout'],
  'expect.toHaveRole': ['timeout'],
  'expect.toHaveJSProperty': ['timeout'],
  'expect.toHaveScreenshot': [
    'threshold',
    'maxDiffPixels',
    'maxDiffPixelRatio',
    'animations',
    'mask',
    'fullPage',
    'clip',
    'stylePath',
    'omitBackground',
    'maskColor',
    'caret',
    'scale',
    'timeout',
  ],
  'expect.toMatchAriaSnapshot': ['name', 'timeout'],
  'expect.toHaveURL': ['ignoreCase', 'timeout'],
  'expect.toHaveTitle': ['timeout'],
  'expect.toPass': ['intervals', 'timeout'],
  'expect.configure': ['timeout', 'soft', 'message'],
  'expect.poll': ['intervals', 'message', 'timeout'],
} as const satisfies Record<string, readonly string[]>;

const OPTION_SET_CACHE = new Map<string, ReadonlySet<string>>();

function getAllowedSet(methodName: keyof typeof SUPPORTED_OPTIONS): ReadonlySet<string> {
  let set = OPTION_SET_CACHE.get(methodName);
  if (!set) {
    set = new Set<string>(SUPPORTED_OPTIONS[methodName]);
    OPTION_SET_CACHE.set(methodName, set);
  }
  return set;
}

/**
 * Throws a clear error naming the first unsupported option key if `options` contains any own
 * or inherited enumerable key with a defined value that is not supported by `methodName`.
 */
export function assertSupportedOptions(
  methodName: keyof typeof SUPPORTED_OPTIONS,
  options: unknown
): void {
  if (!options || typeof options !== 'object') return;
  const allowed = getAllowedSet(methodName);
  const rec = options as Record<string, unknown>;
  const keys = new Set<string>(Object.keys(rec));
  for (const k in rec) keys.add(k);
  for (const key of keys) {
    if (rec[key] === undefined) continue;
    if (!allowed.has(key)) {
      throw new Error(
        `PlayRight: unsupported option "${key}" in ${methodName}(). ` +
          `Supported options: ${[...allowed].join(', ')}`
      );
    }
  }
}
