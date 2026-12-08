#!/usr/bin/env bash
set -euo pipefail

REPO="karibew/PlayRight"
PREFIX_BIN="${PLAYRIGHT_BIN_DIR:-$HOME/.local/bin}"
RUNTIME_DIR="${PLAYRIGHT_RUNTIME_DIR:-$HOME/.playright}"
SKILLS_DIR="${PLAYRIGHT_SKILLS_DIR:-$HOME/.agents/skills/playright}"
MODE="auto"
SKIP_BUILD=0

for arg in "$@"; do
  case "$arg" in
    --from-source) MODE="source" ;;
    --binary) MODE="binary" ;;
    --skip-build) SKIP_BUILD=1 ;;
    --help|-h)
      echo "Usage: install.sh [--from-source | --binary] [--skip-build]"
      exit 0
      ;;
  esac
done

install_bin() {
  local src="$1"
  local dst="$2"
  local tmp="${dst}.tmp.$$"
  cp "$src" "$tmp"
  chmod +x "$tmp"
  mv -f "$tmp" "$dst"
}

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)"
if [ "$MODE" = "auto" ]; then
  if [ -f "$SCRIPT_DIR/Cargo.toml" ] && [ -d "$SCRIPT_DIR/crates/playright-cli" ]; then
    MODE="source"
  else
    MODE="binary"
  fi
fi

mkdir -p "$PREFIX_BIN" "$RUNTIME_DIR/sdk" "$SKILLS_DIR"

if [ "$MODE" = "source" ]; then
  echo "[playright] Installing from local checkout ($SCRIPT_DIR)..."
  if [ "$SKIP_BUILD" != "1" ] || ! [ -x "$SCRIPT_DIR/target/release/playright" ]; then
    (cd "$SCRIPT_DIR" && cargo build --release)
  fi
  if [ -f "$SCRIPT_DIR/packages/test/scripts/build.mjs" ]; then
    (cd "$SCRIPT_DIR" && node ./packages/test/scripts/build.mjs)
  fi

  install_bin "$SCRIPT_DIR/target/release/playright" "$PREFIX_BIN/playright"

  if [ "$(uname -s)" = "Darwin" ] && [ -f "$SCRIPT_DIR/target/release/playright-webkit" ]; then
    install_bin "$SCRIPT_DIR/target/release/playright-webkit" "$PREFIX_BIN/playright-webkit"
  fi

  rm -rf "$RUNTIME_DIR/sdk/test"
  mkdir -p "$RUNTIME_DIR/sdk/test"
  cp "$SCRIPT_DIR/packages/test/package.json" "$RUNTIME_DIR/sdk/test/package.json"
  cp -R "$SCRIPT_DIR/packages/test/dist" "$RUNTIME_DIR/sdk/test/dist"
  cp -R "$SCRIPT_DIR/packages/test/src" "$RUNTIME_DIR/sdk/test/src"

  if [ -f "$SCRIPT_DIR/skills/playright/SKILL.md" ]; then
    cp "$SCRIPT_DIR/skills/playright/SKILL.md" "$SKILLS_DIR/SKILL.md"
  fi
else
  OS_RAW="$(uname -s)"
  ARCH_RAW="$(uname -m)"
  case "${OS_RAW}:${ARCH_RAW}" in
    Darwin:arm64) TARGET="aarch64-apple-darwin" ;;
    Darwin:x86_64) TARGET="x86_64-apple-darwin" ;;
    Linux:x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
    Linux:aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
    *)
      echo "Unsupported platform: ${OS_RAW}/${ARCH_RAW}" >&2
      exit 1
      ;;
  esac

  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "$TMP_DIR"' EXIT

  TAG="${PLAYRIGHT_VERSION:-latest}"
  if [ "$TAG" = "latest" ]; then
    BASE_URL="https://github.com/$REPO/releases/latest/download"
  else
    TAG="v${TAG#v}"
    BASE_URL="https://github.com/$REPO/releases/download/$TAG"
  fi

  ARCHIVE="playright-${TARGET}.tar.gz"
  echo "[playright] Downloading ${BASE_URL}/${ARCHIVE}..."
  curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "$TMP_DIR/$ARCHIVE"
  if ! curl -fsSL "${BASE_URL}/SHA256SUMS" -o "$TMP_DIR/SHA256SUMS"; then
    echo "Failed to download ${BASE_URL}/SHA256SUMS for integrity verification" >&2
    exit 1
  fi
  EXPECTED_SHA="$(awk -v f="$ARCHIVE" '{ name=$2; sub(/^\*/, "", name); if (name==f) print $1 }' "$TMP_DIR/SHA256SUMS")"
  if [ -z "$EXPECTED_SHA" ]; then
    echo "Missing SHA256SUMS entry for $ARCHIVE" >&2
    exit 1
  fi
  if command -v shasum >/dev/null 2>&1; then
    ACTUAL_SHA="$(shasum -a 256 "$TMP_DIR/$ARCHIVE" | awk '{print $1}')"
  else
    ACTUAL_SHA="$(sha256sum "$TMP_DIR/$ARCHIVE" | awk '{print $1}')"
  fi
  if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    echo "Checksum verification failed for $ARCHIVE" >&2
    exit 1
  fi

  tar -xzf "$TMP_DIR/$ARCHIVE" -C "$TMP_DIR"
  install_bin "$TMP_DIR/bin/playright" "$PREFIX_BIN/playright"
  if [ -f "$TMP_DIR/bin/playright-webkit" ]; then
    install_bin "$TMP_DIR/bin/playright-webkit" "$PREFIX_BIN/playright-webkit"
  fi
  rm -rf "$RUNTIME_DIR/sdk/test"
  cp -R "$TMP_DIR/sdk/test" "$RUNTIME_DIR/sdk/test"
  if [ -f "$TMP_DIR/skills/playright/SKILL.md" ]; then
    cp "$TMP_DIR/skills/playright/SKILL.md" "$SKILLS_DIR/SKILL.md"
  fi
fi

echo ""
echo "[playright] Installed:"
echo "  binary: $PREFIX_BIN/playright"
if [ -f "$PREFIX_BIN/playright-webkit" ]; then
  echo "  webkit: $PREFIX_BIN/playright-webkit"
fi
echo "  sdk:    $RUNTIME_DIR/sdk/test"
echo "  skill:  $SKILLS_DIR/SKILL.md"
case ":$PATH:" in
  *":$PREFIX_BIN:"*) ;;
  *)
    echo ""
    echo "Add $PREFIX_BIN to your PATH:"
    echo "  export PATH=\"$PREFIX_BIN:\$PATH\""
    ;;
esac
