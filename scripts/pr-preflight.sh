#!/usr/bin/env bash
# Local pre-flight before opening a pull request.
#
# Checks DCO sign-off, searches for duplicate work, runs formatting and lint,
# and warns about files that have historically caused regressions.
#
# Usage:
#   scripts/pr-preflight.sh [--full] [--no-duplicates] [base-ref]
#
#   --full            also run `cargo test`
#   --no-duplicates   skip the GitHub duplicate search
#   base-ref          comparison base (default: origin/main)
set -euo pipefail

base="${BASE_REF:-origin/main}"
full=0
check_duplicates=1

for arg in "$@"; do
    case "$arg" in
        --full) full=1 ;;
        --no-duplicates) check_duplicates=0 ;;
        -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
        *) base="$arg" ;;
    esac
done

fail=0

if ! git rev-parse --verify --quiet "$base" >/dev/null; then
    echo "error: base ref '$base' not found; pass a valid base-ref" >&2
    exit 2
fi

echo "==> DCO sign-off ($base..HEAD)"
missing=0
while IFS=$'\t' read -r sha subject; do
    [ -z "$sha" ] && continue
    case "$subject" in
        Merge\ *|Revert\ *) continue ;;
    esac
    if ! git log -1 --format='%B' "$sha" | grep -qE '^Signed-off-by: .+<[^>]+>'; then
        echo "    missing sign-off: $sha $subject"
        missing=1
    fi
done < <(git log "$base..HEAD" --format='%H%x09%s')
if [ "$missing" = 1 ]; then
    echo "    fix with: git commit --amend --no-edit --signoff"
    fail=1
fi

if [ "$check_duplicates" = 1 ] && command -v gh >/dev/null 2>&1; then
    echo "==> Duplicate search"
    repo=$(gh repo view --json nameWithOwner --jq .nameWithOwner 2>/dev/null || true)
    if [ -n "$repo" ]; then
        query=$(git log "$base..HEAD" --format='%s' | head -1 \
            | sed -E 's/^[a-z]+(\([^)]*\))?: //; s/\(#[0-9]+\)//g; s/#[0-9]+//g' \
            | xargs || true)
        if [ -n "$query" ]; then
            echo "    $repo: $query"
            gh search issues --repo "$repo" "$query" --limit 5 \
                --json number,title,state,url \
                --jq '.[]|"    #\(.number) [\(.state)] \(.title)"' 2>/dev/null \
                || echo "    (search unavailable)"
        fi
    fi
fi

echo "==> Changed files in regression hotspots"
git diff --name-only "$base"...HEAD \
    | grep -E 'executor/(request|rehydrate|compaction|engine|upstream|persist)\.rs|types/request_response\.rs|types/io/' \
    || echo "    (none)"

echo "==> cargo fmt -- --check"
cargo fmt -- --check || fail=1

echo "==> cargo clippy --all-targets -- -D warnings"
cargo clippy --all-targets -- -D warnings || fail=1

if [ "$full" = 1 ]; then
    echo "==> cargo test"
    cargo test || fail=1
fi

if [ "$fail" -ne 0 ]; then
    echo "preflight: FAILED" >&2
    exit 1
fi
echo "preflight: OK"
