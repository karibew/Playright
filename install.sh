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
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: install.sh [--from-source | --binary] [--skip-build]" >&2
      exit 1
      ;;
  esac
done

install_bin() {
  local src="$1"
  local dst="$2"
  local tmp
  tmp="$(mktemp "${dst}.tmp.XXXXXX")"
  cp "$src" "$tmp"
  chmod 0755 "$tmp"
  mv -f "$tmp" "$dst"
}

stop_running_daemon() {
  local bin="$1"
  if [ -x "$bin" ]; then
    PLAYRIGHT_RUNTIME_DIR="$RUNTIME_DIR" "$bin" daemon stop >/dev/null 2>&1 || true
  fi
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
chmod 700 "$RUNTIME_DIR"

if [ "$MODE" = "source" ]; then
  echo "[playright] Installing from local checkout ($SCRIPT_DIR)..."
  if [ "$SKIP_BUILD" != "1" ] || ! [ -x "$SCRIPT_DIR/target/release/playright" ]; then
    (cd "$SCRIPT_DIR" && cargo build --release)
  fi
  if [ -f "$SCRIPT_DIR/packages/test/scripts/build.mjs" ]; then
    (cd "$SCRIPT_DIR" && node ./packages/test/scripts/build.mjs)
  fi

  stop_running_daemon "$PREFIX_BIN/playright"
  install_bin "$SCRIPT_DIR/target/release/playright" "$PREFIX_BIN/playright"

  if [ "$(uname -s)" = "Darwin" ] && [ -f "$SCRIPT_DIR/target/release/playright-webkit" ]; then
    install_bin "$SCRIPT_DIR/target/release/playright-webkit" "$PREFIX_BIN/playright-webkit"
  fi

  SDK_STAGE="$(mktemp -d "$RUNTIME_DIR/sdk/.test.staging.XXXXXX")"
  cp "$SCRIPT_DIR/packages/test/package.json" "$SDK_STAGE/package.json"
  cp -R "$SCRIPT_DIR/packages/test/dist" "$SDK_STAGE/dist"
  cp -R "$SCRIPT_DIR/packages/test/src" "$SDK_STAGE/src"
  rm -rf "$RUNTIME_DIR/sdk/test"
  mv "$SDK_STAGE" "$RUNTIME_DIR/sdk/test"

  if [ -f "$SCRIPT_DIR/skills/playright/SKILL.md" ]; then
    SKILL_TMP="$(mktemp "$SKILLS_DIR/SKILL.md.tmp.XXXXXX")"
    cp "$SCRIPT_DIR/skills/playright/SKILL.md" "$SKILL_TMP"
    chmod 0644 "$SKILL_TMP"
    mv -f "$SKILL_TMP" "$SKILLS_DIR/SKILL.md"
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
  if ! curl -fsSL "${BASE_URL}/SHA256SUMS" -o "$TMP_DIR/SHA256SUMS"; then
    echo "Failed to download ${BASE_URL}/SHA256SUMS for integrity verification" >&2
    exit 1
  fi
  EXPECTED_SHA="$(awk -v f="$ARCHIVE" '{ gsub(/\r$/, ""); if (/^#/) next; name=$2; sub(/^\*/, "", name); if (name==f) { print tolower($1); exit } }' "$TMP_DIR/SHA256SUMS")"
  if [[ ! "$EXPECTED_SHA" =~ ^[0-9a-f]{64}$ ]]; then
    echo "Missing or invalid SHA256SUMS entry for $ARCHIVE" >&2
    exit 1
  fi

  echo "[playright] Downloading ${BASE_URL}/${ARCHIVE}..."
  curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "$TMP_DIR/$ARCHIVE"
  if command -v shasum >/dev/null 2>&1; then
    ACTUAL_SHA="$(shasum -a 256 "$TMP_DIR/$ARCHIVE" | awk '{print tolower($1)}')"
  else
    ACTUAL_SHA="$(sha256sum "$TMP_DIR/$ARCHIVE" | awk '{print tolower($1)}')"
  fi
  if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    echo "Checksum verification failed for $ARCHIVE" >&2
    exit 1
  fi

  if ! tar -tvzf "$TMP_DIR/$ARCHIVE" > "$TMP_DIR/tar.list"; then
    echo "Failed listing archive $ARCHIVE" >&2
    exit 1
  fi
  BAD_TAR_ENTRY="$(awk '/^$/ { next } !/^[d-]/ { print; exit } { p=$NF; sub(/^\.\//, "", p); if (p ~ /^\// || p ~ /(^|\/)\.\.(\/|$)/) { print; exit } }' "$TMP_DIR/tar.list")"
  if [ -n "$BAD_TAR_ENTRY" ]; then
    echo "Unsafe tar archive entry rejected: $BAD_TAR_ENTRY" >&2
    exit 1
  fi

  EXTRACT_DIR="$TMP_DIR/extract"
  mkdir -p "$EXTRACT_DIR"
  tar -xzf "$TMP_DIR/$ARCHIVE" -C "$EXTRACT_DIR"

  if [ ! -f "$EXTRACT_DIR/bin/playright" ] || [ -L "$EXTRACT_DIR/bin/playright" ]; then
    echo "Release archive missing regular bin/playright" >&2
    exit 1
  fi

  stop_running_daemon "$PREFIX_BIN/playright"
  install_bin "$EXTRACT_DIR/bin/playright" "$PREFIX_BIN/playright"
  if [ -f "$EXTRACT_DIR/bin/playright-webkit" ] && [ ! -L "$EXTRACT_DIR/bin/playright-webkit" ]; then
    install_bin "$EXTRACT_DIR/bin/playright-webkit" "$PREFIX_BIN/playright-webkit"
  fi
  if [ -d "$EXTRACT_DIR/sdk/test" ] && [ ! -L "$EXTRACT_DIR/sdk/test" ]; then
    SDK_STAGE="$(mktemp -d "$RUNTIME_DIR/sdk/.test.staging.XXXXXX")"
    cp -R "$EXTRACT_DIR/sdk/test/." "$SDK_STAGE/"
    rm -rf "$RUNTIME_DIR/sdk/test"
    mv "$SDK_STAGE" "$RUNTIME_DIR/sdk/test"
  fi
  if [ -f "$EXTRACT_DIR/skills/playright/SKILL.md" ] && [ ! -L "$EXTRACT_DIR/skills/playright/SKILL.md" ]; then
    SKILL_TMP="$(mktemp "$SKILLS_DIR/SKILL.md.tmp.XXXXXX")"
    cp "$EXTRACT_DIR/skills/playright/SKILL.md" "$SKILL_TMP"
    chmod 0644 "$SKILL_TMP"
    mv -f "$SKILL_TMP" "$SKILLS_DIR/SKILL.md"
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
