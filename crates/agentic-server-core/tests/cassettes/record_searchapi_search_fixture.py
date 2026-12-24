#!/usr/bin/env python3
"""Record one live SearchApi ``GET /api/v1/search`` round trip as a replay fixture.

``web_search_searchapi_test.rs`` replays the recording through the gateway's
``web_search`` handler and requires the handler to send exactly the recorded
query parameters, so pass the parameters the gateway sends for the scenario.

The key is read from ``SEARCHAPI_API_KEY``, sent only in the ``Authorization``
header, and never written. Sanitization removes the per-account search
identifiers (``id``, ``html_url`` and ``json_url`` in ``search_metadata``), the
``gsessionid`` of ``google.com/goto`` links, and each result's ``favicon`` and
``link_token`` blobs. Nothing else is changed, and an error response is refused
rather than recorded.

Usage, from the repository root:
    python crates/agentic-server-core/tests/cassettes/record_searchapi_search_fixture.py \
        --param "q=release notes site:rust-lang.org OR site:github.com" \
        --param time_period=last_week --param gl=us --param hl=en --param lr=lang_en \
        --output crates/agentic-server-core/tests/fixtures/searchapi_filtered_search.json
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.parse
import urllib.request
from pathlib import Path

BASE_URL = "https://www.searchapi.io"
SEARCH_PATH = "/api/v1/search"
ACCOUNT_FIELDS = ("id", "html_url", "json_url")
RESULT_BLOBS = ("favicon", "link_token")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--param", action="append", required=True, metavar="NAME=VALUE", help="repeatable")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()

    api_key = os.environ.get("SEARCHAPI_API_KEY")
    if not api_key:
        print("SEARCHAPI_API_KEY must be set", file=sys.stderr)
        return 1

    query = {"engine": "google"} | dict(param.split("=", 1) for param in args.param)
    request = urllib.request.Request(
        f"{BASE_URL}{SEARCH_PATH}?{urllib.parse.urlencode(query)}",
        headers={"Accept": "application/json", "Authorization": f"Bearer {api_key}"},
    )
    with urllib.request.urlopen(request, timeout=90) as response:  # noqa: S310 - fixed https origin
        status = response.status
        body = json.load(response)
    if "error" in body or not body.get("organic_results"):
        print(f"not recorded: {body.get('error', 'no organic_results')}", file=sys.stderr)
        return 1

    for field in ACCOUNT_FIELDS:
        body["search_metadata"].pop(field, None)
    for result in body["organic_results"]:
        for field in RESULT_BLOBS:
            result.pop(field, None)
        result["link"] = re.sub(r"&gsessionid=[^&]*", "", result["link"])
    recording = {
        "request": {"method": "GET", "path": SEARCH_PATH, "query": query},
        "response": {"status": status, "body": body},
    }
    text = json.dumps(recording, indent=2, ensure_ascii=False) + "\n"
    if api_key in text:
        print("not recorded: the response echoes the API key", file=sys.stderr)
        return 1
    args.output.write_text(text, encoding="utf-8")
    print(f"wrote {args.output} ({len(body['organic_results'])} organic results)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
