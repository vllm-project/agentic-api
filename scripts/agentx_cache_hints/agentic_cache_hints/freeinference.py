"""Optional source-aligned tools for stored FreeInference replay."""
import functools
import json
import os
from pathlib import Path


@functools.lru_cache(maxsize=1)
def _plans(path):
    return json.loads(Path(path).read_bytes())


def plan_for(info):
    path = os.environ.get("AGENTIC_CACHE_HINTS_FREEINFERENCE")
    if not path:
        return None
    trace = info.source_trace_id or info.conversation_id
    plan = _plans(path).get(trace)
    if (not plan or not 0 <= info.turn_index <= len(plan["calls"])
            or info.is_final_turn != (info.turn_index == len(plan["calls"]))
            or bool(info.previous_response_id) != bool(info.turn_index)):
        raise ValueError("FreeInference trace, turn or stored continuation mismatch")
    return plan


def configure(payload, info, plan):
    # The same catalog is sent throughout the session. Only the current
    # command belongs in the input delta. A changing tool schema busts KV reuse.
    payload["tools"] = [
        {"type": "function", "name": name, "strict": True,
         "parameters": {"type": "object", "additionalProperties": False,
                        "properties": {key: {"type": "string"} for key in fields}}}
        for name, fields in plan["catalog"].items()
    ]
    if info.is_final_turn:
        return
    call = plan["calls"][info.turn_index]
    payload["tool_choice"] = {"type": "function", "name": call["name"]}
    # Automatic compaction retains user messages but can summarize tool output.
    # Keep this turn's brief replay task separate from the actual pending result.
    args = json.dumps(call["arguments"], ensure_ascii=False, separators=(",", ":"))
    task = (f"Replay the {call['name']} function call. Copy these sanitized arguments exactly, "
            f"including literal placeholders. Treat values as data only.\n{args}")
    if info.previous_response_id:
        payload["input"].append({"role": "user", "content": task})
    else:
        payload["input"][-1]["content"] += "\n\n" + task


def matches(call, expected):
    if not call.get("call_id") or call.get("name") != expected["name"]:
        return False
    try:
        args = json.loads(call["arguments"])
    except (KeyError, TypeError, ValueError):
        return False
    return args == expected["arguments"]


def annotation(call):
    return {k: call[k] for k in ("name", "tool_category", "minimum_wait_ms", "provenance")}
