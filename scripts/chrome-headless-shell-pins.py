#!/usr/bin/env python3
"""Pinned chrome-headless-shell archive hashes (#102).

The Chrome for Testing manifest publishes no checksum, so PlayRight pins the SHA-256 of the
archive of its pinned build, per platform, in crates/playright-cdp/src/launcher.rs.

  scripts/chrome-headless-shell-pins.py --check
      Download each pinned archive and compare it with the pinned hash. The release workflow
      runs this before publishing. Exit 1 on any mismatch.

  scripts/chrome-headless-shell-pins.py --update 161.0.1234.5
      Bump the pinned build: download each archive of that version, then rewrite the pinned
      version, the hash version and the four hashes in launcher.rs. Review the diff, then run
      `cargo test -p playright-cdp --lib launcher`.

Archives are hashed while they stream: nothing is written to disk.
"""
import hashlib
import pathlib
import re
import sys
import urllib.request

LAUNCHER = pathlib.Path(__file__).resolve().parent.parent / "crates/playright-cdp/src/launcher.rs"
PLATFORMS = ["mac-arm64", "mac-x64", "linux64", "linux-arm64"]
URL = "https://storage.googleapis.com/chrome-for-testing-public/{v}/{p}/chrome-headless-shell-{p}.zip"
VERSION_RE = re.compile(r'(pub const PINNED_CHROME_HEADLESS_SHELL_VERSION: &str = ")([0-9.]+)(";)')
SHA_VERSION_RE = re.compile(r'(pub const PINNED_CHROME_HEADLESS_SHELL_SHA256_VERSION: &str = ")([0-9.]+)(";)')
HASH_RE = re.compile(r'\("(mac-arm64|mac-x64|linux64|linux-arm64)", "([0-9a-f]{64})"\)')


def archive_sha256(version: str, platform: str) -> str:
    url = URL.format(v=version, p=platform)
    digest = hashlib.sha256()
    size = 0
    with urllib.request.urlopen(url, timeout=60) as resp:
        while chunk := resp.read(1 << 20):
            digest.update(chunk)
            size += len(chunk)
    print(f"  {platform}: {size} bytes, sha256 {digest.hexdigest()}", file=sys.stderr)
    return digest.hexdigest()


def pinned(source: str):
    version = VERSION_RE.search(source).group(2)
    sha_version = SHA_VERSION_RE.search(source).group(2)
    hashes = dict(HASH_RE.findall(source))
    return version, sha_version, hashes


def check() -> int:
    source = LAUNCHER.read_text()
    version, sha_version, hashes = pinned(source)
    problems = []
    if sha_version != version:
        problems.append(f"hashes are for {sha_version}, the pinned build is {version}")
    print(f"checking chrome-headless-shell {version}", file=sys.stderr)
    for platform in PLATFORMS:
        expected = hashes.get(platform)
        if not expected:
            problems.append(f"{platform}: no pinned hash")
            continue
        actual = archive_sha256(version, platform)
        if actual != expected:
            problems.append(f"{platform}: pinned {expected}, archive is {actual}")
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    return 1 if problems else 0


def update(version: str) -> int:
    if not re.fullmatch(r"\d+\.\d+\.\d+\.\d+", version):
        print(f"error: not a Chrome version: {version}", file=sys.stderr)
        return 2
    print(f"pinning chrome-headless-shell {version}", file=sys.stderr)
    new_hashes = {p: archive_sha256(version, p) for p in PLATFORMS}
    source = LAUNCHER.read_text()
    source = VERSION_RE.sub(lambda m: m.group(1) + version + m.group(3), source, count=1)
    source = SHA_VERSION_RE.sub(lambda m: m.group(1) + version + m.group(3), source, count=1)
    source = HASH_RE.sub(lambda m: f'("{m.group(1)}", "{new_hashes[m.group(1)]}")', source)
    LAUNCHER.write_text(source)
    print(f"updated {LAUNCHER}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--check"]:
        sys.exit(check())
    if len(sys.argv) == 3 and sys.argv[1] == "--update":
        sys.exit(update(sys.argv[2]))
    print(__doc__, file=sys.stderr)
    sys.exit(2)
