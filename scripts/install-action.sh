#!/usr/bin/env bash
set -euo pipefail

REPO="${PLAYRIGHT_ACTION_REPO:-karibew/Playright}"
RAW_VERSION="${PLAYRIGHT_ACTION_VERSION:-latest}"
GH_TOKEN_VAL="${PLAYRIGHT_ACTION_GITHUB_TOKEN:-${GITHUB_TOKEN:-${GH_TOKEN:-}}}"
PREFIX_BIN="${PLAYRIGHT_BIN_DIR:-$HOME/.local/bin}"
RUNTIME_DIR="${PLAYRIGHT_RUNTIME_DIR:-$HOME/.playright}"

CURL_BASE=(curl -q -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --retry 3 --retry-delay 2)

is_safe_token() {
  local tok="$1"
  [ -n "$tok" ] || return 1
  case "$tok" in
    *$'\r'*|*$'\n'*|*'"'*|*'\\'*) return 1 ;;
  esac
  return 0
}

curl_github_api() {
  local url="$1"
  if is_safe_token "$GH_TOKEN_VAL"; then
    printf 'header = "Authorization: Bearer %s"\n' "$GH_TOKEN_VAL" \
      | "${CURL_BASE[@]}" --config - -H "Accept: application/vnd.github+json" -- "$url"
  else
    "${CURL_BASE[@]}" -H "Accept: application/vnd.github+json" -- "$url"
  fi
}

parse_json_tag_name() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("tag_name",""))'
  elif command -v node >/dev/null 2>&1; then
    node -e 'const fs=require("fs"); const d=JSON.parse(fs.readFileSync(0,"utf8")); console.log(d.tag_name||"");'
  elif command -v jq >/dev/null 2>&1; then
    jq -r '.tag_name // empty'
  else
    sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1
  fi
}

resolve_latest_tag() {
  local api_url="https://api.github.com/repos/${REPO}/releases/latest"
  local rel_json=""
  local tag=""

  if rel_json="$(curl_github_api "$api_url" 2>/dev/null)"; then
    tag="$(printf '%s' "$rel_json" | parse_json_tag_name 2>/dev/null || true)"
  fi

  if [ -z "$tag" ]; then
    local effective_url=""
    effective_url="$("${CURL_BASE[@]}" -I -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" 2>/dev/null || true)"
    case "$effective_url" in
      *"/releases/tag/"*)
        tag="${effective_url##*/releases/tag/}"
        tag="${tag%%[?#]*}"
        ;;
    esac
  fi

  if [ -z "$tag" ]; then
    echo "Failed to resolve latest PlayRight release tag from ${REPO}" >&2
    return 1
  fi

  printf '%s\n' "$tag"
}

resolve_gh_asset_url() {
  local tag="$1"
  local asset_name="$2"
  is_safe_token "$GH_TOKEN_VAL" || return 1

  local api_url="https://api.github.com/repos/${REPO}/releases/tags/${tag}"
  local rel_json=""
  rel_json="$(curl_github_api "$api_url")" || return 1

  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$rel_json" | python3 -c 'import json,sys; d=json.load(sys.stdin); name=sys.argv[1]; u=next((a.get("url","") for a in d.get("assets",[]) if a.get("name")==name),""); print(u) if u.startswith("https://") else sys.exit(1)' "$asset_name"
  elif command -v node >/dev/null 2>&1; then
    printf '%s' "$rel_json" | node -e 'const fs=require("fs"); const d=JSON.parse(fs.readFileSync(0,"utf8")); const name=process.argv[1]; const u=(d.assets||[]).find(a=>a&&a.name===name)?.url||""; if(!u.startsWith("https://")) process.exit(1); console.log(u);' "$asset_name"
  elif command -v jq >/dev/null 2>&1; then
    local url=""
    url="$(printf '%s' "$rel_json" | jq -r --arg name "$asset_name" '.assets[]? | select(.name == $name) | .url' | head -n 1)"
    case "$url" in
      https://*) printf '%s\n' "$url" ;;
      *) return 1 ;;
    esac
  else
    return 1
  fi
}

download_release_file() {
  local tag="$1"
  local direct_url="$2"
  local asset_name="$3"
  local dest="$4"

  if "${CURL_BASE[@]}" -- "$direct_url" -o "$dest" 2>/dev/null; then
    return 0
  fi

  local asset_api_url=""
  asset_api_url="$(resolve_gh_asset_url "$tag" "$asset_name")" || return 1
  printf 'header = "Authorization: Bearer %s"\n' "$GH_TOKEN_VAL" \
    | "${CURL_BASE[@]}" --config - -H "Accept: application/octet-stream" -o "$dest" -- "$asset_api_url"
}

compute_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  else
    echo "Neither sha256sum nor shasum is available for checksum verification" >&2
    return 1
  fi
}

install_bin() {
  local src="$1"
  local dst="$2"
  local tmp=""
  tmp="$(mktemp "${dst}.tmp.XXXXXX")"
  cp "$src" "$tmp"
  chmod 0755 "$tmp"
  mv -f "$tmp" "$dst"
}

# 1. Detect platform
OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"
case "${OS_RAW}:${ARCH_RAW}" in
  Darwin:arm64) TARGET="aarch64-apple-darwin" ;;
  Darwin:x86_64) TARGET="x86_64-apple-darwin" ;;
  Linux:x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  *)
    echo "Unsupported platform: ${OS_RAW}/${ARCH_RAW}" >&2
    exit 1
    ;;
esac

# 2. Resolve and validate version tag
if [ -z "$RAW_VERSION" ] || [ "$RAW_VERSION" = "latest" ]; then
  TAG="$(resolve_latest_tag)"
else
  if [[ ! "$RAW_VERSION" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$ ]]; then
    echo "Invalid PlayRight version format: ${RAW_VERSION}" >&2
    exit 1
  fi
  TAG="v${RAW_VERSION#v}"
fi

if [[ ! "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$ ]]; then
  echo "Resolved release tag has unexpected format: ${TAG}" >&2
  exit 1
fi

BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
ARCHIVE="playright-${TARGET}.tar.gz"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

# 3. Download SHA256SUMS and verify archive checksum before extraction
echo "[playright-action] Resolving PlayRight ${TAG} (${TARGET})..."
if ! download_release_file "$TAG" "${BASE_URL}/SHA256SUMS" "SHA256SUMS" "$TMP_DIR/SHA256SUMS"; then
  echo "Failed to download ${BASE_URL}/SHA256SUMS for integrity verification" >&2
  exit 1
fi

EXPECTED_SHA="$(awk -v f="$ARCHIVE" '{ gsub(/\r$/, ""); if (/^#/) next; name=$2; sub(/^\*/, "", name); if (name==f) { print tolower($1); exit } }' "$TMP_DIR/SHA256SUMS")"
if [[ ! "$EXPECTED_SHA" =~ ^[0-9a-f]{64}$ ]]; then
  echo "Missing or invalid SHA256SUMS entry for ${ARCHIVE}" >&2
  exit 1
fi

echo "[playright-action] Downloading ${ARCHIVE}..."
if ! download_release_file "$TAG" "${BASE_URL}/${ARCHIVE}" "$ARCHIVE" "$TMP_DIR/$ARCHIVE"; then
  echo "Failed to download ${BASE_URL}/${ARCHIVE}" >&2
  exit 1
fi

ACTUAL_SHA="$(compute_sha256 "$TMP_DIR/$ARCHIVE")"
if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  echo "Checksum verification failed for ${ARCHIVE}: expected ${EXPECTED_SHA}, got ${ACTUAL_SHA}" >&2
  exit 1
fi
echo "[playright-action] Verified SHA256 (${ACTUAL_SHA})"

# 4. Inspect archive members before extraction (reject symlinks/special files and path traversal)
if ! tar -tvzf "$TMP_DIR/$ARCHIVE" > "$TMP_DIR/tar.type.list"; then
  echo "Failed listing archive ${ARCHIVE}" >&2
  exit 1
fi
BAD_TAR_TYPE="$(awk '/^$/ { next } !/^[d-]/ { print; exit }' "$TMP_DIR/tar.type.list")"
if [ -n "$BAD_TAR_TYPE" ]; then
  echo "Unsafe tar archive member type rejected: ${BAD_TAR_TYPE}" >&2
  exit 1
fi

if ! tar -tzf "$TMP_DIR/$ARCHIVE" > "$TMP_DIR/tar.path.list"; then
  echo "Failed reading archive paths for ${ARCHIVE}" >&2
  exit 1
fi
BAD_TAR_ENTRY="$(awk '{ gsub(/\r$/, ""); p=$0; while (sub(/^\.\//, "", p)) {} if (p == "" || p == ".") next; if (p ~ /^\// || p ~ /(^|\/)\.\.(\/|$)/) { print; exit } }' "$TMP_DIR/tar.path.list")"
if [ -n "$BAD_TAR_ENTRY" ]; then
  echo "Unsafe tar archive entry rejected: ${BAD_TAR_ENTRY}" >&2
  exit 1
fi

# 5. Extract and install binaries + bundled SDK
EXTRACT_DIR="$TMP_DIR/extract"
mkdir -p "$EXTRACT_DIR" "$PREFIX_BIN" "$RUNTIME_DIR/sdk"
chmod 700 "$RUNTIME_DIR"

tar -xzf "$TMP_DIR/$ARCHIVE" -C "$EXTRACT_DIR" --no-same-owner --no-same-permissions

if [ ! -f "$EXTRACT_DIR/bin/playright" ] || [ -L "$EXTRACT_DIR/bin/playright" ]; then
  echo "Release archive missing regular bin/playright" >&2
  exit 1
fi

install_bin "$EXTRACT_DIR/bin/playright" "$PREFIX_BIN/playright"
if [ -f "$EXTRACT_DIR/bin/playright-webkit" ] && [ ! -L "$EXTRACT_DIR/bin/playright-webkit" ]; then
  install_bin "$EXTRACT_DIR/bin/playright-webkit" "$PREFIX_BIN/playright-webkit"
fi

SDK_INSTALLED=""
if [ -d "$EXTRACT_DIR/sdk/test" ] && [ ! -L "$EXTRACT_DIR/sdk/test" ]; then
  SDK_STAGE="$(mktemp -d "$RUNTIME_DIR/sdk/.test.staging.XXXXXX")"
  cp -R "$EXTRACT_DIR/sdk/test/." "$SDK_STAGE/"
  if [ -f "$SDK_STAGE/bin/playright.mjs" ]; then
    chmod 0755 "$SDK_STAGE/bin/playright.mjs"
  fi
  rm -rf "$RUNTIME_DIR/sdk/test"
  mv "$SDK_STAGE" "$RUNTIME_DIR/sdk/test"
  if [ -f "$RUNTIME_DIR/sdk/test/package.json" ]; then
    SDK_INSTALLED="$RUNTIME_DIR/sdk/test"
  fi
fi

# 6. Export PATH, PLAYRIGHT_TEST_PKG_DIR, and action outputs
if [ -n "${GITHUB_PATH:-}" ]; then
  printf '%s\n' "$PREFIX_BIN" >> "$GITHUB_PATH"
fi

if [ -n "$SDK_INSTALLED" ] && [ -n "${GITHUB_ENV:-}" ]; then
  printf 'PLAYRIGHT_TEST_PKG_DIR=%s\n' "$SDK_INSTALLED" >> "$GITHUB_ENV"
fi

if [ -n "${GITHUB_OUTPUT:-}" ]; then
  printf 'version=%s\n' "$TAG" >> "$GITHUB_OUTPUT"
  printf 'binary-path=%s\n' "$PREFIX_BIN/playright" >> "$GITHUB_OUTPUT"
fi

echo "[playright-action] Installed PlayRight ${TAG} to ${PREFIX_BIN}/playright"
