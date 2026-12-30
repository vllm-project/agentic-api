"""Grouping must retain captured traffic when a focused scenario is refreshed."""

import copy
import json
from pathlib import Path

import httpx

import pytest
import yaml

from record_agent_sessions import PATH, STORES, history_pages, history_retrieval, history_stores, history_validation, save_scenario, tools
from record_cassette import _append_turn


def test_recorded_memory_parity():
    from validate_agent_memory import verify_pair

    assert verify_pair() == 16
    with pytest.raises(ValueError, match="Child memory SSE delivery differs from OpenAI"):
        verify_pair(include_probes=True)


@pytest.mark.parametrize("scenario", ["tool-errors", "tool-line-ranges", "tool-append", "tool-stream"])
def test_memory_validation_rejects_corrupted_traffic(scenario):
    from validate_agent_memory import DIRECTORY, compare_memory, load

    reference = [turn for turn in load(DIRECTORY, "openai") if turn["scenario"] == scenario]
    compare_memory(reference, reference)
    changed = copy.deepcopy(reference)
    stream = next(turn["response"]["sse"] for turn in changed if turn["response"].get("sse"))
    index = next(index for index, line in enumerate(stream) if line.startswith("data: {")
                 and json.loads(line[6:])["type"] == "agent.session.turn.item.done"
                 and json.loads(line[6:]).get("item", {}).get("name", "").startswith("notes."))
    stream.pop(index)
    with pytest.raises(ValueError, match="lifecycle"):
        compare_memory(reference, changed)


def test_memory_validation_rejects_a_different_tool_error():
    from validate_agent_memory import DIRECTORY, compare_memory, load

    reference = [turn for turn in load(DIRECTORY, "openai") if turn["scenario"] == "tool-errors"]
    changed = copy.deepcopy(reference)
    turn = next(turn for turn in changed if turn["request"]["headers"]["x-run-id"] == "tool-errors/missing/items")
    output = next(item for item in turn["response"]["body"]["data"] if item["type"] == "function_call_output")
    output["error"] = "Incorrect missing-note error"
    with pytest.raises(ValueError, match="tool output differs"):
        compare_memory(reference, changed)


@pytest.mark.parametrize("mutation", ["missing-child-call", "changed-history", "wrong-error"])
def test_multi_agent_memory_validation_rejects_corrupted_traffic(mutation):
    from validate_agent_memory import DIRECTORY, compare_memory, item_pages, load

    reference = [turn for turn in load(DIRECTORY, "openai") if turn["scenario"] == "tool-multi-agent-errors"]
    changed = copy.deepcopy(reference)
    child_pages = [(step, items) for step, items in item_pages(changed) if "-child-" in step]
    if mutation == "missing-child-call":
        for step, items in child_pages:
            if "/initial-" in step:
                items[:] = [item for item in items if item.get("name") != "notes.write_file"]
    elif mutation == "changed-history":
        for step, items in child_pages:
            if "/continued-" in step:
                items[0]["id"] = "changed_item_identity"
    else:
        for _, items in child_pages:
            for item in items:
                if item.get("type") == "function_call_output" and item.get("status") == "failed":
                    item["error"] = "Incorrect delegated tool error"
    with pytest.raises(ValueError):
        compare_memory(reference, changed)


def test_multi_agent_recordings_use_four_complete_provider_pairs():
    from record_agent_sessions import GROUPS, MULTI_AGENT_SCENARIOS

    directory = Path(__file__).parent / "agent_sessions"
    groups = {group: scenarios for group, scenarios in GROUPS.items() if group.startswith("multi-agent-")}
    assert len(groups) == 4
    for provider in ("openai", "gateway"):
        seen = []
        for group, scenarios in groups.items():
            turns = yaml.safe_load((directory / f"sessions-{group}-{provider}.yaml").read_text())["turns"]
            recorded = list(dict.fromkeys(turn["scenario"] for turn in turns))
            assert recorded == list(scenarios)
            assert not any("scenario_failure" in turn for turn in turns)
            seen.extend(recorded)
        assert seen == list(MULTI_AGENT_SCENARIOS)
        assert len(seen) == len(set(seen))
        assert not (directory / f"sessions-multi-agent-{provider}.yaml").exists()


def test_recorded_history_parity_and_separate_multi_agent_probe():
    from validate_agent_history import verify_pair

    directory = Path(__file__).parent / "agent_sessions"
    verify_pair(directory)
    with pytest.raises(ValueError, match="history-multi-agent"):
        verify_pair(directory, include_probes=True)


@pytest.mark.parametrize("scenario", ["history-stores", "history-retrieval"])
def test_live_history_checks_validate_each_scenario_and_reject_corrupted_content(scenario):
    from validate_agent_history import check_history

    capture = yaml.safe_load((Path(__file__).parent / "agent_sessions/sessions-history-stores-gateway.yaml").read_text())
    turns = [turn for turn in capture["turns"] if turn["scenario"] == scenario]
    check_history(turns)
    bodies = {turn["request"]["headers"]["x-run-id"]: turn["response"]["body"] for turn in turns}
    if scenario == "history-stores":
        bodies["retained-items"]["data"] = []
        error = "store deletion changed items"
    else:
        items = bodies["reader-items"]["data"]
        calls = {item["call_id"] for item in items if item.get("name") == "history.read"}
        assert calls
        for item in items:
            if item["type"] == "function_call_output" and item["call_id"] in calls:
                result = json.loads(item["output"][0]["text"])
                result["text"] = "Incorrect source text"
                item["output"][0]["text"] = json.dumps(result)
        error = "reader did not round-trip"
    with pytest.raises(ValueError, match=error):
        check_history(turns)


def capture(marker):
    return {"turns": [{
        "filename": "t1",
        "request": {"headers": {"x-run-id": "create"}, "body": {"input": marker}},
        "response": {"status_code": 201, "sse": [f"data: {marker}", ""]},
    }]}


def test_live_validation_failure_marks_the_saved_capture(monkeypatch, tmp_path):
    import test_agent_history_live as live

    source = yaml.safe_load((Path(__file__).parent / "agent_sessions/sessions-history-stores-gateway.yaml").read_text())
    reference = [turn for turn in source["turns"] if turn["scenario"] == "history-stores"]
    captured = copy.deepcopy(reference)
    retained = next(turn for turn in captured if turn["request"]["headers"]["x-run-id"] == "retained-items")
    retained["response"]["body"]["data"] = []

    def start_proxy(*args, capture):
        capture["turns"] = captured
        return object()

    monkeypatch.setenv("GATEWAY_BASE_URL", "http://unused.invalid")
    monkeypatch.setenv("GATEWAY_MODEL", "unused")
    monkeypatch.delenv("HISTORY_RECORD_DIR", raising=False)
    monkeypatch.setattr(live.recorder, "_start_proxy", start_proxy)
    monkeypatch.setattr(live.recorder, "_stop_proxy", lambda server: None)
    monkeypatch.setattr(live, "run_history_scenario", lambda *args: None)
    with pytest.raises(ValueError, match="store deletion changed items"):
        live.test_live_gateway_history("history-stores", reference, tmp_path)
    saved = yaml.safe_load((tmp_path / "sessions-history-stores-gateway.yaml").read_text())
    assert all("store deletion changed items" in turn["scenario_failure"] for turn in saved["turns"])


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


def test_failed_scenario_preserves_traffic_and_is_cleared_only_by_rerecording(tmp_path):
    output = tmp_path / "sessions-history-stores-openai.yaml"
    save_scenario(output, "history-stores", capture("management"))
    save_scenario(output, "history-multi-agent", capture("accepted"), failure="TimeoutError: unfinished turn")
    turns = yaml.safe_load(output.read_text())["turns"]
    assert "scenario_failure" not in turns[0]
    assert turns[1]["scenario_failure"] == "TimeoutError: unfinished turn"
    assert turns[1]["response"] == capture("accepted")["turns"][0]["response"]
    save_scenario(output, "history-multi-agent", capture("completed"))
    assert all("scenario_failure" not in turn for turn in yaml.safe_load(output.read_text())["turns"])


def test_validation_cleans_up_unexpectedly_accepted_root_bodies():
    created = set()
    deleted = set()

    def respond(request):
        if request.method == "DELETE":
            deleted.add(request.url.path.rsplit("/", 1)[-1])
        if request.method == "POST" and request.url.path == STORES:
            store = "owned-" + str(len(created))
            created.add(store)
            return httpx.Response(200, json={"id": store})
        return httpx.Response(200, json={})

    with httpx.Client(base_url="https://example.org", transport=httpx.MockTransport(respond)) as client:
        history_validation(client, client, "model")
    assert len(created) == 29
    assert created <= deleted
    assert deleted - created == {"histstore_missing"}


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


def test_history_comparison_checks_full_errors_and_keeps_repeated_steps():
    from validate_agent_history import compare_outcomes

    turn = {"scenario": "history-validation", "request": {"headers": {"x-run-id": "invalid"}},
            "response": {"status_code": 400, "body": {"error": {
                "code": "invalid_type", "type": "invalid_request_error", "message": "Expected string", "param": "name",
            }}}}
    changed = copy.deepcopy(turn)
    changed["response"]["body"]["error"]["param"] = None
    errors = compare_outcomes([turn, turn], [turn, changed])
    assert len(errors) == 1
    assert "invalid#2: error envelope differs" in errors[0]
    assert compare_outcomes([turn], [turn]) == []
    assert "step missing from gateway" in compare_outcomes([turn], [])[0]


def test_history_stream_comparison_detects_an_extra_hosted_result():
    from validate_agent_history import stream_profile

    call = {"type": "function_call", "name": "history.search", "call_id": "call_history", "status": "in_progress"}
    events = [
        {"type": "agent.session.turn.item.added", "output_index": 0, "item": call},
        {"type": "agent.session.turn.item.done", "output_index": 0, "item": {**call, "status": "completed"}},
        {"type": "agent.session.turn.completed"},
    ]

    def captured(values):
        return [{"scenario": "history-stream", "response": {"sse": ["data: " + json.dumps(e) for e in values]}}]

    reference = stream_profile(captured(events))
    events.insert(-1, {"type": "agent.session.turn.item.added", "output_index": None, "item": {
        "type": "function_call_output", "call_id": "call_history", "status": "completed",
    }})
    assert stream_profile(captured(events)) != reference
    with pytest.raises(ValueError, match="stream did not complete"):
        stream_profile(captured(events[:-1]))


def test_cancel_followup_waits_for_a_new_turn_even_when_session_is_still_idle(monkeypatch):
    stage = "waiting"
    polls = 0
    monkeypatch.setattr("record_agent_sessions.time.sleep", lambda _: None)

    def respond(request):
        nonlocal stage, polls
        step = request.headers.get("x-run-id")
        if step == "create":
            return httpx.Response(201, json={"id": "session"})
        if request.url.path.endswith("/events"):
            event = json.loads(request.content)["events"][0]
            stage = "cancelled" if event["type"].endswith("cancel") else "followup"
            return httpx.Response(202, json={})
        if request.url.path.endswith("/turns"):
            if stage == "followup" and step is None:
                polls += 1
            if step == "completed-turns":
                assert polls >= 2, "recorder inspected the cancelled turn before the followup existed"
            current = "followup" if polls >= 2 else "original"
            return httpx.Response(200, json={"data": [{"id": current, "completed_at": 1,
                                                       "status": "completed" if polls >= 2 else "cancelled"}]})
        if request.url.path == PATH + "/session":
            return httpx.Response(200, json={"status": "requires_action" if stage == "waiting" else "idle",
                                           "required_actions": [{"call_id": "call_one", "turn_id": "original", "name": "get_weather"}]})
        return httpx.Response(200, json={"data": []})

    with httpx.Client(base_url="https://example.org", transport=httpx.MockTransport(respond)) as client:
        tools(client, client, "model", cancel=True)
    assert polls == 2


@pytest.mark.parametrize("provider", ["openai", "gateway"])
def test_queued_interrupt_checks_order_recipient_and_child_answer(provider):
    from record_agent_sessions import validate_queued_interrupt

    path = Path(__file__).parent / f"agent_sessions/sessions-multi-agent-coordination-{provider}.yaml"
    turns = [turn for turn in yaml.safe_load(path.read_text())["turns"]
             if turn["scenario"] == "multi-agent-interrupt-queued"]
    root = next(turn["response"]["body"]["data"] for turn in turns
                if turn["request"]["headers"]["x-run-id"] == "multi-items")
    children = [item for turn in turns
                if turn["request"]["headers"]["x-run-id"].startswith("multi-created-child-")
                and "/subagents/" in turn["request"]["path"] and "/turns/" not in turn["request"]["path"]
                for item in turn["response"]["body"]["data"]]
    validate_queued_interrupt(root, children)
    with pytest.raises(RuntimeError, match="did not answer"):
        validate_queued_interrupt(root, [])
    broken = copy.deepcopy(root)
    send = next(index for index, item in enumerate(broken) if item["type"] == "send_subagent_input_call")
    interrupt = next(index for index, item in enumerate(broken) if item["type"] == "interrupt_subagent_call")
    broken[send], broken[interrupt] = broken[interrupt], broken[send]
    with pytest.raises(RuntimeError, match="must precede"):
        validate_queued_interrupt(broken, children)
    broken = copy.deepcopy(root)
    broken[interrupt]["recipient_agent_id"] = "subagent_unrelated"
    with pytest.raises(RuntimeError, match="same worker"):
        validate_queued_interrupt(broken, children)


@pytest.mark.parametrize("provider", ["openai", "gateway"])
def test_child_publication_requires_a_finished_child_and_a_running_parent(provider):
    from record_agent_sessions import validate_child_publication

    path = Path(__file__).parent / f"agent_sessions/sessions-multi-agent-coordination-{provider}.yaml"
    bodies = {turn["request"]["headers"]["x-run-id"]: turn["response"]["body"]
              for turn in yaml.safe_load(path.read_text())["turns"]
              if turn["scenario"] == "multi-agent-child-publication"}
    args = [bodies[label] for label in ("publication-parent-before", "publication-child-items",
                                      "publication-child-turn", "publication-parent-after")]
    validate_child_publication(*args)
    broken = copy.deepcopy(args)
    broken[-1]["status"] = "idle"
    with pytest.raises(RuntimeError, match="still be generating"):
        validate_child_publication(*broken)
    broken = copy.deepcopy(args)
    broken[1]["data"] = []
    with pytest.raises(RuntimeError, match="answer must be visible"):
        validate_child_publication(*broken)
