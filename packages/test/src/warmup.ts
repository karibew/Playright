const cachedBrowserVersions = new Map<string, string>();

export function setCachedBrowserVersion(engine: string, version: string | null | undefined): void {
  if (typeof version === 'string' && version.trim().length > 0) {
    cachedBrowserVersions.set(engine, version.trim());
  }
}

export function getCachedBrowserVersion(engine: string): string {
  return cachedBrowserVersions.get(engine) ?? '';
}

/** The part of the daemon client the warm-up uses. */
export interface WarmupClient {
  send(
    sessionId: string,
    command: string,
    args: Record<string, unknown>,
    options?: { privileged?: boolean }
  ): Promise<{ data?: { payload?: unknown } }>;
}

/**
 * Leases and releases one test context so the engine is running before the first test needs it.
 * Resolves `'ready'` only when a session was leased and released cleanly, `'stalled'` when the
 * daemon has not answered within `boundMs` (the caller carries on: the test's own lease fails
 * through the normal timeout and retry path), and `'failed'` if the lease/release errored or
 * returned no session id (the test body's own lease reports the error).
 */
export async function warmEngine(
  client: WarmupClient,
  engine: string,
  boundMs: number
): Promise<'ready' | 'failed' | 'stalled'> {
  const warm = (async () => {
    try {
      const resp = await client.send('default', 'lease_test_context', { engine }, { privileged: true });
      const payload = resp.data?.payload as { session_id?: string; browser_version?: string } | undefined;
      if (payload?.browser_version) {
        setCachedBrowserVersion(engine, payload.browser_version);
      }
      const sid = payload?.session_id;
      if (!sid) return 'failed' as const;
      await client.send(sid, 'release_test_context', {}, { privileged: true });
      return 'ready' as const;
    } catch {
      // Let the test body's own fixture lease report any engine launch failure.
      return 'failed' as const;
    }
  })();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const stalled = new Promise<'stalled'>((resolve) => {
    timer = setTimeout(() => resolve('stalled'), boundMs);
  });
  try {
    return await Promise.race([warm, stalled]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}
