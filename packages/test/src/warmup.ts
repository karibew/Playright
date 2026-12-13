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
 * Resolves `'stalled'` when the daemon has not answered within `boundMs` (the caller carries on:
 * the test's own lease fails through the normal timeout and retry path), `'ready'` otherwise. An
 * engine launch error is not reported here either: the test body's own lease reports it.
 */
export async function warmEngine(
  client: WarmupClient,
  engine: string,
  boundMs: number
): Promise<'ready' | 'stalled'> {
  const warm = (async () => {
    try {
      const resp = await client.send('default', 'lease_test_context', { engine }, { privileged: true });
      const sid = (resp.data?.payload as { session_id?: string } | undefined)?.session_id;
      if (sid) {
        await client.send(sid, 'release_test_context', {}, { privileged: true });
      }
    } catch {
      // Let the test body's own fixture lease report any engine launch failure.
    }
    return 'ready' as const;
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
