import fs from 'node:fs/promises';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { setActiveExpectContext } from './expect.ts';
import { DaemonSocketClient, PlayRightRpcError } from './ipc.ts';
import { APIRequestContextImpl, BrowserContextImpl, PageImpl } from './page.ts';
import { resetRegistry, type RegisteredTest, type SuiteRegistry, type TestScopeHooks } from './runner.ts';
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

async function runWithFixtures(
  t: RegisteredTest,
  builtin: Record<string, unknown>,
  testInfo: TestInfo,
  timeoutMs: number
): Promise<void> {
  const keys = Object.keys(t.customFixtures);
  const resolved: Record<string, unknown> = { ...builtin };
  let idx = 0;
  let primaryError: unknown = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let rejectTimeout: ((err: Error) => void) | null = null;
  const timeoutRace = new Promise<never>((_resolve, reject) => {
    rejectTimeout = reject;
  });
  timeoutRace.catch(() => {});

  const armTimer = (ms: number) => {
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
  const g = globalThis as Record<string, unknown>;
  g.__playrightSetActiveTestTimeout = armTimer;

  const invokeNext = async (): Promise<void> => {
    if (idx < keys.length) {
      const k = keys[idx++];
      const def = t.customFixtures[k];
      let used = false;
      try {
        await def(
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
        timeoutRace,
      ]);
    } catch (err) {
      if (primaryError === null) primaryError = err;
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
          if (primaryError === null) primaryError = hookErr;
        }
      }
    }
  };

  try {
    await Promise.race([invokeNext(), timeoutRace]);
  } catch (err) {
    if (primaryError === null) primaryError = err;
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
            };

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

              const effectiveTimeout = t.timeoutMs ?? config.timeout ?? 30_000;
              await runWithFixtures(t, { page, context, request }, testInfo, effectiveTimeout);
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
                const relResp = await client.send(sessionId, 'release_test_context', {
                  capture_failure_snap: failureSomPath,
                });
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
              locator: expectCtx.lastFailedLocator,
              expected: expectCtx.lastExpected ?? rpcErr?.expected,
              actual: expectCtx.lastActual ?? rpcErr?.actual,
              nearMatches: expectCtx.lastNearMatches ?? rpcErr?.nearMatches,
              failureSomPath,
              diffPaths: expectCtx.lastDiffPaths,
              telemetryEvents,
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
