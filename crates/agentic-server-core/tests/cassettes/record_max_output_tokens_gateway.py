"""Record how the gateway shares max_output_tokens between the rounds of one response, in front of a real vLLM.

The model calls an MCP tool once and then answers, so vLLM serves two rounds. Two of the repository's recorder proxies
capture each request: one between the client and the gateway (max-output-tokens-<leg>-gateway-<model>), and one between
the gateway and vLLM (max-output-tokens-<leg>-gateway-upstream-<model>). The legs, JSON only:

  control    limit 1024: both rounds finish. Its usage sets the limits below. Written to --control-dir, not committed.
  limited    the limit ends inside the second round.
  exhausted  the limit is what the round with the tool call takes, so no second round may follow.

Usage from the repository root, with vLLM serving a model that calls tools, for example

  vllm serve Qwen/Qwen3-0.6B --max-model-len 16384 --enable-auto-tool-choice --tool-call-parser hermes --reasoning-parser qwen3
  cargo build -p agentic-server --bin agentic-server
  python crates/agentic-server-core/tests/cassettes/record_max_output_tokens_gateway.py \
    --gateway-binary target/debug/agentic-server --vllm http://localhost:8000 --model Qwen/Qwen3-0.6B
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import httpx
import yaml

from record_cassette import _start_proxy, _stop_proxy
from record_messages_tool_choice import free_port, wait_for_gateway

HERE = Path(__file__).resolve().parent
PROMPT = (
    'Call microsoft_docs_search exactly once, with the query "Azure Functions". '
    "After you have its result, write the numbers from 1 to 80, one per line."
)


def record(args, leg, limit, output_dir):
    """Record one leg and return vLLM's output tokens, by round."""
    slug = args.model.replace("/", "-")
    client_file = output_dir / f"max-output-tokens-{leg}-gateway-{slug}-nonstreaming.yaml"
    upstream_file = output_dir / f"max-output-tokens-{leg}-gateway-upstream-{slug}-nonstreaming.yaml"
    upstream_port, gateway_port = free_port(), free_port()
    proxy = _start_proxy(upstream_file, args.vllm.rstrip("/"), upstream_port)
    try:
        with tempfile.TemporaryDirectory(prefix="max-output-tokens-") as directory:
            env = {name: value for name, value in os.environ.items()
                   if not name.startswith(("OIDC_", "DATABASE_", "OPENAI_"))}
            env.update(AGENTIC_API_HOME=directory, AGENTIC_MCP_ALLOWED_HOSTS="learn.microsoft.com")
            log = Path(directory) / "gateway.log"
            url = f"http://127.0.0.1:{gateway_port}"
            with log.open("w") as stdout:
                gateway = subprocess.Popen(
                    [str(args.gateway_binary), "--llm-api-base", f"http://127.0.0.1:{upstream_port}", "--gateway-host",
                     "127.0.0.1", "--gateway-port", str(gateway_port), "--skip-llm-ready-check"],
                    env=env, stdout=stdout, stderr=subprocess.STDOUT)
                try:
                    with httpx.Client() as client:
                        wait_for_gateway(client, url, gateway, log)
                    subprocess.run(
                        [sys.executable, str(HERE / "record_cassette.py"), "--mode", "responses", "--turns", "1",
                         "--no-stream", "--model", args.model, "--gateway", url,
                         "--tools", str(HERE / "max_output_tokens/tools-mcp.json"), "--tool-choice", "auto",
                         "--max-output-tokens", str(limit), "--request-overrides", '{"temperature": 0}',
                         "--proxy-port", str(free_port()), "--output", str(client_file)],
                        input=PROMPT + "\n", text=True, env=env, check=True)
                finally:
                    gateway.terminate()
                    gateway.wait(20)
    finally:
        _stop_proxy(proxy)
    rounds = yaml.safe_load(upstream_file.read_text())["turns"]
    return [turn["response"]["body"]["usage"]["output_tokens"] for turn in rounds]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gateway-binary", type=Path, required=True)
    parser.add_argument("--vllm", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--output-dir", type=Path, default=HERE / "max_output_tokens")
    parser.add_argument("--control-dir", type=Path, default=Path(tempfile.gettempdir()))
    args = parser.parse_args()

    tool_round, *answer_rounds = record(args, "control", 1024, args.control_dir)
    if len(answer_rounds) != 1:
        raise SystemExit(f"expected one tool call and one answer, got {1 + len(answer_rounds)} rounds")
    record(args, "limited", tool_round + min(answer_rounds[0] // 2, 60), args.output_dir)
    record(args, "exhausted", tool_round, args.output_dir)


if __name__ == "__main__":
    main()
