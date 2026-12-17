#!/usr/bin/env bash
# Runs the page tests in tests/web (Playwright, every request mocked: no server needed).
#   PLAYWRIGHT_PATH  a playwright package (default: the one `require('playwright')` finds)
#   BROWSER_PATH     a Chromium binary (default: Playwright's own download)
# Usage: scripts/web-tests.sh [name ...]   e.g. scripts/web-tests.sh ice picture
set -uo pipefail
cd "$(dirname "$0")/.."
names=("$@")
[ ${#names[@]} -eq 0 ] && names=($(ls tests/web/*.browser.cjs | xargs -n1 basename | sed 's/\.browser\.cjs$//'))
failed=0
for name in "${names[@]}"; do
  if log=$(timeout 180 node "tests/web/$name.browser.cjs" 2>&1); then
    echo "ok    $name"
  else
    echo "FAIL  $name"; echo "$log" | grep -vE '^\s+at ' | tail -8 | sed 's/^/      /'; failed=1
  fi
done
exit $failed
