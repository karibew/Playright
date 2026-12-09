import fs from 'node:fs/promises';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { setActiveExpectContext } from './expect.ts';
import {
  abortRunningTest,
  beginTestAbortScope,
  DaemonSocketClient,
  endTestAbortScope,
  liftTestAbort,
  PlayRightRpcError,
  setTestDeadline,
  TestAbortedError,
  isTestAbortedError,
} from './ipc.ts';
import { APIRequestContextImpl, BrowserContextImpl, PageImpl } from './page.ts';
import {
  fixtureParamNames,
  resetRegistry,
  type RegisteredTest,
  type SuiteRegistry,
  type TestScopeHooks,
  type RegisteredFixture,
} from './runner.ts';
import type { PlayRightConfig, PlayRightUseOptions, TestInfo } from './types.ts';

interface WorkerJob {
  socketPath: string;
  configPath?: string | null;
  specFiles: string[];
  grep?: string | null;
  lineFilter?: number | null;
  lineFilters?: Record<string, number> | null;
  projectName?: string | null;
  projectUse?: PlayRightUseOptions | null;
  engineOverride?: 'chromium' | 'webkit' | null;
  updateSnapshots: boolean;
  retries: number;
  forbidOnly?: boolean;
  resultsDir: string;
  /** When set, this process only runs the config's global setup / teardown modules. */
  globalHooks?: { setup?: string | null; teardown?: string | null } | null;
}

interface TestResultEvent {
  type: 'test_result';
  file: string;
  line: number;
  title: string;
  titlePath: string[];
  projectName: string;
  engine: string;
  status: 'passed' | 'failed' | 'skipped';
  durationMs: number;
  errorMessage?: string;
  /** `file:line:column` of the failing statement inside the spec. */
  errorLocation?: string;
  locator?: string;
  expected?: string;
  actual?: string;
  nearMatches?: Array<{ ref_id: number; role: string; name: string }>;
  failureSomPath?: string;
  diffPaths?: { expected: string; actual: string; diff?: string };
  telemetryEvents: Array<Record<string, unknown>>;
}

function emitEvent(ev: TestResultEvent): void {
  process.stdout.write(`__PR_EVENT__:${JSON.stringify(ev)}\n`);
}

function slugify(parts: string[]): string {
  return parts
    .join('-')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-|-$/g, '')
    .slice(0, 80);
}

/** Position of the spec-file frame closest to where `err` was thrown. */
function errorLocationInSpec(err: unknown, specFile: string): string | undefined {
  const stack = err instanceof Error ? err.stack : undefined;
  if (!stack) return undefined;
  const wanted = specFile.replace(/\\/g, '/');
  for (const raw of stack.split('\n')) {
    const line = raw.replace(/\\/g, '/');
    const at = line.indexOf(wanted);
    if (at < 0) continue;
    const m = line.slice(at + wanted.length).match(/^(?:\?[^:)]*)?:(\d+)(?::(\d+))?/);
    if (m) return `${specFile}:${m[1]}${m[2] ? `:${m[2]}` : ''}`;
  }
  return undefined;
}

/**
 * Fixtures this test needs, dependencies first: those its body and hooks destructure, those
 * they depend on in turn, and every `auto` fixture. Anything else is never set up.
 */
function selectFixtures(t: RegisteredTest): string[] {
  const defs = t.customFixtures;
  const runnable = Object.keys(defs).filter((k) => !defs[k].isOption);
  const wanted = new Set<string>();
  let everything = false;
  for (const fn of [t.fn, ...t.beforeEachHooks, ...t.afterEachHooks]) {
    const names = fixtureParamNames(fn);
    if (names === null) everything = true;
    else for (const n of names) wanted.add(n);
  }
  for (const k of runnable) {
    if (defs[k].auto) wanted.add(k);
  }
  // Built-in fixtures build on each other: a test that only asks for `page` still gets an
  // overridden `context` (cookies, routes, init scripts set up there) and `baseURL`.
  const builtinDeps: Record<string, string[]> = {
    page: ['context', 'baseURL'],
    context: ['baseURL'],
    request: ['baseURL'],
  };
  for (const name of [...wanted]) {
    for (const dep of builtinDeps[name] ?? []) wanted.add(dep);
  }
  const roots = everything ? runnable : runnable.filter((k) => wanted.has(k));
  const ordered: string[] = [];
  const seen = new Set<string>();
  const visit = (name: string) => {
    if (seen.has(name) || !defs[name] || defs[name].isOption) return;
    seen.add(name);
    // A fixture whose parameter list cannot be read gets every other fixture. Every layer
    // of an overridden fixture counts: an earlier override may need what the last one does not.
    for (let layer: RegisteredFixture | undefined = defs[name]; layer; layer = layer.parent) {
      for (const dep of layer.deps ?? runnable) {
        if (dep !== name) visit(dep);
      }
    }
    ordered.push(name);
  };
  for (const k of roots) visit(k);
  return ordered;
}

async function runWithFixtures(
  t: RegisteredTest,
  builtin: Record<string, unknown>,
  testInfo: TestInfo,
  timeoutMs: number,
  onTimeout: (err: TestAbortedError) => void,
  useOptions: Record<string, unknown>
): Promise<void> {
  // Running such a test with scripts on would check nothing it means to check: fail it.
  if (useOptions.javaScriptEnabled === false) {
    throw new Error(
      '`use.javaScriptEnabled: false` is not supported: PlayRight cannot run a page with JavaScript disabled.'
    );
  }
  const keys = selectFixtures(t);
  const resolved: Record<string, unknown> = { ...builtin };
  for (const [name, def] of Object.entries(t.customFixtures)) {
    if (def.isOption) {
      // Config `use`, project `use` and `test.use()` merged, the most specific last.
      resolved[name] = name in useOptions ? useOptions[name] : def.optionDefault;
    }
  }
  let timedOut = false;
  const plainDelay = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
  let idx = 0;
  let primaryError: unknown = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let rejectTimeout: ((err: Error) => void) | null = null;
  const timeoutRace = new Promise<never>((_resolve, reject) => {
    rejectTimeout = reject;
  });
  timeoutRace.catch(() => {});

  const disarm = () => {
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
  };
  // The timeout always counts from the start of the test, also when `test.setTimeout()` or
  // `test.slow()` changes it halfway through.
  const startedAt = Date.now();
  const armTimer = (ms: number) => {
    disarm();
    testInfo.timeout = ms;
    if (ms > 0 && Number.isFinite(ms)) {
      const remaining = Math.max(0, startedAt + ms - Date.now());
      setTestDeadline(startedAt + ms);
      timer = setTimeout(() => {
        const err = new TestAbortedError(`Test timeout of ${ms}ms exceeded.`);
        // Stop the body for real: its page refuses further calls and whatever it is waiting
        // on (daemon call, waitForTimeout, poll) rejects now.
        timedOut = true;
        onTimeout(err);
        rejectTimeout?.(err);
      }, remaining);
    } else {
      setTestDeadline(null);
    }
  };

  const g = globalThis as Record<string, unknown>;
  g.__playrightSetActiveTestTimeout = armTimer;
  g.__playrightActiveTestInfo = testInfo;
  armTimer(timeoutMs);

  // One step per layer of each fixture, oldest override first: each layer receives what the
  // previous one handed to `use()` (or the built-in value for the first).
  const steps: Array<{ name: string; def: RegisteredFixture }> = [];
  for (const name of keys) {
    const layers: RegisteredFixture[] = [];
    for (let layer: RegisteredFixture | undefined = t.customFixtures[name]; layer; layer = layer.parent) {
      if (layer.fn) layers.unshift(layer);
    }
    for (const def of layers) steps.push({ name, def });
  }

  // When the timeout strikes during a fixture's setup the body never starts; the teardown of
  // the fixtures already set up must be able to use the page again.
  let setupLifted = false;
  const liftAfterInterruptedSetup = () => {
    if (setupLifted) return;
    setupLifted = true;
    liftTestAbort();
  };

  const invokeNext = async (): Promise<void> => {
    // A fixture that finishes its setup after the timeout must not start the body.
    if (timedOut) {
      liftAfterInterruptedSetup();
      return;
    }
    if (idx < steps.length) {
      const { name: k, def } = steps[idx++];
      let used = false;
      try {
        await def.fn!(
          resolved,
          async (val: unknown) => {
            used = true;
            resolved[k] = val;
            await invokeNext();
          },
          testInfo
        );
      } catch (err) {
        if (primaryError === null) primaryError = err;
      }
      if (!used && primaryError === null) {
        primaryError = new Error(`Fixture "${k}" finished without calling use().`);
      }
      // A setup cut short by the timeout: the fixtures already set up tear down next.
      if (!used && timedOut) liftAfterInterruptedSetup();
      return;
    }

    const body = (async () => {
      for (const hook of t.beforeEachHooks) {
        await hook(resolved, testInfo);
      }
      await t.fn(resolved, testInfo);
    })();
    body.catch(() => {});
    try {
      await Promise.race([body, timeoutRace]);
    } catch (err) {
      if (primaryError === null) primaryError = err;
    } finally {
      disarm();
      setTestDeadline(null);
      if (timedOut) {
        // Teardown may use the page again once the body has really stopped. A body that
        // swallows the abort and keeps going leaves its sessions refused instead.
        const stopped = await Promise.race([
          body.then(
            () => true,
            () => true
          ),
          plainDelay(250).then(() => false),
        ]);
        if (stopped) liftTestAbort();
        else endTestAbortScope();
      }
      for (const hook of t.afterEachHooks) {
        try {
          await hook(resolved, testInfo);
        } catch (hookErr) {
          if (primaryError === null) primaryError = hookErr;
        }
      }
    }
  };

  // `chain` never rejects: every failure is captured in `primaryError`.
  const chain = invokeNext();
  try {
    const timeoutFired = timeoutRace.then(
      () => false,
      () => true
    );
    const hitTimeout = await Promise.race([chain.then(() => false), timeoutFired]);
    if (hitTimeout) {
      if (primaryError === null) {
        primaryError = new TestAbortedError(`Test timeout of ${testInfo.timeout}ms exceeded.`);
      }
      // afterEach hooks and fixture teardowns still run, awaited, on their own bounded
      // budget, so they neither get cut off nor overlap the next test.
      const teardownBudget = Math.min(Math.max(testInfo.timeout, 1000), 10000);
      const finished = await Promise.race([
        chain.then(() => true),
        plainDelay(teardownBudget).then(() => false),
      ]);
      if (!finished) {
        console.error(
          `[playright] teardown of "${t.title}" did not finish within ${teardownBudget}ms after its timeout`
        );
        // What is left of it must not reach the daemon while the next test runs.
        onTimeout(isTestAbortedError(primaryError) ? (primaryError as TestAbortedError) : new TestAbortedError('Teardown abandoned.'));
      }
    }
  } finally {
    disarm();
    setTestDeadline(null);
    endTestAbortScope();
    delete g.__playrightSetActiveTestTimeout;
    delete g.__playrightActiveTestInfo;
  }

  if (primaryError !== null) {
    throw primaryError;
  }
}

/**
 * Global setup / teardown process: runs the setup module, reports the environment variables it
 * set (so test workers inherit them), then waits for a line on stdin before running teardown.
 */
async function runGlobalHooks(
  hooks: { setup?: string | null; teardown?: string | null },
  config: PlayRightConfig
): Promise<void> {
  const loadDefault = async (file: string) => {
    const mod = await import(pathToFileURL(path.resolve(file)).href);
    const fn = (mod.default ?? mod) as unknown;
    if (typeof fn !== 'function') {
      throw new Error(`${file} must export a default function`);
    }
    return fn as (config: PlayRightConfig) => unknown;
  };

  const envBefore = { ...process.env };
  let returnedTeardown: unknown;
  if (hooks.setup) {
    returnedTeardown = await (await loadDefault(hooks.setup))(config);
  }
  const envDelta: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined && envBefore[key] !== value) envDelta[key] = value;
  }
  // On a line of its own, whatever the setup left unterminated on stdout.
  process.stdout.write(`\n__PR_GLOBAL_READY__:${JSON.stringify({ env: envDelta })}\n`);

  await new Promise<void>((resolve) => {
    process.stdin.once('data', () => resolve());
    process.stdin.once('end', () => resolve());
    process.stdin.resume();
  });

  if (typeof returnedTeardown === 'function') {
    await (returnedTeardown as () => unknown)();
  }
  if (hooks.teardown) {
    await (await loadDefault(hooks.teardown))(config);
  }
}

async function main(): Promise<void> {
  const rawJob = process.env.PLAYRIGHT_WORKER_JOB;
  if (!rawJob) {
    throw new Error('PLAYRIGHT_WORKER_JOB not set');
  }
  const job = JSON.parse(rawJob) as WorkerJob;

  let config: PlayRightConfig = {};
  if (job.configPath) {
    const mod = await import(pathToFileURL(job.configPath).href);
    config = (mod.default ?? mod) as PlayRightConfig;
  }

  if (job.globalHooks) {
    await runGlobalHooks(job.globalHooks, config);
    return;
  }

  // A timed-out test body cannot be cancelled; whatever it throws later must not take the
  // rest of the file down with it.
  process.on('unhandledRejection', (reason) => {
    // A timed-out body that was not awaiting its calls: expected, and already reported.
    if (isTestAbortedError(reason)) return;
    console.error(reason);
    process.exit(1);
  });

  let warnedWebkitLocale = false;

  const client = new DaemonSocketClient(job.socketPath);
  await client.connect();

  const grepRe = job.grep ? new RegExp(job.grep) : null;
  const hookFailures: unknown[] = [];

  try {
    const loadedSuites: Array<{ absFile: string; rawFile: string; reg: SuiteRegistry }> = [];
    for (const file of job.specFiles) {
      const absFile = path.resolve(file);
      const reg = resetRegistry(absFile);
      await import(`${pathToFileURL(absFile).href}?t=${Date.now()}`);
      if ((job.forbidOnly || config.forbidOnly) && (reg.hasOnly || reg.tests.some((t) => t.only))) {
        throw new Error(
          `forbidOnly is enabled in configuration, but test.only / describe.only was found in ${absFile}`
        );
      }
      loadedSuites.push({ absFile, rawFile: file, reg });
    }

    for (const { absFile, rawFile: file, reg } of loadedSuites) {
      const fileLineFilter =
        job.lineFilters?.[absFile] ?? job.lineFilters?.[file] ?? job.lineFilter;
      const hasOnly = reg.tests.some((t) => t.only);
      const selected = reg.tests.filter((t) => {
        if (hasOnly && !t.only) return false;
        if (grepRe && !grepRe.test(t.titlePath.join(' '))) return false;
        if (typeof fileLineFilter === 'number' && Math.abs(t.line - fileLineFilter) > 3) {
          return false;
        }
        return true;
      });

      if (selected.length === 0) continue;

      const baseReq = new APIRequestContextImpl(
        config.use?.baseURL ?? job.projectUse?.baseURL,
        config.use?.extraHTTPHeaders
      );
      const activeScopes: TestScopeHooks[] = [];
      const failedScopeErrors = new Map<number, unknown>();

      const closeScopesDownTo = async (targetLen: number): Promise<void> => {
        while (activeScopes.length > targetLen) {
          const closing = activeScopes.pop()!;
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
          const useOpts: PlayRightUseOptions = {
            ...(config.use ?? {}),
            ...(job.projectUse ?? {}),
            ...t.useOptions,
          };
          const engine = job.engineOverride ?? useOpts.engine ?? 'chromium';
          const projectName = job.projectName ?? engine;

          if (t.skip) {
            emitEvent({
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'skipped',
              durationMs: 0,
              telemetryEvents: [],
            });
            continue;
          }

          let commonLen = 0;
          while (
            commonLen < activeScopes.length &&
            commonLen < t.scopes.length &&
            activeScopes[commonLen].id === t.scopes[commonLen].id
          ) {
            commonLen++;
          }
          await closeScopesDownTo(commonLen);

          let scopeBeforeAllErr: unknown = null;
          for (let i = 0; i < commonLen; i++) {
            if (failedScopeErrors.has(t.scopes[i].id)) {
              scopeBeforeAllErr = failedScopeErrors.get(t.scopes[i].id);
              break;
            }
          }

          for (let i = commonLen; i < t.scopes.length; i++) {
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
            const errMsg =
              scopeBeforeAllErr instanceof Error
                ? scopeBeforeAllErr.message
                : String(scopeBeforeAllErr);
            emitEvent({
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'failed',
              durationMs: 0,
              errorMessage: errMsg,
              telemetryEvents: [],
            });
            continue;
          }

          const maxAttempts = 1 + (job.retries ?? config.retries ?? 0);
          let finalEvent: TestResultEvent | null = null;

          for (let attempt = 0; attempt < maxAttempts; attempt++) {
            const started = Date.now();
            const slugParts = [path.basename(absFile, '.ts'), ...t.titlePath, projectName];
            if (attempt > 0) slugParts.push(`retry${attempt}`);
            const outputDir = path.join(job.resultsDir, slugify(slugParts));
            const testInfo: TestInfo = {
              title: t.title,
              titlePath: t.titlePath,
              file: absFile,
              line: t.line,
              retry: attempt,
              projectName,
              project: { name: projectName },
              outputDir,
              snapshotPath: (...segments: string[]) =>
                path.join(
                  path.dirname(absFile),
                  useOpts.snapshotDir ?? '__screenshots__',
                  path.basename(absFile),
                  ...segments
                ),
              timeout: t.timeoutMs ?? config.timeout ?? 30_000,
            };
            beginTestAbortScope();
            if (engine === 'webkit' && (useOpts.locale || useOpts.timezoneId) && !warnedWebkitLocale) {
              warnedWebkitLocale = true;
              console.error(
                '[playright] warning: `locale` and `timezoneId` are not emulated by the WebKit engine; ' +
                  'WebKit tests run with the system locale and time zone.'
              );
            }

            const request = new APIRequestContextImpl(useOpts.baseURL, useOpts.extraHTTPHeaders);

            const expectCtx = {
              testInfo,
              engine,
              updateSnapshots: job.updateSnapshots,
              defaultExpectTimeout: config.expect?.timeout ?? 5000,
              snapshotDir: useOpts.snapshotDir ?? '__screenshots__',
              defaultVisualOpts: config.expect?.toMatchScreenshot,
              lastFailedLocator: undefined as string | undefined,
              lastExpected: undefined as string | undefined,
              lastActual: undefined as string | undefined,
              lastDiffPaths: undefined as { expected: string; actual: string; diff?: string } | undefined,
              lastNearMatches: undefined as Array<{ ref_id: number; role: string; name: string }> | undefined,
              softErrors: [] as Error[],
              screenshotSeq: 0,
            };
            setActiveExpectContext(expectCtx);

            let sessionId: string | null = null;
            let context: BrowserContextImpl | null = null;
            let failedErr: unknown = null;
            let skippedDynamic = false;
            let failureSomPath: string | undefined;
            let telemetryEvents: Array<Record<string, unknown>> = [];

            try {
              const leaseResp = await client.send('default', 'lease_test_context', {
                engine,
                viewport: useOpts.viewport
                  ? {
                      width: useOpts.viewport.width,
                      height: useOpts.viewport.height,
                      device_scale_factor: useOpts.deviceScaleFactor ?? 1.0,
                    }
                  : undefined,
                color_scheme: useOpts.colorScheme,
                locale: useOpts.locale,
                timezone_id: useOpts.timezoneId,
                extra_headers: useOpts.extraHTTPHeaders ?? {},
                as_profile: useOpts.as,
              });
              sessionId = (leaseResp.data?.payload as { session_id: string }).session_id;

              const page = new PageImpl(client, job.socketPath, sessionId, {
                baseURL: useOpts.baseURL,
                actionTimeout: useOpts.actionTimeout,
                navigationTimeout: useOpts.navigationTimeout,
                settleMode: useOpts.settleMode,
              });
              context = new BrowserContextImpl(page);

              if (useOpts.storageState !== undefined) {
                const configDir = job.configPath ? path.dirname(job.configPath) : process.cwd();
                const rawState =
                  typeof useOpts.storageState === 'string'
                    ? (JSON.parse(
                        await fs.readFile(path.resolve(configDir, useOpts.storageState), 'utf8')
                      ) as {
                        cookies?: Array<{
                          name: string;
                          value: string;
                          domain?: string;
                          path?: string;
                          expires?: number;
                          httpOnly?: boolean;
                          secure?: boolean;
                          sameSite?: 'Strict' | 'Lax' | 'None';
                        }>;
                        origins?: Array<{
                          origin: string;
                          localStorage: Array<{ name: string; value: string }>;
                        }>;
                      })
                    : useOpts.storageState;
                if (Array.isArray(rawState?.cookies) && rawState.cookies.length > 0) {
                  await context.addCookies(rawState.cookies);
                }
                if (Array.isArray(rawState?.origins) && rawState.origins.length > 0) {
                  const origins = rawState.origins.filter(
                    (o) =>
                      o &&
                      typeof o.origin === 'string' &&
                      Array.isArray(o.localStorage) &&
                      o.localStorage.length > 0
                  );
                  if (origins.length > 0) {
                    await client.send(sessionId, 'context_seed_storage_origins', { origins });
                  }
                }
              }

              const effectiveTimeout = (t.timeoutMs ?? config.timeout ?? 30_000) * (t.slow ? 3 : 1);
              // A `test.slow()` inside the body must not triple it a second time.
              if (t.slow) (testInfo as TestInfo & { __slowApplied?: boolean }).__slowApplied = true;
              const liveContext = context;
              context.request = request;
              await runWithFixtures(
                t,
                { page, context, request, baseURL: useOpts.baseURL },
                testInfo,
                effectiveTimeout,
                (err) => {
                  const ids = new Set<string>([page.sessionId]);
                  for (const p of liveContext.pages()) ids.add((p as PageImpl).sessionId);
                  abortRunningTest(err, [...ids]);
                },
                useOpts as Record<string, unknown>
              );
            } catch (err) {
              if (err instanceof Error && err.message.startsWith('__PR_SKIP__:')) {
                skippedDynamic = true;
              } else {
                failedErr = err;
              }
            } finally {
              setActiveExpectContext(null);
              if (context) {
                try {
                  await context.close();
                } catch {
                  // Best-effort cleanup
                }
              }
            }

            if (!skippedDynamic && expectCtx.softErrors.length > 0) {
              const softSummary = expectCtx.softErrors
                .map((e, i) => `Soft assertion ${i + 1}: ${e.message}`)
                .join('\n');
              if (failedErr === null) {
                failedErr =
                  expectCtx.softErrors.length === 1
                    ? expectCtx.softErrors[0]
                    : new Error(softSummary);
              } else {
                const primaryMsg =
                  failedErr instanceof Error ? failedErr.message : String(failedErr);
                failedErr = new Error(`${primaryMsg}\n${softSummary}`);
              }
            }

            if (sessionId) {
              try {
                if (failedErr && useOpts.screenshot !== 'off') {
                  await fs.mkdir(outputDir, { recursive: true });
                  failureSomPath = path.join(outputDir, 'failure-som.webp');
                }
                const relResp = await client.send(
                  sessionId,
                  'release_test_context',
                  { capture_failure_snap: failureSomPath },
                  { privileged: true }
                );
                telemetryEvents =
                  ((relResp.data?.payload as Array<Record<string, unknown>>) ?? []);
              } catch {
                // Best-effort release if daemon closed session
              }
            }

            const durationMs = Date.now() - started;

            if (skippedDynamic) {
              finalEvent = {
                type: 'test_result',
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: 'skipped',
                durationMs,
                telemetryEvents: [],
              };
              break;
            }

            if (!failedErr) {
              finalEvent = {
                type: 'test_result',
                file: absFile,
                line: t.line,
                title: t.title,
                titlePath: t.titlePath,
                projectName,
                engine,
                status: 'passed',
                durationMs,
                telemetryEvents: [],
              };
              break;
            }

            const errMsg =
              failedErr instanceof Error ? failedErr.message : String(failedErr);
            const rpcErr =
              failedErr instanceof PlayRightRpcError ||
              (typeof failedErr === 'object' &&
                failedErr !== null &&
                (failedErr as { name?: string }).name === 'PlayRightRpcError')
                ? (failedErr as PlayRightRpcError)
                : null;

            finalEvent = {
              type: 'test_result',
              file: absFile,
              line: t.line,
              title: t.title,
              titlePath: t.titlePath,
              projectName,
              engine,
              status: 'failed',
              durationMs,
              errorMessage: errMsg,
              errorLocation: errorLocationInSpec(failedErr, absFile),
              locator: expectCtx.lastFailedLocator,
              expected: expectCtx.lastExpected ?? rpcErr?.expected,
              actual: expectCtx.lastActual ?? rpcErr?.actual,
              nearMatches: expectCtx.lastNearMatches ?? rpcErr?.nearMatches,
              failureSomPath,
              diffPaths: expectCtx.lastDiffPaths,
              telemetryEvents,
            };
            // A baseline written by this attempt would make the retry compare the page with
            // itself and report a pass: the first run must stay failed.
            if (/A snapshot doesn't exist at /.test(errMsg)) break;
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

// Exit explicitly once the results are flushed: a timed-out test may have left timers or
// sockets behind, and they must not keep the worker (and the whole run) alive.
const exitWhenFlushed = (code: number) => {
  process.stdout.write('', () => process.exit(code));
  // Should the runtime never call back, exit anyway.
  const fallback = setTimeout(() => process.exit(code), 2000);
  (fallback as { unref?: () => void }).unref?.();
};

main().then(
  () => exitWhenFlushed(0),
  (err) => {
    console.error(err);
    exitWhenFlushed(1);
  }
);
