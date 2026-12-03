#!/usr/bin/env bash
# Record flat Responses API cassettes with the existing Python recorder.
# RESPONSES_RECORD_SET=all|openai|gateway; RESPONSES_SCENARIO=all|lifecycle|pagination|edge-cases|conversation|replayed-items|tool-items|call-ids|item-id-prefixes|background|background-edges|background-stream|background-store-false.
# RESPONSES_STREAM_MODE=nonstreaming|streaming|both (default: nonstreaming).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CASSETTES_DIR="${RESPONSES_CASSETTES_DIR:-$SCRIPT_DIR/responses}"
RECORD_SET="${RESPONSES_RECORD_SET:-all}"
SCENARIO="${RESPONSES_SCENARIO:-all}"
STREAM_MODE="${RESPONSES_STREAM_MODE:-nonstreaming}"
OPENAI_MODEL="${OPENAI_MODEL:-gpt-4.1}"
GATEWAY_MODEL="${GATEWAY_MODEL:-$OPENAI_MODEL}"
GATEWAY_URL="${GATEWAY_URL:-http://localhost:9000}"
WORKTREE_PYTHON="$SCRIPT_DIR/../../../../.venv/bin/python"
if [[ -x "$WORKTREE_PYTHON" ]]; then
    PYTHON_BIN="${PYTHON_BIN:-$WORKTREE_PYTHON}"
else
    PYTHON_BIN="${PYTHON_BIN:-python3}"
fi

case "$RECORD_SET" in
    all|openai|gateway) ;;
    *) echo "RESPONSES_RECORD_SET must be all, openai, or gateway" >&2; exit 2 ;;
esac
case "$SCENARIO" in
    all|lifecycle|pagination|edge-cases|conversation|replayed-items|tool-items|call-ids|item-id-prefixes|background|background-edges|background-stream|background-store-false) ;;
    *) echo "RESPONSES_SCENARIO must be all, lifecycle, pagination, edge-cases, conversation, replayed-items, tool-items, call-ids, item-id-prefixes, background, background-edges, background-stream, or background-store-false" >&2; exit 2 ;;
esac
case "$STREAM_MODE" in
    nonstreaming|streaming|both) ;;
    *) echo "RESPONSES_STREAM_MODE must be nonstreaming, streaming, or both" >&2; exit 2 ;;
esac
if [[ "$RECORD_SET" != gateway && -z "${OPENAI_API_KEY:-}" ]]; then
    echo "OPENAI_API_KEY is required for OpenAI recordings" >&2
    exit 2
fi
if ! "$PYTHON_BIN" -c 'import click, fastapi, httpx, uvicorn, yaml' 2>/dev/null; then
    echo "Recorder dependencies are missing for $PYTHON_BIN; install recorder-requirements.txt" >&2
    exit 2
fi

mkdir -p "$CASSETTES_DIR"
record() {
    local provider="$1" scenario="$2" model="$3" transport="$4"
    local turns mode destination temporary read_timeout
    read_timeout="${HTTP_READ_TIMEOUT:-300}"
    case "$scenario" in
        lifecycle) turns=19; mode=response-lifecycle ;;
        pagination) turns=16; mode=response-pagination ;;
        edge-cases) turns=23; mode=response-edge-cases ;;
        conversation) turns=23; mode=response-conversation ;;
        replayed-items) turns=26; mode=response-replayed-items ;;
        tool-items) turns=48; mode=response-tool-items; read_timeout="${HTTP_READ_TIMEOUT:-900}" ;;
        call-ids) turns=17; mode=response-call-ids ;;
        item-id-prefixes) turns=11; mode=response-item-id-prefixes ;;
        background) turns=25; mode=response-background; read_timeout="${HTTP_READ_TIMEOUT:-600}" ;;
        background-edges) turns=33; mode=response-background-edges; read_timeout="${HTTP_READ_TIMEOUT:-600}" ;;
        background-stream) turns=11; mode=response-background-stream ;;
        background-store-false) turns=20; mode=response-background-store-false ;;
    esac
    local suffix="" stream_flag=--no-stream
    if [[ "$transport" == streaming ]]; then suffix="-stream"; stream_flag=--stream; fi
    destination="$CASSETTES_DIR/response-${scenario}${suffix}-${provider}.yaml"
    temporary="${destination}.tmp"
    local backend=()
    if [[ "$provider" == openai ]]; then
        backend=(--openai https://api.openai.com)
    else
        backend=(--gateway "$GATEWAY_URL")
        export GATEWAY_API_KEY="${GATEWAY_API_KEY:-${OPENAI_API_KEY:-}}"
    fi
    echo "Recording $provider/$scenario -> $destination"
    rm -f "$temporary"
    local multi_agent_model="$model"
    if [[ "$provider" == openai ]]; then multi_agent_model="${OPENAI_MULTI_AGENT_MODEL:-gpt-5.6-sol}"; fi
    RESPONSES_MULTI_AGENT_MODEL="$multi_agent_model" "$PYTHON_BIN" "$SCRIPT_DIR/record_cassette.py" \
        --mode items --items-scenario "$mode" --turns "$turns" \
        --http-read-timeout "$read_timeout" \
        --proxy-port "${RECORDER_PROXY_PORT:-7070}" --model "$model" "$stream_flag" "${backend[@]}" --output "$temporary"
    "$PYTHON_BIN" - "$temporary" "$scenario" "$turns" <<'CASSETTE_CHECK'
import sys
from pathlib import Path
from yaml import safe_load

path, scenario, count = Path(sys.argv[1]), sys.argv[2], int(sys.argv[3])
cassette = safe_load(path.read_text())
assert list(cassette) == ["turns"], "cassette must have one flat turns list"
turns = cassette["turns"]
if scenario == "tool-items":
    assert len(turns) >= 5
elif scenario == "call-ids":
    assert 12 <= len(turns) <= count, "conversation follow-ups run only after a successful creation"
elif scenario == "background":
    assert count - 1 <= len(turns) <= count, "a refused continuation of a cancelled response has no input page"
elif scenario == "background-edges":
    assert count - 1 <= len(turns) <= count, "a refused interleaved turn has no input page"
elif scenario == "background-stream":
    assert len(turns) in (count - 5, count), "a refused streamed create has nothing to resume"
elif scenario == "background-store-false":
    assert count - 1 <= len(turns) <= count, "a refused continuation has no child to list"
else:
    assert len(turns) == count
assert [turn["filename"] for turn in turns] == [f"t{i}" for i in range(1, len(turns) + 1)]
for turn in turns:
    assert set(turn) == {"filename", "request", "response"}
    request, response = turn["request"], turn["response"]
    assert {"method", "path", "query_params", "body", "headers"} <= set(request)
    assert {"status_code", "headers"} <= set(response)
    assert "body" in response or "sse" in response
    assert request["path"].startswith(("/v1/responses", "/v1/conversations")), request["path"]
    assert request["headers"].get("authorization", "Bearer ***") == "Bearer ***"
    assert "transport_error" not in response, "upstream transport failed"
    assert isinstance(response["status_code"], int)
first_path = "/v1/conversations" if scenario in ("conversation", "background-store-false") else "/v1/responses"
assert (turns[0]["request"]["method"], turns[0]["request"]["path"]) == ("POST", first_path)
if scenario == "lifecycle":
    assert sum(turn["request"]["method"] == "DELETE" for turn in turns) == 4
    assert sum(turn["request"]["path"].endswith("/input_items") for turn in turns) == 8
elif scenario == "pagination":
    assert sum(turn["request"]["method"] == "POST" for turn in turns) == 3
    assert {"asc", "desc"} <= {turn["request"]["query_params"].get("order") for turn in turns[2:]}
elif scenario == "edge-cases":
    assert turns[0]["request"]["body"]["store"] is False
    assert turns[7]["request"]["body"]["previous_response_id"] == "resp_missing"
    assert turns[8]["request"]["body"]["store"] is True
    assert sum(turn["request"]["method"] == "DELETE" for turn in turns) == 4
elif scenario == "conversation":
    assert sum(turn["request"]["method"] == "DELETE" for turn in turns) == 3
    assert any(turn["request"]["body"].get("conversation") for turn in turns)
    assert all(turn["request"]["body"].get("conversation") for turn in turns[-4:])
    assert [turn["request"]["body"]["store"] for turn in turns[-4:]] == [True, True, False, True]
elif scenario == "replayed-items":
    assert sum(turn["request"]["method"] == "POST" for turn in turns) == 15
    assert any(len(turn["request"]["body"].get("input", [])) == 3 for turn in turns[:14])
    resends = [turn["request"]["body"] for turn in turns[14:]
               if turn["request"]["path"] == "/v1/responses" and len(turn["request"]["body"]["input"]) == 3]
    assert [("conversation" in body, body["store"]) for body in resends] == [
        (True, True), (True, False), (False, True), (False, False)]
    assert all(body["input"][1]["type"] == "function_call" and body["input"][1]["id"] for body in resends)
elif scenario in ("background-edges", "background-stream", "background-store-false"):
    cases = [turn["request"]["headers"].get("x-run-id") for turn in turns]
    assert all(cases) and len(set(cases)) == len(cases), "every turn carries its own x-run-id case"
    if scenario == "background-edges":
        assert sum(turn["request"]["method"] == "DELETE" for turn in turns) == 2
    elif scenario == "background-store-false":
        assert cases[:2] == ["conversation/create", "conversation/background"], cases
        assert all(turn["request"]["body"]["store"] is False for turn in turns
                   if turn["request"]["body"] and turn["request"]["body"].get("background"))
    else:
        assert cases[:6] == ["foreground/create", "foreground/get-stream", "foreground/get-resume",
                             "foreground/get-starting-after", "foreground/get-stream-false", "streamed/create"], cases
elif scenario == "background":
    assert turns[0]["request"]["body"]["background"] is True
    assert sum(turn["request"]["path"].endswith("/cancel") for turn in turns) == 6
    assert [turn["request"]["path"] for turn in turns].count("/v1/conversations") == 1
    assert turns[-1]["request"]["body"]["store"] is False
elif scenario == "item-id-prefixes":
    posts = [(turn["request"]["method"], turn["request"]["path"]) for turn in turns]
    assert posts[:5] == [("POST", "/v1/responses")] * 5 and posts[5] == ("POST", "/v1/conversations")
    assert posts[7:] == [("POST", "/v1/responses")] * 4
    stored = {item["id"] for item in turns[6]["response"]["body"]["data"]}
    assert all(turn["request"]["body"]["input"][0]["id"] in stored for turn in turns[7:])
elif scenario == "call-ids":
    cases = [turn["request"]["headers"]["x-run-id"] for turn in turns]
    assert cases[:9] == ["A", "A2", "B", "D", "H", "C0", "C1", "C2", "C3"], cases
    assert {"E0", "F0", "G0"} <= set(cases), cases
    assert all(turn["request"]["body"].get("stream") is not True for turn in turns)
elif scenario == "tool-items":
    created_ids = set()
    first_tools = set()
    for index, turn in enumerate(turns):
        request, response = turn["request"], turn["response"]
        if request["method"] != "POST":
            continue
        body = request["body"]
        if "previous_response_id" not in body and not body.get("multi_agent", {}).get("enabled"):
            assert body["tools"], "tool-enabled requests must preserve declarations"
        assert body["stream"] is False
        if "previous_response_id" in body:
            assert body["previous_response_id"] in created_ids
        else:
            first_tools.update(tool["type"] for tool in body.get("tools", []))
        if response["status_code"] == 200:
            response_id = response["body"]["id"]
            created_ids.add(response_id)
            listing = turns[index + 1]["request"]
            assert listing["method"] == "GET"
            assert listing["path"] == f"/v1/responses/{response_id}/input_items"
    assert first_tools == {"web_search_preview", "mcp", "function", "code_interpreter", "shell", "custom", "tool_search", "namespace"}
print(f"Validated {path.name}: {len(turns)} flat HTTP turns")
CASSETTE_CHECK
    mv "$temporary" "$destination"
}

for provider in openai gateway; do
    if [[ "$RECORD_SET" != all && "$RECORD_SET" != "$provider" ]]; then continue; fi
    if [[ "$provider" == openai ]]; then model="$OPENAI_MODEL"; else model="$GATEWAY_MODEL"; fi
    for scenario in lifecycle pagination edge-cases conversation replayed-items tool-items call-ids item-id-prefixes background background-edges background-stream background-store-false; do
        if [[ "$SCENARIO" != all && "$SCENARIO" != "$scenario" ]]; then continue; fi
        # Source tool scenarios, ID admission probes, and background mode use
        # JSON. Capture them once even when both transports are selected.
        if [[ "$scenario" == tool-items || "$scenario" == call-ids || "$scenario" == item-id-prefixes || "$scenario" == background* ]]; then
            record "$provider" "$scenario" "$model" nonstreaming
            continue
        fi
        for transport in nonstreaming streaming; do
            if [[ "$STREAM_MODE" == both || "$STREAM_MODE" == "$transport" ]]; then
                record "$provider" "$scenario" "$model" "$transport"
            fi
        done
    done
done
