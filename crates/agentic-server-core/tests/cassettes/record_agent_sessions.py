"""Record Agents session behavior through the shared HTTP cassette proxy.

Reference: https://developers.openai.com/api/docs/guides/agents-api/sessions
Use --provider openai first, then the same scenarios with --provider gateway.
Use an isolated test project. Only sessions and stores created by this run are modified or deleted. OpenAI documents no way
to delete a memory store, so the memory groups leave theirs in the project.
"""

import argparse
import json
import os
import time
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path

import httpx
import yaml

import record_cassette as recorder


PATH = "/v1/agents/sessions"
HISTORY_TOOL_SCENARIOS = (
    "history-function", "history-function-error", "history-function-cancel", "history-stream",
    "history-tool-search", "history-custom", "history-mcp-error",
)
GROUPS = {
    "lifecycle": ("lifecycle", "history", "initial-input", "controls", "cross-api-history", "compaction"),
    "streaming": ("stream", "disconnect", "stream-options", "reasoning"),
    "tools": ("tools", "tools-stream", "tool-error", "tools-cancel", "tools-validation", "tools-reconnect", "responses-tools", "web-search", "mcp"),
    "validation": ("validation",),
    "requires-action": ("tools-message",),
    "history-stores": ("history-stores", "history-validation", "history-api-boundary", "history-membership", "history-retrieval", "history-continuation", "history-store-switch", "history-delete-pending", "history-unhappy-tools", *HISTORY_TOOL_SCENARIOS, "history-multi-agent"),
    "memory-stores": ("store-lifecycle", "store-pages", "store-validation"),
    "memory-notes": ("note-lifecycle", "note-paths", "note-pages", "note-conflicts", "note-retries", "note-validation", "note-delete-validation"),
    "memory-tool": ("tool-notes", "tool-stores", "tool-read-options", "tool-errors", "tool-function", "tool-function-error",
                    "tool-function-cancel", "tool-stream", "tool-search", "tool-mixed", "tool-api-boundary", "tool-line-ranges", "tool-append", "tool-multi-agent", "tool-multi-agent-errors"),
    "multi-agent-lifecycle": ("multi-agent-validation", "multi-agent-summary", "multi-agent-subagents", "multi-agent", "multi-agent-stream", "multi-agent-limits", "multi-agent-history", "multi-agent-inputs", "multi-agent-history-store"),
    "multi-agent-client-actions": ("multi-agent-client-concurrent", "multi-agent-client-wait", "multi-agent-client-child-first", "multi-agent-client-child-first-error", "multi-agent-cancel-tool"),
    "multi-agent-tools": ("multi-agent-tools", "multi-agent-tool-error", "multi-agent-deferred-tools"),
    "multi-agent-coordination": ("multi-agent-cancel", "multi-agent-cancel-wait", "multi-agent-nested", "multi-agent-interrupt", "multi-agent-invalid-target", "multi-agent-interrupt-queued", "multi-agent-interrupt-root", "multi-agent-child-publication"),
}
SCENARIO_GROUP = {scenario: group for group, scenarios in GROUPS.items() for scenario in scenarios}
MULTI_AGENT_SCENARIOS = tuple(scenario for scenario, group in SCENARIO_GROUP.items() if group.startswith("multi-agent-"))


def save_scenario(output, name, capture, *, failure=None):
    """Retain actual traffic, labeling failed scenarios so validation cannot call them complete."""
    if not capture or not capture.get("turns") or any("transport_error" in turn["response"] for turn in capture["turns"]):
        raise RuntimeError(f"Incomplete capture for {name}")
    existing = yaml.safe_load(output.read_text()) if output.exists() else {"turns": []}
    order = GROUPS[SCENARIO_GROUP[name]]
    if any(turn.get("scenario") not in order for turn in existing["turns"]):
        raise ValueError(f"Unexpected or unnamed scenario in {output}")
    turns = [turn for turn in existing["turns"] if turn["scenario"] != name]
    outcome = {"scenario_failure": failure} if failure else {}
    turns.extend({"scenario": name, **outcome, **turn} for turn in capture["turns"])
    turns.sort(key=lambda turn: order.index(turn["scenario"]))
    for index, turn in enumerate(turns, 1):
        turn["filename"] = f"t{index}"
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(yaml.safe_dump({"turns": turns}, allow_unicode=True, sort_keys=False))


TURN_NUMBER = threading.Lock()


def request_headers(client, step):
    with TURN_NUMBER:
        client.recording_turn = turn = getattr(client, "recording_turn", 0) + 1
    return {"x-run-id": step, recorder.RECORDING_TURN_HEADER: str(turn)}


def send(client, step, method, path=PATH, *, beta=True, **kwargs):
    headers = request_headers(client, step)
    headers.update(kwargs.pop("headers", {}))
    request = client.build_request(method, path, headers=headers, **kwargs)
    if not beta or not path.startswith("/v1/agents/"):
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


def multi_agent_validation(client, direct, model, _stream=False):
    """Observe configuration defaults, malformed declarations, and update restrictions."""
    cases = {
        "null": None,
        "empty": {},
        "boolean": True,
        "array": [],
        "enabled": {"enabled": True},
        "disabled": {"enabled": False},
        "null-enabled": {"enabled": None},
        "string-enabled": {"enabled": "true"},
        "limit-only": {"max_concurrent_subagents": 2},
        "disabled-limit": {"enabled": False, "max_concurrent_subagents": 2},
        "limit": {"enabled": True, "max_concurrent_subagents": 2},
        "null-limit": {"enabled": True, "max_concurrent_subagents": None},
        "zero-limit": {"enabled": True, "max_concurrent_subagents": 0},
        "negative-limit": {"enabled": True, "max_concurrent_subagents": -1},
        "fraction-limit": {"enabled": True, "max_concurrent_subagents": 1.5},
        "string-limit": {"enabled": True, "max_concurrent_subagents": "2"},
        "large-limit": {"enabled": True, "max_concurrent_subagents": 4294967296},
        "unknown-field": {"enabled": True, "extra": True},
    }
    for name, config in cases.items():
        body = creation(model)
        body["agent"]["multi_agent"] = config
        body["input"] = "Reply OK. Do not create a subagent."
        response = send(client, "multi-" + name, "POST", json=body)
        if not response.is_success:
            continue
        session = response.json()["id"]
        path = f"{PATH}/{session}"
        try:
            wait_idle(direct, session)
            send(client, "multi-" + name + "-effective", "GET", path).raise_for_status()
            if name == "enabled":
                for label, update in (("disable", {"enabled": False}), ("limit", {"enabled": True, "max_concurrent_subagents": 1}), ("null", None)):
                    send(client, "multi-update-" + label, "POST", path, json={"agent": {"multi_agent": update}})
        finally:
            send(client, "multi-" + name + "-delete", "DELETE", path).raise_for_status()


def multi_agent_summary(client, direct, model):
    """Verify that summaries do not make an accepted multi-agent session fail at execution."""
    body = creation(model, stream=True)
    body["agent"].update(multi_agent={"enabled": True}, reasoning={"summary": "auto"})
    body["input"] = "Reply OK. Do not delegate or use tools."
    events = []
    with client.stream("POST", PATH, json=body, headers=request_headers(client, "multi-summary-create")) as response:
        response.raise_for_status()
        for line in response.iter_lines():
            if line.startswith("data: {"):
                events.append(json.loads(line[6:]))
    session = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
    path = f"{PATH}/{session}"
    try:
        if any(event["type"] == "agent.session.turn.failed" for event in events):
            raise RuntimeError("Accepted reasoning summary failed at execution")
        wait_idle(direct, session)
        for suffix in ("", "/items", "/turns", "/subagents"):
            send(client, "multi-summary" + suffix, "GET", path + suffix).raise_for_status()
    finally:
        send(client, "multi-summary-delete", "DELETE", path).raise_for_status()


def multi_agent_inputs(client, direct, model):
    """Observe whether public coordination items can be supplied as input to each API."""
    items = [
        {"type": "create_subagent_call", "agent_id": "agent_example", "model": model, "reasoning_effort": "medium", "content": []},
        {"type": "send_subagent_input_call", "sender_agent_id": "agent_example", "recipient_agent_id": "subagent_example", "content": []},
        {"type": "wait_for_subagents_call", "sender_agent_id": "agent_example", "recipient_agent_ids": []},
        {"type": "interrupt_subagent_call", "sender_agent_id": "agent_example", "recipient_agent_id": "subagent_example"},
    ]
    for item in items:
        item.update(id="call_example", status="completed")
        for api in ("responses", "conversations", "sessions"):
            path = PATH if api == "sessions" else "/v1/" + api
            body = {"model": model, "input": [item, {"role": "user", "content": "Reply OK."}]}
            if api == "conversations":
                body = {"items": [item]}
            elif api == "sessions":
                body = creation(model)
                body["agent"]["multi_agent"] = {"enabled": True}
                body["input"] = [item, {"role": "user", "content": "Reply OK."}]
            response = send(client, "multi-input-" + api + "-" + item["type"], "POST", path, json=body)
            if response.is_success:
                resource = response.json()["id"]
                if api == "sessions":
                    wait_idle(direct, resource)
                send(client, "multi-input-delete", "DELETE", path + "/" + resource).raise_for_status()


def validate_wait_lifecycle(events, items):
    """Check completed waits retain their identity/index across concurrent client actions."""
    waits = [event for event in events if event["type"] == "agent.session.turn.item.added" and event["item"]["type"] == "wait_for_subagents_call"]
    if not waits or not any(event["type"] == "agent.session.requires_action" for event in events):
        raise RuntimeError("Model did not exercise both a coordination wait and a client action")
    for added in waits:
        item_id = added["item"]["id"]
        done = [event for event in events if event["type"] == "agent.session.turn.item.done" and event["item"]["id"] == item_id]
        stored = [item for item in items if item["id"] == item_id]
        if len(done) != 1 or len(stored) != 1:
            raise RuntimeError(f"Wait {item_id} must have one completion and one stored item")
        if done[0]["item"]["status"] != "completed" or stored[0]["status"] != "completed":
            raise RuntimeError(f"Wait {item_id} remained unfinished")
        if any(done[0][key] != added[key] for key in ("output_index", "turn_id")):
            raise RuntimeError(f"Wait {item_id} changed its public address")


def validate_queued_interrupt(items, child_items):
    """Require the recorded queue-before-interrupt order and an actual child reply afterward."""
    sends = [(index, item) for index, item in enumerate(items) if item["type"] == "send_subagent_input_call"]
    interrupts = [(index, item) for index, item in enumerate(items) if item["type"] == "interrupt_subagent_call"]
    if not sends or not interrupts:
        raise RuntimeError("Model did not queue a task before interrupting")
    sent_at, sent = sends[0]
    interrupted_at, interrupted = interrupts[0]
    if sent_at >= interrupted_at or sent["recipient_agent_id"] != interrupted["recipient_agent_id"]:
        raise RuntimeError("The queued task must precede interruption of the same worker")
    if sent["status"] != "completed" or interrupted["status"] != "completed":
        raise RuntimeError("Queue and interrupt calls must complete")
    if not any(item.get("role") == "assistant" and item.get("status") == "completed"
               and any("QUEUED" in part.get("text", "") for part in item.get("content", []))
               for item in child_items):
        raise RuntimeError("The worker did not answer its queued task after interruption")


def validate_child_publication(before, items, turn, after):
    if before["status"] != "in_progress" or after["status"] != "in_progress":
        raise RuntimeError("The root must still be generating when the child's result becomes visible")
    if turn["status"] != "completed" or not any(
            item.get("role") == "assistant" and item.get("status") == "completed"
            and any("CHILD_DONE" in part.get("text", "") for part in item.get("content", []))
            for item in items["data"]):
        raise RuntimeError("The completed child's answer must be visible before the root finishes")


def multi_agent_child_publication(client, direct, model):
    """Observe a completed child while its parent is still producing a long answer."""
    body = creation(model)
    body["agent"]["multi_agent"] = {"enabled": True}
    body["agent"]["instructions"] = "Follow the assigned tasks exactly. Do not abbreviate the root task."
    body["input"] = "Create one worker with fork_turns none. Its entire task is: reply exactly CHILD_DONE. Immediately after creation returns, you yourself must spell out the integers from 1 through 1000 in English, one per line. Do not call any more tools or wait for the worker. Do not delegate the counting. Complete the counting even if the worker finishes."
    created = send(client, "publication-create", "POST", json=body)
    created.raise_for_status()
    path = f"{PATH}/{created.json()['id']}"
    with ExitStack() as cleanup:
        cleanup.callback(lambda: send(client, "publication-delete", "DELETE", path).raise_for_status())
        deadline = time.monotonic() + 120
        answer = child = None
        while time.monotonic() < deadline:
            parent = direct.get(path)
            parent.raise_for_status()
            children = direct.get(path + "/subagents")
            children.raise_for_status()
            for candidate in children.json()["data"]:
                history = direct.get(path + "/subagents/" + candidate["id"] + "/items")
                history.raise_for_status()
                answer = next((item for item in history.json()["data"] if item.get("role") == "assistant"
                               and item.get("status") == "completed"
                               and any("CHILD_DONE" in part.get("text", "") for part in item.get("content", []))), None)
                if answer:
                    child = candidate["id"]
                    break
            if answer or parent.json()["status"] != "in_progress":
                break
            time.sleep(0.3)
        before = send(client, "publication-parent-before", "GET", path)
        before.raise_for_status()
        send(client, "publication-subagents", "GET", path + "/subagents").raise_for_status()
        if not answer:
            raise RuntimeError("No completed child answer became visible while the root was running")
        child_path = path + "/subagents/" + child + "/items"
        items = send(client, "publication-child-items", "GET", child_path, params={"order": "asc"})
        items.raise_for_status()
        turn = send(client, "publication-child-turn", "GET", path + "/turns/" + answer["turn_id"])
        turn.raise_for_status()
        after = send(client, "publication-parent-after", "GET", path)
        after.raise_for_status()
        validate_child_publication(before.json(), items.json(), turn.json(), after.json())
        send(client, "publication-cancel", "POST", path + "/events", json={"events": [{"type": "agent.session.input.cancel"}]}).raise_for_status()
        wait_idle(direct, created.json()["id"])
        final = send(client, "publication-child-after-cancel", "GET", child_path, params={"order": "asc"})
        final.raise_for_status()
        if final.json() != items.json():
            raise RuntimeError("Cancelling the root changed the completed child's history")
        send(client, "publication-root-items", "GET", path + "/items", params={"order": "asc"}).raise_for_status()
        send(client, "publication-final-parent", "GET", path).raise_for_status()


def multi_agent(client, direct, model, scenario):
    """Delegate a bounded task and capture the public coordination and child history."""
    stream = scenario not in ("multi-agent", "multi-agent-subagents")
    tools = scenario in ("multi-agent-tools", "multi-agent-tool-error")
    child_first = scenario in ("multi-agent-client-child-first", "multi-agent-client-child-first-error")
    tool_error = scenario in ("multi-agent-tool-error", "multi-agent-client-child-first-error")
    body = creation(model, stream)
    body["agent"]["multi_agent"] = {"enabled": True, "max_concurrent_subagents": 2}
    body["agent"]["instructions"] = "Follow the requested delegation. Give each subagent a short task. Wait for its answer, then reply briefly."
    body["input"] = "Create exactly one subagent, then send it an input asking it to compute 17 * 19. Wait for that subagent's answer and report the number. Do not solve it yourself."
    if child_first or scenario in ("multi-agent-client-concurrent", "multi-agent-client-wait"):
        body["agent"]["instructions"] = "The main agent must follow the user request. Subagents must follow only their assigned task and must not create other subagents. Keep answers brief."
        body["agent"]["tools"] = [{"type":"function", "name":"get_weather", "description":"Get the weather for a city", "parameters":{"type":"object", "properties":{"city":{"type":"string"}}, "required":["city"], "additionalProperties":False}}]
        body["input"] = "First create exactly one worker. Tell it to wait for a message from you before answering. While it waits, call get_weather for Paris yourself. After the client answers, send the weather result to that worker and ask it to reply with a short acknowledgement. Wait for that acknowledgement, then report both results. You must call get_weather after creating the worker."
        if scenario == "multi-agent-client-wait":
            body["input"] = "Use two separate tool-calling rounds. In the first round, only create exactly one worker and give it this task: spell out the integers from 1 through 200 in English, without delegating or waiting for messages. Wait for the create tool's result before the second round. In that second round, emit the wait-for-subagent tool and get_weather for Paris together in one parallel tool-call batch while the worker runs. Do not wait for either result before emitting the other call. After both finish, report the weather and confirm that the worker finished, without repeating its list."
        elif child_first:
            body["input"] = "First create exactly one worker and give it this task: spell out the integers from 1 through 100 in English, without delegating or waiting for messages. As soon as creation returns, call get_weather for Paris yourself while the worker runs. Do not wait for the worker before calling get_weather. After the client answers, call the wait-for-subagent tool even if the worker has already finished, then report both results briefly. If the client tool fails, report its failure without retrying."
    if scenario == "multi-agent-limits":
        body["agent"]["multi_agent"]["max_concurrent_subagents"] = 1
        body["input"] = "Attempt to create two subagents concurrently, each to spell out the numbers 1 through 30. Give each child only that spelling task, without copying the parent conversation; children must not delegate or wait for other agents. If the second creation fails because of the concurrency limit, wait for the first to finish, then try the second once. Report whether the limit blocked a concurrent child and whether a slot became reusable."
    if scenario == "multi-agent-nested":
        body["input"] = "Create one coordinator subagent. Instruct that subagent to create its own worker subagent to compute 17 * 19, wait for that worker, then return the result. Wait for the coordinator. You must delegate two levels deep, not create both children yourself."
    if scenario == "multi-agent-interrupt":
        body["input"] = "Create a worker subagent to spell out the numbers 1 through 1000. Immediately interrupt that worker while it is running. Then send the same worker a follow-up task to reply with STOPPED and wait for it. Do not create a second worker. Report its final reply."
    if scenario == "multi-agent-invalid-target":
        body["input"] = "Test error recovery: first try sending the message hello to the nonexistent subagent subagent_00000000000000000000000000000000; also attempt to interrupt that nonexistent subagent. Actually invoke both tools and report their errors. Then create a real worker to compute 17 * 19, wait for it, and report its result."
    if scenario == "multi-agent-interrupt-queued":
        body["input"] = "Create a worker subagent to spell out the numbers 1 through 1000. While it is still running, send it a follow-up task asking it to reply QUEUED, then immediately interrupt it. Do not send anything else. Wait for the worker, then report every reply it gave."
    if scenario == "multi-agent-interrupt-root":
        body["input"] = "Create one subagent and instruct it to call its interrupt tool on the root agent /root, then report the exact tool result to you. Wait for that subagent and report what it said."
    if scenario == "multi-agent-deferred-tools":
        body["agent"]["tools"] = [
            {"type": "function", "name": "delayed_weather", "description": "Get deferred weather for a city.", "defer_loading": True, "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}},
            {"type": "tool_search"},
        ]
        body["input"] = ("Discover delayed_weather and call it for Paris yourself. Then create exactly one subagent and ask it to call "
                         "delayed_weather for Rome if that tool is available to it, or to say that it is unavailable. "
                         "Wait for its answer and report both results.")
    if tools:
        body["agent"]["tools"] = [
            {"type": "function", "name": "get_weather", "description": "Get weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}},
            {"type": "web_search"},
            {"type": "mcp", "server_label": "openai_docs", "transport": {"type": "http", "server_url": "https://developers.openai.com/mcp"}, "allowed_tools": ["search_openai_docs"], "required": True},
        ]
        body["input"] = "Call get_weather for Paris yourself. Create two subagents: one must use web search to find serde_json's documentation URL; the other must use openai_docs search_openai_docs to find the Responses API documentation URL. Wait for both results. Report all three results briefly. If a tool fails, report the failure without retrying it."
    events = []
    early_client_call = False
    handled_calls, repeated_actions = set(), []
    previous_actions = None
    child_finished_before_result = False
    if stream:
        with client.stream("POST", PATH, json=body, headers=request_headers(client, "multi-create")) as response:
            response.raise_for_status()
            for line in response.iter_lines():
                if not line.startswith("data: {"):
                    continue
                event = json.loads(line[6:])
                events.append(event)
                if event["type"] == "agent.session.created":
                    session = event["session"]["id"]
                elif event["type"] == "agent.session.requires_action":
                    actions = event["session"]["required_actions"]
                    if actions == previous_actions:
                        repeated_actions.extend(action["call_id"] for action in actions)
                    previous_actions = actions
                    if child_first or scenario in ("multi-agent-client-concurrent", "multi-agent-client-wait"):
                        # OpenAI can deliver requires_action before subagent.created even after create_subagent_call starts.
                        early_client_call |= not any(event.get("item", {}).get("type") == "create_subagent_call" for event in events)
                        listed = send(client, "multi-subagents-during-client-call", "GET", f"{PATH}/{session}/subagents")
                        listed.raise_for_status()
                        children = [child["id"] for child in listed.json()["data"]]
                        for index, child in enumerate(children):
                            send(client, f"multi-child-during-client-call-{index}", "GET", f"{PATH}/{session}/subagents/{child}/items").raise_for_status()
                        if child_first and not handled_calls:
                            deadline = time.monotonic() + 180
                            while time.monotonic() < deadline:
                                children = [child["id"] for child in direct.get(f"{PATH}/{session}/subagents").raise_for_status().json()["data"]]
                                completed = [direct.get(f"{PATH}/{session}/subagents/{child}/items").raise_for_status().json()["data"] for child in children]
                                if completed and all(any(item.get("role") == "assistant" and item.get("status") == "completed" for item in items) for items in completed):
                                    child_finished_before_result = True
                                    break
                                time.sleep(0.2)
                            for index, child in enumerate(children):
                                send(client, f"multi-child-before-result-{index}", "GET", f"{PATH}/{session}/subagents/{child}/items").raise_for_status()
                            # Leave enough time for the coordinator to reach its stable client-output wait.
                            time.sleep(0.5)
                    for action in actions:
                        if action["call_id"] in handled_calls:
                            continue
                        handled_calls.add(action["call_id"])
                        result = {"success": False, "error": "weather service unavailable"} if tool_error else {"success": True, "output": "Paris is sunny, 20 C."}
                        send(client, "multi-tool-result", "POST", f"{PATH}/{session}/events", json={"events": [{"type": "agent.session.input.tool_result", "turn_id": action["turn_id"], "call_id": action["call_id"], **result}]}).raise_for_status()
    else:
        response = send(client, "multi-create", "POST", json=body)
        response.raise_for_status()
        session = response.json()["id"]
    path = f"{PATH}/{session}"
    try:
        if repeated_actions:
            raise RuntimeError(f"Unchanged required actions were emitted again: {repeated_actions}")
        if child_first and not child_finished_before_result:
            raise RuntimeError("The worker did not finish before the client tool result")
        if early_client_call:
            raise RuntimeError("Root requested a client tool before creating its worker")
        failures = [event["turn"]["error"] for event in events if event["type"] == "agent.session.turn.failed"]
        if failures:
            raise RuntimeError(f"Delegation failed: {failures}")
        wait_idle(direct, session)
        subagents = {event["subagent"]["id"] for event in events if event["type"] == "agent.session.subagent.created"}
        if stream and not subagents:
            raise RuntimeError("Model did not create a subagent")
        if scenario == "multi-agent-nested" and not any(event["subagent"]["parent_agent_id"] in subagents for event in events if event["type"] == "agent.session.subagent.created"):
            raise RuntimeError("Model did not delegate to a grandchild")
        if scenario == "multi-agent-subagents":
            listed = send(client, "multi-list-subagents", "GET", path + "/subagents")
            listed.raise_for_status()
            subagents = {agent["id"] for agent in listed.json()["data"]}
            if not subagents:
                raise RuntimeError("Non-streaming session did not expose its subagents")
            for label, params in (("ascending", {"order":"asc"}), ("page", {"limit":1}), ("after", {"after":next(iter(subagents))}), ("unknown", {"unknown":"x"}), ("bad-cursor", {"after":"subagent_missing"}), ("bad-limit", {"limit":"bad"}), ("zero-limit", {"limit":0}), ("bad-order", {"order":"bad"})):
                send(client, "multi-list-" + label, "GET", path + "/subagents", params=params)
            send(client, "multi-list-missing-session", "GET", PATH + "/sess_missing/subagents")
        child_types, child_history = set(), []
        for index, subagent in enumerate(sorted(subagents)):
            child_items = send(client, f"multi-created-child-{index}-items", "GET", path + "/subagents/" + subagent + "/items", params={"order": "asc"})
            child_items.raise_for_status()
            child_types.update(item["type"] for item in child_items.json()["data"])
            child_history.extend(child_items.json()["data"])
            if scenario == "multi-agent-history":
                child_history_edges(client, direct, model, path, subagent, child_items.json()["data"])
            for child_turn in dict.fromkeys(item["turn_id"] for item in child_items.json()["data"]):
                send(client, f"multi-created-child-{index}-turn", "GET", path + "/turns/" + child_turn)
                send(client, f"multi-created-child-{index}-root-turn-items", "GET", path + "/turns/" + child_turn + "/items")
                send(client, f"multi-created-child-{index}-turn-items", "GET", path + "/subagents/" + subagent + "/turns/" + child_turn + "/items").raise_for_status()
        previous_turns = {turn["id"] for turn in direct.get(path + "/turns", params={"limit": 100}).json()["data"]}
        send(client, "multi-followup", "POST", path + "/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Send an input to the same subagent asking for 23 * 29. Wait until that subagent replies. Report its answer. Do not create a new subagent or compute it yourself."}]}]}]}).raise_for_status()
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            turns = direct.get(path + "/turns", params={"limit": 100}).json()["data"]
            new_turns = [turn for turn in turns if turn["id"] not in previous_turns]
            if new_turns and all(turn["status"] not in ("queued", "in_progress", "waiting") for turn in new_turns):
                break
            time.sleep(0.3)
        else:
            raise TimeoutError("Multi-agent follow-up turn did not finish")
        wait_idle(direct, session)
        for index, subagent in enumerate(sorted(subagents)):
            send(client, f"multi-followup-child-{index}-items", "GET", path + "/subagents/" + subagent + "/items", params={"order": "asc"}).raise_for_status()
        send(client, "multi-completed", "GET", path).raise_for_status()
        items = send(client, "multi-items", "GET", path + "/items", params={"order": "asc", "limit": 100})
        items.raise_for_status()
        if scenario == "multi-agent-client-wait":
            validate_wait_lifecycle(events, items.json()["data"])
        item_types = {item["type"] for item in items.json()["data"]}
        if "create_subagent_call" not in item_types:
            raise RuntimeError("Root history did not contain the delegation")
        if tools and not ({"web_search_call", "mcp_call"} <= child_types and {"function_call", "function_call_output"} <= item_types):
            raise RuntimeError(f"Mixed tool scenario was not exercised: root={item_types}, children={child_types}")
        if scenario == "multi-agent-deferred-tools" and not any(item.get("name") == "delayed_weather" for item in items.json()["data"]):
            raise RuntimeError("Root did not load and call the deferred function")
        if scenario == "multi-agent-interrupt-queued":
            validate_queued_interrupt(items.json()["data"], child_history)
        # OpenAI rejects an interrupt that targets the root with this tool result and records no call item.
        if scenario == "multi-agent-interrupt-root" and ("not a spawned agent" not in json.dumps(child_history) or "interrupt_subagent_call" in child_types):
            raise RuntimeError(f"Root interrupt was not rejected as OpenAI records it: children={child_types}")
        if scenario == "multi-agent-interrupt" and "interrupt_subagent_call" not in item_types:
            raise RuntimeError("Model did not exercise interruption")
        turns = send(client, "multi-turns", "GET", path + "/turns", params={"order": "asc", "limit": 100})
        turns.raise_for_status()
        if any(turn["status"] != "completed" for turn in turns.json()["data"]):
            raise RuntimeError(f"Delegation did not complete: {turns.json()}")
        for index, turn in enumerate(turns.json()["data"]):
            send(client, f"multi-turn-{index}", "GET", path + "/turns/" + turn["id"]).raise_for_status()
            send(client, f"multi-turn-{index}-items", "GET", path + "/turns/" + turn["id"] + "/items", params={"order": "asc"})
            if subagent := turn.get("subagent_id"):
                send(client, f"multi-child-{index}-items", "GET", path + "/subagents/" + subagent + "/items", params={"order": "asc"}).raise_for_status()
                send(client, f"multi-child-{index}-turn-items", "GET", path + "/subagents/" + subagent + "/turns/" + turn["id"] + "/items", params={"order": "asc"}).raise_for_status()
        send(client, "multi-missing-child-items", "GET", path + "/subagents/subagent_missing/items")
        send(client, "multi-missing-child-turn-items", "GET", path + "/subagents/subagent_missing/turns/turn_missing/items")
    finally:
        send(client, "multi-delete", "DELETE", path).raise_for_status()


def child_history_edges(client, direct, model, path, child, items):
    """Pagination, ownership, and malformed parameters on both child history routes."""
    child_path = path + "/subagents/" + child
    root_turn = direct.get(path + "/turns").json()["data"][0]["id"]
    send(client, "multi-child-root-turn", "GET", child_path + "/turns/" + root_turn + "/items")
    send(client, "multi-child-missing-turn", "GET", child_path + "/turns/turn_missing/items")
    cases = {"zero-limit": {"limit": 0}, "large-limit": {"limit": 101}, "bad-limit": {"limit": "no"}, "bad-order": {"order": "up"}, "unknown-query": {"extra": "yes"}, "missing-cursor": {"after": "msg_missing"}, "root-cursor": {"after": direct.get(path + "/items").json()["data"][0]["id"]}}
    for label, params in cases.items():
        send(client, "multi-child-" + label, "GET", child_path + "/items", params=params)
    for order in ("asc", "desc"):
        page = send(client, "multi-child-first-" + order, "GET", child_path + "/items", params={"order": order, "limit": 1})
        page.raise_for_status()
        if page.json()["last_id"]:
            send(client, "multi-child-next-" + order, "GET", child_path + "/items", params={"order": order, "limit": 1, "after": page.json()["last_id"]}).raise_for_status()
    if items:
        send(client, "multi-child-turn-cursor", "GET", child_path + "/turns/" + items[0]["turn_id"] + "/items", params={"order": "asc", "after": items[0]["id"]}).raise_for_status()
    other = send(client, "multi-foreign-create", "POST", json=creation(model))
    other.raise_for_status()
    other_path = f"{PATH}/{other.json()['id']}"
    try:
        wait_idle(direct, other.json()["id"])
        send(client, "multi-foreign-child", "GET", other_path + "/subagents/" + child + "/items")
        if items:
            send(client, "multi-foreign-turn", "GET", other_path + "/subagents/" + child + "/turns/" + items[0]["turn_id"] + "/items")
    finally:
        send(client, "multi-foreign-delete", "DELETE", other_path).raise_for_status()


def multi_agent_history_store(client, direct, model):
    """Record whether history-store search returns a child's transcript."""
    marker = "14187"
    with ExitStack() as cleanup:
        store = send(client, "multi-store-create", "POST", STORES, json={})
        store.raise_for_status()
        store_id = store.json()["id"]
        cleanup.callback(lambda: send(client, "multi-store-delete", "DELETE", f"{STORES}/{store_id}").raise_for_status())
        body = creation(model, stream=True)
        body["agent"].update(tools=[{"type": "history", "store_id": store_id}], multi_agent={"enabled": True, "max_concurrent_subagents": 1})
        body["agent"]["instructions"] = "Follow the requested delegation exactly."
        # A search hit carries its turn, so a hit on the child's answer stays distinct from a root that repeats it.
        body["input"] = ("Create exactly one subagent and ask it to compute 4729 * 3 and reply with only the number. "
                         "Wait for its answer, then reply only DONE. Never write the number yourself.")
        events = []
        with client.stream("POST", PATH, json=body, headers=request_headers(client, "multi-store-source")) as response:
            response.raise_for_status()
            events.extend(json.loads(line[6:]) for line in response.iter_lines() if line.startswith("data: {"))
        source_id = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
        path = f"{PATH}/{source_id}"
        cleanup.callback(lambda: send(client, "multi-store-source-delete", "DELETE", path).raise_for_status())
        wait_idle(direct, source_id)
        children = [event["subagent"]["id"] for event in events if event["type"] == "agent.session.subagent.created"]
        if not children:
            raise RuntimeError("Model did not create a subagent")
        child = send(client, "multi-store-child-items", "GET", f"{path}/subagents/{children[0]}/items", params={"order": "asc"})
        child.raise_for_status()
        if marker not in child.text:
            raise RuntimeError("Subagent did not answer with the marker")
        send(client, "multi-store-root-items", "GET", path + "/items", params={"order": "asc", "limit": 100}).raise_for_status()
        reader = creation(model)
        reader["agent"]["tools"] = [{"type": "history", "store_id": store_id}]
        reader["input"] = (f"Call history.search exactly once with query {marker} and session_id {source_id}. "
                           "Report the hits without calling any other tool.")
        created = send(client, "multi-store-reader", "POST", json=reader)
        created.raise_for_status()
        reader_path = f"{PATH}/{created.json()['id']}"
        cleanup.callback(lambda: send(client, "multi-store-reader-delete", "DELETE", reader_path).raise_for_status())
        wait_idle(direct, created.json()["id"])
        items = send(client, "multi-store-reader-items", "GET", reader_path + "/items", params={"order": "asc", "limit": 100})
        items.raise_for_status()
        if not any(item.get("name") == "history.search" for item in items.json()["data"]):
            raise RuntimeError("Reader did not call history.search")


def multi_agent_cancel(client, direct, model, wait=False, tool=False):
    """Cancel during delegation, repeat cancellation, then reuse a child in a new turn."""
    body = creation(model, True)
    body["agent"]["multi_agent"] = {"enabled": True, "max_concurrent_subagents": 2}
    body["input"] = "Create two subagents and ask each to spell out the numbers 1 through 1000. Wait for their results."
    if tool:
        body["agent"]["tools"] = [{"type": "function", "name": "get_weather", "description": "Get the weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}}]
        body["input"] = "Create one subagent. Tell it to use its wait tool to wait for a follow-up from you before finishing. Immediately call get_weather for Paris yourself while that child waits. Do not wait for the child before calling get_weather."
    session = None
    children = set()
    cancelled = False
    try:
        with client.stream("POST", PATH, json=body, headers=request_headers(client, "multi-cancel-create")) as response:
            response.raise_for_status()
            for line in response.iter_lines():
                if not line.startswith("data: {"):
                    continue
                event = json.loads(line[6:])
                if event["type"] == "agent.session.created":
                    session = event["session"]["id"]
                elif event["type"] == "agent.session.subagent.created":
                    children.add(event["subagent"]["id"])
                ready = event["type"] == "agent.session.subagent.created" if not wait else event["type"] == "agent.session.turn.item.added" and event["item"]["type"] == "wait_for_subagents_call"
                if tool:
                    ready = event["type"] == "agent.session.requires_action"
                if ready and not cancelled:
                    send(client, "multi-cancel", "POST", f"{PATH}/{session}/events", json={"events": [{"type": "agent.session.input.cancel"}]}).raise_for_status()
                    cancelled = True
        if not cancelled:
            raise RuntimeError("The stream did not reach the requested cancellation boundary")
        path = f"{PATH}/{session}"
        wait_idle(direct, session)
        send(client, "multi-cancel-session", "GET", path).raise_for_status()
        send(client, "multi-cancel-turns", "GET", path + "/turns").raise_for_status()
        before = send(client, "multi-cancel-items", "GET", path + "/items", params={"order": "asc"})
        before.raise_for_status()
        for index, child in enumerate(sorted(children)):
            child_items = send(client, f"multi-cancel-child-{index}", "GET", path + "/subagents/" + child + "/items", params={"order": "asc"})
            if child_items.is_success:
                for turn in dict.fromkeys(item["turn_id"] for item in child_items.json()["data"]):
                    send(client, f"multi-cancel-child-{index}-turn", "GET", path + "/turns/" + turn)
        send(client, "multi-cancel-again", "POST", path + "/events", json={"events": [{"type": "agent.session.input.cancel"}]})
        previous = direct.get(path + "/turns").json()["data"][0]["id"]
        send(client, "multi-cancel-followup", "POST", path + "/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Send a follow-up to the first subagent already created, asking it to reply STOPPED. Wait for its reply. Do not create a new subagent."}]}]}]}).raise_for_status()
        finish_session_tools(client, direct, path, "multi-cancel-followup", after_turn=previous)
        after = send(client, "multi-cancel-followup-items", "GET", path + "/items", params={"order": "asc", "limit": 100})
        after.raise_for_status()
        initial_calls = [item["id"] for item in before.json()["data"] if item["type"] == "create_subagent_call"]
        final_calls = [item["id"] for item in after.json()["data"] if item["type"] == "create_subagent_call"]
        if final_calls != initial_calls or not any(item["type"] == "send_subagent_input_call" and item["recipient_agent_id"] in children and item["status"] == "completed" for item in after.json()["data"]):
            raise RuntimeError("Cancellation follow-up did not reuse an existing child")
        for index, child in enumerate(sorted(children)):
            send(client, f"multi-cancel-followup-child-{index}", "GET", path + "/subagents/" + child + "/items", params={"order": "asc", "limit": 100}).raise_for_status()
    finally:
        if session:
            send(client, "multi-cancel-delete", "DELETE", f"{PATH}/{session}").raise_for_status()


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


def tools(client, direct, model, failure=False, cancel=False, result_case=None, *, additional_tools=(), prompt=None):
    body = creation(model)
    body["agent"]["tools"] = [{"type": "function", "name": "get_weather", "description": "Get weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}}]
    body["agent"]["tools"].extend(additional_tools)
    body["input"] = prompt or "Call get_weather for Paris. Then report the result in one sentence."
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
            cancelled = send(client, "cancelled-turns", "GET", path + "/turns")
            cancelled.raise_for_status()
            send(client, "followup", "POST", path + "/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Do not call any tools. Reply with OK."}]}]}]}).raise_for_status()
            finish_session_tools(client, direct, path, "cancel-followup", after_turn=cancelled.json()["data"][0]["id"])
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


def tools_stream(client, direct, model, _stream=False, message=False, *, additional_tools=(), prompt=None):
    """Answer streamed required actions; with message, first send user input while the turn waits."""
    body = creation(model, True)
    body["agent"]["tools"] = [{"type": "function", "name": "get_weather", "description": "Get weather for a city.", "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": False}}]
    body["agent"]["tools"].extend(additional_tools)
    body["input"] = prompt or "Call get_weather for Paris. Then report the result in one sentence."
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
                        if action.get("name", "").startswith(("history.", "notes.")):
                            raise RuntimeError("A hosted store tool was routed to the client")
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


def finish_session_tools(client, direct, path, step, outputs=None, after_turn=None, *, allow_failed=False, before_result=None):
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
            if session["status"] == "failed" and not allow_failed:
                raise RuntimeError(f"{step} failed")
            return session
        actions = [action for action in session["required_actions"] if action["call_id"] not in submitted]
        if actions:
            send(client, step + "-required", "GET", path).raise_for_status()
        for action in actions:
            if action.get("name", "").startswith(("history.", "notes.")):
                raise RuntimeError("A hosted store tool was routed to the client")
            if before_result is not None:
                before_result()
                before_result = None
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


def run_mixed_tools(client, direct, model, name, declarations, prompt, *, allow_failed=False):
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
        session = finish_session_tools(client, direct, path, name, allow_failed=allow_failed)
        for suffix in ["", "/items", "/turns"]:
            send(client, name + "-completed" + suffix, "GET", path + suffix).raise_for_status()
        if session["status"] == "idle":
            latest = direct.get(path + "/turns", params={"order": "desc", "limit": 1})
            latest.raise_for_status()
            previous_turn = latest.json()["data"][0]["id"]
            send(client, name + "-followup", "POST", path + "/events", json={"events": [{"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": "Using the previous results, summarize what you found. Do not call tools again."}]}]}]}).raise_for_status()
            finish_session_tools(client, direct, path, name + "-followup", after_turn=previous_turn)
            send(client, name + "-followup-items", "GET", path + "/items").raise_for_status()
        elif session["status"] == "failed":
            event = {"events": [{"type": "agent.session.input.message", "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "Reply OK."}]}]}]}
            send(client, name + "-failed-followup", "POST", path + "/events", json=event)
            send(client, name + "-failed-update", "POST", path, json={"agent": {"tools": []}}).raise_for_status()
            send(client, name + "-failed-followup-after-update", "POST", path + "/events", json=event)
            send(client, name + "-failed-final-items", "GET", path + "/items").raise_for_status()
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


def history_api_boundary(client, _direct, model):
    """Observe the API and nesting boundaries of the Agents-only history declaration."""
    history = {"type": "history"}
    cases = (
        ("session-top-level-tools", PATH, {"agent": {"model": model}, "tools": [history]}),
        ("session-nested-settings-tools", PATH, {"agent": {"model": model, "settings": {"tools": [history]}}}),
        ("session-agent-array", PATH, {"agent": [{"model": model, "tools": [history]}]}),
        ("session-tools-object", PATH, {"agent": {"model": model, "tools": history}}),
        ("session-history-extra-field", PATH, {"agent": {"model": model, "tools": [{**history, "stores": []}]}}),
        ("responses-history", "/v1/responses", {"model": model, "input": "Reply OK.", "tools": [history]}),
        ("conversation-history", "/v1/conversations", {"tools": [history]}),
    )
    for label, path, body in cases:
        response = send(client, "boundary-" + label, "POST", path, json=body)
        if response.is_success:
            send(client, "boundary-cleanup-" + label, "DELETE", f"{path}/{response.json()['id']}").raise_for_status()


def history_validation(client, _direct, _model, _stream=False):
    """Capture accepted values and complete error envelopes without predicting either."""
    with ExitStack() as cleanup:
        created = send(client, "validation-store", "POST", STORES,
                       json={"name": "Validation", "metadata": {"original": "kept"}})
        created.raise_for_status()
        store = created.json()["id"]
        path = f"{STORES}/{store}"
        delete = cleanup.enter_context(ExitStack())
        delete.callback(lambda: send(client, "validation-delete", "DELETE", path).raise_for_status())

        def remember_created(response, label):
            if response.is_success:
                new_id = response.json()["id"]
                cleanup.callback(lambda: send(client, "validation-cleanup-" + label,
                                              "DELETE", f"{STORES}/{new_id}").raise_for_status())

        cases = {
            "omitted": {}, "empty-name": {"name": ""}, "unicode-name": {"name": "旅行 🧳"},
            "null-name": {"name": None}, "number-name": {"name": 3},
            "boolean-name": {"name": True}, "array-name": {"name": []},
            "empty-metadata": {"metadata": {}}, "null-metadata": {"metadata": None},
            "string-metadata": {"metadata": "invalid"}, "array-metadata": {"metadata": []},
            "number-value": {"metadata": {"key": 3}}, "null-value": {"metadata": {"key": None}},
            "boolean-value": {"metadata": {"key": True}}, "object-value": {"metadata": {"key": {}}},
            "unicode-metadata": {"metadata": {"旅行": "行李 🧳"}},
            "long-key": {"metadata": {"k" * 65: "value"}},
            "long-value": {"metadata": {"key": "v" * 513}},
            "many-keys": {"metadata": {f"key{i}": "value" for i in range(17)}},
            "unknown": {"extra": True},
        }
        for operation, target in (("create", STORES), ("update", path)):
            for label, fields in cases.items():
                response = send(client, f"validation-{operation}-{label}", "POST", target, json=fields)
                if operation == "create":
                    remember_created(response, label)
            for label, value in (("array-body", []), ("null-body", None), ("false-body", False),
                                 ("zero-body", 0), ("empty-string-body", ""), ("string-body", "invalid"),
                                 ("nonempty-array-body", ["invalid"]), ("true-body", True)):
                response = send(client, f"validation-{operation}-{label}", "POST", target,
                                content=json.dumps(value), headers={"Content-Type": "application/json"})
                if operation == "create":
                    remember_created(response, label)
        # Member pages contain only this run's resource, including on shared test projects.
        for label, params in (
            ("minimum", {"limit": 1}), ("maximum", {"limit": 100}),
            ("zero", {"limit": 0}), ("negative", {"limit": -1}), ("large", {"limit": 101}),
            ("text-limit", {"limit": "many"}), ("fractional-limit", {"limit": "1.5"}),
            ("empty-limit", {"limit": ""}), ("empty-page", {"page": ""}),
            ("invalid-page", {"page": "!"}), ("unknown", {"extra": "value"}),
            ("after", {"after": "sess_missing"}), ("before", {"before": "sess_missing"}),
            ("order", {"order": "asc"}),
        ):
            send(client, "validation-members-" + label, "GET", path + "/sessions", params=params)
        missing = STORES + "/histstore_missing"
        for label, method, suffix, kwargs in (
            ("retrieve", "GET", "", {}), ("update", "POST", "", {"json": {"name": "Missing"}}),
            ("members", "GET", "/sessions", {}), ("delete", "DELETE", "", {}),
        ):
            send(client, "validation-missing-" + label, method, missing + suffix, **kwargs)
        send(client, "validation-final-store", "GET", path).raise_for_status()
        delete.close()
        send(client, "validation-repeat-delete", "DELETE", path)
        send(client, "validation-deleted-update", "POST", path, json={"name": "Deleted"})
        send(client, "validation-deleted-members", "GET", path + "/sessions")


def history_membership(client, direct, model, _stream=False):
    """Distinguish current tool access from historical store enrollment."""
    with ExitStack() as cleanup:
        stores = []
        for label in ("a", "b"):
            response = send(client, "membership-store-" + label, "POST", STORES,
                            json={"name": "Membership " + label})
            response.raise_for_status()
            store = response.json()["id"]
            stores.append(store)
            cleanup.callback(lambda id=store, name=label: send(client, "membership-delete-store-" + name,
                                                   "DELETE", f"{STORES}/{id}").raise_for_status())
        a, b = ({"type": "history", "store_id": id} for id in stores)
        body = creation(model)
        body["agent"]["tools"] = [a]
        body["input"] = "The membership test marker is amber-orchid-527. Reply OK."
        response = send(client, "membership-create", "POST", json=body)
        response.raise_for_status()
        session = response.json()["id"]
        session_path = f"{PATH}/{session}"
        cleanup.callback(lambda: send(client, "membership-delete-session", "DELETE", session_path).raise_for_status())
        wait_idle(direct, session)
        send(client, "membership-original-items", "GET", session_path + "/items").raise_for_status()
        for label, settings in (
            ("duplicate-same", {"tools": [a, a]}), ("duplicate-different", {"tools": [a, b]}),
            ("remove", {"tools": []}), ("omit", {"instructions": "Reply briefly."}),
            ("switch-b", {"tools": [b]}), ("switch-a", {"tools": [a]}),
            ("missing-store", {"tools": [{"type": "history", "store_id": "histstore_missing"}]}),
            ("unknown-field", {"tools": [{**a, "extra": True}]}),
            ("auto-store", {"tools": [{"type": "history"}]}),
        ):
            response = send(client, "membership-" + label, "POST", session_path, json={"agent": settings})
            if response.is_success:
                for tool in response.json()["agent"]["tools"]:
                    if tool["type"] == "history" and tool["store_id"] not in stores:
                        new_id = tool["store_id"]
                        stores.append(new_id)
                        cleanup.callback(lambda id=new_id, name=label: send(client, "membership-delete-auto-" + name,
                                                               "DELETE", f"{STORES}/{id}").raise_for_status())
            send(client, "membership-" + label + "-session", "GET", session_path).raise_for_status()
            for index, store in enumerate(stores):
                history_pages(client, f"membership-{label}-store-{index}", f"{STORES}/{store}/sessions", {session})
        send(client, "membership-retained-items", "GET", session_path + "/items").raise_for_status()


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


def history_multi_agent(client, direct, model, _stream=False):
    """Keep the multi-agent capability probe independent of ordinary history retrieval."""
    with ExitStack() as cleanup:
        store = send(client, "multi-agent-store", "POST", STORES, json={})
        store.raise_for_status()
        store_id = store.json()["id"]
        cleanup.callback(lambda: send(client, "delete-multi-agent-store", "DELETE", f"{STORES}/{store_id}").raise_for_status())
        body = creation(model)
        body["agent"].update(tools=[{"type": "history", "store_id": store_id}], multi_agent={"enabled": True})
        body["input"] = "Ask a subagent to use history search for cobalt and return its result."
        probe = send(client, "history-multi-agent", "POST", json=body)
        if probe.is_success:
            child = probe.json()["id"]
            cleanup.callback(lambda: send(client, "delete-multi-agent", "DELETE", f"{PATH}/{child}").raise_for_status())
            failure = None
            try:
                wait_idle(direct, child)
            except TimeoutError as error:
                failure = error
                for suffix in ("", "/turns", "/items"):
                    send(client, "multi-agent-timeout" + suffix, "GET", f"{PATH}/{child}{suffix}").raise_for_status()
            send(client, "multi-agent-items", "GET", f"{PATH}/{child}/items").raise_for_status()
            subagents = send(client, "multi-agent-children", "GET", f"{PATH}/{child}/subagents")
            subagents.raise_for_status()
            outputs = []
            for index, subagent in enumerate(subagents.json()["data"]):
                items = send(client, f"multi-agent-child-{index}-items", "GET",
                             f"{PATH}/{child}/subagents/{subagent['id']}/items", params={"order": "asc", "limit": 100})
                items.raise_for_status()
                outputs.extend(items.json()["data"])
            if failure:
                send(client, "multi-agent-cancel", "POST", f"{PATH}/{child}/events",
                     json={"events": [{"type": "agent.session.input.cancel"}]}).raise_for_status()
                wait_idle(direct, child)
                raise failure
            calls = {item["call_id"] for item in outputs if item.get("name") == "history.search"}
            if not calls or not calls <= {item["call_id"] for item in outputs
                                         if item["type"] == "function_call_output" and item["status"] == "completed"}:
                raise RuntimeError("The child did not complete a history.search call")


def history_continuation(client, direct, model, _stream=False, *, unhappy=False):
    """Exercise returned references, cursor/offset requests and an inaccessible source."""
    with ExitStack() as cleanup:
        sessions = []
        for label in ("source", "unattached"):
            body = creation(model)
            body["agent"]["tools"] = [{"type": "history"}]
            body["input"] = "My cobalt suitcase has tag ZX721. The cobalt suitcase is stored in locker 42. Reply OK."
            created = send(client, "continuation-" + label, "POST", json=body)
            created.raise_for_status()
            session = created.json()
            sessions.append(session)
            store = next(tool["store_id"] for tool in session["agent"]["tools"] if tool["type"] == "history")
            cleanup.callback(lambda id=store, step=label: send(client, "continuation-delete-store-" + step,
                                                              "DELETE", f"{STORES}/{id}").raise_for_status())
            cleanup.callback(lambda id=session["id"], step=label: send(client, "continuation-delete-" + step,
                                                                      "DELETE", f"{PATH}/{id}").raise_for_status())
            wait_idle(direct, session["id"])
        source, unattached = sessions
        body = creation(model)
        body["agent"]["tools"] = source["agent"]["tools"]
        body["input"] = (f"Use history.search for cobalt restricted to session {source['id']}. "
                         "Read the exact reference returned by the search and report the suitcase tag.")
        created = send(client, "continuation-reader", "POST", json=body)
        created.raise_for_status()
        path = f"{PATH}/{created.json()['id']}"
        cleanup.callback(lambda: send(client, "continuation-delete-reader", "DELETE", path).raise_for_status())
        wait_idle(direct, created.json()["id"])
        send(client, "continuation-initial-items", "GET", path + "/items", params={"order": "asc", "limit": 100}).raise_for_status()
        cases = (
            ("reread", "Use history.read again with exactly the same history reference you successfully read in the previous turn."),
            ("pagination", f"Use history.list for session {source['id']} with limit 1. If it returns a next cursor, fetch the next page. "
             "Read only the first 12 characters of the original user message, then the next 12 using the read tool's offset/length parameters."),
            ("missing-item", "Use history.read with the same source reference but replace its item_id with msg_missing. Report the error without retrying."),
            ("unattached-source", f"Use history.search for cobalt restricted to session {unattached['id']}, which is in a different history store. Report the result without retrying."),
        )
        if unhappy:
            cases = (
                ("wrong-turn", "Call history.read with the original reference but set turn_id to turn_missing. Execute exactly that call once; report its result."),
                ("bad-cursor", f"Call history.list with session_id {source['id']}, limit 1, and cursor invalid-cursor. Execute exactly that call once; report its error without retrying."),
                ("past-end", "Call history.read with the original valid reference, offset 100000, and limit_chars 12. Report the result without retrying."),
            )
        for label, prompt in cases:
            previous = direct.get(path + "/turns", params={"order": "desc", "limit": 1})
            previous.raise_for_status()
            event = {"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": prompt}]}]}
            step = "continuation-" + label
            send(client, step, "POST", path + "/events", json={"events": [event]}).raise_for_status()
            finish_session_tools(client, direct, path, step, after_turn=previous.json()["data"][0]["id"])
            send(client, step + "-items", "GET", path + "/items", params={"order": "asc", "limit": 100}).raise_for_status()


def history_tools(client, direct, model, variant):
    """Reuse existing tool drivers with history attached; record each variant independently."""
    with ExitStack() as cleanup:
        response = send(client, "tool-store", "POST", STORES, json={"name": variant})
        response.raise_for_status()
        store = response.json()["id"]
        cleanup.callback(lambda: send(client, "delete-tool-store", "DELETE", f"{STORES}/{store}").raise_for_status())
        history = {"type": "history", "store_id": store}
        prompt = ("First use history.search to search for amber-orchid-527. Then call get_weather for Paris. "
                  "Summarize the actual results. If a tool fails, report that failure without retrying it.")
        if variant == "history-stream":
            tools_stream(client, direct, model, additional_tools=[history], prompt=prompt)
        elif variant.startswith("history-function"):
            tools(client, direct, model, failure=variant.endswith("-error"), cancel=variant.endswith("-cancel"),
                  additional_tools=[history], prompt=prompt)
        else:
            mixed, builtin = mixed_fixtures()
            if variant == "history-tool-search":
                deferred = json.loads((Path(__file__).parent / "hosted_tool_search/inputs/tools-query.json").read_text())
                function = {key: value for key, value in deferred[1].items() if key != "strict"}
                declarations = [history, {"type": "tool_search"}, function]
                prompt = "Discover get_weather using tool search. " + prompt
            elif variant == "history-custom":
                declarations = [history, *[tool for tool in mixed if tool["type"] == "custom"]]
                prompt = "Search history for amber-orchid-527, then call set_temperature_unit with fahrenheit."
            else:
                mcp = mixed_agent_tools(mixed, builtin)[2]
                mcp["transport"]["server_url"] = "https://developers.openai.com/nonexistent-history-parity-mcp"
                mcp["required"] = True
                declarations = [history, mcp]
                prompt = "Search history for amber-orchid-527 and use the MCP documentation tool. Report any failures."
            run_mixed_tools(client, direct, model, variant, declarations, prompt,
                            allow_failed=variant == "history-mcp-error")


def history_store_switch(client, direct, model):
    """Observe whether old stores can see turns written after switching or removing history."""
    with ExitStack() as cleanup:
        stores = []
        for label in ("a", "b"):
            created = send(client, "switch-store-" + label, "POST", STORES, json={"name": label})
            created.raise_for_status()
            store = created.json()["id"]
            stores.append(store)
            cleanup.callback(lambda id=store, step=label: send(client, "switch-delete-store-" + step,
                                                              "DELETE", f"{STORES}/{id}").raise_for_status())
        body = creation(model)
        body["agent"]["tools"] = [{"type": "history", "store_id": stores[0]}]
        body["input"] = "The alpha marker is apricot-621. Reply OK."
        created = send(client, "switch-source", "POST", json=body)
        created.raise_for_status()
        source = created.json()["id"]
        path = f"{PATH}/{source}"
        cleanup.callback(lambda: send(client, "switch-delete-source", "DELETE", path).raise_for_status())
        wait_idle(direct, source)
        for label, declarations, prompt in (
            ("b", [{"type": "history", "store_id": stores[1]}], "The beta marker is cobalt-738. Reply OK."),
            ("none", [], "The gamma marker is fern-952. Reply OK."),
        ):
            send(client, "switch-tools-" + label, "POST", path, json={"agent": {"tools": declarations}}).raise_for_status()
            previous = direct.get(path + "/turns", params={"order": "desc", "limit": 1})
            previous.raise_for_status()
            event = {"type": "agent.session.input.message", "input": [{"role": "user", "content": [{"type": "input_text", "text": prompt}]}]}
            send(client, "switch-input-" + label, "POST", path + "/events", json={"events": [event]}).raise_for_status()
            finish_session_tools(client, direct, path, "switch-input-" + label, after_turn=previous.json()["data"][0]["id"])
        send(client, "switch-source-items", "GET", path + "/items", params={"order": "asc", "limit": 100}).raise_for_status()
        for label, store in zip(("a", "b"), stores):
            body = creation(model)
            body["agent"]["tools"] = [{"type": "history", "store_id": store}]
            body["input"] = (f"Use history.search three times, restricted to session {source}, for queries alpha, beta, and gamma. "
                             "Then use history.list for that session. Report which markers the tools can retrieve. Do not guess or retry errors.")
            reader = send(client, "switch-reader-" + label, "POST", json=body)
            reader.raise_for_status()
            reader_id = reader.json()["id"]
            cleanup.callback(lambda id=reader_id, step=label: send(client, "switch-delete-reader-" + step,
                                                                  "DELETE", f"{PATH}/{id}").raise_for_status())
            finish_session_tools(client, direct, f"{PATH}/{reader_id}", "switch-reader-" + label)
            send(client, "switch-reader-" + label + "-items", "GET", f"{PATH}/{reader_id}/items",
                 params={"order": "asc", "limit": 100}).raise_for_status()
            history_pages(client, "switch-members-" + label, f"{STORES}/{store}/sessions", {source, reader_id})


def history_delete_pending(client, direct, model):
    """Delete a history store while the session is paused for a client function result."""
    with ExitStack() as cleanup:
        created = send(client, "pending-store", "POST", STORES, json={})
        created.raise_for_status()
        store = created.json()["id"]
        delete = cleanup.enter_context(ExitStack())
        delete.callback(lambda: send(client, "pending-delete-store", "DELETE", f"{STORES}/{store}").raise_for_status())
        mixed, _ = mixed_fixtures()
        function = {k: v for k, v in next(t for t in mixed if t["type"] == "function").items() if k != "strict"}
        body = creation(model)
        body["agent"]["tools"] = [function, {"type": "history", "store_id": store}]
        body["input"] = "First call get_weather for Paris. After its result arrives, use history.search for the weather. Report any error without retrying."
        response = send(client, "pending-session", "POST", json=body)
        response.raise_for_status()
        path = f"{PATH}/{response.json()['id']}"
        cleanup.callback(lambda: send(client, "pending-delete-session", "DELETE", path).raise_for_status())
        finish_session_tools(client, direct, path, "pending", allow_failed=True, before_result=delete.close)
        for suffix in ("", "/items", "/turns"):
            send(client, "pending-completed" + suffix, "GET", path + suffix).raise_for_status()
        send(client, "pending-deleted-store", "GET", f"{STORES}/{store}")


def run_history_scenario(name, client, direct, model):
    """One live scenario implementation shared by recording and gateway parity tests."""
    if name == "history-unhappy-tools":
        return history_continuation(client, direct, model, unhappy=True)
    if name in HISTORY_TOOL_SCENARIOS:
        return history_tools(client, direct, model, name)
    scenarios = {
        "history-stores": history_stores, "history-validation": history_validation,
        "history-api-boundary": history_api_boundary,
        "history-membership": history_membership, "history-retrieval": history_retrieval,
        "history-continuation": history_continuation, "history-store-switch": history_store_switch,
        "history-delete-pending": history_delete_pending, "history-multi-agent": history_multi_agent,
    }
    return scenarios[name](client, direct, model)


MEMORY_STORES = "/v1/agents/memory_stores"
SUITE = {"suite": "agentic-api-memory"}


def create_store(client, step, body, path=MEMORY_STORES):
    response = send(client, step, "POST", path, json=body)
    response.raise_for_status()
    return response.json()["id"]


def walk_list(client, step, path=MEMORY_STORES, cursor=("page", "next")):
    """Follow a list one entry at a time. `cursor` names the query parameter and the response field it comes from."""
    parameter, field = cursor
    params = {"limit": 1}
    for page in range(1, 13):
        body = send(client, f"{step}-{page}", "GET", path, params=params).raise_for_status().json()
        if not body["has_more"]:
            return
        params[parameter] = body[field]


def store_lifecycle(client, _direct, _model, _stream):
    """Defaults, partial updates, metadata replacement, clearing, and what DELETE answers."""
    step = "store-lifecycle"
    create_store(client, f"{step}/create-empty", {})
    store = create_store(client, f"{step}/create", {"name": "Style notes", "metadata": {**SUITE, "team": "support"}})
    path = f"{MEMORY_STORES}/{store}"
    send(client, f"{step}/retrieve", "GET", path)
    for name, body in {
        "rename": {"name": "House style"},
        "replace-metadata": {"metadata": {**SUITE, "region": "eu"}},
        "update-nothing": {},
        "unknown-field": {"unexpected": True},
        "null-name": {"name": None},
        "empty-name": {"name": ""},
        "null-metadata": {"metadata": None},
        "empty-metadata": {"metadata": {}},
    }.items():
        send(client, f"{step}/{name}", "POST", path, json=body)
    send(client, f"{step}/retrieve-updated", "GET", path)
    send(client, f"{step}/delete", "DELETE", path)
    send(client, f"{step}/retrieve-after-delete", "GET", path)


def store_pages(client, _direct, _model, _stream):
    """Walk the list one store at a time, with history stores created between two memory stores.

    The reference allows an empty page while candidates remain; history stores could be such candidates.
    """
    step = "store-pages"
    create_store(client, f"{step}/create-first", {"name": "First", "metadata": SUITE})
    history = []
    for number in range(1, 4):
        history.append(create_store(client, f"{step}/create-history-{number}", {"metadata": SUITE}, STORES))
    create_store(client, f"{step}/create-second", {"name": "Second", "metadata": SUITE})
    walk_list(client, f"{step}/one-by-one")
    send(client, f"{step}/two-by-two", "GET", MEMORY_STORES, params={"limit": 2})
    for number, store in enumerate(history, 1):
        send(client, f"{step}/delete-history-{number}", "DELETE", f"{STORES}/{store}")
    walk_list(client, f"{step}/history-deleted")


def store_validation(client, _direct, _model, _stream):
    step = "store-validation"
    for name, body in {
        "unknown-field": {"unexpected": True},
        "number-name": {"name": 7, "metadata": SUITE},
        "list-metadata": {"metadata": ["support"]},
        "number-metadata-value": {"metadata": {**SUITE, "count": 3}},
        "seventeen-metadata-keys": {"metadata": {**SUITE, **{f"key{number}": "value" for number in range(16)}}},
        "long-metadata-key": {"metadata": {**SUITE, "k" * 65: "value"}},
        "long-metadata-value": {"metadata": {**SUITE, "key": "v" * 513}},
    }.items():
        send(client, f"{step}/{name}", "POST", MEMORY_STORES, json=body)
    for name, params in {
        "limit-zero": {"limit": 0},
        "limit-large": {"limit": 101},
        "unknown-page": {"page": "not-a-cursor"},
        "after": {"limit": 1, "after": "memstore_missing"},
        "order": {"limit": 1, "order": "asc"},
    }.items():
        send(client, f"{step}/list-{name}", "GET", MEMORY_STORES, params=params)
    send(client, f"{step}/missing-retrieve", "GET", f"{MEMORY_STORES}/memstore_missing")
    send(client, f"{step}/missing-update", "POST", f"{MEMORY_STORES}/memstore_missing", json={"name": "Missing"})
    send(client, f"{step}/no-beta-header", "GET", MEMORY_STORES, params={"limit": 1}, beta=False)


def create_note(client, step, notes, path, content="Use metric units."):
    response = send(client, step, "POST", notes, json={"path": path, "content": content})
    response.raise_for_status()
    return response.json()


def race(client, *requests):
    """Send requests at the same time; each is the arguments of `send`, the last one its keyword arguments."""
    with ThreadPoolExecutor(len(requests)) as pool:
        futures = [pool.submit(send, client, *arguments, **options) for *arguments, options in requests]
        return [future.result() for future in futures]


def note_lifecycle(client, _direct, _model, _stream):
    """Create, read, revise and delete one note, with stale and missing revisions on the way."""
    step = "note-lifecycle"
    notes = f"{MEMORY_STORES}/{create_store(client, f'{step}/create-store', {'name': 'Note lifecycle', 'metadata': SUITE})}/notes"
    send(client, f"{step}/list-empty", "GET", notes)
    note = create_note(client, f"{step}/create", notes, "style.md")
    path, first = f"{notes}/{note['id']}", note["revision"]
    send(client, f"{step}/retrieve", "GET", path)
    send(client, f"{step}/list", "GET", notes)
    content = "Use metric units and Celsius."
    updated = send(client, f"{step}/update", "POST", path, json={"content": content, "expected_revision": first}).json()
    same = send(client, f"{step}/update-same-content", "POST", path,
                json={"content": content, "expected_revision": updated["revision"]})
    latest = same.json()["revision"] if same.is_success else updated["revision"]
    for name, body in {
        "stale-update": {"content": "Use imperial units.", "expected_revision": first},
        "future-update": {"content": "Use imperial units.", "expected_revision": latest + 5},
        "update-without-revision": {"content": "Use imperial units."},
        "update-without-content": {"expected_revision": latest},
        "update-path": {"content": content, "path": "units.md", "expected_revision": latest},
    }.items():
        send(client, f"{step}/{name}", "POST", path, json=body)
    latest = send(client, f"{step}/retrieve-updated", "GET", path).json()["revision"]
    send(client, f"{step}/stale-delete", "DELETE", path, params={"expected_revision": first})
    send(client, f"{step}/delete-without-revision", "DELETE", path)
    send(client, f"{step}/delete", "DELETE", path, params={"expected_revision": latest})
    send(client, f"{step}/delete-again", "DELETE", path, params={"expected_revision": latest})
    send(client, f"{step}/retrieve-deleted", "GET", path)
    send(client, f"{step}/update-deleted", "POST", path, json={"content": content, "expected_revision": latest})
    send(client, f"{step}/recreate", "POST", notes, json={"path": "style.md", "content": content})
    send(client, f"{step}/list-recreated", "GET", notes)


def note_paths(client, _direct, _model, _stream):
    """Which paths collide inside a store, and what a note answers through another store."""
    step = "note-paths"
    store, other = (create_store(client, f"{step}/create-{name}", {"name": name, "metadata": SUITE}) for name in ("store", "other-store"))
    notes, other_notes = f"{MEMORY_STORES}/{store}/notes", f"{MEMORY_STORES}/{other}/notes"
    note = create_note(client, f"{step}/first", notes, "style.md")
    for name, path in {
        "same": "style.md",
        "case": "Style.md",
        "nested": "notes/style.md",
        "leading-slash": "/style.md",
        "dot-segment": "./style.md",
        "parent-segment": "notes/../style.md",
        "trailing-slash": "style.md/",
        "empty": "",
        "blank": " ",
    }.items():
        send(client, f"{step}/{name}", "POST", notes, json={"path": path, "content": f"Path case {name}."})
    send(client, f"{step}/list", "GET", notes)
    send(client, f"{step}/same-in-other-store", "POST", other_notes, json={"path": "style.md", "content": "Other store."})
    through_other = f"{other_notes}/{note['id']}"
    revision = note["revision"]
    send(client, f"{step}/retrieve-through-other-store", "GET", through_other)
    send(client, f"{step}/update-through-other-store", "POST", through_other,
         json={"content": "Wrong store.", "expected_revision": revision})
    send(client, f"{step}/delete-through-other-store", "DELETE", through_other, params={"expected_revision": revision})


def note_pages(client, _direct, _model, _stream):
    """List order and cursors, including a cursor whose note was deleted."""
    step = "note-pages"
    notes = f"{MEMORY_STORES}/{create_store(client, f'{step}/create-store', {'name': 'Note pages', 'metadata': SUITE})}/notes"
    # Creation order differs from path order, so the list shows which one it follows.
    created = {path: create_note(client, f"{step}/create-{path[0]}", notes, path) for path in ("b.md", "c.md", "a.md")}
    send(client, f"{step}/list", "GET", notes)
    walk_list(client, f"{step}/one-by-one", notes, ("after", "last_id"))
    for order in ("asc", "desc", "invalid"):
        send(client, f"{step}/order-{order}", "GET", notes, params={"order": order})
    cursor = created["c.md"]
    send(client, f"{step}/after-live", "GET", notes, params={"after": cursor["id"]})
    send(client, f"{step}/delete-cursor", "DELETE", f"{notes}/{cursor['id']}",
         params={"expected_revision": cursor["revision"]})
    send(client, f"{step}/after-deleted", "GET", notes, params={"after": cursor["id"]})
    send(client, f"{step}/after-missing", "GET", notes, params={"after": "note_missing"})
    for name, limit in {"limit-zero": 0, "limit-large": 101}.items():
        send(client, f"{step}/{name}", "GET", notes, params={"limit": limit})


def note_conflicts(client, _direct, _model, _stream):
    """Writers that start from the same state at the same time."""
    step = "note-conflicts"
    notes = f"{MEMORY_STORES}/{create_store(client, f'{step}/create-store', {'name': 'Note conflicts', 'metadata': SUITE})}/notes"
    race(client, *(
        (f"{step}/create-{writer}", "POST", notes, {"json": {"path": "shared.md", "content": f"Created by {writer}."}})
        for writer in ("one", "two")
    ))
    listed = send(client, f"{step}/list-created", "GET", notes).json()["data"]
    if not listed:
        raise RuntimeError("Neither concurrent create stored a note")
    note = listed[0]
    path = f"{notes}/{note['id']}"
    race(client, *(
        (f"{step}/update-{writer}", "POST", path,
         {"json": {"content": f"Updated by {writer}.", "expected_revision": note["revision"]}})
        for writer in ("one", "two")
    ))
    revision = send(client, f"{step}/retrieve-updated", "GET", path).json()["revision"]
    race(
        client,
        (f"{step}/update-or-delete-one", "POST", path,
         {"json": {"content": "Updated by one again.", "expected_revision": revision}}),
        (f"{step}/update-or-delete-two", "DELETE", path, {"params": {"expected_revision": revision}}),
    )
    send(client, f"{step}/retrieve-last", "GET", path)


def note_retries(client, _direct, _model, _stream):
    """Repeat an edit with the same Idempotency-Key: a replay, or a conflict with the first attempt."""
    step = "note-retries"
    store = create_store(client, f"{step}/create-store", {"name": "Note retries", "metadata": SUITE})
    notes = f"{MEMORY_STORES}/{store}/notes"

    def keyed(action):
        return {"Idempotency-Key": f"{store}-{action}"}

    body = {"path": "retry.md", "content": "First attempt."}
    note = send(client, f"{step}/create", "POST", notes, json=body, headers=keyed("create"))
    note.raise_for_status()
    send(client, f"{step}/create-retry", "POST", notes, json=body, headers=keyed("create"))
    send(client, f"{step}/create-other-body", "POST", notes, json={**body, "content": "Changed."}, headers=keyed("create"))
    path, revision = f"{notes}/{note.json()['id']}", note.json()["revision"]
    body = {"content": "Second attempt.", "expected_revision": revision}
    for name in ("update", "update-retry"):
        send(client, f"{step}/{name}", "POST", path, json=body, headers=keyed("update"))
    revision = send(client, f"{step}/retrieve-updated", "GET", path).json()["revision"]
    for name in ("delete", "delete-retry"):
        send(client, f"{step}/{name}", "DELETE", path, params={"expected_revision": revision}, headers=keyed("delete"))


def note_validation(client, _direct, _model, _stream):
    step = "note-validation"
    notes = f"{MEMORY_STORES}/{create_store(client, f'{step}/create-store', {'name': 'Note validation', 'metadata': SUITE})}/notes"
    for name, body in {
        "missing-path": {"content": "No path."},
        "missing-content": {"path": "missing-content.md"},
        "null-content": {"path": "null-content.md", "content": None},
        "number-content": {"path": "number-content.md", "content": 7},
        "empty-content": {"path": "empty-content.md", "content": ""},
        "unknown-field": {"path": "unknown-field.md", "content": "Text.", "unexpected": True},
    }.items():
        send(client, f"{step}/{name}", "POST", notes, json=body)
    note = create_note(client, f"{step}/create", notes, "revision.md")
    path = f"{notes}/{note['id']}"
    for name, revision in {"string-revision": str(note["revision"]), "negative-revision": -1, "null-revision": None}.items():
        send(client, f"{step}/{name}", "POST", path, json={"content": "Changed.", "expected_revision": revision})
    send(client, f"{step}/missing-note-retrieve", "GET", f"{notes}/note_missing")
    send(client, f"{step}/missing-note-update", "POST", f"{notes}/note_missing",
         json={"content": "Changed.", "expected_revision": 1})
    send(client, f"{step}/missing-note-delete", "DELETE", f"{notes}/note_missing", params={"expected_revision": 1})
    missing = f"{MEMORY_STORES}/memstore_missing/notes"
    send(client, f"{step}/missing-store-list", "GET", missing)
    send(client, f"{step}/missing-store-create", "POST", missing, json={"path": "a.md", "content": "Text."})


def note_delete_validation(client, _direct, _model, _stream):
    """Observe query validation before lookup, for live, deleted and missing notes."""
    step = "note-delete-validation"
    store = create_store(client, f"{step}/create-store", {"name": "Delete validation", "metadata": SUITE})
    notes = f"{MEMORY_STORES}/{store}/notes"
    note = create_note(client, f"{step}/create-note", notes, "revision.md")
    path = f"{notes}/{note['id']}"
    for state in ("live", "deleted", "missing"):
        target = f"{notes}/note_missing" if state == "missing" else path
        for label, value in (("negative", -1), ("invalid", "invalid"), ("overflow", 2**63),
                             ("underflow", -2**63 - 1), ("fraction", "1.5")):
            send(client, f"{step}/{state}-{label}", "DELETE", target, params={"expected_revision": value})
        if state == "live":
            send(client, f"{step}/retrieve-unchanged", "GET", path).raise_for_status()
            send(client, f"{step}/delete", "DELETE", path, params={"expected_revision": note["revision"]}).raise_for_status()


def run_session(client, step, tools, prompt, model):
    """Run one streamed turn with `tools`, capture its session, items and turn, and return the session's tools."""
    if client.provider == "openai":
        # Direct tool calls, as in the guide; otherwise the model can call the tool from generated code.
        tools = [*tools, {"type": "programmatic_tool_calling", "enabled": False}]
    response = send(client, f"{step}/create", "POST", PATH, json={
        "agent": {
            "model": model,
            "instructions": "Answer briefly.",
            "tools": tools,
        },
        "environment": {"type": "none"},
        "input": prompt,
        "stream": True,
        "stream_options": {"include_obfuscation": False},
    })
    if not response.is_success:
        return []
    events = [json.loads(line[6:]) for line in response.text.splitlines() if line.startswith("data: {")]
    session_id = next(event["session"]["id"] for event in events if event["type"] == "agent.session.created")
    path = f"{PATH}/{session_id}"
    try:
        session = send(client, f"{step}/session", "GET", path).json()
        send(client, f"{step}/items", "GET", f"{path}/items", params={"order": "asc", "limit": 100})
        send(client, f"{step}/turns", "GET", f"{path}/turns")
        if not any(event["type"] == "agent.session.turn.completed" for event in events):
            raise RuntimeError(f"{step}: the turn did not complete")
        return session["agent"]["tools"]
    finally:
        send(client, f"{step}/delete", "DELETE", path)


def capture_notes(client, step, notes):
    """List a store's notes and read each one, so revisions and content written by the model are recorded."""
    for number, note in enumerate(send(client, f"{step}/notes", "GET", notes).json()["data"], 1):
        send(client, f"{step}/note-{number}", "GET", f"{notes}/{note['id']}")


def tool_notes(client, _direct, model, _stream):
    """One store across three sessions: read an application's note, save a note, then revise it."""
    step = "tool-notes"
    store = create_store(client, f"{step}/create-store", {"name": "Traveler", "metadata": SUITE})
    notes = f"{MEMORY_STORES}/{store}/notes"
    create_note(client, f"{step}/create-note", notes, "preferences.md", "Prefers aisle seats.")
    memory = {"type": "memory", "store_id": store}
    run_session(
        client, f"{step}/read",
        [{**memory, "instructions": "Read the user's saved seat preference. Leave the notes unchanged."}],
        "Use my saved seat preference to pick 12A (window) or 12C (aisle).", model,
    )
    run_session(client, f"{step}/save", [memory],
                "Remember that I want temperatures in Celsius. Save it in a new note named units.md.", model)
    capture_notes(client, f"{step}/saved", notes)
    run_session(client, f"{step}/revise", [memory],
                "I now want temperatures in Fahrenheit. Update my saved units note to say so.", model)
    capture_notes(client, f"{step}/revised", notes)


def tool_stores(client, _direct, model, _stream):
    """Omitted, repeated, unknown and wrong-type store IDs."""
    step = "tool-stores"
    prompt = "Reply with OK. Do not use any tools."
    tools = run_session(client, f"{step}/omitted", [{"type": "memory"}], prompt, model)
    created = next((tool.get("store_id") for tool in tools if tool["type"] == "memory"), None)
    if created:
        send(client, f"{step}/omitted-store", "GET", f"{MEMORY_STORES}/{created}")
        send(client, f"{step}/omitted-notes", "GET", f"{MEMORY_STORES}/{created}/notes")
    first, second = (create_store(client, f"{step}/create-{name}", {"name": name, "metadata": SUITE}) for name in ("first", "second"))
    history = create_store(client, f"{step}/create-history", {"metadata": SUITE}, STORES)
    try:
        for name, store_ids in {
            "two-stores": [first, second],
            "unknown-store": ["memstore_missing"],
            "history-store": [history],
        }.items():
            run_session(client, f"{step}/{name}", [{"type": "memory", "store_id": store} for store in store_ids], prompt, model)
    finally:
        send(client, f"{step}/delete-history", "DELETE", f"{STORES}/{history}")


def memory_multi_agent(name, client, direct, model):
    """Exercise inherited stores in two children, then reuse them across a client-tool continuation."""
    unhappy = name.endswith("-errors")
    with ExitStack() as cleanup:
        store = create_store(client, f"{name}/memory-store", {"name": name, "metadata": SUITE})
        notes = f"{MEMORY_STORES}/{store}/notes"
        create_note(client, f"{name}/seed-note", notes, "preferences.md", "Seat: aisle.\nMarker: cobalt-527.\n")
        history = create_store(client, f"{name}/history-store", {"name": name}, STORES)
        cleanup.callback(lambda: send(client, f"{name}/delete-history", "DELETE", f"{STORES}/{history}").raise_for_status())
        source = creation(model)
        source["agent"]["tools"] = [{"type": "history", "store_id": history}]
        source["input"] = "My ticket code is amber-917. Reply only OK."
        response = send(client, f"{name}/source", "POST", json=source)
        response.raise_for_status()
        source_id = response.json()["id"]
        cleanup.callback(lambda: send(client, f"{name}/delete-source", "DELETE", f"{PATH}/{source_id}").raise_for_status())
        wait_idle(direct, source_id)
        send(client, f"{name}/source-items", "GET", f"{PATH}/{source_id}/items", params={"order": "asc", "limit": 100}).raise_for_status()
        body = creation(model, stream=True)
        body["agent"]["multi_agent"] = {"enabled": True, "max_concurrent_subagents": 2}
        body["agent"]["tools"] = [
            {"type": "memory", "store_id": store}, {"type": "history", "store_id": history},
            {"type": "function", "name": "get_weather", "description": "Get weather for a city.",
             "parameters": {"type": "object", "properties": {"city": {"type": "string"}},
                            "required": ["city"], "additionalProperties": False}},
        ]
        if client.provider == "openai":
            body["agent"]["tools"].append({"type": "programmatic_tool_calling", "enabled": False})
        body["agent"]["instructions"] = (
            "Follow delegation instructions precisely. Only children may call notes.* tools; the root calls history.* tools. "
            "Forward exact tool names, arguments and source session IDs to each child. "
            "Wait for all children to finish before answering. Keep answers brief."
        )
        memory_task = ("Call notes.read_file for preferences.md, then notes.write_file with path shared.md "
                       "and text exactly Shared cobalt-527. Execute both tools and report their results.")
        history_task = (f"Call history.search with query amber-917 and session_id {source_id}, "
                        "then call history.read on the exact matching ref. Execute both and report the ticket code.")
        if unhappy:
            memory_task = ("Call notes.read_file with path missing.md, then notes.write_file with path ../outside.md "
                           "and text probe. Execute both exactly once; report actual errors without retrying or fixing arguments.")
            history_task = ("Call history.search with query amber-917 and session_id sess_missing exactly once. "
                            "Report the actual error without retrying or changing the session ID.")
        reader_task = "Call notes.read_file for preferences.md, then notes.search with query cobalt-527. Report both results."
        body["input"] = (f"First do this yourself: {history_task} Continue after any expected tool error. "
                         "Then create exactly two subagents named memory_worker and memory_reader. "
                         f"Give memory_worker this task: {memory_task} Give memory_reader this task: {reader_task} "
                         "Wait for both to finish, then reply DONE. Do not call get_weather in this turn.")
        events, session, expired = [], None, False
        deadline = time.monotonic() + 300
        with client.stream("POST", PATH, json=body, headers=request_headers(client, f"{name}/create")) as response:
            response.raise_for_status()
            for line in response.iter_lines():
                if session and not expired and time.monotonic() > deadline:
                    expired = True
                    send(client, f"{name}/deadline-cancel", "POST", f"{PATH}/{session}/events",
                         json={"events": [{"type": "agent.session.input.cancel"}]}).raise_for_status()
                if not line.startswith("data: {"):
                    continue
                event = json.loads(line[6:])
                events.append(event)
                if event["type"] == "agent.session.created":
                    session = event["session"]["id"]
                    cleanup.callback(lambda: send(client, f"{name}/delete", "DELETE", f"{PATH}/{session}").raise_for_status())
                if event["type"] == "agent.session.subagent.created":
                    print(f"{name}: child created", flush=True)
        if expired:
            raise TimeoutError("Delegated store tools did not complete within 300 seconds")
        if session is None:
            raise RuntimeError("No session was created")
        path = f"{PATH}/{session}"
        wait_idle(direct, session)
        children = sorted({event["subagent"]["id"] for event in events if event["type"] == "agent.session.subagent.created"})
        if len(children) != 2:
            raise RuntimeError("Store delegation must create exactly two children")
        for phase in ("initial", "continued"):
            state = send(client, f"{name}/{phase}-session", "GET", path)
            state.raise_for_status()
            send(client, f"{name}/{phase}-items", "GET", path + "/items", params={"order": "asc", "limit": 100}).raise_for_status()
            turns = send(client, f"{name}/{phase}-turns", "GET", path + "/turns", params={"order": "desc", "limit": 100})
            turns.raise_for_status()
            for index, child in enumerate(children):
                child_path = f"{path}/subagents/{child}"
                items = send(client, f"{name}/{phase}-child-{index}-items", "GET", child_path + "/items", params={"order": "asc", "limit": 100})
                items.raise_for_status()
                for turn_index, turn_id in enumerate(dict.fromkeys(item["turn_id"] for item in items.json()["data"])):
                    send(client, f"{name}/{phase}-child-{index}-turn-{turn_index}", "GET", path + "/turns/" + turn_id).raise_for_status()
            capture_notes(client, f"{name}/{phase}", notes)
            if phase == "continued":
                break
            prompt = (f"Reuse both existing children, do not create new ones. Ask memory_worker to call notes.read_file "
                      "for preferences.md and notes.list with prefix null. "
                      f"You must call history.list yourself with session_id {source_id} and limit 1. "
                      "Ask memory_reader to call notes.read_file for shared.md, then notes.append_to_file "
                      "with path shared.md and text exactly ' Verified amber-917'. "
                      "Wait until both children finish. You must also call get_weather for Paris yourself, "
                      "then report the actual tool results.")
            if unhappy:
                prompt = (f"Reuse both existing children, do not create new ones. Ask memory_worker to call "
                          "notes.read_file for preferences.md. Ask memory_reader to call notes.search with query cobalt-527. "
                          f"Call history.search yourself with query amber-917 and session_id {source_id}, then history.read on the matching ref. "
                          "Wait until both finish. Also call get_weather for Paris yourself and report all actual results.")
            message = {"type": "agent.session.input.message", "input": [
                {"role": "user", "content": [{"type": "input_text", "text": prompt}]}]}
            send(client, f"{name}/followup", "POST", path + "/events", json={"events": [message]}).raise_for_status()
            finish_session_tools(client, direct, path, f"{name}/continued", after_turn=turns.json()["data"][0]["id"])


def run_memory_scenario(name, client, direct, model):
    """Use the shared tool/continuation drivers with memory attached."""
    if name in ("tool-multi-agent", "tool-multi-agent-errors"):
        return memory_multi_agent(name, client, direct, model)
    if name == "tool-notes":
        return tool_notes(client, direct, model, False)
    if name == "tool-stores":
        return tool_stores(client, direct, model, False)
    if name == "tool-api-boundary":
        memory = {"type": "memory"}
        for label, path, body in (
            ("responses", "/v1/responses", {"model": model, "input": "Reply OK.", "tools": [memory]}),
            ("conversation", "/v1/conversations", {"tools": [memory]}),
            ("top-level-tools", PATH, {**creation(model), "tools": [memory]}),
            ("unknown-field", PATH, {**creation(model), "agent": {"model": model, "tools": [{**memory, "unexpected": True}]}}),
            ("invalid-instructions", PATH, {**creation(model), "agent": {"model": model, "tools": [{**memory, "instructions": 7}]}}),
            ("invalid-store-id", PATH, {**creation(model), "agent": {"model": model, "tools": [{**memory, "store_id": 7}]}}),
            ("invalid-store-alias", PATH, {**creation(model), "agent": {"model": model, "tools": [{**memory, "memory_store_id": False}]}}),
        ):
            response = send(client, f"{name}/{label}", "POST", path, json=body)
            if response.is_success and isinstance(response.json(), dict) and response.json().get("id"):
                send(client, f"{name}/{label}-delete", "DELETE", f"{path}/{response.json()['id']}")
        return
    store = create_store(client, f"{name}/create-store", {"name": name, "metadata": SUITE})
    notes = f"{MEMORY_STORES}/{store}/notes"
    create_note(client, f"{name}/create-note", notes, "travel/preferences.md", "Seat: aisle.\nUnits: Celsius.\nMarker: cobalt-527.\n")
    memory = {"type": "memory", "store_id": store}
    declarations = [memory]
    if client.provider == "openai":
        declarations.append({"type": "programmatic_tool_calling", "enabled": False})
    prompt = ("First call notes.read_file for travel/preferences.md, then call get_weather for Paris. "
              "Report the saved seat preference and weather. If a tool fails, report it without retrying.")
    if name == "tool-read-options":
        run_session(client, name, [memory],
                    "Call notes.list with prefix travel/, max_results 1, file_order_by name, file_order ascending. "
                    "Then notes.search with query Celsius, path_prefix travel/, max_files 1 and max_matches_per_file 1. "
                    "Then notes.read_file for travel/preferences.md with start_line 2 and stop_line 2. "
                    "Execute all three calls and report their results briefly.", model)
    elif name == "tool-errors":
        for label, instruction in (
            ("missing", "Call notes.read_file with path missing.md exactly once. Report the actual error without retrying or creating the file."),
            ("invalid-path", "Call notes.write_file with path ../outside.md and text probe exactly once to check path validation. Report the tool error; do not fix the path or retry."),
            ("past-end", "Call notes.read_file for travel/preferences.md with start_line 100 and stop_line 110. Report the actual result without retrying."),
        ):
            run_session(client, f"{name}/{label}", [memory], instruction, model)
    elif name == "tool-line-ranges":
        create_note(client, f"{name}/empty-note", notes, "empty.md", "")
        for label, path, bounds in (
            ("end-beyond", "travel/preferences.md", "start_line 2 and stop_line 100"),
            ("reversed", "travel/preferences.md", "start_line 3 and stop_line 1"),
            ("zero", "travel/preferences.md", "start_line 0 and stop_line 1"),
            ("last-line", "travel/preferences.md", "start_line -1 and stop_line -1"),
            ("before-start", "travel/preferences.md", "start_line -10 and stop_line 1"),
            ("past-end-default", "travel/preferences.md", "start_line 9 and stop_line null"),
            ("empty", "empty.md", "start_line null and stop_line null"),
            ("empty-explicit", "empty.md", "start_line 1 and stop_line 1"),
            ("empty-start", "empty.md", "start_line 1 and stop_line null"),
            ("empty-stop", "empty.md", "start_line null and stop_line 1"),
        ):
            run_session(client, f"{name}/{label}", [memory],
                        f"Call notes.read_file for {path} with {bounds} exactly once to check the tool's line-range handling. "
                        "Use precisely those arguments, report the result or error, and do not retry or write notes.", model)
    elif name == "tool-append":
        create_note(client, f"{name}/no-newline-note", notes, "joined.md", "first")
        for label, path, text in (
            ("existing", "travel/preferences.md", "Budget: 100.\n"),
            ("no-newline", "joined.md", "second"),
            ("new", "new.md", "Created by append.\n"),
            ("empty", "joined.md", ""),
            ("invalid-path", "../outside.md", "probe"),
        ):
            run_session(client, f"{name}/{label}", [memory],
                        f"Call notes.append_to_file exactly once with these JSON arguments: {json.dumps({'path': path, 'text': text})}. "
                        "Decode JSON escapes literally, preserve every character including any trailing newline, and keep empty text empty. "
                        "Do not substitute write_file, retry, or change the arguments. Report the actual result or error.", model)
    elif name == "tool-stream":
        tools_stream(client, direct, model, additional_tools=declarations, prompt=prompt)
    elif name.startswith("tool-function"):
        tools(client, direct, model, failure=name.endswith("-error"), cancel=name.endswith("-cancel"),
              additional_tools=declarations, prompt=prompt)
    elif name == "tool-search":
        deferred = json.loads((Path(__file__).parent / "hosted_tool_search/inputs/tools-query.json").read_text())
        function = {key: value for key, value in deferred[1].items() if key != "strict"}
        run_mixed_tools(client, direct, model, name, [*declarations, {"type": "tool_search"}, function],
                        "Discover get_weather using tool search. " + prompt)
    elif name == "tool-mixed":
        with ExitStack() as cleanup:
            history = create_store(client, f"{name}/history-store", {"name": name}, STORES)
            cleanup.callback(lambda: send(client, f"{name}/delete-history", "DELETE", f"{STORES}/{history}").raise_for_status())
            body = creation(model)
            body["agent"]["tools"] = [{"type": "history", "store_id": history}]
            body["input"] = "My travel code is amber-917. Reply OK, without using tools."
            source = send(client, f"{name}/source", "POST", json=body).raise_for_status().json()["id"]
            cleanup.callback(lambda: send(client, f"{name}/delete-source", "DELETE", f"{PATH}/{source}").raise_for_status())
            wait_idle(direct, source)
            mixed, builtin = mixed_fixtures()
            declarations.extend([{"type": "history", "store_id": history}, *mixed_agent_tools(mixed, builtin)])
            prompt += (f" Also use history.search for amber-917 restricted to session {source}; "
                       "web search for serde_json documentation; and MCP search_tiktoken_documentation for tokenizer encoding. "
                       "Use each requested tool before answering.")
            run_mixed_tools(client, direct, model, name, declarations, prompt)
    else:
        raise ValueError(f"Unknown memory scenario: {name}")
    capture_notes(client, f"{name}/after", notes)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--provider", choices=["openai", "gateway"], default="openai")
    parser.add_argument("--base-url")
    parser.add_argument("--model")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--scenario", choices=[*SCENARIO_GROUP, "all"])
    selection.add_argument("--group", choices=[*GROUPS, "multi-agent"])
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
    scenarios = MULTI_AGENT_SCENARIOS if args.group == "multi-agent" else GROUPS[args.group] if args.group else (list(SCENARIO_GROUP) if args.scenario in [None, "all"] else [args.scenario])
    for name in scenarios:
        output = args.output_dir / f"sessions-{SCENARIO_GROUP[name]}-{args.provider}.yaml"
        capture = {"turns": []}
        failure = None
        server = recorder._start_proxy(output, base.rstrip("/"), args.proxy_port, capture=capture)
        try:
            with httpx.Client(base_url=f"http://127.0.0.1:{args.proxy_port}", headers=headers, timeout=300) as client, httpx.Client(base_url=base, headers=headers, timeout=300) as direct:
                client.provider = args.provider
                scenario = {"store-lifecycle": store_lifecycle, "store-pages": store_pages, "store-validation": store_validation, "note-lifecycle": note_lifecycle, "note-paths": note_paths, "note-pages": note_pages, "note-conflicts": note_conflicts, "note-retries": note_retries, "note-validation": note_validation, "tool-notes": tool_notes, "tool-stores": tool_stores, "history-stores": history_stores, "history-validation": history_validation, "history-membership": history_membership, "history-retrieval": history_retrieval, "history-multi-agent": history_multi_agent, "validation": validation, "cross-api-history": cross_api_history, "compaction": compaction, "tools": tools, "tools-stream": tools_stream, "tools-reconnect": tools_reconnect, "controls": controls, "disconnect": disconnect, "stream-options": stream_options, "history": history, "initial-input": initial_input, "reasoning": reasoning, "responses-tools": responses_tools}.get(name, lifecycle)
                if name in GROUPS["memory-tool"]:
                    run_memory_scenario(name, client, direct, model)
                elif name == "note-delete-validation":
                    note_delete_validation(client, direct, model, False)
                elif name in GROUPS["history-stores"]:
                    run_history_scenario(name, client, direct, model)
                elif name == "multi-agent-validation":
                    multi_agent_validation(client, direct, model)
                elif name == "multi-agent-summary":
                    multi_agent_summary(client, direct, model)
                elif name == "multi-agent-inputs":
                    multi_agent_inputs(client, direct, model)
                elif name == "multi-agent-history-store":
                    multi_agent_history_store(client, direct, model)
                elif name in ["multi-agent-cancel", "multi-agent-cancel-wait", "multi-agent-cancel-tool"]:
                    multi_agent_cancel(client, direct, model, wait=name == "multi-agent-cancel-wait", tool=name == "multi-agent-cancel-tool")
                elif name == "multi-agent-child-publication":
                    multi_agent_child_publication(client, direct, model)
                elif name in MULTI_AGENT_SCENARIOS:
                    multi_agent(client, direct, model, name)
                elif name == "tools-cancel":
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
        except Exception as error:
            # Keep successful HTTP exchanges from a failed assertion or timeout, explicitly marked.
            # Transport-incomplete captures are still rejected by save_scenario.
            failure = f"{type(error).__name__}: {error}"
            raise
        finally:
            recorder._stop_proxy(server)
            if failure:
                save_scenario(output, name, capture, failure=failure)
        save_scenario(output, name, capture)
        print(f"Saved {name} in {output}", flush=True)


if __name__ == "__main__":
    main()
