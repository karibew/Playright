#!/usr/bin/env python3
"""Pinned Linux Playwright WebKit archive hashes.

Playwright publishes no checksum manifest for its patched WebKit builds, so PlayRight pins the
SHA-256 of each Linux platform archive in crates/playright-webkit/src/linux_pins.rs.

  scripts/webkit-pins.py --check
      Stream each pinned Linux WebKit archive and compare its SHA-256 with the pinned hash.
      Exits 1 on any mismatch.

  scripts/webkit-pins.py --update 2420
      Bump the pinned Linux WebKit revision: stream each archive across all 8 Linux platforms,
      then rewrite PINNED_WEBKIT_REVISION, PINNED_WEBKIT_SHA256_REVISION, and all 8 hashes in
      crates/playright-webkit/src/linux_pins.rs.

Archives are hashed while they stream: nothing is written to disk.
"""
import hashlib
import http.client
import os
import pathlib
import re
import sys
from typing import Optional
import urllib.error
import urllib.parse
import urllib.request

PINS_FILE = pathlib.Path(__file__).resolve().parent.parent / "crates/playright-webkit/src/linux_pins.rs"
MAX_ARCHIVE_BYTES = 256 * 1024 * 1024

# Exact platform keys and archive filenames matching Playwright's registry/index.js.
PLATFORM_ARCHIVES = [
    ("ubuntu24.04-x64", "webkit-ubuntu-24.04.zip"),
    ("ubuntu24.04-arm64", "webkit-ubuntu-24.04-arm64.zip"),
    ("ubuntu22.04-x64", "webkit-ubuntu-22.04.zip"),
    ("ubuntu22.04-arm64", "webkit-ubuntu-22.04-arm64.zip"),
    ("debian12-x64", "webkit-debian-12.zip"),
    ("debian12-arm64", "webkit-debian-12-arm64.zip"),
    ("debian13-x64", "webkit-debian-13.zip"),
    ("debian13-arm64", "webkit-debian-13-arm64.zip"),
]
PLATFORMS = [p for p, _ in PLATFORM_ARCHIVES]
ARCHIVE_BY_PLATFORM = dict(PLATFORM_ARCHIVES)

CDN_MIRRORS = [
    "https://cdn.playwright.dev/dbazure/download/playwright",
    "https://playwright.download.prss.microsoft.com/dbazure/download/playwright",
    "https://cdn.playwright.dev",
]

REV_RE = re.compile(r'(pub const PINNED_WEBKIT_REVISION: &str = ")([0-9]+)(";)')
SHA_REV_RE = re.compile(r'(pub const PINNED_WEBKIT_SHA256_REVISION: &str = ")([0-9]+)(";)')
HASH_RE = re.compile(
    r'(\(\s*"(ubuntu24\.04-x64|ubuntu24\.04-arm64|ubuntu22\.04-x64|ubuntu22\.04-arm64'
    r'|debian12-x64|debian12-arm64|debian13-x64|debian13-arm64)",\s*")([0-9a-fA-F]{64})("\s*,?\s*\))'
)


def is_loopback_http_authority(authority: str, hostname: Optional[str]) -> bool:
    if not hostname:
        return False
    lower_auth = authority.lower()
    lower_host = hostname.lower()
    if lower_host == "127.0.0.1":
        return authority == "127.0.0.1" or authority.startswith("127.0.0.1:")
    if lower_host == "localhost":
        return lower_auth == "localhost" or lower_auth.startswith("localhost:")
    if lower_host == "::1":
        return authority == "[::1]" or authority.startswith("[::1]:")
    return False


def validate_url(url: str, *, allow_local_http: bool, is_base_url: bool = False) -> str:
    label = "PLAYRIGHT_WEBKIT_BASE_URL" if is_base_url else "download URL"
    if (
        not url
        or url.startswith("-")
        or any(ord(c) < 0x20 or ord(c) == 0x7F or c.isspace() for c in url)
    ):
        raise ValueError(f"invalid {label} {url!r}: must not be empty or contain whitespace/control characters")
    if "://" not in url:
        raise ValueError(f"invalid {label} {url!r}: missing scheme")
    raw_scheme, rest = url.split("://", 1)
    authority = re.split(r"[/?#]", rest, maxsplit=1)[0]
    if not authority or "@" in authority or "\\" in authority:
        raise ValueError(f"invalid authority in {label} {url!r}: userinfo and backslashes are not allowed")

    parsed = urllib.parse.urlsplit(url)
    scheme = raw_scheme.lower()
    if parsed.scheme.lower() != scheme or parsed.username is not None or parsed.password is not None:
        raise ValueError(f"invalid {label} {url!r}: malformed authority or userinfo")
    try:
        _ = parsed.port
    except ValueError as err:
        raise ValueError(f"invalid port in {label} {url!r}: {err}") from err
    if not parsed.hostname:
        raise ValueError(f"invalid {label} {url!r}: missing host")
    if is_base_url and (parsed.query or parsed.fragment):
        raise ValueError(f"invalid {label} {url!r}: query and fragment are not allowed")

    if scheme == "https":
        return url
    if scheme == "http":
        if allow_local_http and is_loopback_http_authority(authority, parsed.hostname):
            return url
        raise ValueError(
            f"disallowed plaintext http:// {label} {url!r}: only https:// or loopback http:// "
            "(127.0.0.1, localhost, [::1]) is permitted"
        )
    raise ValueError(
        f"disallowed URL scheme {scheme!r} in {label} {url!r}: only https:// "
        "(or loopback http:// on 127.0.0.1, localhost, [::1]) is permitted"
    )


class SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Reject TLS downgrades (https -> non-https) and disallowed redirect URLs."""

    def __init__(self, initial_scheme: str, allow_local_http: bool):
        super().__init__()
        self._initial_scheme = initial_scheme.lower()
        self._allow_local_http = allow_local_http

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        resolved = urllib.parse.urljoin(req.full_url, newurl)
        orig_scheme = (urllib.parse.urlsplit(req.full_url).scheme or self._initial_scheme).lower()
        target_scheme = urllib.parse.urlsplit(resolved).scheme.lower()
        if (self._initial_scheme == "https" or orig_scheme == "https") and target_scheme != "https":
            raise urllib.error.HTTPError(
                resolved,
                code,
                f"refusing TLS downgrade redirect from https to {target_scheme or 'unknown'}",
                headers,
                fp,
            )
        allow_http_target = (
            self._allow_local_http
            and self._initial_scheme == "http"
            and orig_scheme == "http"
        )
        try:
            validate_url(resolved, allow_local_http=allow_http_target)
        except ValueError as err:
            raise urllib.error.HTTPError(
                resolved, code, f"disallowed redirect target: {err}", headers, fp
            ) from err
        return super().redirect_request(req, fp, code, msg, headers, resolved)


def candidate_urls(revision: str, platform: str) -> list[str]:
    filename = ARCHIVE_BY_PLATFORM[platform]
    env_base = os.environ.get("PLAYRIGHT_WEBKIT_BASE_URL", "").strip()
    if env_base:
        validate_url(env_base, allow_local_http=True, is_base_url=True)
        base = env_base.rstrip("/")
        return [f"{base}/builds/webkit/{revision}/{filename}"]
    return [f"{mirror}/builds/webkit/{revision}/{filename}" for mirror in CDN_MIRRORS]


def archive_sha256(revision: str, platform: str) -> str:
    allow_local_http = bool(os.environ.get("PLAYRIGHT_WEBKIT_BASE_URL", "").strip())
    urls = candidate_urls(revision, platform)
    errors = []
    for url in urls:
        validate_url(url, allow_local_http=allow_local_http)
        initial_scheme = urllib.parse.urlsplit(url).scheme.lower()
        opener = urllib.request.build_opener(SafeRedirectHandler(initial_scheme, allow_local_http))
        digest = hashlib.sha256()
        size = 0
        try:
            with opener.open(url, timeout=120) as resp:
                raw_len = resp.headers.get("Content-Length")
                expected_len = None
                if raw_len is not None:
                    try:
                        expected_len = int(raw_len.strip())
                    except ValueError as err:
                        raise RuntimeError(f"invalid Content-Length header {raw_len!r}") from err
                    if expected_len < 0:
                        raise RuntimeError(f"negative Content-Length header {expected_len}")
                    if expected_len > MAX_ARCHIVE_BYTES:
                        raise RuntimeError(
                            f"archive Content-Length {expected_len} exceeds limit ({MAX_ARCHIVE_BYTES} bytes)"
                        )
                while chunk := resp.read(1 << 20):
                    size += len(chunk)
                    if size > MAX_ARCHIVE_BYTES:
                        raise RuntimeError(
                            f"archive stream exceeded limit ({MAX_ARCHIVE_BYTES} bytes)"
                        )
                    digest.update(chunk)
                if expected_len is not None and size != expected_len:
                    raise RuntimeError(
                        f"truncated download ({size} of {expected_len} bytes)"
                    )
            if size == 0:
                raise RuntimeError("empty response body")
            hex_digest = digest.hexdigest()
            print(f"  {platform}: {size} bytes, sha256 {hex_digest}", file=sys.stderr)
            return hex_digest
        except (urllib.error.URLError, http.client.HTTPException, OSError, RuntimeError) as err:
            print(f"  {platform}: mirror {url} failed ({err}), trying next...", file=sys.stderr)
            errors.append(f"{url}: {err}")
    raise RuntimeError(
        f"all mirrors failed for {platform} rev {revision}:\n  " + "\n  ".join(errors)
    )


def pinned(source: str) -> tuple[str, str, dict[str, str]]:
    rev_m = REV_RE.search(source)
    sha_rev_m = SHA_REV_RE.search(source)
    if not rev_m or not sha_rev_m:
        raise RuntimeError(f"could not locate PINNED_WEBKIT_* constants in {PINS_FILE}")
    revision = rev_m.group(2)
    sha_revision = sha_rev_m.group(2)
    hashes = {m.group(2): m.group(3).lower() for m in HASH_RE.finditer(source)}
    return revision, sha_revision, hashes


def check() -> int:
    source = PINS_FILE.read_text(encoding="utf-8")
    revision, sha_revision, hashes = pinned(source)
    problems = []
    if sha_revision != revision:
        problems.append(
            f"hashes are for revision {sha_revision}, the pinned build is {revision}"
        )
    print(f"checking Linux WebKit revision {revision}", file=sys.stderr)
    for platform in PLATFORMS:
        expected = hashes.get(platform)
        if not expected:
            problems.append(f"{platform}: no pinned hash")
            continue
        if expected == "0" * 64:
            problems.append(f"{platform}: placeholder all-zero hash (run --update {revision})")
            continue
        try:
            actual = archive_sha256(revision, platform)
        except RuntimeError as err:
            problems.append(f"{platform}: {err}")
            continue
        if actual != expected:
            problems.append(f"{platform}: pinned {expected}, archive is {actual}")
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    return 1 if problems else 0


def update(revision: str) -> int:
    if not re.fullmatch(r"\d+", revision):
        print(f"error: not a Playwright WebKit revision number: {revision}", file=sys.stderr)
        return 2
    print(f"pinning Linux WebKit revision {revision}", file=sys.stderr)
    new_hashes = {p: archive_sha256(revision, p) for p in PLATFORMS}
    source = PINS_FILE.read_text(encoding="utf-8")

    source, rev_count = REV_RE.subn(
        lambda m: m.group(1) + revision + m.group(3), source, count=1
    )
    source, sha_rev_count = SHA_REV_RE.subn(
        lambda m: m.group(1) + revision + m.group(3), source, count=1
    )
    if rev_count != 1 or sha_rev_count != 1:
        print(
            f"error: failed to update revision constants in {PINS_FILE} "
            f"(rev_count={rev_count}, sha_rev_count={sha_rev_count})",
            file=sys.stderr,
        )
        return 1

    seen = set()

    def replace_hash(match: re.Match) -> str:
        platform = match.group(2)
        seen.add(platform)
        return f"{match.group(1)}{new_hashes[platform]}{match.group(4)}"

    source = HASH_RE.sub(replace_hash, source)
    missing = [p for p in PLATFORMS if p not in seen]
    if missing:
        print(
            f"error: {PINS_FILE} missing PINNED_WEBKIT_SHA256 entries for: {', '.join(missing)}",
            file=sys.stderr,
        )
        return 1

    PINS_FILE.write_text(source, encoding="utf-8")
    print(f"updated {PINS_FILE}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    try:
        if sys.argv[1:] == ["--check"]:
            sys.exit(check())
        if len(sys.argv) == 3 and sys.argv[1] == "--update":
            sys.exit(update(sys.argv[2]))
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        sys.exit(2)
    print(__doc__, file=sys.stderr)
    sys.exit(2)
