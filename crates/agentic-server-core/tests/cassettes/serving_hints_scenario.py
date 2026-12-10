"""A real gateway multi-agent workflow and validation of both capture boundaries."""
import json
import time

import yaml

SALT = "recording-user"
SESSION = "recording-team"
PROMPT = """Spawn exactly two subagents, alpha and beta, with fork_turns='none'.
Give each a distinct assignment: call cache_probe for its own branch at stages 1, 2,
3, 4, 5, and 6 in order. Each stage must wait for the actual client tool result before the
next call. After stage 6, report all six values to the parent. Children must not
spawn agents. You must not perform their probes yourself. While client results
are pending, reply PENDING_CLIENT_RESULTS and keep the children for continuation;
do not wait_agent for results that the client has not supplied. Once both finish,
summarize their twelve observed values. Never invent a tool result."""


def completed_response(response, stream):
    response.raise_for_status()
    if not stream:
        result = response.json()
    else:
        events = [json.loads(line[5:]) for line in response.text.splitlines()
                  if line.startswith("data:") and line[5:].strip() != "[DONE]"]
        failures = [event for event in events if event.get("type") in {"error", "response.failed", "response.incomplete"}]
        if failures:
            raise RuntimeError(f"Stream failed: {failures[0]}")
        completed = [event["response"] for event in events if event.get("type") == "response.completed"]
        if len(completed) != 1:
            raise RuntimeError("Expected one completed response")
        result = completed[0]
    if result.get("status") != "completed":
        raise RuntimeError(f"Response is not completed: {result}")
    return result


def response_from_turn(turn):
    if turn["response"]["status_code"] != 200:
        raise RuntimeError("A recorded request failed")
    if not turn["request"]["body"].get("stream"):
        return turn["response"]["body"]
    events = [json.loads(line[5:]) for line in "".join(turn["response"]["sse"]).splitlines()
              if line.startswith("data:") and line[5:].strip() != "[DONE]"]
    if any(event.get("type") in {"error", "response.failed", "response.incomplete"} for event in events):
        raise RuntimeError("A recorded stream failed")
    completed = [event["response"] for event in events if event.get("type") == "response.completed"]
    if len(completed) != 1:
        raise RuntimeError("Missing recorded completion")
    return completed[0]


def run_workflow(client, url, args, stream, *, send=None, before_continuation=None, previous_response_id=None):
    if send is None:
        def send(body):
            return completed_response(client.post(url + "/v1/responses", json=body), stream)
    request = {"model": args.model, "input": PROMPT, "store": True, "stream": stream,
               "temperature": 0, "max_output_tokens": 1024,
               "parallel_tool_calls": False,
               "instructions": "Follow your assigned agent identity. /root must only delegate alpha and beta, "
                   "then return PENDING_CLIENT_RESULTS until they finish. /root must NEVER call cache_probe. "
                   "A child must issue exactly ONE cache_probe per model response, wait for that result, "
                   "then proceed to the next stage. Never call two stages together. No wait_agent calls.",
               "cache_salt": SALT, "session_id": SESSION,
               "multi_agent": {"enabled": True, "max_concurrent_subagents": 2},
               "chat_template_kwargs": {"enable_thinking": False},
               "tools": [{"type": "function", "name": "cache_probe", "strict": False,
                          "description": "Read a branch's next stage. Wait for its actual result before the next stage.",
                          "parameters": {"type": "object", "additionalProperties": False,
                                         "properties": {"branch": {"type": "string", "enum": ["alpha", "beta"]},
                                                        "stage": {"type": "integer", "minimum": 1, "maximum": 6}},
                                         "required": ["branch", "stage"]}}]}
    if previous_response_id:
        request["previous_response_id"] = previous_response_id
    if args.backend == "dynamo":
        request["nvext"] = {"agent_hints": {"osl": 128, "speculative_prefill": False}}
    pending, supplied, stages, owners = {}, set(), {"alpha": 0, "beta": 0}, {}
    for continuation in range(24):
        result = send(request)
        for item in result["output"]:
            if item.get("type") == "function_call" and item["call_id"] not in supplied:
                if item["name"] != "cache_probe":
                    raise RuntimeError(f"Unexpected client tool: {item['name']}")
                pending[item["call_id"]] = item
        if not pending:
            if stages != {"alpha": 6, "beta": 6}:
                raise RuntimeError(f"Workflow ended without twelve sequential probes: {stages}")
            break
        batch = []
        max_stage = 0
        for call_id, call in pending.items():
            arguments = json.loads(call["arguments"])
            branch, stage = arguments["branch"], arguments["stage"]
            owner = call.get("agent", {}).get("agent_name", "")
            if owner == "/root":
                supplied.add(call_id)
                batch.append({"type": "function_call_output", "call_id": call_id,
                              "output": "Permission denied: cache_probe may only be called by a child agent. "
                                        "Use your children's results. Reply PENDING_CLIENT_RESULTS while they run."})
                continue
            if not owner.startswith("/root/") or branch not in stages or stage != stages[branch] + 1:
                raise RuntimeError(f"Invalid delegated probe sequence: {call}")
            if owners.setdefault(branch, owner) != owner or len(set(owners.values())) != len(owners):
                raise RuntimeError("Branches must belong to distinct subagents")
            stages[branch] = stage
            supplied.add(call_id)
            max_stage = max(stage, max_stage)
            value = f"{branch.upper()}_{stage}={100 * (1 if branch == 'alpha' else 2) + stage}"
            batch.append({"type": "function_call_output", "call_id": call_id, "output": value})
            print(f"  {args.backend} stream={stream}: supplying {value} to {owner}", flush=True)
        pending.clear()
        if before_continuation is None:
            time.sleep(args.tool_delay * max_stage)
        else:
            before_continuation(max_stage, dict(stages))
        request.update(previous_response_id=result["id"], input=batch)
        if stages == {"alpha": 6, "beta": 6}:
            request["tool_choice"] = "none"
            request["instructions"] = (
                "All six stages for each child have finished. Reply only in plain text with your observed values. "
                "Do not call any function. There is no final_answer tool. Children: report your six values; "
                "parent: summarize both reports. Do not restart the task.")
        request.pop("priority", None)
        if max_stage == 3 and getattr(args, "caller_override", True):
            request["priority"] = 65  # Caller override amid automatically selected priorities.
    else:
        raise RuntimeError("Workflow exceeded continuation budget")
    # A genuine final synthesis with further tool calls disabled exercises the normal priority.
    request.pop("priority", None)
    request.update(previous_response_id=result["id"], tool_choice="none",
                   input="Give the final twelve values, grouped by alpha and beta, without further tool calls.")
    final = send(request)
    text = json.dumps(final["output"])
    for value in (101, 102, 103, 104, 105, 106, 201, 202, 203, 204, 205, 206):
        if str(value) not in text:
            raise RuntimeError(f"Final synthesis omitted observed value {value}")
    return {"child_agents": owners, "stages": stages, "client_turns": continuation + 2}


def validate_workflow(upstream_path, gateway_path, backend):
    upstream = yaml.safe_load(upstream_path.read_text())["turns"]
    gateway = yaml.safe_load(gateway_path.read_text())["turns"]
    return validate_turns(upstream, gateway, backend)


def validate_turns(upstream, gateway, backend, *, lifecycle=False):
    if len(gateway) < 8 or len(upstream) <= 5:
        raise RuntimeError(f"Workflow too short: {len(gateway)} client turns, {len(upstream)} inference turns")
    calls, outputs, output_turns, children, priorities = {}, {}, {}, set(), set()
    for index, turn in enumerate(gateway):
        body = turn["request"]["body"]
        result = response_from_turn(turn)
        for item in result["output"]:
            if item.get("type") == "function_call":
                if item["name"] != "cache_probe":
                    raise RuntimeError("Unexpected client function")
                calls.setdefault(item["call_id"], (index, item))
                if item["agent"]["agent_name"] != "/root":
                    children.add(item["agent"]["agent_name"])
        if isinstance(body["input"], list):
            for item in body["input"]:
                if item.get("type") == "function_call_output":
                    if item["call_id"] in outputs or item["call_id"] not in calls:
                        raise RuntimeError("Duplicate or unmatched tool output")
                    if calls[item["call_id"]][0] >= index:
                        raise RuntimeError("Tool output must follow its actual invocation")
                    outputs[item["call_id"]] = item
                    output_turns[item["call_id"]] = index
    delegated = {key: value for key, value in calls.items() if value[1]["agent"]["agent_name"] != "/root"}
    if len(delegated) != 12 or calls.keys() != outputs.keys() or len(children) != 2 or \
            not all(child.startswith("/root/") for child in children):
        raise RuntimeError("Expected twelve completed tool calls across two distinct child agents")
    for child in children:
        sequence = [(call_id, turn, item) for call_id, (turn, item) in delegated.items()
                    if item["agent"]["agent_name"] == child]
        previous_output = -1
        branch = None
        for stage, (call_id, turn, item) in enumerate(sequence, 1):
            arguments = json.loads(item["arguments"])
            branch = branch or arguments["branch"]
            if arguments != {"branch": branch, "stage": stage} or turn < previous_output:
                raise RuntimeError("Child probes must be sequential and wait for the preceding result")
            expected = f"{branch.upper()}_{stage}={100 * (1 if branch == 'alpha' else 2) + stage}"
            if outputs[call_id]["output"] != expected:
                raise RuntimeError("Recorded tool output does not match the executed probe")
            previous_output = output_turns[call_id]
        if len(sequence) != 6:
            raise RuntimeError("Each child must finish six stages")
    priorities = validate_metadata(upstream, backend)
    if lifecycle:
        active = {abs(value) for value in priorities if value != 0}
        if len(active) < 2 or not all(1 <= value <= 100 for value in active):
            raise RuntimeError(f"Expected changing lifecycle priorities, got {priorities}")
        if any(value > 0 if backend == "vllm" else value < 0 for value in priorities):
            raise RuntimeError(f"Wrong automatic priority polarity for {backend}: {priorities}")
    elif priorities != {20, 65, 80, 90}:
        raise RuntimeError(f"Expected automatic priorities 20/80/90 and caller override 65, got {priorities}")
    return {"client_turns": len(gateway), "inference_turns": len(upstream),
            "child_agents": sorted(children), "completed_child_tool_calls": len(delegated),
            "denied_parent_tool_calls": len(calls) - len(delegated),
            "priorities": sorted(priorities)}


def validate_metadata(upstream, backend):
    priorities = set()
    for turn in upstream:
        response_from_turn(turn)
        body = turn["request"]["body"]
        if "previous_response_id" in body:
            raise RuntimeError("Upstream history was not hydrated")
        if backend == "dynamo":
            priority = body["nvext"]["agent_hints"]["priority"]
            assert body["nvext"]["cache_salt"] == SALT
            assert body["nvext"]["agent_hints"]["osl"] == 128
            assert body["nvext"]["agent_hints"]["speculative_prefill"] is False
            assert turn["request"]["headers"]["x-dynamo-session-id"] == SESSION
            assert all(key not in body for key in ("priority", "cache_salt", "session_id"))
        else:
            priority = body["priority"]
            assert body["cache_salt"] == SALT
            assert body["session_id"] == SESSION
            if priority < 0:
                hint = body["kv_hints"]["actions"][0]
                assert hint["action_type"] == "vllm.set_priority"
                assert hint["payload"]["priority"] == -priority
                assert 1 <= hint["payload"]["priority"] <= 100
                assert hint["payload"]["ttl_unit"] == "ms"
                assert 1_000 <= hint["payload"]["ttl_value"] <= 60_000
                assert hint["payload"]["blocks"] == {"type": "token_range", "start": 0, "end": None}
        priorities.add(priority)
    return priorities
