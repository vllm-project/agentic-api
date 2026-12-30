"""Compare real memory captures, including failed tools and streamed item lifecycles."""

import argparse
import json
from collections import defaultdict
from pathlib import Path

import yaml

from record_agent_sessions import GROUPS
from validate_agent_history import compare_outcomes, require, tool_outputs


DIRECTORY = Path(__file__).parent / "agent_sessions"
SCENARIOS = (*GROUPS["memory-tool"], "note-delete-validation")


def load(directory, provider):
    return [turn for group in ("memory-tool", "memory-notes")
            for turn in yaml.safe_load((directory / f"sessions-{group}-{provider}.yaml").read_text())["turns"]
            if turn["scenario"] in SCENARIOS]


def events(turn):
    return [json.loads(line[6:]) for line in turn["response"].get("sse", []) if line.startswith("data: {")]


def item_pages(turns):
    for turn in turns:
        body = turn["response"].get("body")
        if turn["request"]["path"].endswith("/items") and isinstance(body, dict) and "data" in body:
            yield turn["request"]["headers"]["x-run-id"], body["data"]


def memory_results(items):
    calls = [item for item in items if item.get("type") == "function_call" and item["name"].startswith("notes.")]
    ids = {call["call_id"] for call in calls}
    outputs = [item for item in items if item.get("type") == "function_call_output" and item["call_id"] in ids]
    require(len(ids) == len(calls) == len(outputs) == len({item["call_id"] for item in outputs}),
            "Memory calls must have unique, paired results")
    for name in {call["name"] for call in calls}:
        yield from tool_outputs(items, name)


def stream_profiles(turns, *, children=False):
    profiles = defaultdict(set)
    for turn in turns:
        stream = events(turn)
        if not stream:
            continue
        require(stream[-1]["type"] == "agent.session.idle", "Memory stream did not end idle")
        require(sum(event["type"] == "agent.session.turn.completed" for event in stream) == 1,
                "Memory stream must complete exactly one turn")
        ids = [event["event_id"] for event in stream]
        require(len(ids) == len(set(ids)), "Duplicate SSE event ID")
        root = next(event["turn_id"] for event in stream if event["type"] == "agent.session.turn.completed")
        calls = {event["item"]["call_id"]: event["item"] for event in stream
                 if event.get("item", {}).get("type") == "function_call" and event["item"]["name"].startswith("notes.")
                 and (event["turn_id"] != root) == children}
        for call_id, call in calls.items():
            lifecycle = [event for event in stream if event.get("item", {}).get("call_id") == call_id
                         and event["item"]["type"] == "function_call"]
            require([event["type"] for event in lifecycle] == ["agent.session.turn.item.added", "agent.session.turn.item.done"],
                    f"{call['name']}: incomplete or duplicate streamed lifecycle")
            added, done = lifecycle
            require(added["item"]["status"] == "in_progress" and done["item"]["status"] in ("completed", "failed"),
                    f"{call['name']}: invalid streamed statuses")
            require(added["item"]["arguments"] == done["item"]["arguments"], f"{call['name']}: arguments changed")
            require(added["item"]["id"] == done["item"]["id"], f"{call['name']}: item identity changed")
            outputs = [event for event in stream if event.get("item", {}).get("call_id") == call_id
                       and event["item"]["type"] == "function_call_output"]
            if children:
                # Captured child calls have an unindexed added event, an indexed done event and an
                # unindexed result. Root tools have a different wire lifecycle; do not conflate them.
                require(added.get("output_index") is None and isinstance(done.get("output_index"), int),
                        "Child memory call has an unexpected output index")
                require(len(outputs) == 1 and outputs[0]["type"] == "agent.session.turn.item.added"
                        and outputs[0].get("output_index") is None
                        and outputs[0]["item"]["status"] == done["item"]["status"],
                        "Child memory call has no unique streamed result")
            else:
                require(not outputs, "Root memory stream unexpectedly included a tool result")
                require(added.get("output_index") == done.get("output_index"), f"{call['name']}: output index changed")
            lifecycle.extend(outputs)
            require(all(event["turn_id"] == event["item"]["turn_id"] for event in lifecycle), "Streamed item has wrong turn")
            profiles[(call["name"], done["item"]["status"])].add(tuple(
                (event["type"], event["item"]["status"], event.get("output_index") is not None) for event in lifecycle))
        for event in stream:
            if event["type"] == "agent.session.requires_action":
                require(all(not action["name"].startswith(("notes.", "history."))
                            for action in event["session"]["required_actions"]), "Hosted store call was sent to the client")
    return profiles


def check_memory_delegation(turns):
    """Verify actual child tool results, shared stores, ownership, and continuation history."""
    scenario = turns[0]["scenario"]
    responses = {turn["request"]["headers"]["x-run-id"]: turn["response"] for turn in turns}
    pages = dict(item_pages(turns))
    stream = next(events(turn) for turn in turns if events(turn))
    children = {event["subagent"]["id"] for event in stream if event["type"] == "agent.session.subagent.created"}
    require(len(children) == 2, "Memory/history scenario did not create two children")
    source = responses[f"{scenario}/source"]["body"]["id"]
    initial_children, later_children = [], []
    root_ids = {item["id"] for item in pages[f"{scenario}/continued-items"]}
    for index in range(2):
        initial = pages[f"{scenario}/initial-child-{index}-items"]
        later = pages[f"{scenario}/continued-child-{index}-items"]
        require(initial and later, "Missing child transcript")
        saved = {item["id"]: item for item in later}
        require(all(saved.get(item["id"]) == item for item in initial), "Continuation changed child history")
        require(len({item["turn_id"] for item in later}) > len({item["turn_id"] for item in initial}),
                "An existing child was not continued")
        require(not root_ids.intersection(saved), "Child items leaked into the root transcript")
        initial_children.extend(initial)
        later_children.extend(later)
    require(len({item["id"] for item in later_children}) == len(later_children), "Children share item identities")
    for step, response in responses.items():
        if "-child-" in step and "-turn-" in step:
            require(response["status_code"] == 200 and response["body"]["status"] == "completed",
                    "Child turn did not complete")
    calls = [item for item in later_children if item.get("type") == "function_call"]
    names = {item["name"] for item in calls}
    required = {"notes.read_file", "notes.search"}
    if scenario == "tool-multi-agent":
        required |= {"notes.write_file", "notes.append_to_file", "notes.list"}
    require(required <= names, f"Missing child tool execution: {required - names}")
    require(not any(item.get("name") == "get_weather" for item in calls), "Client function ran in a child")
    root_items = pages[f"{scenario}/continued-items"]
    require(not any(item.get("name", "").startswith("notes.") for item in root_items),
            "Root substituted for delegated memory tools")
    all_items = [*later_children, *root_items]
    for name in names:
        list(tool_outputs(later_children, name))
    weather = list(tool_outputs(pages[f"{scenario}/continued-items"], "get_weather"))
    require(weather and all(output["status"] == "completed" for _, output in weather), "Root client tool was not resumed")
    searches = [(call, json.loads(output["output"][0]["text"]))
                for call, output in tool_outputs(all_items, "history.search") if output["status"] == "completed"]
    hits = [hit for call, result in searches if call["arguments"].get("session_id") == source for hit in result["hits"]]
    require(any(hit["ref"]["session_id"] == source and "amber-917" in hit["snippet"] for hit in hits),
            "History search missed the enrolled source")
    refs = [hit["ref"] for hit in hits]
    reads = [(call, json.loads(output["output"][0]["text"]))
             for call, output in tool_outputs(all_items, "history.read") if output["status"] == "completed"]
    require(any(call["arguments"]["ref"] in refs and result["ref"] == call["arguments"]["ref"]
                and "amber-917" in result["text"] for call, result in reads), "History read did not use the returned ref")
    if scenario == "tool-multi-agent-errors":
        failed_items = [*initial_children, *pages[f"{scenario}/initial-items"]]
        for name in ("notes.read_file", "notes.write_file", "history.search"):
            outputs = list(tool_outputs(failed_items, name))
            require(any(output["status"] == "failed" and output["error"] for _, output in outputs),
                    f"Delegation did not exercise the expected {name} failure")
        old = {item["id"] for item in initial_children}
        resumed = [item for item in later_children if item["id"] not in old]
        for name in ("notes.read_file", "notes.search"):
            outputs = list(tool_outputs(resumed, name))
            require(outputs and all(output["status"] == "completed" for _, output in outputs),
                    f"Child did not recover after its {name} error")
    else:
        notes = [response["body"] for step, response in responses.items() if step.startswith(f"{scenario}/continued/note-")]
        require(any(note["path"] == "shared.md" and note["content"] == "Shared cobalt-527 Verified amber-917" for note in notes),
                "One child did not read and append the other child's shared memory")
    return [*initial_children, *pages[f"{scenario}/initial-items"]]


def check_memory(turns):
    require(turns and not any(turn.get("scenario_failure") for turn in turns), "Missing or failed memory scenario")
    stream_profiles(turns)
    stream_profiles(turns, children=True)
    streamed = {event["item"]["id"]: event["item"] for turn in turns for event in events(turn)
                if (event["type"] == "agent.session.turn.item.done"
                    and event.get("item", {}).get("name", "").startswith("notes."))
                or (event["type"] == "agent.session.turn.item.added"
                    and event.get("item", {}).get("type") == "function_call_output")}
    names = set()
    for _, items in item_pages(turns):
        names.update(item["name"] for item in items if item.get("type") == "function_call")
        for call, output in memory_results(items):
            for item in (call, output):
                if item["id"] in streamed:
                    require(item == streamed[item["id"]], "Saved memory item differs from its streamed completion")
            if output["status"] == "failed":
                require(output["output"] is None and isinstance(output["error"], str) and output["error"],
                        "Failed memory output must contain an error and no output")
            else:
                require(output["status"] == "completed" and output["error"] is None, "Invalid memory output status")
                require(isinstance(json.loads(output["output"][0]["text"]), dict), "Memory result is not an object")
    scenario = turns[0]["scenario"]
    if scenario in ("tool-multi-agent", "tool-multi-agent-errors"):
        check_memory_delegation(turns)
    required = {
        "tool-read-options": {"notes.list", "notes.search", "notes.read_file"},
        "tool-errors": {"notes.read_file", "notes.write_file"},
        "tool-line-ranges": {"notes.read_file"},
        "tool-append": {"notes.append_to_file"},
        "tool-function": {"notes.read_file", "get_weather"},
        "tool-function-error": {"notes.read_file", "get_weather"},
        "tool-function-cancel": {"notes.read_file", "get_weather"},
        "tool-stream": {"notes.read_file", "get_weather"},
        "tool-search": {"notes.read_file", "get_weather"},
        "tool-mixed": {"notes.read_file", "get_weather", "history.search"},
    }.get(scenario, set())
    require(required <= names, f"{scenario}: missing executed tools {required - names}")
    if scenario == "tool-mixed":
        pages = dict(item_pages(turns))
        items = pages["tool-mixed-completed/items"]
        for kind in ("web_search_call", "mcp_call"):
            require(any(item["type"] == kind and item["status"] == "completed" and not item.get("error")
                        for item in items), f"Mixed turn has no successful {kind}")
        source = next(turn["response"]["body"]["id"] for turn in turns
                      if turn["request"]["headers"]["x-run-id"] == "tool-mixed/source")
        hits = [hit for _, output in tool_outputs(items, "history.search") if output["status"] == "completed"
                for hit in json.loads(output["output"][0]["text"])["hits"]]
        require(any(hit["ref"]["session_id"] == source and "amber-917" in hit["snippet"] for hit in hits),
                "Mixed history search missed its seeded session")
    if scenario in ("tool-mixed", "tool-search"):
        pages = dict(item_pages(turns))
        earlier = pages[f"{scenario}-completed/items"]
        later = {item["id"]: item for item in pages[f"{scenario}-followup-items"]}
        require(len(later) > len(earlier) and all(later.get(item["id"]) == item for item in earlier),
                "Continuation changed or lost completed tool history")
    if scenario == "tool-search":
        # OpenAI's Sessions history omits tool-search items. Check the deferred declaration and actual call;
        # public history alone cannot prove how the provider performed discovery.
        declarations = [tool for turn in turns for tool in
                        (turn["request"].get("body") or {}).get("agent", {}).get("tools", [])]
        require(any(tool["type"] == "tool_search" for tool in declarations)
                and any(tool.get("name") == "get_weather" and tool.get("defer_loading") for tool in declarations),
                "Missing deferred-function declaration")
    if scenario == "tool-notes":
        require(bool(names & {"notes.read_file", "notes.search", "notes.list"}), "Saved preference was not consulted")
        require(bool(names & {"notes.write_file", "notes.append_to_file"}), "Memory was not written")


def compare_memory(reference, gateway, *, include_child_stream=True):
    check_memory(reference)
    check_memory(gateway)
    errors = compare_outcomes(reference, gateway)
    scenario = reference[0]["scenario"]
    left, right = stream_profiles(reference), stream_profiles(gateway)
    # Models may choose different calls and encounter different valid failures. Compare lifecycle shape;
    # check_memory pairs each call's actual terminal status with its persisted result, and deterministic
    # tool scenarios below additionally compare the exact status, error and result with OpenAI.
    def shape(profile):
        return tuple((kind, "terminal" if status in ("completed", "failed") else status, indexed)
                     for kind, status, indexed in profile)
    reference_profiles = {shape(profile) for profiles in left.values() for profile in profiles}
    for key, profiles in right.items():
        if {shape(profile) for profile in profiles} - reference_profiles:
            errors.append(f"{scenario}/{key}: streamed lifecycle differs")
    if scenario in ("tool-read-options", "tool-errors", "tool-line-ranges", "tool-append"):
        actual_pages = dict(item_pages(gateway))
        for step, items in item_pages(reference):
            require(step in actual_pages, f"Missing item page {step}")
            actual = list(memory_results(actual_pages[step]))
            for call, output in memory_results(items):
                arguments = {key: value for key, value in call["arguments"].items() if value is not None}
                candidates = [(other, result) for other, result in actual if other["name"] == call["name"]
                              and all(other["arguments"].get(key, True if key == "recent_file_first" else None) == value
                                      for key, value in arguments.items())]
                require(candidates, f"{step}: missing recorded {call['name']} arguments {arguments}")
                result = candidates[0][1]
                expected_output = json.loads(output["output"][0]["text"]) if output["output"] else None
                actual_output = json.loads(result["output"][0]["text"]) if result["output"] else None
                require((output["status"], output["error"], expected_output) ==
                        (result["status"], result["error"], actual_output), f"{step}: tool output differs from OpenAI")
    if scenario == "tool-multi-agent-errors":
        left_items, right_items = (check_memory_delegation(run) for run in (reference, gateway))
        for name in ("notes.read_file", "notes.write_file", "history.search"):
            actual = list(tool_outputs(right_items, name))
            for call, output in tool_outputs(left_items, name):
                if output["status"] != "failed":
                    continue
                arguments = {key: value for key, value in call["arguments"].items() if value is not None}
                matches = [result for other, result in actual
                           if all(other["arguments"].get(key) == value for key, value in arguments.items())]
                require(matches and any(result["error"] == output["error"] for result in matches),
                        f"Child {name} error differs from OpenAI")
    if scenario in ("tool-function", "tool-function-error", "tool-function-cancel"):
        left_pages, right_pages = dict(item_pages(reference)), dict(item_pages(gateway))
        step = "cancelled-items" if scenario.endswith("-cancel") else "completed-items"
        for pages in (left_pages, right_pages):
            items = pages[step]
            call = next(item for item in items if item.get("name") == "get_weather")
            outputs = [item for item in items if item.get("type") == "function_call_output" and item["call_id"] == call["call_id"]]
            if scenario.endswith("-cancel"):
                require(call["status"] == "failed" and not outputs, "Cancelled call has incorrect history")
            else:
                require(len(outputs) == 1, "Client call has no unique result")
                status = "failed" if scenario.endswith("-error") else "completed"
                require(call["status"] == outputs[0]["status"] == status, "Client-result status differs")
    if scenario == "note-delete-validation":
        for turn in gateway:
            if turn["request"]["method"] == "DELETE" and not turn["request"]["headers"]["x-run-id"].endswith("/delete"):
                require(turn["response"]["status_code"] == 400, "Invalid revision reached note deletion")
    require(not errors, "\n".join(errors))
    if include_child_stream:
        expected = {shape(profile) for profiles in stream_profiles(reference, children=True).values() for profile in profiles}
        actual = {shape(profile) for profiles in stream_profiles(gateway, children=True).values() for profile in profiles}
        require(expected == actual, "Child memory SSE delivery differs from OpenAI")


def verify_pair(directory=DIRECTORY, *, include_probes=False):
    reference, gateway = load(directory, "openai"), load(directory, "gateway")
    for scenario in SCENARIOS:
        compare_memory([turn for turn in reference if turn["scenario"] == scenario],
                       [turn for turn in gateway if turn["scenario"] == scenario], include_child_stream=include_probes)
    return len(SCENARIOS)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=DIRECTORY)
    parser.add_argument("--include-probes", action="store_true", help="Also require child SSE parity; currently reports a recorded gap")
    args = parser.parse_args()
    print(f"Verified {verify_pair(args.directory, include_probes=args.include_probes)} memory scenarios; "
          f"child SSE parity {'included' if args.include_probes else 'excluded (use --include-probes)'}")
