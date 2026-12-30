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


def stream_profiles(turns):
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
        calls = {event["item"]["call_id"]: event["item"] for event in stream
                 if event.get("item", {}).get("type") == "function_call" and event["item"]["name"].startswith("notes.")}
        for call_id, call in calls.items():
            lifecycle = [event for event in stream if event.get("item", {}).get("call_id") == call_id]
            require([event["type"] for event in lifecycle] == ["agent.session.turn.item.added", "agent.session.turn.item.done"],
                    f"{call['name']}: incomplete or duplicate streamed lifecycle")
            added, done = lifecycle
            require(added["item"]["status"] == "in_progress" and done["item"]["status"] in ("completed", "failed"),
                    f"{call['name']}: invalid streamed statuses")
            require(added["item"]["arguments"] == done["item"]["arguments"], f"{call['name']}: arguments changed")
            require(added["item"]["id"] == done["item"]["id"], f"{call['name']}: item identity changed")
            require(added.get("output_index") == done.get("output_index"), f"{call['name']}: output index changed")
            require(all(event["turn_id"] == event["item"]["turn_id"] for event in lifecycle), "Streamed item has wrong turn")
            profiles[(call["name"], done["item"]["status"])].add(tuple(
                (event["type"], event["item"]["status"], event.get("output_index") is not None) for event in lifecycle))
        for event in stream:
            if event["type"] == "agent.session.requires_action":
                require(all(not action["name"].startswith(("notes.", "history."))
                            for action in event["session"]["required_actions"]), "Hosted store call was sent to the client")
    return profiles


def check_memory(turns):
    require(turns and not any(turn.get("scenario_failure") for turn in turns), "Missing or failed memory scenario")
    profiles = stream_profiles(turns)
    streamed = {event["item"]["call_id"]: event["item"] for turn in turns for event in events(turn)
                if event["type"] == "agent.session.turn.item.done"
                and event.get("item", {}).get("name", "").startswith("notes.")}
    names = set()
    for _, items in item_pages(turns):
        names.update(item["name"] for item in items if item.get("type") == "function_call")
        for call, output in memory_results(items):
            if call["call_id"] in streamed:
                require(call == streamed[call["call_id"]], "Saved memory call differs from its streamed completion")
            if output["status"] == "failed":
                require(output["output"] is None and isinstance(output["error"], str) and output["error"],
                        "Failed memory output must contain an error and no output")
            else:
                require(output["status"] == "completed" and output["error"] is None, "Invalid memory output status")
                require(isinstance(json.loads(output["output"][0]["text"]), dict), "Memory result is not an object")
            if profiles and any(key[0] == call["name"] for key in profiles):
                require((call["name"], output["status"]) in profiles, "Saved tool status disagrees with the stream")
    scenario = turns[0]["scenario"]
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


def compare_memory(reference, gateway):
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


def verify_pair(directory=DIRECTORY):
    reference, gateway = load(directory, "openai"), load(directory, "gateway")
    for scenario in SCENARIOS:
        compare_memory([turn for turn in reference if turn["scenario"] == scenario],
                       [turn for turn in gateway if turn["scenario"] == scenario])
    return len(SCENARIOS)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=DIRECTORY)
    args = parser.parse_args()
    print(f"Verified {verify_pair(args.directory)} paired memory scenarios")
