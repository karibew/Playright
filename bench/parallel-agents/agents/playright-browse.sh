#!/bin/sh
# A browsing agent on PlayRight: the same steps as playwright-browse.mjs, through the CLI and the
# shared daemon. Each agent has its own session.
#
# Env: PLAYRIGHT (binary), BASE_URL (default http://127.0.0.1:$PORT), BROWSE_PATHS (comma list,
# default "/"), STEPS (default 10), THINK_MS (default 20000), AGENT_INDEX.
set -eu

bin="${PLAYRIGHT:?set PLAYRIGHT to the binary under test}"
base="${BASE_URL:-http://127.0.0.1:${PORT:?}}"
paths="${BROWSE_PATHS:-/}"
steps="${STEPS:-10}"
think_s=$(awk "BEGIN { print ${THINK_MS:-20000} / 1000 }")
session="bench-browse-${AGENT_INDEX:-0}"

count=$(printf '%s' "$paths" | awk -F, '{ print NF }')
i=0
while [ "$i" -lt "$steps" ]; do
  p=$(printf '%s' "$paths" | cut -d, -f$((i % count + 1)))
  # `open` creates the session on the first step, then navigates it, settles and captures the
  # page (screenshot + refs): the same work as goto + ariaSnapshot + screenshot on Playwright.
  "$bin" --session "$session" --quiet open "$base$p"
  sleep "$think_s"
  i=$((i + 1))
done
"$bin" --session "$session" --quiet sessions close "$session"
