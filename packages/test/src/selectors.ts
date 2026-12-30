// Stored on `globalThis` via `Symbol.for` because `@crewkit/playright` ships separate entry
// (`dist/index.js`) and worker (`dist/worker.js`) bundles that must share the active attribute.
const TEST_ID_ATTR_KEY = Symbol.for('playright.testIdAttribute');
const TEST_ID_ATTR_SEQ_KEY = Symbol.for('playright.testIdAttributeSeq');

export function getTestIdAttribute(): string {
  const val = (globalThis as Record<symbol, unknown>)[TEST_ID_ATTR_KEY];
  return typeof val === 'string' && val.length > 0 ? val : 'data-testid';
}

export function getTestIdAttributeSeq(): number {
  const val = (globalThis as Record<symbol, unknown>)[TEST_ID_ATTR_SEQ_KEY];
  return typeof val === 'number' && Number.isFinite(val) ? val : 0;
}

export interface Selectors {
  /**
   * Defines custom attribute name to be used in `page.getByTestId()`.
   * `data-testid` is used by default.
   */
  setTestIdAttribute(attributeName: string): void;
}

export const selectors: Selectors = {
  setTestIdAttribute(attributeName: string): void {
    if (typeof attributeName !== 'string' || attributeName.trim().length === 0) {
      throw new Error('selectors.setTestIdAttribute: attributeName must be a non-empty string');
    }
    const g = globalThis as Record<symbol, unknown>;
    g[TEST_ID_ATTR_KEY] = attributeName;
    g[TEST_ID_ATTR_SEQ_KEY] = getTestIdAttributeSeq() + 1;
  },
};
