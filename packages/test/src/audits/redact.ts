const SENSITIVE_PARAM_RE =
  /^(?:password|passwd|pwd|secret|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|private[_-]?key|token|auth|session[_-]?id|sig|signature)$/i;

/**
 * Redact credentials, sensitive query parameters, and sensitive hash parameters from a URL string
 * before returning it in audit results, logs, or persisted JSON attachments.
 */
export function redactUrl(rawUrl: string): string {
  try {
    const u = new URL(rawUrl);
    if (u.username || u.password) {
      u.username = u.username ? '<redacted>' : '';
      u.password = u.password ? '<redacted>' : '';
    }
    for (const key of Array.from(u.searchParams.keys())) {
      if (SENSITIVE_PARAM_RE.test(key)) {
        u.searchParams.set(key, '<redacted>');
      }
    }
    if (u.hash && u.hash.length > 1) {
      const hashBody = u.hash.slice(1);
      if (hashBody.includes('=')) {
        const hashParams = new URLSearchParams(hashBody);
        let changed = false;
        for (const key of Array.from(hashParams.keys())) {
          if (SENSITIVE_PARAM_RE.test(key)) {
            hashParams.set(key, '<redacted>');
            changed = true;
          }
        }
        if (changed) {
          u.hash = '#' + hashParams.toString();
        }
      }
    }
    return u.toString();
  } catch {
    return rawUrl.split('?')[0].split('#')[0];
  }
}
