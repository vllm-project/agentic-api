"""Join a converted FreeInference cohort to its sanitized source calls before AgentX starts."""
import hashlib
import io
import json
import math
from pathlib import Path


# Stable replay definitions for the pinned Claude Code and Codex cohort. Values
# in the public release are strings, including typed placeholders like <num>.
# Do not infer a schema from future turns or put per-call constants in the prefix.
PARAMETERS = {
    "bash": ("command", "description", "timeout"),
    "shell_command": ("command", "workdir", "justification", "timeout_ms", "sandbox_permissions"),
    "apply_patch": ("input",),
    "read": ("file_path", "limit", "offset"),
    "edit": ("file_path", "old_string", "new_string", "replace_all"),
    "taskcreate": ("subject", "description"),
    "taskupdate": ("taskId", "status"),
    "mcp__playwright__browser_navigate": ("url",),
    "mcp__playwright__browser_find": ("text",),
    "mcp__playwright__browser_evaluate": ("function",),
    "mcp__playwright__browser_snapshot": ("depth",),
    "mcp__playwright__browser_type": ("target", "text"),
    "mcp__playwright__browser_wait_for": ("text", "time"),
}


def tool_plan(trace, segment, session):
    """Check every original edge and preserve exactly one sequential call per continuation."""
    steps = {r["step"]: r for r in session["requests"]}
    events = trace["requests"]
    turns = segment["turns"]
    if (len(turns) < 2 or len(events) != len(turns) or session["session_id"] != segment["source_session"]
            or segment["trace"] != trace["id"]):
        raise ValueError("FreeInference session or length mismatch")
    rows = [steps[t["step"]] for t in turns]
    catalog = {name: fields for name, fields in PARAMETERS.items() if name in rows[0]["tool_definition_names"]}
    calls = []
    for i, (row, event) in enumerate(zip(rows, events, strict=True)):
        if (turns[i]["turn"] != i or row["step"] != segment["first_step"] + i
                or row["block_ids"] != event["hash_ids"] or event.get("requests")
                or row["tool_definition_names"] != rows[0]["tool_definition_names"]):
            raise ValueError("FreeInference replay requires aligned linear turns with a stable tool catalog")
        if i == len(rows) - 1:
            if row["tool_calls"] or event["stop"] != "end_turn":
                raise ValueError("FreeInference segment ends with an unresolved call")
            break
        nxt = rows[i + 1]
        if (len(row["tool_calls"]) != 1 or event["stop"] != "tool_use"
                or nxt["step_trigger"] != "tool" or nxt["link_reason"] != "tool_call_id"
                or (nxt["mutation"] or {}).get("transition") != "append"):
            raise ValueError("FreeInference requires one linked tool result per turn")
        call = row["tool_calls"][0]
        name = call["name"]
        gap = nxt["start_ms"] - row["end_ms"]
        if (call["subagent"] or name not in catalog or name != turns[i]["tool"] or not call["category"]
                or not 0 < gap == call["latency_ms"] == turns[i + 1]["gap_ms"]
                or not math.isclose(events[i + 1]["think_time"] * 1000, gap, abs_tol=1e-6)):
            raise ValueError("unsupported FreeInference tool or inconsistent recorded gap")
        arguments = {}
        for key, value in call["arguments"] or []:
            if key in arguments or key not in catalog[name] or not isinstance(value, str):
                raise ValueError(f"unsupported sanitized argument for {name}")
            arguments[key] = value
        calls.append({"name": name, "arguments": arguments, "tool_category": call["category"],
                      "minimum_wait_ms": gap, "provenance": "freeinference"})
    return {"catalog": catalog, "calls": calls}


def prepare_freeinference(source: Path, output: Path, dataset: dict) -> dict:
    """Read existing conversion provenance and verify the downloaded, indexed shards."""
    import orjson
    import zstandard

    provenance = json.loads((source / "provenance.json").read_text())
    if provenance["sha256"] != dataset["sha256"]:
        raise ValueError("FreeInference cohort SHA-256 mismatch")
    traces = {}
    for path in (output / "traces").glob("*.json"):
        trace = json.loads(path.read_bytes())
        traces[trace["id"]] = trace
    wanted = {s["source_session"]: s for s in provenance["selected"] if s["trace"] in traces}
    if len(wanted) != len(traces):
        raise ValueError("FreeInference provenance must identify one session per selected trace")
    index = json.loads((source / "pinned-index.json").read_text())
    plans = {}
    for path in sorted(source.glob("release/*/traces/*.jsonl.zst")):
        if hashlib.sha256(path.read_bytes()).hexdigest() != index[str(path.relative_to(source))]["sha256"]:
            raise ValueError(f"FreeInference shard SHA-256 mismatch: {path.name}")
        with zstandard.open(path, "rb") as stream, io.BufferedReader(stream) as reader:
            for line in reader:
                session = orjson.loads(line)
                if segment := wanted.pop(session["session_id"], None):
                    key = segment["trace"]
                    plans[key] = tool_plan(traces[key], segment, session)
        if not wanted:
            break
    if plans.keys() != traces.keys():
        raise ValueError("FreeInference source sessions missing for selected traces")
    path = output / "freeinference-tools.json"
    path.write_bytes(orjson.dumps(plans, option=orjson.OPT_SORT_KEYS))
    return {"revision": provenance["revision"], "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            "file": str(path.resolve()), "source_calls": sum(len(p["calls"]) for p in plans.values())}
