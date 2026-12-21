"""Adapt WEKA replay to live Responses continuations and simulated tool waits.

AgentX owns session state, response IDs, branch dependencies and end-to-start
delays. No tool is executed here: its next scheduled input resolves the live
function call returned by the preceding inference request.
"""
import hashlib
import json
import math
import os
from pathlib import Path

from aiperf.common.enums import ConversationContextMode
from aiperf.dataset.loader.weka_trace import WekaTraceLoader

from . import freeinference


def enabled():
    return os.environ.get("AGENTIC_CACHE_HINTS_TOOL_LIFECYCLE") == "true"


def simulated_tool(conversation_id, result_turn_index):
    """Reproducible synthetic annotation, independent of arm and live response IDs."""
    configured = os.environ.get("AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS")
    if not enabled() or configured is None:
        return None
    waits = json.loads(configured)
    if not waits or any(not isinstance(wait, (int, float)) or not math.isfinite(wait) or wait <= 0 for wait in waits):
        raise ValueError("Simulated tool waits must be finite positive seconds")
    seed = os.environ.get("AGENTIC_CACHE_HINTS_SEED", "42")
    digest = hashlib.sha256(f"{seed}/{conversation_id}/{result_turn_index}".encode()).digest()
    return {"provenance": "synthetic", "tool_category": ("shell", "web_search", "code_interpreter", "file_search")[digest[0] % 4],
            "minimum_wait_ms": waits[int.from_bytes(digest[1:5], "big") % len(waits)] * 1000}


def audit_tool_timing(request_info, payload, record):
    """Capture actual call IDs and client timestamps; never send future waits upstream."""
    directory = os.environ.get("AGENTIC_CACHE_HINTS_AUDIT_DIR")
    plan = freeinference.plan_for(request_info)
    if not directory or not (plan or os.environ.get("AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS")):
        return
    body = json.loads(payload) if isinstance(payload, bytes) else payload
    row = {"request_id": request_info.x_request_id, "conversation_id": request_info.conversation_id,
           "source_trace_id": request_info.source_trace_id, "turn_index": request_info.turn_index,
           "phase": str(request_info.credit_phase), "previous_response_id": body.get("previous_response_id"),
           "request_start_ns": record.start_perf_ns, "response_end_ns": record.end_perf_ns,
           "returned_call_ids": [item["call_id"] for item in body.get("input", [])
                                 if isinstance(item, dict) and item.get("type") == "function_call_output"],
           "next_tool": None if request_info.is_final_turn else simulated_tool(
               request_info.conversation_id, request_info.turn_index + 1),
           "status": "transport_error" if record.error else "missing_terminal"}
    if plan and not request_info.is_final_turn:
        expected = plan["calls"][request_info.turn_index]
        row["next_tool"] = freeinference.annotation(expected)
    for response in record.responses:
        event = response.get_json()
        if isinstance(event, dict) and event.get("type") in {"response.completed", "response.incomplete", "response.failed"}:
            terminal = event.get("response", {})
            row.update(response_id=terminal.get("id"), status=terminal.get("status"),
                       pending_call_ids=[item["call_id"] for item in terminal.get("output", [])
                                         if item.get("type") == "function_call"])
            if plan:
                calls = [item for item in terminal.get("output", []) if item.get("type") == "function_call"]
                row["source_call_matches"] = (not calls if request_info.is_final_turn else
                                              len(calls) == 1 and freeinference.matches(calls[0], expected))
                row["generated_names"] = [c.get("name") for c in calls]
    with (Path(directory) / f"tool-timing-{os.getpid()}.jsonl").open("a") as stream:
        stream.write(json.dumps(row) + "\n")


class LifecycleWekaLoader(WekaTraceLoader):
    """Use the existing AgentX live-response session manager when requested."""

    @classmethod
    def get_default_context_mode(cls):
        if enabled():
            return ConversationContextMode.DELTAS_WITHOUT_RESPONSES
        return super().get_default_context_mode()

    def convert_to_conversations(self, data):
        conversations = super().convert_to_conversations(data)
        if enabled():
            for conversation in conversations:
                conversation.context_mode = ConversationContextMode.DELTAS_WITHOUT_RESPONSES
                for index, turn in enumerate(conversation.turns):
                    if index and not turn.reset_context:
                        if annotation := simulated_tool(conversation.session_id, index):
                            # Use AgentX's nonblocking continuation/join timers. A
                            # longer recorded gap or child dependency still wins.
                            turn.delay = max(turn.delay or 0, annotation["minimum_wait_ms"])
                    # Initial/fresh contexts may contain inherited historical
                    # messages. Later turns retain only their new input; the
                    # preceding assistant output comes from live inference.
                    if index and not turn.reset_context and turn.raw_messages:
                        turn.raw_messages = [item for item in turn.raw_messages
                                             if item.get("role") != "assistant"]
        return conversations


def continuation_payload(payload, request_info):
    """Resolve exactly the live pending call, never a reconstructed call ID."""
    plan = freeinference.plan_for(request_info)
    previous = request_info.previous_response_id
    if previous:
        if len(request_info.turns) < 2:
            raise ValueError("Stored continuation is missing its live assistant turn")
        calls = [item for item in request_info.turns[-2].raw_messages or []
                 if item.get("type") == "function_call"]
        if plan:
            if len(calls) != 1 or not freeinference.matches(calls[0], plan["calls"][request_info.turn_index - 1]):
                raise ValueError("Live call does not match FreeInference tool name or sanitized arguments")
        elif (len(calls) != 1 or calls[0].get("name") != "recorded_tool"
              or not calls[0].get("call_id")):
            raise ValueError("Expected exactly one live recorded_tool call before the simulated wait")
        messages = payload["input"]
        if any(item.get("role") != "user" or not isinstance(item.get("content"), str) for item in messages):
            raise ValueError("Expected only the new WEKA text input on a stored continuation")
        payload["input"] = [{"type": "function_call_output", "call_id": calls[0]["call_id"],
                             "output": "\n".join(item["content"] for item in messages)}]
    elif len(request_info.turns) > 1 and not request_info.turns[-1].reset_context:
        raise ValueError("Live replay lost its previous_response_id; refusing stateless fallback")
    minimum = int(os.environ.get("AGENTIC_CACHE_HINTS_MIN_OUTPUT_TOKENS", "64"))
    if minimum <= 0:
        raise ValueError("Live replay minimum output budget must be positive")
    payload.update(store=True, ignore_eos=False, parallel_tool_calls=False,
                   max_output_tokens=max(minimum, payload.get("max_output_tokens", 0)))
    # Complete a real call before the scheduler starts the wait. A one-token
    # warmup or an original short decode budget cannot encode a function call.
    payload["tool_choice"] = ("none" if request_info.is_final_turn else
                              {"type": "function", "name": "recorded_tool"})
    if request_info.is_final_turn:
        # The corpus supplies synthetic text, not an answer target. A bounded
        # end marker completes the live session without truncating a free-form
        # answer to an unrelated recorded decode budget.
        payload["text"] = {"format": {"type": "json_schema", "name": "replay_complete", "strict": True,
                          "schema": {"type": "object", "properties": {"done": {"type": "boolean", "enum": [True]}},
                                     "required": ["done"], "additionalProperties": False}}}
    return payload
