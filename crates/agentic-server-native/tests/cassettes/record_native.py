#!/usr/bin/env python3
"""Record live native/HTTP Responses qualification through the shared recording proxy."""

import argparse
import json
from pathlib import Path
import sys
from typing import Any

import httpx
import yaml

CORE_CASSETTES = Path(__file__).resolve().parents[3] / "agentic-server-core/tests/cassettes"
sys.path.insert(0, str(CORE_CASSETTES))
from record_cassette import (  # noqa: E402
    WEATHER_TOOL, _item_request, _observed_turn, _responses_text_from_payload, _start_proxy, _stop_proxy,
)


def record(client: httpx.Client, proxy_url: str, model: str, stream: bool) -> None:
    """Exercise the same Responses contract through native and HTTP inference.

    The smoke runner supplies a local search service; model generation and both parsers are live.
    Send requests through the shared recorder helpers to retain its redaction and wire format.
    """
    def create(input_data: str | list[dict], **settings: Any) -> dict:
        result = _observed_turn(client, proxy_url, {
            "model": model, "input": input_data, "store": True, "stream": stream,
            "temperature": 0, "max_output_tokens": 2048, **settings,
        })
        if result.get("status") != "completed":
            raise RuntimeError(f"native qualification turn did not complete: {result}")
        usage = result["usage"]
        if not (usage["input_tokens"] > 0 and usage["output_tokens"] > 0
                and usage["total_tokens"] == usage["input_tokens"] + usage["output_tokens"]):
            raise RuntimeError(f"invalid generation usage: {usage}")
        return result

    def items(response: dict) -> list[dict]:
        page = _item_request(client, proxy_url, "GET", f"/v1/responses/{response['id']}/input_items",
                             params={"order": "asc", "limit": 100})
        if page["has_more"]:
            raise RuntimeError("qualification history unexpectedly exceeds one page")
        return page["data"]

    def retrieved(response: dict) -> None:
        stored = _item_request(client, proxy_url, "GET", f"/v1/responses/{response['id']}")
        if stored["output"] != response["output"] or stored["usage"] != response["usage"]:
            raise RuntimeError("retrieval changed output or usage")

    parent = create("Remember the marker ORCHID. What is 17 times 19? Think briefly, then answer with the number.")
    if not any(item["type"] == "reasoning" for item in parent["output"]):
        raise RuntimeError("the configured reasoning parser produced no reasoning item")
    retrieved(parent)
    continued = create("What marker did I ask you to remember? Think briefly and repeat it.",
                       previous_response_id=parent["id"])
    history = items(continued)
    if not any(item.get("id") == parent["output"][-1]["id"] for item in history):
        raise RuntimeError("continuation lost the parent's output identity")

    called = create("Call get_weather for Paris exactly once.", tools=[WEATHER_TOOL],
                    tool_choice={"type": "function", "name": "get_weather"})
    call, = (item for item in called["output"] if item["type"] == "function_call")
    if call["name"] != "get_weather" or json.loads(call["arguments"])["city"].casefold() != "paris":
        raise RuntimeError(f"unexpected client tool call: {call}")
    answered = create([{"type": "function_call_output", "call_id": call["call_id"],
                        "output": "Paris is 21 degrees Celsius."},
                       {"role": "user", "content": "What temperature did the tool report? Answer in one sentence."}],
                      previous_response_id=called["id"],
                      tools=[], tool_choice="none", instructions="Briefly report the weather from the tool result.")
    if "21" not in _responses_text_from_payload(answered):
        raise RuntimeError("client tool continuation did not report the tool's temperature")
    history = items(answered)
    for kind in ("function_call", "function_call_output"):
        if not any(item["type"] == kind and item["call_id"] == call["call_id"] for item in history):
            raise RuntimeError(f"continuation lost the {kind}")

    searched = create("Search for the native qualification marker, then quote the marker returned by search.",
                      tools=[{"type": "web_search"}], tool_choice={"type": "web_search"}, max_tool_calls=1)
    if not any(item["type"] == "web_search_call" and item["status"] == "completed"
               for item in searched["output"]):
        raise RuntimeError("gateway did not execute web_search")
    if "SAPPHIRE" not in _responses_text_from_payload(searched):
        raise RuntimeError("gateway continuation did not report the search result's marker")
    retrieved(searched)
    items(searched)

def record_stopping(client: httpx.Client, proxy_url: str, model: str) -> None:
    """Compare the same Qwen tokenizer and greedy generation through both Responses backends."""
    def create(expected: str, **settings: Any) -> dict:
        result = _observed_turn(client, proxy_url, {
            "model": model, "input": "Repeat exactly: alpha beta gamma", "temperature": 0,
            "max_output_tokens": 24, "store": True, **settings,
        })
        if result.get("status") != "completed" or _responses_text_from_payload(result) != expected:
            raise RuntimeError(f"expected {expected!r} for {settings}, got {result}")
        if expected == "":
            message, = result["output"]
            if (message["type"], message["role"], message["status"], message["content"]) != (
                "message", "assistant", "completed", [],
            ):
                raise RuntimeError(f"unexpected immediate-stop message: {message}")
        return result

    def check_continuation(parent: dict) -> None:
        stored = _item_request(client, proxy_url, "GET", f"/v1/responses/{parent['id']}")
        if stored["output"] != parent["output"] or stored["usage"] != parent["usage"]:
            raise RuntimeError("retrieval changed the stopped output or usage")
        child = create("alpha beta gamma", previous_response_id=parent["id"])
        history = _item_request(client, proxy_url, "GET", f"/v1/responses/{child['id']}/input_items")
        if child["previous_response_id"] != parent["id"] or parent["output"][0] not in history["data"]:
            raise RuntimeError("continuation did not retain the stopped message")

    create("alpha beta gamma")
    check_continuation(create("alpha b", stop="eta g", stream=True))
    create("alpha beta ga", stop=["absent", "beta ga"], include_stop_str_in_output=True, stream=True)
    # In the pinned Qwen tokenizer 13440 is the single token " beta".
    create("alpha", stop_token_ids=[13440])
    create("alpha beta", stop_token_ids=[13440], include_stop_str_in_output=True, stream=True)
    immediate = create("", stop="alpha")
    invalid = _item_request(client, proxy_url, "POST", "/v1/responses", expected_status=400,
                            body={"model": model, "input": "hi", "stop_token_ids": [99999999]})
    if invalid["error"].get("param") != "stop_token_ids":
        raise RuntimeError(f"expected the invalid token ID to name its parameter: {invalid}")
    # The default vLLM limit is four. A streaming request must receive the HTTP error before any SSE frame.
    _item_request(client, proxy_url, "POST", "/v1/responses", expected_status=400,
                  body={"model": model, "input": "hi", "stream": True, "stop": ["a", "b", "c", "d", "e"]})
    # 7141 is the first sampled token ("alpha") in the control.
    check_continuation(immediate)
    check_continuation(create("", stop_token_ids=[7141], stream=True))
    # A stateless client sends the returned output verbatim between its two user turns.
    parent = create("", stop="alpha", store=False)
    prompt = {"role": "user", "content": "Repeat exactly: alpha beta gamma"}
    create("alpha beta gamma", input=[prompt, *parent["output"], prompt], store=False)


def record_sampling(client: httpx.Client, proxy_url: str, model: str, backend: str) -> None:
    """Record the sampling values each backend reports. Qwen2.5-0.5B-Instruct's generation config sets 0.7 and 0.8."""
    def check(response: dict, temperature: float, top_p: float) -> dict:
        reported = response["temperature"], response["top_p"]
        if response["status"] != "completed" or reported != (temperature, top_p):
            raise RuntimeError(f"expected {temperature} and {top_p}, got {response}")
        return response

    def create(**settings: Any) -> dict:
        return _observed_turn(client, proxy_url, {
            "model": model, "input": "Reply with the single word hello.", "max_output_tokens": 64, "store": True,
            **settings,
        })

    omitted = check(create(), 0.7, 0.8)
    check(_item_request(client, proxy_url, "GET", f"/v1/responses/{omitted['id']}"), 0.7, 0.8)
    check(create(stream=True), 0.7, 0.8)
    check(create(temperature=0.3), 0.3, 0.8)
    # The engine does not use top_p for greedy decoding. vLLM's HTTP server reports that as 1; the native backend
    # reports the value vLLM resolved before the engine adjusts it.
    check(create(temperature=0), 0, 1 if backend == "http" else 0.8)


SCENARIO_TURNS = {"tools": 10, "stopping": 20, "sampling": 5}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--proxy-port", type=int, default=7070)
    parser.add_argument("--stream", action="store_true")
    parser.add_argument("--scenario", choices=SCENARIO_TURNS, default="tools")
    parser.add_argument("--backend", choices=["http", "native"], help="the gateway's inference backend, for sampling")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.scenario != "tools" and args.stream:
        parser.error(f"the {args.scenario} scenario already exercises both JSON and SSE")
    if args.scenario == "sampling" and args.backend is None:
        parser.error("the sampling scenario needs --backend: the two report different values for temperature 0")
    temporary = args.output.with_suffix(".yaml.tmp")
    proxy = _start_proxy(temporary, args.gateway, args.proxy_port)
    try:
        with httpx.Client(timeout=300) as client:
            proxy_url = f"http://127.0.0.1:{args.proxy_port}"
            if args.scenario == "stopping":
                record_stopping(client, proxy_url, args.model)
            elif args.scenario == "sampling":
                record_sampling(client, proxy_url, args.model, args.backend)
            else:
                record(client, proxy_url, args.model, args.stream)
    finally:
        _stop_proxy(proxy)
    document = yaml.safe_load(temporary.read_text())
    expected_turns = SCENARIO_TURNS[args.scenario]
    if len(document["turns"]) != expected_turns:
        raise RuntimeError(f"expected {expected_turns} captured requests")
    temporary.replace(args.output)


if __name__ == "__main__":
    main()
