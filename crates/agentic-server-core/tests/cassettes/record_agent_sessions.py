"""Record Agents session behavior through the shared HTTP cassette proxy.

Reference: https://developers.openai.com/api/docs/guides/agents-api/sessions
Use --provider openai first, then the same scenarios with --provider gateway.
Only sessions created by this invocation are modified or deleted.
"""

import argparse
import json
import os
import time
import threading
from pathlib import Path

import httpx
import yaml

import record_cassette as recorder


PATH = "/v1/agents/sessions"
GROUPS = {
    "lifecycle": ("lifecycle", "history", "initial-input", "controls"),
    "streaming": ("stream", "disconnect", "stream-options", "reasoning"),
    "tools": ("tools", "tools-stream", "tool-error", "tools-cancel", "web-search", "mcp"),
    "validation": ("validation",),
}
SCENARIO_GROUP = {scenario: group for group, scenarios in GROUPS.items() for scenario in scenarios}


def save_scenario(output, name, capture):
    """Atomically replace one named scenario without changing other recorded exchanges."""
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
    temporary = output.with_suffix(".yaml.merge.tmp")
    temporary.write_text(yaml.safe_dump({"turns": turns}, allow_unicode=True, sort_keys=False))
    temporary.replace(output)


def request_headers(client, step):
    client.recording_turn = getattr(client, "recording_turn", 0) + 1
    return {"x-run-id": step, recorder.RECORDING_TURN_HEADER: str(client.recording_turn)}


def send(client, step, method, path=PATH, **kwargs):
    headers = request_headers(client, step)
    headers.update(kwargs.pop("headers", {}))
    response = client.request(method, path, headers=headers, **kwargs)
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
    for name, body in cases.items():
        response = send(client, name, "POST", json=body)
        if response.is_success:
            send(client, name + "/cleanup", "DELETE", PATH + "/" + response.json()["id"]).raise_for_status()
    for name, params in [("limit-zero", {"limit": 0}), ("limit-large", {"limit": 101}), ("order-invalid", {"order": "invalid"}), ("after-missing", {"after": "sess_missing"})]:
        send(client, name, "GET", params=params)
    for suffix in ["", "/turns", "/items"]:
        send(client, "missing" + suffix, "GET", PATH + "/sess_missing" + suffix)


def tools(client, direct, model, failure=False, cancel=False):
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
            send(client, "tool-result", "POST", path + "/events", json={"events": [{
                "type": "agent.session.input.tool_result", "turn_id": action["turn_id"],
                "call_id": action["call_id"], **({"success": False, "error": "weather service unavailable"} if failure else {"success": True, "output": "Paris is sunny, 20 C."}),
            }]}).raise_for_status()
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


def tools_stream(client, direct, model, _stream):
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
                    for action in event["session"]["required_actions"]:
                        send(client, "tool-result", "POST", f"{PATH}/{session_id}/events", json={"events": [{"type": "agent.session.input.tool_result", "turn_id": action["turn_id"], "call_id": action["call_id"], "success": True, "output": "Paris is sunny, 20 C."}]}).raise_for_status()
                elif event["type"] == "agent.session.idle":
                    break
        if session_id is None:
            raise RuntimeError("Creation stream provided no session ID")
        send(client, "completed-items", "GET", f"{PATH}/{session_id}/items", params={"order": "asc"}).raise_for_status()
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
        temporary = args.output_dir / f".{name}-{args.provider}.yaml.tmp"
        server = recorder._start_proxy(temporary, base.rstrip("/"), args.proxy_port)
        try:
            with httpx.Client(base_url=f"http://127.0.0.1:{args.proxy_port}", headers=headers, timeout=300) as client, httpx.Client(base_url=base, headers=headers, timeout=300) as direct:
                scenario = {"validation": validation, "tools": tools, "tools-stream": tools_stream, "controls": controls, "disconnect": disconnect, "stream-options": stream_options, "history": history, "initial-input": initial_input, "reasoning": reasoning}.get(name, lifecycle)
                if name == "tools-cancel":
                    tools(client, direct, model, cancel=True)
                elif name == "tool-error":
                    tools(client, direct, model, True)
                elif name in ["web-search", "mcp"]:
                    server_tools(client, direct, model, name)
                else:
                    scenario(client, direct, model, name == "stream")
        finally:
            recorder._stop_proxy(server)
        capture = yaml.safe_load(temporary.read_text())
        save_scenario(output, name, capture)
        temporary.unlink()
        print(f"Saved {name} in {output}", flush=True)


if __name__ == "__main__":
    main()
