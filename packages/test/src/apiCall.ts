import { AsyncLocalStorage } from 'node:async_hooks';
import { isTestAbortedError } from './ipc.ts';

/**
 * Public API calls a test is waiting on (`locator.click`, `page.goto`, `expect.toBeVisible`…),
 * so a test timeout can name the step it interrupted, as Playwright does.
 */
export interface ApiCall {
  /** `locator.click`, `page.goto`, `expect.toBeVisible`, … */
  name: string;
  /** Description of the locator the call waits on, if any. */
  locator?: string;
  /** Stack captured where the call was made, pointing at the spec line. */
  stack: string;
}

/**
 * Property of an error thrown by a tracked call: the stack where the spec made that call (the
 * outermost one). A registered symbol, as the SDK and the worker may be separate bundles.
 */
export const API_CALL_SITE: unique symbol = Symbol.for('playright.apiCallSite');

/** The calls of one test. A body that outlived its timeout keeps adding to its own. */
interface ApiCallScope {
  /** Outermost calls only: a call made inside another (page.fill → locator.fill) is not one. */
  pending: Set<ApiCall>;
}

interface ApiCallState {
  /** The call being made, for the code it runs: calls made inside it are not recorded. */
  calls: AsyncLocalStorage<ApiCall>;
  /** The test whose body, hooks or fixtures made the call. */
  scopes: AsyncLocalStorage<ApiCallScope>;
  /** Scope of the test running now. */
  current: ApiCallScope | null;
}

/** Shared through `globalThis`: the SDK and the worker may be separate bundles. */
function state(): ApiCallState {
  const g = globalThis as Record<string, unknown>;
  if (!g.__playrightApiCalls) {
    g.__playrightApiCalls = {
      calls: new AsyncLocalStorage<ApiCall>(),
      scopes: new AsyncLocalStorage<ApiCallScope>(),
      current: null,
    } satisfies ApiCallState;
  }
  return g.__playrightApiCalls as ApiCallState;
}

/**
 * Runs a test (fixtures, hooks and body) so that the calls it makes are the ones
 * `pendingApiCall()` reports, and not those of an earlier body that never stopped.
 */
export function runInApiCallScope<T>(fn: () => T): T {
  const st = state();
  const scope: ApiCallScope = { pending: new Set<ApiCall>() };
  st.current = scope;
  return st.scopes.run(scope, fn);
}

function isThenable(v: unknown): v is PromiseLike<unknown> {
  return (
    (typeof v === 'object' || typeof v === 'function') &&
    v !== null &&
    typeof (v as { then?: unknown }).then === 'function'
  );
}

/**
 * Runs `fn` as the public call `name`. While the promise it returns is pending, the call is
 * what a test timeout reports. Synchronous results, calls made from within another tracked
 * call and calls made outside a test are not recorded.
 */
export function trackApiCall<T>(
  name: string,
  describeLocator: (() => string | undefined) | undefined,
  fn: () => T
): T {
  const st = state();
  const scope = st.scopes.getStore();
  if (!scope || st.calls.getStore()) return fn();
  const call: ApiCall = { name, stack: '' };
  const out = st.calls.run(call, fn);
  if (!isThenable(out)) return out;
  // Still synchronous: the caller's frames are on the stack.
  call.stack = new Error().stack ?? '';
  try {
    call.locator = describeLocator?.();
  } catch {
    // A locator that cannot describe itself is simply not named.
  }
  scope.pending.add(call);
  // Awaited from an async function, not followed with `.then()`: a plain reaction on the
  // promise would cut the async stack trace, and errors raised after an `await` inside the
  // call would lose the spec line they come from.
  const tracked = (async () => {
    try {
      return await out;
    } catch (err) {
      // Some runtimes (Bun 1.3) drop the async frames across this wrapper: the error then
      // carries no spec line. Keep the stack captured above, where the spec made the call.
      // Not on a test timeout: that one error is shared by every call made after it, and the
      // first of them would claim it. Never on an error that cannot take the property.
      if (
        err instanceof Error &&
        !isTestAbortedError(err) &&
        Object.isExtensible(err) &&
        !Object.prototype.hasOwnProperty.call(err, API_CALL_SITE)
      ) {
        Object.defineProperty(err, API_CALL_SITE, { value: call.stack, configurable: true });
      }
      throw err;
    } finally {
      scope.pending.delete(call);
    }
  })();
  return tracked as T;
}

/**
 * Wraps every method of `proto` (but `skip`) so that each call returning a promise is tracked
 * as `${prefix}.${method}`.
 */
export function instrumentApi(
  proto: object,
  prefix: string,
  describe?: (self: any) => string | undefined,
  skip: readonly string[] = []
): void {
  for (const key of Object.getOwnPropertyNames(proto)) {
    if (key === 'constructor' || skip.includes(key)) continue;
    const desc = Object.getOwnPropertyDescriptor(proto, key);
    if (!desc || typeof desc.value !== 'function') continue;
    const original = desc.value as (...args: unknown[]) => unknown;
    const name = `${prefix}.${key}`;
    Object.defineProperty(proto, key, {
      ...desc,
      value: function (this: unknown, ...args: unknown[]) {
        return trackApiCall(name, describe ? () => describe(this) : undefined, () => original.apply(this, args));
      },
    });
  }
}

/** The call the running test is waiting on: the most recently started one still pending. */
export function pendingApiCall(): ApiCall | undefined {
  let last: ApiCall | undefined;
  for (const call of state().current?.pending ?? []) last = call;
  return last;
}
