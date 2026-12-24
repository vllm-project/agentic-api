"""Check both recorded history-store runs and their public ID relationships."""

import argparse
import json
from pathlib import Path

import yaml


def require(ok, message):
    if not ok:
        raise ValueError(message)


def tool_results(items, name):
    outputs = {item["call_id"]: item for item in items if item["type"] == "function_call_output"}
    for call in items:
        if call["type"] != "function_call" or call["name"] != name:
            continue
        output = outputs.get(call["call_id"])
        require(output and output["turn_id"] == call["turn_id"], f"{name} has no output in its turn")
        require(output["status"] == "completed", f"{name} failed")
        yield call, json.loads(output["output"][0]["text"])


def check_history(turns):
    """Validate references within one run before comparing nondeterministic provider data."""
    responses = {turn["request"]["headers"]["x-run-id"]: turn["response"] for turn in turns}

    def body(step):
        response = responses[step]
        require(200 <= response["status_code"] < 300, f"{step} failed")
        return response["body"]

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
    source = body("auto-store")["id"]
    reader = body("search-read")["id"]
    members = [item for step in responses if step.startswith("members-") for item in body(step)["data"]]
    require({m["id"] for m in members if "agent" in m and "status" in m} == {source, reader}, "missing full members")
    message = next(item for item in body("source-items")["data"] if item.get("role") == "user")
    ref = {"session_id": source, "item_id": message["id"]}
    first = body("reader-items")["data"]
    searches = [(call, answer) for call, answer in tool_results(first, "history.search")
                if call["arguments"].get("session_id") == source]
    hits = [hit["ref"] for _, answer in searches for hit in answer["hits"]]
    require(ref in hits and all(hit["session_id"] == source for hit in hits), "search missed the filtered public ID")
    reads = [call["turn_id"] for call, result in tool_results(first, "history.read") if result.get("item") == message]
    require(reads, "reader did not read the original message")
    later = body("later-items")["data"]
    require(any(call["turn_id"] not in reads and result.get("item") == message
                for call, result in tool_results(later, "history.read")), "original reference lost on continuation")
    require(any(True for _ in tool_results(later, "history.list")), "no completed listing")
    require(body("delete-source")["deleted"], "source deletion failed")
    before = {item["id"] for item in later}
    after = [item for item in body("deleted-items")["data"] if item["id"] not in before]
    require(any(call["arguments"].get("session_id") == source and not result["hits"]
                for call, result in tool_results(after, "history.search")), "deleted history was not checked or leaked")
    mixed = body("history-mixed-completed/items")["data"]
    require({"web_search_call", "mcp_call"} <= {item["type"] for item in mixed}, "missing mixed hosted tools")
    require({"get_weather", "history.search"} <= {i.get("name") for i in mixed if i["type"] == "function_call"},
            "missing mixed function or history call")
    require(any(True for _ in tool_results(mixed, "history.search")), "missing mixed history output")
    require("history-multi-agent" in responses, "missing multi-agent probe")
    for step in ("bad-metadata", "unknown", "null-name", "zero", "large", "bad-page", "wrong-cursor",
                 "replace-metadata", "two-stores", "detach", "reattach"):
        require(step in responses, f"missing {step}")
    return {step: (response["status_code"], (response.get("body") or {}).get("error", {}).get("code")
                   if response["status_code"] >= 400 else None)
            for step, response in responses.items() if not step.startswith("history-mixed-")}


def verify_pair(directory):
    files = [directory / f"sessions-history-stores-{provider}.yaml" for provider in ("openai", "gateway")]
    missing = [path.name for path in files if not path.is_file()]
    require(not missing, f"Missing recordings: {', '.join(missing)}")
    reference, gateway = (check_history(yaml.safe_load(path.read_text())["turns"]) for path in files)
    differences = sorted(k for k in reference.keys() | gateway.keys() if reference.get(k) != gateway.get(k))
    require(not differences, f"Recording steps or outcomes differ: {differences}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=Path(__file__).parent / "agent_sessions")
    try:
        verify_pair(parser.parse_args().directory)
    except (KeyError, ValueError, TypeError, StopIteration) as error:
        parser.error(f"History contract not verified: {error}")
