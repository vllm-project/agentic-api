#!/usr/bin/env bash
#
# Renders the computer-use fixture screenshots from catalog.html: one 1024x768
# PNG per page state (closed, open, typed). The PNGs are checked in; rerun this
# only when catalog.html changes, then re-record the computer cassettes.
#
# Usage: CHROME=/path/to/chrome-headless-shell bash render.sh

set -euo pipefail

readonly STATES=(closed open typed)

#######################################
# Prints the headless Chromium binary: $CHROME, else the newest Playwright
# chrome-headless-shell.
# Outputs:
#   The binary path on stdout.
#######################################
find_chrome() {
  if [[ -n "${CHROME:-}" ]]; then
    printf '%s\n' "${CHROME}"
    return
  fi
  local found
  found="$(find "${HOME}/.cache/ms-playwright" -type f -name chrome-headless-shell 2>/dev/null \
    | sort --version-sort | tail --lines=1)"
  if [[ -z "${found}" ]]; then
    echo "ERROR: set CHROME to a headless Chromium binary" >&2
    return 1
  fi
  printf '%s\n' "${found}"
}

main() {
  local dir chrome state
  dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  chrome="$(find_chrome)"
  for state in "${STATES[@]}"; do
    "${chrome}" --headless --no-sandbox --disable-gpu --hide-scrollbars --window-size=1024,768 \
      --screenshot="${dir}/catalog-${state}.png" "file://${dir}/catalog.html?state=${state}" >/dev/null 2>&1
    echo "rendered catalog-${state}.png"
  done
}

main "$@"
