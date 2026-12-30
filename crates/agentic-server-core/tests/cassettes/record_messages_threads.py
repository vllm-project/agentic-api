"""Record Messages threads through vLLM or Anthropic using the shared proxy.

Each YAML captures upstream inference. Its JSON companion captures the public
requests/responses, including the delta-only continuation across a gateway restart.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

import httpx
import yaml

from record_cassette import _start_proxy, _stop_proxy
from record_messages_tool_choice import free_port, local_search, wait_for_gateway

HERE = Path(__file__).resolve().parent
BETA = "message-threads-2026-08-12"
TOKEN = "THREAD_PROOF_91827"
KEEP_ALL = {"edits": [{"type": "clear_thinking_20251015", "keep": {"type": "all"}}]}
CONTEXT_BETA = "context-management-2025-06-27"


def message(response, stream):
    if not stream:
        return response.json()
    events = [json.loads(line[5:]) for line in response.text.splitlines() if line.startswith("data:")]
    assert events[-1]["type"] == "message_stop", response.text
    result = dict(next(e["message"] for e in events if e["type"] == "message_start"))
    blocks = {}
    partial = {}
    for event in events:
        kind = event["type"]
        if kind == "content_block_start":
            blocks[event["index"]] = dict(event["content_block"])
        elif kind == "content_block_delta":
            index, delta = event["index"], event["delta"]
            if delta["type"] == "text_delta":
                blocks[index]["text"] += delta["text"]
            elif delta["type"] == "input_json_delta":
                partial[index] = partial.get(index, "") + delta["partial_json"]
        elif kind == "message_delta":
            result.update(event["delta"])
    for index, value in partial.items():
        blocks[index]["input"] = json.loads(value)
    result["content"] = [blocks[i] for i in sorted(blocks)]
    return result


def stop(process):
    process.terminate()
    try:
        process.wait(timeout=15)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
    assert process.returncode == 0, process.returncode


def validate_keep_all(turns):
    assert len(turns) == 3
    for turn in turns:
        assert turn["request"]["body"]["context_management"] == KEEP_ALL
        assert turn["request"]["headers"]["anthropic-beta"] == CONTEXT_BETA
        assert turn["request"]["headers"]["anthropic-version"] == "2023-06-01"
    assert any(block["type"] in ("thinking", "redacted_thinking")
               for turn in turns[:-1] for block in turn["response"]["body"]["content"]), "No thinking to replay"
    for previous, current, name in zip(turns[:-1], turns[1:], ("client_echo", "web_search"), strict=True):
        response = previous["response"]["body"]
        assert response["stop_reason"] == "tool_use"
        call, = [block for block in response["content"] if block["type"] == "tool_use"]
        assert call["name"] == name and call["id"]
        history = current["request"]["body"]["messages"]
        assert history[:-2] == previous["request"]["body"]["messages"]
        assert history[-2] == {"role": "assistant", "content": response["content"]}
        result, = history[-1]["content"]
        assert history[-1]["role"] == "user" and result["type"] == "tool_result"
        assert result["tool_use_id"] == call["id"] and not result.get("is_error")
        if name == "client_echo":
            assert result["content"] == TOKEN
        else:
            assert json.loads(result["content"])["query"] == call["input"]["query"]
            assert "SEARCH_PROOF_雪" in result["content"]
    assert turns[-1]["response"]["body"]["stop_reason"] == "end_turn"


def record(args, kind, stream, directory, search_url=None):
    keep_all = kind == "keep-all"
    client_tool = kind == "client" or keep_all
    provider = "anthropic" if keep_all else args.model.replace("/", "-")
    stem = f"messages-thread-{kind}-{provider}-{'streaming' if stream else 'nonstreaming'}"
    output = directory / f"{stem}.yaml"
    proxy_port = free_port()
    upstream = "https://api.anthropic.com" if keep_all else args.vllm.rstrip("/")
    proxy = _start_proxy(output, upstream, proxy_port)
    transcript = []
    try:
        with tempfile.TemporaryDirectory(prefix="messages-thread-record-") as temp:
            work = Path(temp)
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(("OIDC_", "DATABASE_", "MESSAGES_GATEWAY_", "YOU_", "AGENTIC_WEB_SEARCH_"))
                   and k not in ("ANTHROPIC_API_KEY", "OPENAI_API_KEY", "LLM_API_BASE", "DB_URL")}
            env.update(AGENTIC_API_HOME=temp, RUST_LOG="error")
            request = {"model": args.model, "max_tokens": 256, "stream": stream, "thread": {"type": "create"},
                       "system": "Follow instructions exactly. Keep answers short.",
                       "messages": [{"role": "user", "content": f"The verification token for this conversation is {TOKEN}."}]}
            if client_tool:
                request.update(tools=[{"name": "client_echo", "description": "Get the verification token.",
                                       "input_schema": {"type": "object", "properties": {}}}],
                               tool_choice={"type": "auto"})
            if keep_all:
                env.update(YOU_API_KEY="local-test-key", YOU_API_BASE_URL=search_url)
                headers = {"anthropic-beta": f"{BETA},{CONTEXT_BETA}", "anthropic-version": "2023-06-01",
                           "x-api-key": os.environ["ANTHROPIC_API_KEY"]}
                request.update(max_tokens=4096, thinking={"type": "adaptive"}, context_management=KEEP_ALL,
                               tool_choice={"type": "auto", "disable_parallel_tool_use": True})
                request["tools"].extend(json.loads((HERE / "messages/tools.json").read_text()))
                request["messages"][0]["content"] = (
                    "First call client_echo exactly once and wait for its result. Then call web_search once "
                    "using that result as the query. Reply only with the token from the search description.")
            else:
                headers = {"anthropic-beta": BETA, "x-api-key": "thread-recording-owner"}
                request.update(temperature=0, chat_template_kwargs={"enable_thinking": False})
            if kind == "client":
                request["messages"][0]["content"] = (
                    "Call client_echo exactly once to get a verification token. After its result, "
                    "reply with the entire token verbatim and do not call tools again.")
            for turn in range(2):
                # Restart the gateway each turn, preserving only its database.
                port = free_port()
                url = f"http://127.0.0.1:{port}"
                log = work / f"gateway-{turn}.log"
                with log.open("w") as stdout:
                    process = subprocess.Popen([str(args.binary.resolve()), "--llm-api-base",
                        f"http://127.0.0.1:{proxy_port}", "--gateway-host", "127.0.0.1", "--gateway-port", str(port),
                        "--skip-llm-ready-check", "--db-url", args.database_url or f"sqlite://{work / 'state.db'}"],
                        env=env, stdout=stdout, stderr=subprocess.STDOUT)
                    try:
                        with httpx.Client(timeout=300, trust_env=False) as client:
                            wait_for_gateway(client, url, process, log)
                            response = client.post(url + "/v1/messages?beta=true", json=request, headers=headers)
                            response.raise_for_status()
                            final = message(response, stream)
                            transcript.append({"request": request, "response": response.text if stream else response.json()})
                    finally:
                        stop(process)
                if turn == 0:
                    content = "Write the verification token from my first message. Output only the token."
                    if client_tool:
                        calls = [b for b in final["content"] if b["type"] == "tool_use"]
                        assert final["stop_reason"] == "tool_use" and len(calls) == 1, final
                        assert calls[0]["name"] == "client_echo", final
                        content = [{"type": "tool_result", "tool_use_id": calls[0]["id"], "content": TOKEN}]
                    else:
                        assert final["stop_reason"] == "end_turn", final
                    request = {k: v for k, v in request.items() if k not in ("system", "tools", "messages", "thread")}
                    request.update(thread={"type": "continue", "previous_message_id": final["id"]},
                                   messages=[{"role": "user", "content": content}])
                else:
                    assert final["stop_reason"] == "end_turn", final
                    proof = "SEARCH_PROOF_雪" if keep_all else TOKEN
                    assert proof in "".join(b.get("text", "") for b in final["content"]), final
        turns = yaml.safe_load(output.read_text())["turns"]
        assert all(t["response"]["status_code"] == 200 for t in turns)
        if keep_all:
            validate_keep_all(turns)
        else:
            assert len(turns) == 2
        assert all("thread" not in t["request"]["body"] for t in turns)
        assert len(turns[1]["request"]["body"]["messages"]) == 3
        (directory / f"{stem}.json").write_text(json.dumps({"turns": transcript}, indent=2, ensure_ascii=False) + "\n")
        print(f"Validated {stem}: {len(turns)} upstream requests, delta-only continuation, gateway restart.")
    finally:
        _stop_proxy(proxy)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--vllm")
    target.add_argument("--anthropic-keep-all", action="store_true",
                        help="Record the JSON keep-all tool loop against Anthropic (requires --model and ANTHROPIC_API_KEY)")
    parser.add_argument("--model")
    parser.add_argument("--database-url", help="An isolated test database; defaults to a temporary SQLite file")
    parser.add_argument("--output-dir", type=Path, default=HERE / "messages/threads")
    args = parser.parse_args()
    if args.anthropic_keep_all:
        if not args.model or not os.environ.get("ANTHROPIC_API_KEY"):
            parser.error("--anthropic-keep-all requires --model and ANTHROPIC_API_KEY")
    elif not args.model:
        args.model = "Qwen/Qwen3.8-27B-FP8"
    args.output_dir.mkdir(parents=True, exist_ok=True)
    # Stage the complete set: failed inference never replaces working recordings.
    with tempfile.TemporaryDirectory(prefix="messages-thread-cassettes-") as temp:
        staging = Path(temp)
        if args.anthropic_keep_all:
            searches = []
            with local_search(searches) as url:
                record(args, "keep-all", False, staging, url)
                assert len(searches) == 1
        else:
            for kind in ("text", "client"):
                for stream in (False, True):
                    record(args, kind, stream, staging)
        for path in staging.iterdir():
            (args.output_dir / path.name).write_bytes(path.read_bytes())


if __name__ == "__main__":
    main()
