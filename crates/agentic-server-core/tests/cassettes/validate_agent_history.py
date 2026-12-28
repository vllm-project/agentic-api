"""Check both recorded history-store runs and their public ID relationships."""

import argparse
import json
import re
from collections import defaultdict
from pathlib import Path

import yaml

from record_agent_sessions import GROUPS


def require(ok, message):
    if not ok:
        raise ValueError(message)


def tool_outputs(items, name):
    outputs = {item["call_id"]: item for item in items if item.get("type") == "function_call_output"}
    for call in items:
        if call.get("type") != "function_call" or call["name"] != name:
            continue
        output = outputs.get(call["call_id"])
        require(output and output["turn_id"] == call["turn_id"], f"{name} has no output in its turn")
        require(output["status"] == call.get("status", output["status"]), f"{name} call/output status differs")
        yield call, output


def tool_results(items, name):
    for call, output in tool_outputs(items, name):
        require(output["status"] == "completed", f"{name} failed: {output.get('error')}")
        yield call, json.loads(output["output"][0]["text"])


def check_history(turns):
    """Check the observed provider contract, without equating history refs with public item IDs."""
    responses = {turn["request"]["headers"]["x-run-id"]: turn["response"] for turn in turns}

    def body(step):
        response = responses[step]
        require(200 <= response["status_code"] < 300, f"{step} failed")
        return response["body"]

    scenarios = {turn["scenario"] for turn in turns}
    if "history-stores" in scenarios:
        original = body("new-store")
        require(body("rename")["metadata"] == original["metadata"], "rename changed metadata")
        updated = body("retrieve-store")
        require(updated["id"] == original["id"] and updated["name"] == "Travel", "store identity changed")
        require(updated["metadata"] == {"new": "two"}, "metadata was not replaced")
        require(body("delete-store")["deleted"] and body("retained-session")["id"] == body("attach")["id"],
                "store deletion changed the session")
        require(body("original-items")["data"] == body("retained-items")["data"], "store deletion changed items")
        require(body("retained-turns")["data"], "store deletion removed turns")
        require(responses["deleted-store"]["status_code"] == 404, "deleted store is accessible")
        for step in ("bad-metadata", "unknown", "null-name", "zero", "large", "bad-page", "wrong-cursor",
                     "replace-metadata", "two-stores", "detach", "reattach"):
            require(step in responses, f"missing {step}")
    if "history-retrieval" in scenarios:
        source = body("auto-store")["id"]
        reader = body("search-read")["id"]
        members = [item for step in responses if step.startswith("members-") for item in body(step)["data"]]
        require({m["id"] for m in members if "agent" in m and "status" in m} == {source, reader}, "missing full members")
        message = next(item for item in body("source-items")["data"] if item.get("role") == "user")
        text = message["content"][0]["text"]
        first = body("reader-items")["data"]
        searches = [(call, answer) for call, answer in tool_results(first, "history.search")
                    if call["arguments"].get("session_id") == source]
        hits = [hit for _, answer in searches for hit in answer["hits"]]
        require(hits and all(hit["ref"]["session_id"] == source for hit in hits), "search missed the filtered session")
        reference = next(hit["ref"] for hit in hits if "ZX721" in hit["snippet"])
        require({"session_id", "turn_id", "item_id"} <= reference.keys(), "history reference omits an identity field")
        reads = [(call, result) for call, result in tool_results(first, "history.read")]
        require(any(call["arguments"].get("ref") == reference and result.get("ref") == reference
                    and result.get("text") == text and "next_offset" in result and "created_at" in result
                    for call, result in reads), "reader did not round-trip the search reference and text")
        later = body("later-items")["data"]
        lists = list(tool_results(later, "history.list"))
        require(lists and all("items" in result and "next_cursor" in result for _, result in lists),
                "history.list did not return items and next_cursor")
        require(body("delete-source")["deleted"], "source deletion failed")
        before = {item["id"] for item in later}
        after = [item for item in body("deleted-items")["data"] if item["id"] not in before]
        require(any(call["arguments"].get("session_id") == source and output["status"] == "failed"
                    and output.get("error") == "History session is unavailable"
                    for call, output in tool_outputs(after, "history.search")),
                "search of a deleted source did not return the recorded unavailable-session error")
        mixed = body("history-mixed-completed/items")["data"]
        require({"web_search_call", "mcp_call"} <= {item["type"] for item in mixed}, "missing mixed hosted tools")
        require({"get_weather", "history.search"} <= {i.get("name") for i in mixed if i["type"] == "function_call"},
                "missing mixed function or history call")
        require(any(True for _ in tool_results(mixed, "history.search")), "missing mixed history output")


def indexed(turns):
    """Keep repeated steps; a dictionary of single responses silently loses tool rounds."""
    result = defaultdict(list)
    for turn in turns:
        result[(turn["scenario"], turn["request"]["headers"]["x-run-id"])].append(turn)
    return result


def compare_outcomes(reference, gateway):
    """Compare complete error envelopes, not just their HTTP status or code."""
    errors = []
    left, right = indexed(reference), indexed(gateway)
    for key in sorted(left.keys() ^ right.keys()):
        step = key[1]
        if "cleanup" in step or "delete-auto" in step or re.search(r"-\d+$", step) or step.endswith(("-required", "-result")):
            continue
        errors.append(f"{key[0]}/{step}: step missing from {'gateway' if key in left else 'OpenAI'}")
    for key in sorted(left.keys() & right.keys()):
        for index, (a, b) in enumerate(zip(left[key], right[key]), 1):
            a, b = a["response"], b["response"]
            location = f"{key[0]}/{key[1]}#{index}"
            if a["status_code"] != b["status_code"]:
                errors.append(f"{location}: HTTP {a['status_code']} != {b['status_code']}")
            elif a["status_code"] >= 400 and a.get("body") != b.get("body"):
                errors.append(f"{location}: error envelope differs: OpenAI={json.dumps(a.get('body'))}; "
                              f"gateway={json.dumps(b.get('body'))}")
            elif isinstance(a.get("body"), dict) and isinstance(b.get("body"), dict):
                if a["body"].get("status") != b["body"].get("status"):
                    errors.append(f"{location}: resource status differs: OpenAI={a['body'].get('status')}; "
                                  f"gateway={b['body'].get('status')}")
    return errors


def compare_memberships(reference, gateway):
    errors = []
    left, right = indexed(reference), indexed(gateway)
    # The later observation also allows asynchronous indexing to catch up after a switch.
    for step in ("membership-remove-store-0-1", "membership-switch-a-store-0-1", "membership-switch-a-store-1-1"):
        key = ("history-membership", step)
        if key not in left or key not in right:
            errors.append(f"Missing membership observation: {step}")
            continue
        a, b = (run[key][0]["response"]["body"]["data"] for run in (left, right))
        if bool(a) != bool(b):
            errors.append(f"{step}: membership retained by OpenAI={bool(a)}, gateway={bool(b)}")
    reused = []
    for run in (left, right):
        before = run.get(("history-membership", "membership-switch-a"))
        after = run.get(("history-membership", "membership-auto-store"))
        if before and after:
            reused.append(before[0]["response"]["body"]["agent"]["tools"] == after[0]["response"]["body"]["agent"]["tools"])
    if len(reused) != 2:
        errors.append("Missing observation for an omitted history store ID during update")
    elif reused[0] != reused[1]:
        errors.append(f"membership-auto-store: omitted ID preserves active store: OpenAI={reused[0]}, gateway={reused[1]}")
    return errors


def history_contracts(turns):
    """Observed field sets; compare protocol shapes without comparing generated answer prose."""
    contracts = defaultdict(list)
    seen = set()
    for turn in turns:
        body = turn["response"].get("body")
        if not isinstance(body, dict) or not isinstance(body.get("data"), list):
            continue
        items = [item for item in body["data"]
                 if item.get("type") != "function_call" or item.get("status") == "completed"]
        for name in ("history.search", "history.list", "history.read"):
            for call, output in tool_outputs(items, name):
                if call["call_id"] in seen or output["status"] != "completed":
                    continue
                seen.add(call["call_id"])
                result = json.loads(output["output"][0]["text"])
                contracts[name].append({"arguments": set(call["arguments"]), "result": set(result)})
    return {name: {"arguments": sorted(set.intersection(*(entry["arguments"] for entry in entries))),
                   "results": sorted({tuple(sorted(entry["result"])) for entry in entries})}
            for name, entries in contracts.items()}


def stream_profile(turns):
    events = []
    for turn in turns:
        if turn["scenario"] == "history-stream":
            events.extend(json.loads(line[6:]) for line in turn["response"].get("sse", [])
                          if line.startswith("data: {"))
    require(any(event["type"] == "agent.session.turn.completed" for event in events), "stream did not complete a turn")
    calls = {event["item"]["call_id"] for event in events if event.get("item", {}).get("name") == "history.search"}
    require(calls, "stream contains no history.search call")
    for event in events:
        if event["type"] == "agent.session.requires_action":
            require(all(action["name"] == "get_weather" for action in event["session"]["required_actions"]),
                    "stream routes a hosted history call to the client")
    return {tuple((event["type"], event["item"]["type"], event["item"]["status"], event.get("output_index") is None)
                  for event in events if event.get("item", {}).get("call_id") == call_id)
            for call_id in calls}


def check_continuation(turns):
    by_step = indexed(turns)

    def body(step):
        response = by_step[("history-continuation", "continuation-" + step)][0]["response"]
        require(response["status_code"] == 200, f"continuation-{step} failed")
        return response["body"]

    initial = list(tool_results(body("initial-items")["data"], "history.read"))
    require(initial, "continuation has no initial history.read")
    first, answer = initial[0]
    reference = answer["ref"]
    require("text" in answer and "ZX721" in answer["text"], "initial read did not return source text")
    rereads = list(tool_results(body("reread-items")["data"], "history.read"))
    require(any(call["turn_id"] != first["turn_id"] and result == answer for call, result in rereads),
            "history reference did not survive into another turn")
    items = body("pagination-items")["data"]
    pages = list(tool_results(items, "history.list"))
    cursors = {result.get("next_cursor") for _, result in pages} - {None}
    require(cursors and any(call["arguments"].get("cursor") in cursors for call, _ in pages),
            "history.list did not follow its next_cursor")
    reads = list(tool_results(items, "history.read"))
    for offset in (0, 12):
        require(any(call["arguments"].get("offset") == offset and call["arguments"].get("limit_chars") == 12
                    and result.get("ref") == reference and result.get("text") == answer["text"][offset:offset + 12]
                    and result.get("next_offset") == offset + 12 for call, result in reads),
                f"history.read did not honor offset={offset}, limit_chars=12")
    previous = {item["id"] for item in items}
    for step, name in (("missing-item-items", "history.read"), ("unattached-source-items", "history.search")):
        current = body(step)["data"]
        new = [item for item in current if item["id"] not in previous]
        require(any(output["status"] == "failed" and output.get("error") == "History session is unavailable"
                    and output.get("output") is None for _, output in tool_outputs(new, name)),
                f"{step} did not produce the recorded tool error")
        previous = {item["id"] for item in current}


def check_tool_variants(turns, scenarios=None):
    errors = []
    by_step = indexed(turns)
    for scenario in scenarios or ("history-function", "history-function-error", "history-function-cancel", "history-stream", "history-tool-search"):
        step = "cancelled-items" if scenario.endswith("-cancel") else "completed-items"
        if scenario == "history-tool-search":
            step = "history-tool-search-completed/items"
        key = (scenario, step)
        if key not in by_step:
            errors.append(f"{scenario}: missing terminal item capture")
            continue
        items = by_step[key][0]["response"]["body"]["data"]
        names = {item.get("name") for item in items if item["type"] == "function_call"}
        if not {"history.search", "get_weather"} <= names:
            errors.append(f"{scenario}: did not execute both history.search and get_weather")
        try:
            require(any(True for _ in tool_results(items, "history.search")), "no completed history search")
            if scenario.endswith("-cancel"):
                continue
            outputs = list(tool_outputs(items, "get_weather"))
            expected = "failed" if scenario.endswith("-error") else "completed"
            require(outputs and all(output["status"] == expected for _, output in outputs),
                    f"get_weather did not finish with {expected}")
        except (KeyError, ValueError, TypeError) as error:
            errors.append(f"{scenario}: {error}")
    return errors



def check_complex_history(turns):
    """Validate only the newly requested calls, rather than accepting an earlier successful result."""
    by_scenario = defaultdict(dict)
    for turn in turns:
        by_scenario[turn["scenario"]][turn["request"]["headers"]["x-run-id"]] = turn["response"].get("body")
    if bodies := by_scenario.get("history-store-switch"):
        source = bodies["switch-source"]["id"]
        for label in ("a", "b"):
            results = list(tool_results(bodies[f"switch-reader-{label}-items"]["data"], "history.search"))
            for marker, expected in (("alpha", True), ("beta", True), ("gamma", False)):
                matches = [answer for call, answer in results
                           if call["arguments"].get("query") == marker and call["arguments"].get("session_id") == source]
                require(matches, f"store {label}: model did not execute search for {marker}")
                require(all(bool(answer["hits"]) == expected for answer in matches),
                        f"store {label}: visibility of {marker}")
    if bodies := by_scenario.get("history-delete-pending"):
        require(any(output["status"] == "failed" and output["output"] is None
                    and output["error"] == "History session is unavailable"
                    for _, output in tool_outputs(bodies["pending-completed/items"]["data"], "history.search")),
                "Deleted store remained accessible after a client tool reply")
    if bodies := by_scenario.get("history-mcp-error"):
        session = bodies["history-mcp-error-completed"]
        require(session["status"] == "failed" and session["error"] == "An internal error occurred."
                and not session["required_actions"], "required MCP setup failure differs")
        require(not bodies["history-mcp-error-completed/items"]["data"], "failed MCP setup published input items")
        require(not bodies["history-mcp-error-failed-final-items"]["data"], "failed session accepted follow-up input")
        turns = bodies["history-mcp-error-completed/turns"]["data"]
        require(len(turns) == 1 and turns[0]["status"] == "failed" and turns[0]["started_at"] is None
                and turns[0]["error"] == {"code": "internal_error", "message": "An internal error occurred."},
                "failed MCP setup turn differs")
    if bodies := by_scenario.get("history-unhappy-tools"):
        cases = (
            ("wrong-turn", "history.read", lambda args: args.get("ref", {}).get("turn_id") == "turn_missing"),
            ("bad-cursor", "history.list", lambda args: args.get("cursor") == "invalid-cursor"),
            ("past-end", "history.read", lambda args: args.get("offset") == 100000),
        )
        for step, name, matches in cases:
            items = bodies[f"continuation-{step}-items"]["data"]
            outputs = [(call, output) for call, output in tool_outputs(items, name) if matches(call["arguments"])]
            require(outputs, f"{step}: the requested tool call was not executed")
            for call, output in outputs:
                if step == "wrong-turn":
                    require(output["status"] == "failed" and output["output"] is None
                            and output["error"] == "History session is unavailable", "wrong-turn error differs")
                else:
                    require(output["status"] == "completed", f"{step}: unexpected tool failure")
                    answer = json.loads(output["output"][0]["text"])
                    if step == "bad-cursor":
                        require(answer == {"items": [], "next_cursor": None}, "invalid cursor did not return an empty page")
                    else:
                        require(answer["ref"] == call["arguments"]["ref"] and answer["text"] == ""
                                and answer["next_offset"] is None, "past-end read differs")


def verify_pair(directory, *, include_probes=False):
    files = [directory / f"sessions-history-stores-{provider}.yaml" for provider in ("openai", "gateway")]
    missing = [path.name for path in files if not path.is_file()]
    require(not missing, f"Missing recordings: {', '.join(missing)}")
    reference, gateway = (yaml.safe_load(path.read_text())["turns"] for path in files)
    scenarios = set(GROUPS["history-stores"])
    if not include_probes:
        # Multi-agent Sessions is separate work; retain its recordings for that implementation.
        scenarios.remove("history-multi-agent")
        reference = [turn for turn in reference if turn["scenario"] in scenarios]
        gateway = [turn for turn in gateway if turn["scenario"] in scenarios]
    errors = []
    for provider, turns in (("openai", reference), ("gateway", gateway)):
        missing = scenarios - {turn["scenario"] for turn in turns}
        errors.extend(f"{provider}: missing scenario {scenario}" for scenario in sorted(missing))
        failures = {(turn["scenario"], turn["scenario_failure"]) for turn in turns if turn.get("scenario_failure")}
        errors.extend(f"{provider}/{scenario}: recorded failure: {failure}" for scenario, failure in sorted(failures))
        try:
            check_history(turns)
        except (KeyError, ValueError, TypeError, StopIteration) as error:
            errors.append(f"{provider}: history retrieval contract: {error}")
        try:
            check_continuation(turns)
            check_complex_history(turns)
        except (KeyError, IndexError, ValueError, TypeError, StopIteration) as error:
            errors.append(f"{provider}: history continuation contract: {error}")
        errors.extend(f"{provider}: {error}" for error in check_tool_variants(turns))
    errors.extend(compare_outcomes(reference, gateway))
    errors.extend(compare_memberships(reference, gateway))
    contracts = []
    for provider, turns in (("openai", reference), ("gateway", gateway)):
        try:
            contracts.append(history_contracts(turns))
        except (KeyError, ValueError, TypeError) as error:
            errors.append(f"{provider}: tool contract could not be checked: {error}")
    if len(contracts) == 2:
        left, right = contracts
        for name in sorted(left.keys() | right.keys()):
            if left.get(name, {}).get("results") != right.get(name, {}).get("results"):
                errors.append(f"{name} contract differs: OpenAI={left.get(name)}; gateway={right.get(name)}")
    profiles = []
    for provider, turns in (("openai", reference), ("gateway", gateway)):
        try:
            profiles.append(stream_profile(turns))
        except (KeyError, ValueError, TypeError) as error:
            errors.append(f"{provider}: history SSE contract: {error}")
    if len(profiles) == 2 and profiles[0] != profiles[1]:
        errors.append(f"history.search SSE lifecycle differs: OpenAI={profiles[0]}; gateway={profiles[1]}")
    require(not errors, "\n".join(errors))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=Path(__file__).parent / "agent_sessions")
    parser.add_argument("--include-probes", action="store_true", help="Also require the future multi-agent probe to pass")
    args = parser.parse_args()
    try:
        verify_pair(args.directory, include_probes=args.include_probes)
    except (KeyError, ValueError, TypeError, StopIteration) as error:
        parser.error(f"History contract not verified: {error}")
    count = len(GROUPS["history-stores"]) - 1
    print("History contracts match" if args.include_probes else f"All {count} supported history scenarios match; multi-agent probe is separate work")
