"""Record Agents session behavior through the shared HTTP cassette proxy.

Reference: https://developers.openai.com/api/docs/guides/agents-api/sessions
Use --provider openai first, then the same scenarios with --provider gateway.
Use an isolated test project. Only sessions and stores created by this run are modified or deleted.
"""

import argparse
import json
import os
import time
import threading
from contextlib import ExitStack
from pathlib import Path

import httpx
import yaml

import record_cassette as recorder


PATH = "/v1/agents/sessions"
GROUPS = {
    "lifecycle": ("lifecycle", "history", "initial-input", "controls", "cross-api-history", "compaction"),
    "streaming": ("stream", "disconnect", "stream-options", "reasoning"),
    "tools": ("tools", "tools-stream", "tool-error", "tools-cancel", "tools-validation", "tools-reconnect", "responses-tools", "web-search", "mcp"),
    "validation": ("validation",),
    "requires-action": ("tools-message",),
    "history-stores": ("history-stores", "history-retrieval"),
}
SCENARIO_GROUP = {scenario: group for group, scenarios in GROUPS.items() for scenario in scenarios}


def save_scenario(output, name, capture):
    """Replace one complete scenario without changing other recorded exchanges."""
    if not capture or not capture.get("turns") or any("transport_error" in turn["response"] for turn in capture["turns"]):
        raise RuntimeError(f"Incomplete capture for {name}")
    existing = yaml.safe_load(output.read_text()) if output.exists() else {"turns": []}
    order = GROUPS[SCENARIO_GROUP[name]]
    if any(turn.get("scenario") not in order for turn in existing["turns"]):
        raise ValueError(f"Unexpected or unnamed scenario in {output}")
    turns = [turn for turn in existing["turns"] if turn["scenario"] != name]
    turns.extend({"scenario": name, **turn} for turn in capture["turns"])
    turns.sort(key=lambda turn: order.index(turn["scenario"]))
    for index, turn in enumerate(turns, 1):
        turn["filename"] = f"t{index}"
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(yaml.safe_dump({"turns": turns}, allow_unicode=True, sort_keys=False))


def request_headers(client, step):
    client.recording_turn = getattr(client, "recording_turn", 0) + 1
    return {"x-run-id": step, recorder.RECORDING_TURN_HEADER: str(client.recording_turn)}


def send(client, step, method, path=PATH, **kwargs):
    headers = request_headers(client, step)
    headers.update(kwargs.pop("headers", {}))
    request = client.build_request(method, path, headers=headers, **kwargs)
    if not path.startswith("/v1/agents/"):
        request.headers.pop("OpenAI-Beta", None)
    response = client.send(request)
    print(f"{step}: HTTP {response.status_code}", flush=True)
    return response


def wait_idle(direct, session_id, allow_requires_action=False):
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        response = direct.get(f"{PATH}/{session_id}")
        response.raise_for_status()
        session = response.json()
        if session["status"] != "in_progress" and not (allow_requires_action and session["status"] == "requires_action"):
            if session["status"] != "idle":
                raise RuntimeError(f"Session did not complete: {session['status']}")
            return
        time.sleep(0.3)
    raise TimeoutError("Session did not become idle within 180 seconds")


def creation(model, stream=False):
    body = {
        "agent": {"model": model, "instructions": "Answer briefly."},
        "environment": {"type": "none"},
        "input": "Remember the word violet. Reply with OK.",
        "metadata": {"suite": "agentic-api-sessions-parity"},
        "stream": stream,
    }
    if stream:
        body["stream_options"] = {"include_obfuscation": False}
    return body


def cross_api_history(client, direct, model, _stream=False):
    """Observe cross-API references separately from copying message content."""
    sessions = []
    conversation = None
    try:
        body = creation(model)
        body["input"] = "Remember the marker session-cobalt. Reply OK."
        session = send(client, "session-create", "POST", json=body).json()
        sessions.append(session["id"])
        wait_idle(direct, session["id"])
        items = send(client, "session-items", "GET", f"{PATH}/{session['id']}/items", params={"order": "asc"}).json()["data"]
        session_item = next(item for item in items if item.get("role") == "user")
        conversation = send(client, "conversation-create", "POST", "/v1/conversations", json={"items": [{
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": "Remember the marker conversation-amber."}],
        }]}).json()["id"]
        conversation_path = f"/v1/conversations/{conversation}/items"
        conversation_item = send(client, "conversation-items", "GET", conversation_path).json()["data"][0]
        send(client, "session-reference-in-conversation", "POST", conversation_path,
             json={"items": [{"type": "item_reference", "id": session_item["id"]}]})
        send(client, "session-message-id-in-conversation", "POST", conversation_path,
             json={"items": [{key: session_item[key] for key in ("id", "type", "role", "content")} ]})
        response = send(client, "session-reference-in-responses", "POST", "/v1/responses", json={
            "model": model, "input": [{"type": "item_reference", "id": session_item["id"]}], "max_output_tokens": 64,
        })
        if response.is_success:
            send(client, "delete-response", "DELETE", f"/v1/responses/{response.json()['id']}")
        send(client, "existing-conversation-reference", "POST", conversation_path,
             json={"items": [{"type": "item_reference", "id": conversation_item["id"]}]})
        response = send(client, "conversation-reference-in-responses", "POST", "/v1/responses", json={
            "model": model, "input": [{"type": "item_reference", "id": conversation_item["id"]}], "max_output_tokens": 64,
        })
        if response.is_success:
            send(client, "delete-reference-response", "DELETE", f"/v1/responses/{response.json()['id']}")
        for name, history in [
            ("conversation-reference-in-session", {"type": "item_reference", "id": conversation_item["id"]}),
            ("conversation-message-id-in-session", {key: conversation_item[key] for key in ("id", "type", "role", "content")}),
        ]:
            body = creation(model)
            body["input"] = [history, {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "What marker was mentioned?"}]}]
            response = send(client, name, "POST", json=body)
            if response.is_success:
                child = response.json()["id"]
                sessions.append(child)
                wait_idle(direct, child)
                send(client, name + "-items", "GET", f"{PATH}/{child}/items", params={"order": "asc"})
    finally:
        for session_id in sessions:
            send(client, "delete-session", "DELETE", f"{PATH}/{session_id}")
        if conversation:
            send(client, "delete-conversation", "DELETE", f"/v1/conversations/{conversation}")


def compaction(client, direct, model, _stream=False):
    """Capture compaction settings and continuation without inventing a Sessions threshold parameter."""
    cases = {
        "blocking": {"async": False},
        "async-compatibility": {"async": True},
        "null-async": {"async": None},
        "null-compaction": None,
        "threshold": {"compact_threshold": 1024},
    }
    for name, settings in cases.items():
        body = creation(model)
        body["agent"]["compaction"] = settings
        response = send(client, name + "-create", "POST", json=body)
        if not response.is_success:
            continue
        session_id = response.json()["id"]
        path = f"{PATH}/{session_id}"
        try:
            wait_idle(direct, session_id)
            send(client, name + "-effective", "GET", path).raise_for_status()
            send(client, name + "-items", "GET", path + "/items", params={"order": "asc"}).raise_for_status()
            previous = direct.get(path + "/turns", params={"order": "desc", "limit": 1}).json()["data"][0]["id"]
            send(client, name + "-followup", "POST", path + "/events", json={"events": [{
                "type": "agent.session.input.message", "input": [{"role": "user", "content": [{
                    "type": "input_text", "text": "What word did I ask you to remember? Answer with that word only.",
                }]}],
            }]}).raise_for_status()
            finish_session_tools(client, direct, path, name, after_turn=previous)
            send(client, name + "-followup-items", "GET", path + "/items", params={"order": "asc"}).raise_for_status()
            send(client, name + "-turns", "GET", path + "/turns", params={"order": "asc"}).raise_for_status()
        finally:
            send(client, name + "-delete", "DELETE", path).raise_for_status()


def lifecycle(client, direct, model, stream):
    response = send(client, "create", "POST", json=creation(model, stream))
    response.raise_for_status()
    if stream:
        events = [json.loads(line[6:]) for line in response.text.splitlines() if line.startswith("data: {")]
        session_id = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
        if not any(event["type"] == "agent.session.turn.completed" for event in events):
            raise RuntimeError("Creation stream did not include a completed turn")
    else:
        session_id = response.json()["id"]
    path = f"{PATH}/{session_id}"
    try:
        wait_idle(direct, session_id)
        send(client, "retrieve", "GET", path).raise_for_status()
        send(client, "list", "GET", params={"limit": 1, "metadata[suite]": "agentic-api-sessions-parity"})
        turns = send(client, "turns", "GET", path + "/turns").json()
        send(client, "items", "GET", path + "/items", params={"order": "asc"})
        if turns.get("data"):
            turn = turns["data"][0]["id"]
            send(client, "retrieve-turn", "GET", path + "/turns/" + turn)
            send(client, "turn-items", "GET", path + "/turns/" + turn + "/items")
        send(client, "update", "POST", path, json={"metadata": {"updated": "yes"}, "agent": {"reasoning": {"effort": "low"}}})
        send(client, "retrieve-updated", "GET", path)
        send(client, "followup", "POST", path + "/events", json={"events": [{
            "type": "agent.session.input.message",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "What word did I ask you to remember?"}]}],
        }]}).raise_for_status()
        # Submission is asynchronous; wait for a second turn, then its terminal state.
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            result = direct.get(path + "/turns").json()
            if len(result.get("data", [])) >= 2:
                wait_idle(direct, session_id)
                break
            time.sleep(0.3)
        else:
            raise TimeoutError("Follow-up turn was not created")
        send(client, "followup-items", "GET", path + "/items", params={"order": "asc"})
        send(client, "followup-turns", "GET", path + "/turns")
        send(client, "clear-metadata", "POST", path, json={"metadata": None})
        function = {"type": "function", "name": "get_weather", "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}
        send(client, "update-tools-missing-description", "POST", path, json={"agent": {"tools": [function]}})
        send(client, "update-tools", "POST", path, json={"agent": {"tools": [{**function, "description": "Get the weather."}]}}).raise_for_status()
        send(client, "unknown-update-field", "POST", path, json={"unexpected": True})
        send(client, "immutable-instructions", "POST", path, json={"agent": {"instructions": "changed"}})
        send(client, "cancel-idle", "POST", path + "/events", json={"events": [{"type": "agent.session.input.cancel"}]})
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()
    send(client, "retrieve-deleted", "GET", path)
    send(client, "delete-again", "DELETE", path)


def validation(client, _direct, model, _stream):
    cases = {
        "stream-options-without-stream": {**creation(model), "stream_options": {"include_obfuscation": False}},
        "empty": {},
        "no-input": {"agent": {"model": model}, "environment": {"type": "none"}},
        "no-model": {"agent": {}, "environment": {"type": "none"}, "input": "hello"},
        "null-agent": {"agent": None, "environment": {"type": "none"}, "input": "hello"},
        "invalid-environment": {**creation(model), "environment": {"type": "invalid"}},
        "invalid-input": {**creation(model), "input": 42},
        "null-input": {**creation(model), "input": None},
        "function-missing-description": {**creation(model), "agent": {"model": model, "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object", "properties": {}}}]}},
    }
    for field in ("response_id", "previous_response_id", "conversation_id", "conversation", "session_id"):
        cases[f"session-with-{field}"] = {**creation(model), field: "foreign_resource"}
    for name, body in cases.items():
        response = send(client, name, "POST", json=body)
        if response.is_success:
            send(client, name + "/cleanup", "DELETE", PATH + "/" + response.json()["id"]).raise_for_status()
    for resource, body in (
        ("responses", {"model": model, "input": "Reply OK.", "max_output_tokens": 64}),
        ("conversations", {}),
    ):
        name = f"session-id-in-{resource}"
        path = f"/v1/{resource}"
        response = send(client, name, "POST", path, json={**body, "session_id": "sess_foreign"})
        if response.is_success:
            send(client, name + "/cleanup", "DELETE", path + "/" + response.json()["id"]).raise_for_status()
    for name, params in [("limit-zero", {"limit": 0}), ("limit-large", {"limit": 101}), ("order-invalid", {"order": "invalid"}), ("after-missing", {"after": "sess_missing"})]:
        send(client, name, "GET", params=params)
    for suffix in ["", "/turns", "/items"]:
        send(client, "missing" + suffix, "GET", PATH + "/sess_missing" + suffix)


def tools(client, direct, model, failure=False, cancel=False, result_case=None):
    body = creation(model)
    body["agent"]["tools"] = [{"type": "function", "name": "get_weather", "description": "Get weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}}]
    body["input"] = "Call get_weather for Paris. Then report the result in one sentence."
    response = send(client, "create", "POST", json=body)
    response.raise_for_status()
    session_id = response.json()["id"]
    path = f"{PATH}/{session_id}"
    try:
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            session = direct.get(path).json()
            if session.get("status") == "requires_action":
                break
            if session.get("status") in ["failed", "idle"]:
                raise RuntimeError("Session did not request a function result")
            time.sleep(0.3)
        else:
            raise TimeoutError("Function call not received")
        send(client, "required-action", "GET", path)
        send(client, "pending-items", "GET", path + "/items", params={"order": "asc"})
        send(client, "pending-turns", "GET", path + "/turns")
        action = session["required_actions"][0]
        if cancel:
            send(client, "cancel", "POST", path + "/events", json={"events": [{"type": "agent.session.input.cancel"}]}).raise_for_status()
            wait_idle(direct, session_id, allow_requires_action=True)
            send(client, "cancelled-items", "GET", path + "/items", params={"order": "asc"}).raise_for_status()
            send(client, "cancelled-turns", "GET", path + "/turns").raise_for_status()
            send(client, "followup", "POST", path + "/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Do not call any tools. Reply with OK."}]}]}]}).raise_for_status()
        else:
            result = {
                "type": "agent.session.input.tool_result", "turn_id": action["turn_id"],
                "call_id": action["call_id"],
            }
            accepted = False
            if result_case:
                name, fields = result_case
                attempted = send(client, name, "POST", path + "/events", json={"events": [{**result, **fields}]})
                if attempted.status_code not in (202, 400):
                    attempted.raise_for_status()
                accepted = attempted.is_success
            if not accepted:
                fields = {"success": False, "error": "weather service unavailable"} if failure else {"success": True, "output": "Paris is sunny, 20 C."}
                send(client, "tool-result", "POST", path + "/events", json={"events": [{**result, **fields}]}).raise_for_status()
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            state = direct.get(path).json()["status"]
            if state == "idle":
                break
            if state == "failed":
                raise RuntimeError("Function continuation failed")
            time.sleep(0.3)
        else:
            raise TimeoutError("Function continuation did not finish")
        send(client, "completed", "GET", path)
        send(client, "completed-items", "GET", path + "/items", params={"order": "asc"})
        completed_turns = send(client, "completed-turns", "GET", path + "/turns").json()
        if completed_turns["data"][0]["status"] != "completed":
            raise RuntimeError("Latest function-tool turn did not complete")
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()


def tools_reconnect(client, direct, model, _stream):
    """Leave a required action unanswered, reconnect, and finish the same turn."""
    body = creation(model)
    body["agent"]["tools"] = [{"type": "function", "name": "get_weather", "description": "Get weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}}]
    body["input"] = "Call get_weather for Paris. Then report the result in one sentence."
    session_id = None
    try:
        with httpx.Client(base_url=client.base_url, headers=client.headers, timeout=300) as first:
            created = send(first, "create", "POST", json=body)
            created.raise_for_status()
            session_id = created.json()["id"]
            path = f"{PATH}/{session_id}"
            deadline = time.monotonic() + 180
            while time.monotonic() < deadline:
                state = direct.get(path)
                state.raise_for_status()
                if state.json()["status"] == "requires_action":
                    break
                time.sleep(0.3)
            else:
                raise TimeoutError("Function call not received")
            before = send(first, "before-disconnect", "GET", path).json()
            client.recording_turn = first.recording_turn
        time.sleep(2)
        after = send(client, "after-reconnect", "GET", path).json()
        if after["status"] != "requires_action" or after["required_actions"] != before["required_actions"]:
            raise RuntimeError("Unanswered tool call changed after reconnect")
        finish_session_tools(client, direct, path, "resumed")
        send(client, "completed-items", "GET", path + "/items", params={"order": "asc"}).raise_for_status()
        turns = send(client, "completed-turns", "GET", path + "/turns").json()["data"]
        if len(turns) != 1 or turns[0]["status"] != "completed":
            raise RuntimeError("Reconnected tool call did not complete its original turn")
    finally:
        if session_id is not None:
            send(client, "delete", "DELETE", f"{PATH}/{session_id}").raise_for_status()


def tools_stream(client, direct, model, _stream=False, message=False):
    """Answer streamed required actions; with message, first send user input while the turn waits."""
    body = creation(model, True)
    body["agent"]["tools"] = [{"type": "function", "name": "get_weather", "description": "Get weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}}]
    body["input"] = "Call get_weather for Paris. Then report the result in one sentence."
    session_id = None
    try:
        with client.stream("POST", PATH, json=body, headers=request_headers(client, "create-stream")) as response:
            response.raise_for_status()
            for line in response.iter_lines():
                if not line.startswith("data: {"):
                    continue
                event = json.loads(line[6:])
                if event["type"] == "agent.session.created":
                    session_id = event["session"]["id"]
                elif event["type"] == "agent.session.requires_action":
                    if message:
                        send(client, "message-while-waiting", "POST", f"{PATH}/{session_id}/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Also say which city you checked."}]}]}]})
                    for action in event["session"]["required_actions"]:
                        send(client, "tool-result", "POST", f"{PATH}/{session_id}/events", json={"events": [{"type": "agent.session.input.tool_result", "turn_id": action["turn_id"], "call_id": action["call_id"], "success": True, "output": "Paris is sunny, 20 C."}]}).raise_for_status()
                elif event["type"] == "agent.session.idle":
                    break
        if session_id is None:
            raise RuntimeError("Creation stream provided no session ID")
        send(client, "completed-items", "GET", f"{PATH}/{session_id}/items", params={"order": "asc"}).raise_for_status()
        if message:
            send(client, "completed-turns", "GET", f"{PATH}/{session_id}/turns", params={"order": "asc"}).raise_for_status()
    finally:
        if session_id:
            send(client, "delete", "DELETE", f"{PATH}/{session_id}").raise_for_status()


def server_tools(client, direct, model, tool):
    body = creation(model, True)
    if tool == "web-search":
        body["agent"]["tools"] = [{"type": "web_search"}]
        body["input"] = "Use web search to find serde_json's Rust documentation. Return one short sentence with its URL."
    else:
        body["agent"]["tools"] = [{"type": "mcp", "server_label": "openai_docs", "transport": {"type": "http", "server_url": "https://developers.openai.com/mcp"}, "allowed_tools": ["search_openai_docs"], "required": True}]
        body["input"] = "Use the openai_docs search_openai_docs tool to search for 'Responses API'. Return a short summary with a documentation URL."
    response = send(client, "create", "POST", json=body)
    response.raise_for_status()
    events = [json.loads(line[6:]) for line in response.text.splitlines() if line.startswith("data: {")]
    session_id = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
    path = f"{PATH}/{session_id}"
    try:
        send(client, "completed", "GET", path)
        items = send(client, "items", "GET", path + "/items", params={"order": "asc"}).json()
        send(client, "turns", "GET", path + "/turns")
        kind = "mcp_call" if tool == "mcp" else "web_search_call"
        if not any(item["type"] == kind and item["status"] == "completed" for item in items["data"]):
            raise RuntimeError(f"No completed {kind} in stored history")
        if not any(event["type"] == "agent.session.turn.completed" for event in events):
            raise RuntimeError("Server-tool turn did not complete")
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()


def controls(client, direct, model, _stream):
    response = send(client, "create", "POST", json=creation(model))
    response.raise_for_status()
    session_id = response.json()["id"]
    path = f"{PATH}/{session_id}"
    try:
        wait_idle(direct, session_id)
        ready, active, ended = threading.Event(), threading.Event(), threading.Event()
        errors = []
        headers = {**request_headers(client, "live-stream"), "Accept": "text/event-stream"}

        def listen():
            try:
                with client.stream("GET", path + "/events", params={"include_obfuscation": "false"}, headers=headers) as stream:
                    stream.raise_for_status()
                    ready.set()
                    for line in stream.iter_lines():
                        if not line.startswith("data: {"):
                            continue
                        event = json.loads(line[6:])
                        if event["type"] == "agent.session.turn.in_progress":
                            active.set()
                        if active.is_set() and event["type"] == "agent.session.idle":
                            ended.set()
                            break
            except Exception as error:
                errors.append(error)
                ready.set()

        listener = threading.Thread(target=listen)
        listener.start()
        if not ready.wait(20):
            raise TimeoutError("Live event subscription did not open")
        if errors:
            raise errors[0]
        body = {"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Write the numbers 1 through 200 in words, one per line."}]}]}]}
        key = "agentic-sessions-parity-controls"
        send(client, "start", "POST", path + "/events", headers={"Idempotency-Key": key}, json=body).raise_for_status()
        send(client, "retry", "POST", path + "/events", headers={"Idempotency-Key": key}, json=body)
        if not active.wait(30):
            raise TimeoutError("Turn did not enter in_progress")
        steer = {"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Change of plan: stop listing numbers and reply with STEERED."}]}]}]}
        send(client, "conflicting-key", "POST", path + "/events", headers={"Idempotency-Key": key}, json=steer)
        send(client, "steer", "POST", path + "/events", json=steer).raise_for_status()
        listener.join(180)
        if listener.is_alive() or not ended.is_set():
            raise TimeoutError("Steered turn did not end")
        if errors:
            raise errors[0]
        send(client, "steered-turns", "GET", path + "/turns")
        send(client, "steered-items", "GET", path + "/items", params={"order": "asc"})
        send(client, "cancel-start", "POST", path + "/events", json=body).raise_for_status()
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if direct.get(path).json()["status"] == "in_progress":
                break
            time.sleep(0.1)
        send(client, "cancel", "POST", path + "/events", json={"events": [{"type": "agent.session.input.cancel"}]}).raise_for_status()
        wait_idle(direct, session_id)
        send(client, "cancelled-turns", "GET", path + "/turns")
        send(client, "cancelled-items", "GET", path + "/items", params={"order": "asc"})
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()


def disconnect(client, direct, model, _stream):
    body = creation(model, True)
    body["input"] = "Write the numbers 1 through 40, one per line."
    session_id = None
    with client.stream("POST", PATH, json=body, headers=request_headers(client, "create-disconnect")) as response:
        response.raise_for_status()
        for line in response.iter_lines():
            if line.startswith("data: {"):
                event = json.loads(line[6:])
                if event["type"] == "agent.session.created":
                    session_id = event["session"]["id"]
                if event["type"] == "agent.session.turn.in_progress":
                    break
    if session_id is None:
        raise RuntimeError("Creation stream provided no session ID")
    path = f"{PATH}/{session_id}"
    try:
        wait_idle(direct, session_id)
        send(client, "completed-after-disconnect", "GET", path)
        send(client, "items-after-disconnect", "GET", path + "/items", params={"order": "asc"})
        send(client, "turns-after-disconnect", "GET", path + "/turns")
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()


def stream_options(client, direct, model, _stream):
    for option in [None, True, False]:
        body = creation(model, True)
        if option is None:
            body.pop("stream_options")
        else:
            body["stream_options"] = {"include_obfuscation": option}
        response = send(client, f"padding-{option}", "POST", json=body)
        response.raise_for_status()
        events = [json.loads(line[6:]) for line in response.text.splitlines() if line.startswith("data: {")]
        session_id = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
        try:
            if not any(event["type"] == "agent.session.turn.completed" for event in events):
                raise RuntimeError("Stream did not complete")
        finally:
            send(client, "delete", "DELETE", PATH + "/" + session_id).raise_for_status()


def history(client, direct, model, _stream):
    body = creation(model)
    body["input"] = [
        {"role":"developer", "content":"Answer briefly."},
        {"role":"user", "content":"What is the weather in Paris?"},
        {"role":"assistant", "content":[{"type":"output_text", "text":"I will check."}], "phase":"commentary"},
        {"type":"function_call", "call_id":"call_historical", "name":"get_weather", "arguments":"{\"city\":\"Paris\"}"},
        {"type":"function_call_output", "call_id":"call_historical", "output":"Sunny, 20 C"},
        {"role":"user", "content":"Summarize the weather result in one sentence."},
    ]
    response = send(client, "create-history", "POST", json=body)
    response.raise_for_status()
    session_id = response.json()["id"]
    path = PATH + "/" + session_id
    try:
        wait_idle(direct, session_id)
        send(client, "history-items", "GET", path + "/items", params={"order":"asc"}).raise_for_status()
        send(client, "history-turns", "GET", path + "/turns").raise_for_status()
        followup = {"events":[{"type":"agent.session.input.message", "input":[{"content":"Repeat the temperature only."}]}]}
        send(client, "missing-role", "POST", path + "/events", json=followup)
        followup["events"][0]["input"][0]["role"] = "user"
        send(client, "string-content", "POST", path + "/events", json=followup)
        followup["events"][0]["input"][0]["content"] = [{"type":"input_text", "text":"Repeat the temperature only."}]
        send(client, "followup", "POST", path + "/events", json=followup).raise_for_status()
        wait_idle(direct, session_id)
        send(client, "continued-history-items", "GET", path + "/items", params={"order":"asc"}).raise_for_status()
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()


def initial_input(client, direct, model, _stream):
    cases = {
        "empty": [],
        "two-users": [{"role":"user", "content":"Remember violet."}, {"role":"user", "content":"Reply OK."}],
        "final-assistant": [{"role":"user", "content":"Say OK."}, {"role":"assistant", "content":"OK"}],
    }
    for label, initial in cases.items():
        body = creation(model)
        body["input"] = initial
        response = send(client, label, "POST", json=body)
        if response.is_success:
            session_id = response.json()["id"]
            path = PATH + "/" + session_id
            try:
                wait_idle(direct, session_id)
                send(client, label + "-items", "GET", path + "/items", params={"order":"asc"}).raise_for_status()
                send(client, label + "-turns", "GET", path + "/turns").raise_for_status()
            finally:
                send(client, "delete", "DELETE", path).raise_for_status()


def reasoning(client, _direct, model, _stream):
    body = creation(model, True)
    body["agent"]["reasoning"] = {"effort":"high", "summary":"detailed"}
    body["input"] = "Calculate (17 * 23) + (19 * 31). Check the arithmetic, then give the number."
    response = send(client, "reasoning", "POST", json=body)
    response.raise_for_status()
    events = [json.loads(line[6:]) for line in response.text.splitlines() if line.startswith("data: {")]
    session_id = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
    path = PATH + "/" + session_id
    try:
        if not any(event["type"] == "agent.session.turn.completed" for event in events):
            raise RuntimeError("Reasoning turn did not complete")
        send(client, "items", "GET", path + "/items", params={"order":"asc"}).raise_for_status()
    finally:
        send(client, "delete", "DELETE", path).raise_for_status()


def finish_session_tools(client, direct, path, step, outputs=None, after_turn=None):
    deadline = time.monotonic() + 240
    submitted = set()
    while time.monotonic() < deadline:
        state = direct.get(path)
        state.raise_for_status()
        session = state.json()
        if session["status"] in ["idle", "failed"]:
            if after_turn is not None:
                turns = direct.get(path + "/turns", params={"order": "desc", "limit": 1})
                turns.raise_for_status()
                latest = turns.json()["data"]
                if not latest or latest[0]["id"] == after_turn or latest[0]["completed_at"] is None:
                    time.sleep(0.3)
                    continue
            if session["status"] == "failed":
                raise RuntimeError(f"{step} failed")
            return session
        actions = [action for action in session["required_actions"] if action["call_id"] not in submitted]
        if actions:
            send(client, step + "-required", "GET", path).raise_for_status()
        for action in actions:
            if action.get("name", "").startswith("history."):
                raise RuntimeError("Hosted history was routed to the client")
            output = "Paris is sunny, 20 C."
            if outputs is not None:
                output = json.dumps(getattr(outputs, action["name"])(**action["arguments"]))
            send(client, step + "-result", "POST", path + "/events", json={"events": [{"type": "agent.session.input.tool_result", "call_id": action["call_id"], "turn_id": action["turn_id"], "success": True, "output": output}]}).raise_for_status()
            submitted.add(action["call_id"])
        time.sleep(0.3)
    raise TimeoutError(f"{step} did not finish")


def mixed_fixtures():
    fixtures = Path(__file__).parent
    mixed = json.loads((fixtures / "parallel_tool_calls/tools-mixed.json").read_text())
    builtin = json.loads((fixtures / "parallel_tool_calls/tools-builtin-only.json").read_text())
    return mixed, builtin


def mixed_agent_tools(mixed, builtin):
    mcp = next(tool for tool in builtin if tool["type"] == "mcp")
    session_mcp = {"type": "mcp", "server_label": mcp["server_label"], "transport": {"type": "http", "server_url": mcp["server_url"]}, "allowed_tools": mcp["allowed_tools"]}
    function = next(tool for tool in mixed if tool["type"] == "function")
    # Function strictness is a Responses-only declaration field; use the documented agent fields.
    function = {key: value for key, value in function.items() if key != "strict"}
    return [{"type": "web_search"}, function, session_mcp]


def responses_tools(client, direct, model, _stream):
    """Reuse Responses fixtures, capturing both accepted tools and provider rejections."""
    fixtures = Path(__file__).parent
    mixed, builtin = mixed_fixtures()
    deferred = json.loads((fixtures / "hosted_tool_search/inputs/tools-query.json").read_text())
    file_history = yaml.safe_load((fixtures / "text_files/responses/files-api-search-history-openai-gpt-4o.yaml").read_text())
    file_tools = next(turn["request"]["body"]["tools"] for turn in file_history["turns"] if turn["request"].get("body", {}).get("tools"))
    search_function = {key: value for key, value in deferred[1].items() if key != "strict"}
    cases = {
        "file-search": (file_tools, "Use file search to find the release codeword."),
        "code-interpreter": (json.loads((fixtures / "code_interpreter/openai_tools.json").read_text()), "Use Python to calculate 17 * 19."),
        "custom": ([tool for tool in mixed if tool["type"] == "custom"], "Call set_temperature_unit with fahrenheit."),
        "responses-mixed": (mixed, "Search the web for Paris, get its weather, and set the unit to fahrenheit."),
        "tool-search": ([{"type": "tool_search"}, search_function], "Discover get_weather and call it for Paris. Report its result."),
        "web-function-mcp": (mixed_agent_tools(mixed, builtin), "Use all three tools: get_weather for Paris; web search for serde_json documentation; and MCP search_tiktoken_documentation for tokenizer encoding. Summarize their results briefly."),
    }
    for name, (declarations, prompt) in cases.items():
        run_mixed_tools(client, direct, model, name, declarations, prompt)


def run_mixed_tools(client, direct, model, name, declarations, prompt):
    body = creation(model)
    body["agent"]["tools"] = declarations
    body["input"] = prompt
    response = send(client, name + "-create", "POST", json=body)
    if response.status_code == 400:
        return
    response.raise_for_status()
    session_id = response.json()["id"]
    path = f"{PATH}/{session_id}"
    try:
        session = finish_session_tools(client, direct, path, name)
        for suffix in ["", "/items", "/turns"]:
            send(client, name + "-completed" + suffix, "GET", path + suffix).raise_for_status()
        if session["status"] == "idle":
            latest = direct.get(path + "/turns", params={"order": "desc", "limit": 1})
            latest.raise_for_status()
            previous_turn = latest.json()["data"][0]["id"]
            send(client, name + "-followup", "POST", path + "/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Using the previous results, summarize what you found. Do not call tools again."}]}]}]}).raise_for_status()
            finish_session_tools(client, direct, path, name + "-followup", after_turn=previous_turn)
            send(client, name + "-followup-items", "GET", path + "/items").raise_for_status()
    finally:
        send(client, name + "-delete", "DELETE", path).raise_for_status()



STORES = "/v1/agents/history_stores"


def history_pages(client, step, path, owned_ids):
    """Advance by next even if filtering removed every item on this page."""
    params = {"limit": 1}
    seen = set()
    while True:
        response = send(client, f"{step}-{len(seen) + 1}", "GET", path, params=params)
        response.raise_for_status()
        page = response.json()
        if any(item["id"] not in owned_ids for item in page["data"]):
            raise RuntimeError("Unrelated resources in capture. Use an isolated project.")
        if not page["has_more"]:
            return
        cursor = page["next"]
        if not cursor or cursor in seen:
            raise RuntimeError("Missing or repeated history page cursor")
        seen.add(cursor)
        params["page"] = cursor


def history_stores(client, direct, model, _stream=False):
    """Probe updates, attachment cardinality and deletion without assuming parity."""
    with ExitStack() as cleanup:
        first = send(client, "new-store", "POST", STORES, json={"name": "Trips", "metadata": {"old": "one"}})
        first.raise_for_status()
        store = first.json()["id"]
        path = f"{STORES}/{store}"
        delete_first = cleanup.enter_context(ExitStack())
        delete_first.callback(lambda: send(client, "delete-store", "DELETE", path).raise_for_status())
        second = send(client, "empty-store", "POST", STORES, json={})
        second.raise_for_status()
        other = second.json()["id"]
        cleanup.callback(lambda: send(client, "delete-empty", "DELETE", f"{STORES}/{other}").raise_for_status())
        history_pages(client, "stores", STORES, {store, other})
        send(client, "rename", "POST", path, json={"name": "Travel"}).raise_for_status()
        send(client, "replace-metadata", "POST", path, json={"metadata": {"new": "two"}}).raise_for_status()
        send(client, "retrieve-store", "GET", path).raise_for_status()
        for label, fields in (("clear", {"metadata": {}}), ("bad-metadata", {"metadata": {"n": 1}}),
                              ("unknown", {"extra": True}), ("null-name", {"name": None})):
            send(client, label, "POST", path, json=fields)
        for label, params in (("zero", {"limit": 0}), ("large", {"limit": 101}),
                              ("bad-page", {"page": "!"}), ("wrong-cursor", {"after": "sess_missing"})):
            send(client, label, "GET", path + "/sessions", params=params)
        tool = {"type": "history", "store_id": store}
        body = creation(model)
        body["agent"]["tools"] = [tool]
        created = send(client, "attach", "POST", json=body)
        created.raise_for_status()
        session = created.json()["id"]
        session_path = f"{PATH}/{session}"
        cleanup.callback(lambda: send(client, "delete-member", "DELETE", session_path).raise_for_status())
        wait_idle(direct, session)
        send(client, "original-items", "GET", session_path + "/items").raise_for_status()
        for step, tools in (("two-stores", [tool, {"type": "history", "store_id": other}]),
                            ("detach", []), ("reattach", [tool])):
            send(client, step, "POST", session_path, json={"agent": {"tools": tools}})
            history_pages(client, step + "-members", path + "/sessions", {session})
            history_pages(client, step + "-other", f"{STORES}/{other}/sessions", {session})
        delete_first.close()
        send(client, "deleted-store", "GET", path)
        send(client, "retained-session", "GET", session_path).raise_for_status()
        send(client, "retained-items", "GET", session_path + "/items").raise_for_status()
        send(client, "retained-turns", "GET", session_path + "/turns").raise_for_status()


def history_retrieval(client, direct, model, _stream=False):
    """Capture public references before and after continuation and source deletion."""
    with ExitStack() as cleanup:
        source = creation(model)
        source["agent"]["tools"] = [{"type": "history"}]
        source["input"] = "My cobalt suitcase has tag ZX721. Remember it and reply OK."
        created = send(client, "auto-store", "POST", json=source)
        created.raise_for_status()
        session = created.json()
        source_id = session["id"]
        delete_source = cleanup.enter_context(ExitStack())
        delete_source.callback(lambda: send(client, "delete-source", "DELETE", f"{PATH}/{source_id}").raise_for_status())
        store = next(tool["store_id"] for tool in session["agent"]["tools"] if tool["type"] == "history")
        path = f"{STORES}/{store}"
        cleanup.callback(lambda: send(client, "delete-auto-store", "DELETE", path).raise_for_status())
        wait_idle(direct, source_id)
        items = send(client, "source-items", "GET", f"{PATH}/{source_id}/items", params={"order": "asc"})
        items.raise_for_status()
        item = next(item for item in items.json()["data"] if item.get("role") == "user")
        reader = creation(model)
        reader["agent"]["tools"] = [{"type": "history", "store_id": store}]
        reader["input"] = (f"Use history.search for cobalt in session {source_id}, then history.read on the "
                           "returned reference. Report the suitcase tag. Do not guess.")
        response = send(client, "search-read", "POST", json=reader)
        response.raise_for_status()
        reader_id = response.json()["id"]
        reader_path = f"{PATH}/{reader_id}"
        cleanup.callback(lambda: send(client, "delete-reader", "DELETE", reader_path).raise_for_status())
        wait_idle(direct, reader_id)
        send(client, "reader-items", "GET", reader_path + "/items", params={"order": "asc"}).raise_for_status()
        history_pages(client, "members", path + "/sessions", {source_id, reader_id})

        def followup(step, text):
            turns = direct.get(reader_path + "/turns", params={"order": "desc", "limit": 1})
            turns.raise_for_status()
            message = {"role": "user", "content": [{"type": "input_text", "text": text}]}
            event = {"type": "agent.session.input.message", "input": [message]}
            send(client, step, "POST", reader_path + "/events", json={"events": [event]}).raise_for_status()
            finish_session_tools(client, direct, reader_path, step, after_turn=turns.json()["data"][0]["id"])
            send(client, step + "-items", "GET", reader_path + "/items", params={"order": "asc", "limit": 100}).raise_for_status()

        followup("later", f"Use history.list for {source_id}. Read item {item['id']} from that session again.")
        delete_source.close()
        history_pages(client, "after-source-delete", path + "/sessions", {reader_id, source_id})
        followup("deleted", f"Search history for cobalt only in session {source_id}. Is the original item available?")
        mixed, builtin = mixed_fixtures()
        tools = [*mixed_agent_tools(mixed, builtin), *reader["agent"]["tools"]]
        run_mixed_tools(client, direct, model, "history-mixed", tools,
                        "Use get_weather for Paris, web search for serde_json, MCP search_tiktoken_documentation "
                        "for encoding, and history search for cobalt. Summarize each result.")
        body = creation(model)
        body["agent"].update(tools=reader["agent"]["tools"], multi_agent={"enabled": True})
        body["input"] = "Ask a subagent to use history search for cobalt and return its result."
        probe = send(client, "history-multi-agent", "POST", json=body)
        if probe.is_success:
            child = probe.json()["id"]
            cleanup.callback(lambda: send(client, "delete-multi-agent", "DELETE", f"{PATH}/{child}").raise_for_status())
            wait_idle(direct, child)
            send(client, "multi-agent-items", "GET", f"{PATH}/{child}/items").raise_for_status()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--provider", choices=["openai", "gateway"], default="openai")
    parser.add_argument("--base-url")
    parser.add_argument("--model")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--scenario", choices=[*SCENARIO_GROUP, "all"])
    selection.add_argument("--group", choices=GROUPS)
    parser.add_argument("--output-dir", type=Path, default=Path(__file__).parent / "agent_sessions")
    parser.add_argument("--proxy-port", type=int, default=17076)
    args = parser.parse_args()
    base = args.base_url or ("https://api.openai.com" if args.provider == "openai" else "http://127.0.0.1:9026")
    model = args.model or ("gpt-6-astra" if args.provider == "openai" else None)
    if model is None:
        parser.error("--model is required for the gateway")
    key = os.environ.get("OPENAI_API_KEY" if args.provider == "openai" else "GATEWAY_API_KEY")
    if args.provider == "openai" and not key:
        parser.error("OPENAI_API_KEY is required")
    headers = {"OpenAI-Beta": "agents=v1"}
    if key:
        headers["Authorization"] = "Bearer " + key
    scenarios = GROUPS[args.group] if args.group else (list(SCENARIO_GROUP) if args.scenario in [None, "all"] else [args.scenario])
    for name in scenarios:
        output = args.output_dir / f"sessions-{SCENARIO_GROUP[name]}-{args.provider}.yaml"
        capture = {"turns": []}
        server = recorder._start_proxy(output, base.rstrip("/"), args.proxy_port, capture=capture)
        try:
            with httpx.Client(base_url=f"http://127.0.0.1:{args.proxy_port}", headers=headers, timeout=300) as client, httpx.Client(base_url=base, headers=headers, timeout=300) as direct:
                scenario = {"history-stores": history_stores, "history-retrieval": history_retrieval, "validation": validation, "cross-api-history": cross_api_history, "compaction": compaction, "tools": tools, "tools-stream": tools_stream, "tools-reconnect": tools_reconnect, "controls": controls, "disconnect": disconnect, "stream-options": stream_options, "history": history, "initial-input": initial_input, "reasoning": reasoning, "responses-tools": responses_tools}.get(name, lifecycle)
                if name == "tools-cancel":
                    tools(client, direct, model, cancel=True)
                elif name == "tools-validation":
                    cases = {
                        "success-missing-output": {"success": True},
                        "success-null-output": {"success": True, "output": None},
                        "success-with-error": {"success": True, "output": "Sunny", "error": "unexpected"},
                        "success-null-error": {"success": True, "output": "Sunny", "error": None},
                        "failure-missing-error": {"success": False},
                        "failure-null-error": {"success": False, "error": None},
                        "failure-with-output": {"success": False, "error": "Unavailable", "output": "unexpected"},
                        "failure-null-output": {"success": False, "error": "Unavailable", "output": None},
                    }
                    for result_case in cases.items():
                        tools(client, direct, model, result_case=result_case)
                elif name == "tools-message":
                    tools_stream(client, direct, model, message=True)
                elif name == "tool-error":
                    tools(client, direct, model, True)
                elif name in ["web-search", "mcp"]:
                    server_tools(client, direct, model, name)
                else:
                    scenario(client, direct, model, name == "stream")
        finally:
            recorder._stop_proxy(server)
        save_scenario(output, name, capture)
        print(f"Saved {name} in {output}", flush=True)


if __name__ == "__main__":
    main()
