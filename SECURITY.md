# Security Policy

## Supported Versions

Security fixes are released on the latest minor release of PlayRight (currently `0.7.x`). Older releases are not backported.

| Version | Supported |
| :--- | :--- |
| Latest minor release (currently `0.7.x`) | Yes |
| Older releases | No |

## Reporting a Vulnerability

**Please do not report security vulnerabilities in public GitHub issues or discussions.**

Instead, open a private report through GitHub Security Advisories:

- **Report privately**: https://github.com/karibew/Playright/security/advisories/new

Include as much of the following as you can:
- PlayRight version (`playright --version`) and install method (npm, Homebrew, release tarball, or source)
- Operating system, architecture, and browser engine (`chromium`, `webkit`, or `both`)
- Minimal reproduction steps or proof of concept
- Expected impact (e.g., credential disclosure, local privilege/file boundary bypass, arbitrary code execution)

We aim to acknowledge reports within **3 business days**, keep you updated on investigation and fix progress, and coordinate public disclosure once a patched release is available.

## Security Model & Scope

PlayRight is a local-first browser daemon (`playrightd`), CLI, MCP server, and E2E test runner designed to run under a single local OS user account.

### Security Boundaries In Scope

- **Local daemon & socket permissions**: `playrightd` enforces `umask(0o077)`, a `0700` runtime directory, a `flock` singleton lock, and `0600` permissions on `playrightd.sock`, Auth Vault profiles, and serialized tab checkpoints.
- **Secret handling & redaction**: masking of password/sensitive fields and URL credentials in human CLI output, Failure Capsules, `playright export-test`, and `playright record`.
- **Path & filename sanitization**: validation of session IDs against path traversal and sanitization of browser download `suggestedFilename()` values.
- **Binary & browser downloads**: SHA-256 checksum verification and isolated archive extraction (`python3 -I`) in `playright install` and `playright upgrade`.
- **Shared memory & local dashboard**: `O_CREAT | O_EXCL` POSIX shared memory creation with eager Darwin `shm_unlink` in `playright-webkit`, and token-authenticated loopback access for `playright watch`.

### Known Trust Boundaries (Out of Scope)

- **`extraHTTPHeaders`**: headers configured via `extraHTTPHeaders` are sent to every server the page contacts and are visible to service workers registered by the page (matching Playwright). Do not place production credentials in `extraHTTPHeaders` when testing pages that load untrusted third-party scripts.
- **Explicit raw data commands**: `--json` output, `playright eval` results, locator query values, `request.headers()`, `request.postData()`, and `playright network` intentionally return unredacted data when explicitly requested.
- **Same-UID local attackers**: PlayRight does not attempt to sandbox against another process already running as the same local OS user.
