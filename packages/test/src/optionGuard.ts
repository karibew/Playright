/**
 * Runtime option validation so PlayRight NEVER silently ignores an unknown or unsupported
 * option passed to a public API method.
 */

export const SUPPORTED_OPTIONS = {
  'browser.newContext': [
    'engine',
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
    'extraHTTPHeaders',
    'ignoreHTTPSErrors',
    'storageState',
    'baseURL',
    'recordVideo',
    'recordHar',
    'testIdAttribute',
    'actionTimeout',
    'navigationTimeout',
    'as',
  ],
  'context.clearCookies': ['name', 'domain', 'path'],
  'context.route': ['times'],
  'page.route': ['times'],
  'page.goto': ['waitUntil', 'timeout'],
  'page.reload': ['waitUntil', 'timeout'],
  'page.goBack': ['waitUntil', 'timeout'],
  'page.goForward': ['waitUntil', 'timeout'],
  'page.setContent': ['waitUntil', 'timeout'],
  'page.emulateMedia': ['media', 'colorScheme', 'reducedMotion', 'forcedColors', 'contrast'],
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
    'timeout',
    'style',
  ],
  'locator.filter': ['hasText', 'hasNotText', 'has', 'hasNot', 'visible'],
  'locator.click': [
    'button',
    'clickCount',
    'force',
    'modifiers',
    'noWaitAfter',
    'position',
    'timeout',
    'trial',
  ],
  'locator.dblclick': [
    'button',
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
  'locator.fill': ['timeout'],
  'locator.clear': ['timeout'],
  'locator.press': ['noWaitAfter', 'timeout'],
  'locator.pressSequentially': ['delay', 'timeout'],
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
    'timeout',
    'style',
  ],
  'locator.dragTo': ['force', 'timeout'],
  'expect.toBeVisible': ['visible', 'timeout'],
  'expect.toBeHidden': ['timeout'],
  'expect.toBeEnabled': ['enabled', 'timeout'],
  'expect.toBeDisabled': ['timeout'],
  'expect.toBeChecked': ['checked', 'timeout'],
  'expect.toBeAttached': ['attached', 'timeout'],
  'expect.toBeEditable': ['editable', 'timeout'],
  'expect.toHaveText': ['ignoreCase', 'useInnerText', 'timeout'],
  'expect.toContainText': ['ignoreCase', 'useInnerText', 'timeout'],
  'expect.toHaveAttribute': ['ignoreCase', 'timeout'],
  'expect.toHaveClass': ['timeout'],
  'expect.toHaveCount': ['timeout'],
  'expect.toHaveValue': ['timeout'],
  'expect.toHaveURL': ['ignoreCase', 'timeout'],
  'expect.toHaveTitle': ['timeout'],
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
 * enumerable key with a defined value that is not supported by `methodName`.
 */
export function assertSupportedOptions(
  methodName: keyof typeof SUPPORTED_OPTIONS,
  options: unknown
): void {
  if (!options || typeof options !== 'object') return;
  const allowed = getAllowedSet(methodName);
  for (const key of Object.keys(options as Record<string, unknown>)) {
    if ((options as Record<string, unknown>)[key] === undefined) continue;
    if (!allowed.has(key)) {
      throw new Error(
        `PlayRight: unsupported option "${key}" in ${methodName}(). ` +
          `Supported options: ${[...allowed].join(', ')}`
      );
    }
  }
}
