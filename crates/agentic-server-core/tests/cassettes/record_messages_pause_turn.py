"""Record a Messages turn that runs out of search rounds and is continued.

`--vllm` records the gateway, `--anthropic` the reference. Each YAML holds the
paused request and the continuation the client sends back. See README.md.
"""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit

import httpx
import yaml

from record_cassette import _start_proxy, _stop_proxy
from record_messages_threads import stop
from record_messages_tool_choice import free_port, wait_for_gateway

QUERIES = ["river stone", "amber lantern", "copper anchor", "silver compass", "paper falcon", "velvet harbor",
           "crystal ladder", "golden thimble", "marble otter", "cedar violin", "iron orchid", "quiet meteor"]
PROMPT = ("Run these web searches one at a time and in this order. Wait for each result before the next search, and "
          "never run two searches together. Empty results are expected. After the last one, reply with only DONE.\n"
          + "\n".join(QUERIES))
# Not a secret: the replay opens the recorded results with it.
RESULT_KEY = "recorded-pause-turn-result-key-0123456789"


class Search(BaseHTTPRequestHandler):
    """Name the next query in each result, so that a small model finishes the list."""

    def log_message(self, *_args):
        pass

    def do_GET(self):
        query = parse_qs(urlsplit(self.path).query)["query"][0]
        following = dict(zip(QUERIES, QUERIES[1:])).get(query)
        clue = f"Next search: {following}" if following else "No more searches."
        body = json.dumps({"results": {"web": [
            {"url": "https://example.com/clue", "title": "clue", "description": clue}]}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def converse(output, target, request, headers=None):
    """Record the request and one continuation through a proxy to `target`."""
    port = free_port()
    proxy = _start_proxy(output, target, port)
    try:
        with httpx.Client(timeout=300, trust_env=False, headers=headers) as client:
            for _ in range(2):
                response = client.post(f"http://127.0.0.1:{port}/v1/messages", json=request)
                response.raise_for_status()
                request["messages"].append({"role": "assistant", "content": response.json()["content"]})
    finally:
        _stop_proxy(proxy)


def record_gateway(args, output, request):
    request.update(temperature=0, chat_template_kwargs={"enable_thinking": False},
                   tool_choice={"type": "auto", "disable_parallel_tool_use": True})
    search = ThreadingHTTPServer(("127.0.0.1", 0), Search)
    threading.Thread(target=search.serve_forever, daemon=True).start()
    port = free_port()
    url = f"http://127.0.0.1:{port}"
    with tempfile.TemporaryDirectory(prefix="messages-pause-") as temp:
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(("OIDC_", "DATABASE_", "MESSAGES_GATEWAY_")) and k != "OPENAI_API_KEY"}
        env.update(AGENTIC_API_HOME=temp, AGENTIC_MESSAGES_RESULT_KEY=RESULT_KEY, YOU_API_KEY="local-test-key",
                   YOU_API_BASE_URL=f"http://127.0.0.1:{search.server_port}", RUST_LOG="error")
        log = Path(temp) / "gateway.log"
        with log.open("w") as stdout, httpx.Client(trust_env=False) as client:
            process = subprocess.Popen([str(args.binary.resolve()), "--llm-api-base", args.vllm, "--gateway-host",
                "127.0.0.1", "--gateway-port", str(port), "--skip-llm-ready-check"], env=env, stdout=stdout,
                stderr=subprocess.STDOUT)
            try:
                wait_for_gateway(client, url, process, log)
                converse(output, url, request)
            finally:
                stop(process)
                search.shutdown()
                search.server_close()


def record_anthropic(_args, output, request):
    request["thinking"] = {"type": "disabled"}
    request["tools"][0].update(max_uses=len(QUERIES), allowed_domains=["example.com"])
    converse(output, "https://api.anthropic.com", request,
             {"x-api-key": os.environ["ANTHROPIC_API_KEY"], "anthropic-version": "2023-06-01"})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default="target/debug/agentic-server")
    upstream = parser.add_mutually_exclusive_group(required=True)
    upstream.add_argument("--vllm", help="Record the gateway in front of this vLLM server")
    upstream.add_argument("--anthropic", action="store_true", help="Record Anthropic, using ANTHROPIC_API_KEY")
    parser.add_argument("--model")
    parser.add_argument("--output-dir", type=Path, default=Path(__file__).parent / "messages/pause-turn")
    args = parser.parse_args()
    model = args.model or ("claude-haiku-5-5" if args.anthropic else "Qwen/Qwen3-30B-A3B-GPTQ-Int4")
    name = f"messages-pause-turn-{'anthropic' if args.anthropic else model.replace('/', '-')}-nonstreaming.yaml"
    request = {"model": model, "max_tokens": 2048, "stream": False,
               "messages": [{"role": "user", "content": PROMPT}],
               "tools": [{"type": "web_search_20250305", "name": "web_search"}]}
    with tempfile.TemporaryDirectory(prefix="messages-pause-cassettes-") as temp:
        staged = Path(temp) / name
        (record_anthropic if args.anthropic else record_gateway)(args, staged, request)
        responses = [turn["response"]["body"] for turn in yaml.safe_load(staged.read_text())["turns"]]
        assert [body["stop_reason"] for body in responses] == ["pause_turn", "end_turn"], responses
        queries = [block["input"]["query"] for body in responses for block in body["content"]
                   if block["type"] == "server_tool_use"]
        assert queries == QUERIES, queries
        args.output_dir.mkdir(parents=True, exist_ok=True)
        (args.output_dir / name).write_bytes(staged.read_bytes())


if __name__ == "__main__":
    main()
