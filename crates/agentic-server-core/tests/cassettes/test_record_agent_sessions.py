"""Grouping must retain captured traffic when a focused scenario is refreshed."""

import copy
import json

import httpx

import pytest
import yaml

from record_agent_sessions import PATH, STORES, history_pages, history_retrieval, history_stores, save_scenario
from record_cassette import _append_turn


def capture(marker):
    return {"turns": [{
        "filename": "t1",
        "request": {"headers": {"x-run-id": "create"}, "body": {"input": marker}},
        "response": {"status_code": 201, "sse": [f"data: {marker}", ""]},
    }]}


def test_refresh_keeps_other_scenarios_and_wire_payloads(tmp_path):
    output = tmp_path / "sessions-tools-openai.yaml"
    mcp = capture("mcp")
    original = copy.deepcopy(mcp)
    save_scenario(output, "mcp", mcp)
    save_scenario(output, "tools", capture("old"))
    save_scenario(output, "tool-error", capture("failure"))
    save_scenario(output, "tools", capture("replacement"))
    turns = yaml.safe_load(output.read_text())["turns"]
    assert [turn["scenario"] for turn in turns] == ["tools", "tool-error", "mcp"]
    assert [turn["filename"] for turn in turns] == ["t1", "t2", "t3"]
    assert turns[0]["response"] == capture("replacement")["turns"][0]["response"]
    assert turns[1]["response"] == capture("failure")["turns"][0]["response"]
    for field in ["request", "response"]:
        assert turns[2][field] == mcp["turns"][0][field]
    assert mcp == original
    assert list(tmp_path.iterdir()) == [output]


def test_in_memory_capture_preserves_send_order_without_writing_files(tmp_path):
    output = tmp_path / "sessions-streaming-gateway.yaml"
    recorded = {"turns": []}
    second = capture("second")["turns"][0]
    second["filename"] = "t2"
    first = capture("first")["turns"][0]
    _append_turn(output, second, ordered=True, capture=recorded)
    _append_turn(output, first, ordered=True, capture=recorded)
    assert recorded["turns"] == [first, second]
    assert not list(tmp_path.iterdir())
    save_scenario(output, "stream", recorded)
    assert list(tmp_path.iterdir()) == [output]
    assert [turn["filename"] for turn in yaml.safe_load(output.read_text())["turns"]] == ["t1", "t2"]


@pytest.mark.parametrize("invalid", [None, {"turns": []}, {"turns": [{"response": {"transport_error": "offline"}}]}])
def test_incomplete_capture_leaves_existing_group_unchanged(tmp_path, invalid):
    output = tmp_path / "sessions-tools-openai.yaml"
    save_scenario(output, "mcp", capture("saved"))
    before = output.read_bytes()
    with pytest.raises(RuntimeError, match="Incomplete capture"):
        save_scenario(output, "mcp", invalid)
    assert output.read_bytes() == before


def test_group_mismatch_is_rejected_before_replacement(tmp_path):
    output = tmp_path / "sessions-tools-openai.yaml"
    save_scenario(output, "mcp", capture("saved"))
    before = output.read_bytes()
    with pytest.raises(ValueError, match="Unexpected or unnamed scenario"):
        save_scenario(output, "history", capture("wrong group"))
    assert output.read_bytes() == before


def test_history_pages_follow_empty_candidate_page():
    pages = []

    def respond(request):
        pages.append(dict(request.url.params))
        if len(pages) == 1:
            return httpx.Response(200, json={"data": [], "has_more": True, "next": "cursor"})
        return httpx.Response(200, json={"data": [{"id": "sess_one"}], "has_more": False, "next": None})

    with httpx.Client(base_url="https://example.org", transport=httpx.MockTransport(respond)) as client:
        history_pages(client, "members", STORES + "/one/sessions", {"sess_one"})
    assert pages == [{"limit": "1"}, {"limit": "1", "page": "cursor"}]


@pytest.mark.parametrize(("items", "reason"), [([], "repeated"), ([{"id": "other"}], "Unrelated")])
def test_history_pages_reject_incomplete_or_foreign_captures(items, reason):
    def respond(_request):
        return httpx.Response(200, json={"data": items, "has_more": True, "next": "same"})

    with httpx.Client(base_url="https://example.org", transport=httpx.MockTransport(respond)) as client:
        with pytest.raises(RuntimeError, match=reason):
            history_pages(client, "stores", STORES, {"ours"})


def test_history_management_cleans_up_only_created_resources_on_error():
    deleted = []

    def respond(request):
        step = request.headers.get("x-run-id")
        if request.method == "DELETE":
            deleted.append(request.url.path)
        if step in ("new-store", "empty-store", "attach"):
            return httpx.Response(200, json={"id": step})
        if step == "original-items":
            return httpx.Response(503)
        return httpx.Response(200, json={"data": [], "has_more": False, "status": "idle"})

    with httpx.Client(base_url="https://example.org", transport=httpx.MockTransport(respond)) as client:
        with pytest.raises(httpx.HTTPStatusError):
            history_stores(client, client, "model")
    assert deleted == [PATH + "/attach", STORES + "/empty-store", STORES + "/new-store"]


def test_history_retrieval_records_continuation_and_delete_before_cleanup():
    steps = []
    turns = 0

    def respond(request):
        nonlocal turns
        step = request.headers.get("x-run-id")
        if step:
            steps.append(step)
        if step == "auto-store":
            return httpx.Response(201, json={"id": "source", "agent": {"tools": [{"type": "history", "store_id": "store"}]}})
        if step == "source-items":
            return httpx.Response(200, json={"data": [{"role": "user", "id": "msg_one"}]})
        if step == "search-read":
            assert json.loads(request.content)["agent"]["tools"] == [{"type": "history", "store_id": "store"}]
            return httpx.Response(201, json={"id": "reader"})
        if request.url.path.endswith("/turns"):
            return httpx.Response(200, json={"data": [{"id": str(turns), "completed_at": 1}]})
        if request.url.path.endswith("/events"):
            turns += 1
            if step == "later":
                assert "msg_one" in request.content.decode()
        if step == "history-mixed-create":
            assert {tool["type"] for tool in json.loads(request.content)["agent"]["tools"]} == {
                "history", "web_search", "function", "mcp"
            }
            return httpx.Response(400)
        if step == "history-multi-agent":
            return httpx.Response(400)
        return httpx.Response(200, json={"data": [], "has_more": False, "status": "idle"})

    with httpx.Client(base_url="https://example.org", transport=httpx.MockTransport(respond)) as client:
        history_retrieval(client, client, "model")
    assert steps.index("later-items") < steps.index("delete-source") < steps.index("deleted-items")
    assert steps[-2:] == ["delete-reader", "delete-auto-store"]
    assert steps.count("delete-source") == 1


def test_missing_history_recordings_fail_closed(tmp_path):
    from validate_agent_history import verify_pair

    with pytest.raises(ValueError, match="Missing recordings: .*openai.*gateway"):
        verify_pair(tmp_path)


def test_history_call_output_must_belong_to_the_same_turn():
    from validate_agent_history import tool_results

    call = {"type": "function_call", "call_id": "exec_one", "turn_id": "t1", "name": "history.search"}
    result = {"type": "function_call_output", "call_id": "exec_one", "turn_id": "t2",
              "status": "completed", "output": [{"text": '{"hits":[]}'}]}
    with pytest.raises(ValueError, match="no output in its turn"):
        list(tool_results([call, result], "history.search"))
    result["turn_id"] = "t1"
    assert list(tool_results([call, result], "history.search")) == [(call, {"hits": []})]
