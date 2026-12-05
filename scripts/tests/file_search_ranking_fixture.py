"""Deterministic query-rewrite and rerank endpoints for the gateway ranking cassette."""

import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Model(BaseHTTPRequestHandler):
    def send_json(self, body, status=200):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/v1/models":
            self.send_json({"object": "list", "data": [{"object": "model", "id": "local-fixture"}]})
        else:
            self.send_json({})

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/v1/chat/completions":
            prompt = request["messages"][0]["content"].lower()
            rewritten = "deployment owner platform" if "deployment owner" in prompt else "release codeword"
            self.send_json({"choices": [{"message": {"content": rewritten}}]})
        elif self.path == "/rerank":
            self.send_json({"results": [
                {"index": index, "relevance_score": 0.9}
                for index, _ in enumerate(request["documents"])
            ]})
        else:
            self.send_json({"error": "unknown route"}, 404)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=19481)
    port = parser.parse_args().port
    with ThreadingHTTPServer(("127.0.0.1", port), Model) as server:
        server.serve_forever()
