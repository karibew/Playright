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
import urllib.error
import urllib.request

PINS_FILE = pathlib.Path(__file__).resolve().parent.parent / "crates/playright-webkit/src/linux_pins.rs"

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


def candidate_urls(revision: str, platform: str) -> list[str]:
    filename = ARCHIVE_BY_PLATFORM[platform]
    env_base = os.environ.get("PLAYRIGHT_WEBKIT_BASE_URL", "").strip()
    if env_base:
        base = env_base.rstrip("/")
        return [f"{base}/builds/webkit/{revision}/{filename}"]
    return [f"{mirror}/builds/webkit/{revision}/{filename}" for mirror in CDN_MIRRORS]


def archive_sha256(revision: str, platform: str) -> str:
    errors = []
    for url in candidate_urls(revision, platform):
        digest = hashlib.sha256()
        size = 0
        try:
            with urllib.request.urlopen(url, timeout=120) as resp:
                expected_len = resp.headers.get("Content-Length")
                while chunk := resp.read(1 << 20):
                    digest.update(chunk)
                    size += len(chunk)
                if expected_len is not None and size != int(expected_len):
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
    if sys.argv[1:] == ["--check"]:
        sys.exit(check())
    if len(sys.argv) == 3 and sys.argv[1] == "--update":
        sys.exit(update(sys.argv[2]))
    print(__doc__, file=sys.stderr)
    sys.exit(2)
