#!/usr/bin/env python3
"""Record the SerpApi Google Light exchange replayed by web_search_serpapi_test.rs.

Run from the repository root with SERPAPI_API_KEY set:
    python crates/agentic-server-core/tests/cassettes/record_serpapi_search_fixture.py

Keep only the request parameters and response fields used by the replay, never
account metadata or the authenticated URL. Error responses are not recorded.
"""

import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def main():
    key = os.environ.get("SERPAPI_API_KEY")
    if not key:
        sys.exit("SERPAPI_API_KEY must be set")

    path = "/search.json"
    query = {
        "engine": "google_light",
        "q": "The Rust Programming Language site:doc.rust-lang.org",
        "gl": "us",
        "hl": "en",
    }
    params = urllib.parse.urlencode({**query, "api_key": key})
    request = urllib.request.Request(f"https://serpapi.com{path}?{params}", headers={"Accept": "application/json"})
    try:
        with urllib.request.build_opener(NoRedirect()).open(request, timeout=30) as response:
            status = response.status
            body = json.load(response)
    except urllib.error.HTTPError as error:
        sys.exit(f"Not recorded: SerpApi returned HTTP {error.code}")
    except (OSError, ValueError):
        sys.exit("Not recorded: could not read the SerpApi response")
    if "error" in body or not body.get("organic_results"):
        sys.exit("Not recorded: SerpApi did not return organic results")

    results = [
        {field: hit[field] for field in ("position", "title", "link", "snippet", "date") if field in hit}
        for hit in body["organic_results"]
    ]
    fixture = {
        "request": {"method": "GET", "path": path, "query": query},
        "response": {"status": status, "body": {"organic_results": results}},
    }
    text = json.dumps(fixture, indent=2, ensure_ascii=False) + "\n"
    if key in text or urllib.parse.quote_plus(key) in text:
        sys.exit("Not recorded: response echoes the API key")
    output = Path(__file__).resolve().parents[1] / "fixtures" / "serpapi_google_light.json"
    output.write_text(text, encoding="utf-8")
    print(f"Recorded {len(results)} organic results")


if __name__ == "__main__":
    main()
