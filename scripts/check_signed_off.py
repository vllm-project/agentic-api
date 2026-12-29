#!/usr/bin/env python3
"""Reject a commit message that lacks a DCO ``Signed-off-by`` trailer.

Run as a pre-commit ``commit-msg`` hook: pre-commit passes the path to the
commit message file as the first argument. Merge and revert commits created by
git itself are exempt.
"""

from __future__ import annotations

import re
import sys

SIGNOFF = re.compile(r"^Signed-off-by:\s+.+<[^>]+>\s*$", re.MULTILINE)


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print("check_signed_off: expected a commit-message path", file=sys.stderr)
        return 2
    with open(argv[1], encoding="utf-8", errors="replace") as handle:
        message = handle.read()
    stripped = message.lstrip()
    first = stripped.splitlines()[0] if stripped else ""
    if first.startswith(("Merge ", "Revert ")):
        return 0
    if SIGNOFF.search(message):
        return 0
    print(
        "Commit message is missing a DCO sign-off.\n"
        "Create the commit with `git commit -s`, or amend it with\n"
        "`git commit --amend --no-edit --signoff`.",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
