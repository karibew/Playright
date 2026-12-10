#!/usr/bin/env bash
set -euo pipefail

REPO="karibew/Playright"
PREFIX_BIN="${PLAYRIGHT_BIN_DIR:-$HOME/.local/bin}"
RUNTIME_DIR="${PLAYRIGHT_RUNTIME_DIR:-$HOME/.playright}"
SKILLS_DIR="${PLAYRIGHT_SKILLS_DIR:-$HOME/.agents/skills/playright}"
# Claude Code reads skills from its config directory (CLAUDE_CONFIG_DIR, else ~/.claude). Mirror
# the skill there when that directory exists, unless a custom PLAYRIGHT_SKILLS_DIR was given
# (then only an explicit PLAYRIGHT_CLAUDE_SKILLS_DIR is used).
CLAUDE_CONFIG_HOME="${CLAUDE_CONFIG_DIR:-}"
case "$CLAUDE_CONFIG_HOME" in
  *[![:space:]]*) ;;
  *) CLAUDE_CONFIG_HOME="$HOME/.claude" ;;
esac
CLAUDE_SKILLS_DIR="${PLAYRIGHT_CLAUDE_SKILLS_DIR:-}"
if [ -z "$CLAUDE_SKILLS_DIR" ] && [ -z "${PLAYRIGHT_SKILLS_DIR:-}" ] && [ -d "$CLAUDE_CONFIG_HOME" ]; then
  CLAUDE_SKILLS_DIR="$CLAUDE_CONFIG_HOME/skills/playright"
fi

# Without a trailing slash, so that a symlinked directory is seen as a link.
CLAUDE_SKILLS_DIR="${CLAUDE_SKILLS_DIR%/}"

install_skill_file() {
  # $1 = source SKILL.md ; installed atomically into each skills directory
  # The primary skills directory is required: any failure there aborts the install.
  mkdir -p "$SKILLS_DIR"
  SKILL_TMP="$(mktemp "$SKILLS_DIR/SKILL.md.tmp.XXXXXX")"
  cp "$1" "$SKILL_TMP"
  chmod 0644 "$SKILL_TMP"
  mv -f "$SKILL_TMP" "$SKILLS_DIR/SKILL.md"

  # The Claude Code mirror is best-effort: a failure there never breaks the install, and a
  # symlinked SKILL.md or skill directory (a developer pointing at a checkout) is left alone.
  if [ -n "$CLAUDE_SKILLS_DIR" ] && [ ! -L "$CLAUDE_SKILLS_DIR/SKILL.md" ] && [ ! -L "$CLAUDE_SKILLS_DIR" ]; then
    if mkdir -p "$CLAUDE_SKILLS_DIR" 2>/dev/null \
      && SKILL_TMP="$(mktemp "$CLAUDE_SKILLS_DIR/SKILL.md.tmp.XXXXXX" 2>/dev/null)"; then
      if cp "$1" "$SKILL_TMP" && chmod 0644 "$SKILL_TMP" && mv -f "$SKILL_TMP" "$CLAUDE_SKILLS_DIR/SKILL.md"; then
        :
      else
        rm -f "$SKILL_TMP"
        echo "warning: could not update the Claude Code skill in $CLAUDE_SKILLS_DIR" >&2
      fi
    else
      echo "warning: could not update the Claude Code skill in $CLAUDE_SKILLS_DIR" >&2
    fi
  fi
}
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

if [ -n "${BASH_SOURCE[0]:-}" ]; then
  SCRIPT_DIR="$(cd "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
else
  SCRIPT_DIR=""
fi
if [ "$MODE" = "auto" ]; then
  if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/Cargo.toml" ] && [ -d "$SCRIPT_DIR/crates/playright-cli" ]; then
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
  [ -f "$SCRIPT_DIR/packages/test/test.js" ] && cp "$SCRIPT_DIR/packages/test/test.js" "$SDK_STAGE/test.js"
  [ -f "$SCRIPT_DIR/packages/test/test.d.ts" ] && cp "$SCRIPT_DIR/packages/test/test.d.ts" "$SDK_STAGE/test.d.ts"
  if [ -d "$SCRIPT_DIR/packages/test/bin" ]; then
    cp -R "$SCRIPT_DIR/packages/test/bin" "$SDK_STAGE/bin"
    [ -f "$SDK_STAGE/bin/playright.mjs" ] && chmod 0755 "$SDK_STAGE/bin/playright.mjs"
  fi
  cp -R "$SCRIPT_DIR/packages/test/dist" "$SDK_STAGE/dist"
  cp -R "$SCRIPT_DIR/packages/test/src" "$SDK_STAGE/src"
  rm -rf "$RUNTIME_DIR/sdk/test"
  mv "$SDK_STAGE" "$RUNTIME_DIR/sdk/test"

  if [ -f "$SCRIPT_DIR/skills/playright/SKILL.md" ]; then
    install_skill_file "$SCRIPT_DIR/skills/playright/SKILL.md"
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

  gh_token="${GITHUB_TOKEN:-${GH_TOKEN:-}}"
  resolve_gh_asset_url() {
    local asset_name="$1"
    [ -n "$gh_token" ] || return 1
    case "$gh_token" in
      *$'\r'*|*$'\n'*|*'\"'*|*'\\'*) return 1 ;;
    esac
    local api_url
    if [ "$TAG" = "latest" ]; then
      api_url="https://api.github.com/repos/$REPO/releases/latest"
    else
      api_url="https://api.github.com/repos/$REPO/releases/tags/$TAG"
    fi
    local rel_json
    rel_json="$(printf 'header = "Authorization: Bearer %s"\n' "$gh_token" | curl -q -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --config - -H "Accept: application/vnd.github+json" -- "$api_url")" || return 1
    if command -v python3 >/dev/null 2>&1; then
      printf '%s' "$rel_json" | python3 -c 'import json,sys; d=json.load(sys.stdin); name=sys.argv[1]; u=next((a.get("url","") for a in d.get("assets",[]) if a.get("name")==name),""); print(u) if u.startswith("https://") else sys.exit(1)' "$asset_name"
    elif command -v node >/dev/null 2>&1; then
      printf '%s' "$rel_json" | node -e 'const fs=require("fs"); const d=JSON.parse(fs.readFileSync(0,"utf8")); const name=process.argv[1]; const u=(d.assets||[]).find(a=>a&&a.name===name)?.url||""; if(!u.startsWith("https://")) process.exit(1); console.log(u);' "$asset_name"
    else
      return 1
    fi
  }

  download_release_file() {
    local direct_url="$1"
    local asset_name="$2"
    local dest="$3"
    if curl -q -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 -- "$direct_url" -o "$dest" 2>/dev/null; then
      return 0
    fi
    local asset_api_url
    asset_api_url="$(resolve_gh_asset_url "$asset_name")" || return 1
    printf 'header = "Authorization: Bearer %s"\n' "$gh_token" | curl -q -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --config - -H "Accept: application/octet-stream" -o "$dest" -- "$asset_api_url"
  }

  ARCHIVE="playright-${TARGET}.tar.gz"
  if ! download_release_file "${BASE_URL}/SHA256SUMS" "SHA256SUMS" "$TMP_DIR/SHA256SUMS"; then
    echo "Failed to download ${BASE_URL}/SHA256SUMS for integrity verification" >&2
    exit 1
  fi
  EXPECTED_SHA="$(awk -v f="$ARCHIVE" '{ gsub(/\r$/, ""); if (/^#/) next; name=$2; sub(/^\*/, "", name); if (name==f) { print tolower($1); exit } }' "$TMP_DIR/SHA256SUMS")"
  if [[ ! "$EXPECTED_SHA" =~ ^[0-9a-f]{64}$ ]]; then
    echo "Missing or invalid SHA256SUMS entry for $ARCHIVE" >&2
    exit 1
  fi

  echo "[playright] Downloading ${BASE_URL}/${ARCHIVE}..."
  if ! download_release_file "${BASE_URL}/${ARCHIVE}" "$ARCHIVE" "$TMP_DIR/$ARCHIVE"; then
    echo "Failed to download ${BASE_URL}/${ARCHIVE}" >&2
    exit 1
  fi
  if command -v shasum >/dev/null 2>&1; then
    ACTUAL_SHA="$(shasum -a 256 "$TMP_DIR/$ARCHIVE" | awk '{print tolower($1)}')"
  else
    ACTUAL_SHA="$(sha256sum "$TMP_DIR/$ARCHIVE" | awk '{print tolower($1)}')"
  fi
  if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
    echo "Checksum verification failed for $ARCHIVE" >&2
    exit 1
  fi

  if ! tar -tvzf "$TMP_DIR/$ARCHIVE" > "$TMP_DIR/tar.type.list"; then
    echo "Failed listing archive $ARCHIVE" >&2
    exit 1
  fi
  BAD_TAR_TYPE="$(awk '/^$/ { next } !/^[d-]/ { print; exit }' "$TMP_DIR/tar.type.list")"
  if [ -n "$BAD_TAR_TYPE" ]; then
    echo "Unsafe tar archive member type rejected: $BAD_TAR_TYPE" >&2
    exit 1
  fi
  if ! tar -tzf "$TMP_DIR/$ARCHIVE" > "$TMP_DIR/tar.path.list"; then
    echo "Failed reading archive paths for $ARCHIVE" >&2
    exit 1
  fi
  BAD_TAR_ENTRY="$(awk '{ gsub(/\r$/, ""); p=$0; while (sub(/^\.\//, "", p)) {} if (p == "" || p == ".") next; if (p ~ /^\// || p ~ /(^|\/)\.\.(\/|$)/) { print; exit } }' "$TMP_DIR/tar.path.list")"
  if [ -n "$BAD_TAR_ENTRY" ]; then
    echo "Unsafe tar archive entry rejected: $BAD_TAR_ENTRY" >&2
    exit 1
  fi

  EXTRACT_DIR="$TMP_DIR/extract"
  mkdir -p "$EXTRACT_DIR"
  tar -xzf "$TMP_DIR/$ARCHIVE" -C "$EXTRACT_DIR" --no-same-owner --no-same-permissions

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
    install_skill_file "$EXTRACT_DIR/skills/playright/SKILL.md"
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
if [ -n "$CLAUDE_SKILLS_DIR" ] && [ -f "$CLAUDE_SKILLS_DIR/SKILL.md" ]; then
  echo "  skill:  $CLAUDE_SKILLS_DIR/SKILL.md (Claude Code)"
fi
case ":$PATH:" in
  *":$PREFIX_BIN:"*) ;;
  *)
    echo ""
    echo "Add $PREFIX_BIN to your PATH:"
    echo "  export PATH=\"$PREFIX_BIN:\$PATH\""
    ;;
esac
