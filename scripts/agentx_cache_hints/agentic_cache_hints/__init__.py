"""AgentX endpoint extension; keeps its loader, scheduler and streaming metrics intact."""
import json
import os
import urllib.request
from pathlib import Path

from aiperf.endpoints.openai_responses import ResponsesEndpoint
from aiperf.common.models import ParsedResponse

from . import freeinference, lifecycle


def responses_tool_items(messages):
    """Translate WEKA's synthetic Chat tool pairs, preserving text and item order.

    Ordinals disambiguate replay call IDs reused by different source streams. The
    mapping depends only on the history, so shared histories keep identical IDs.
    """
    result, pending = [], {}
    ordinal = 0
    for message in messages:
        if message.get("role") == "tool":
            original = message["tool_call_id"]
            if original not in pending:
                raise ValueError(f"Unpaired WEKA tool output: {original}")
            result.append({"type": "function_call_output", "call_id": pending.pop(original),
                           "output": message["content"]})
            continue
        calls = message.get("tool_calls")
        if not calls:
            result.append(message)
            continue
        if message.get("role") != "assistant":
            raise ValueError("Only assistant messages can contain recorded tool calls")
        if message.get("content"):
            result.append({key: value for key, value in message.items() if key != "tool_calls"})
        for call in calls:
            if call["type"] != "function" or call["id"] in pending:
                raise ValueError("Invalid or duplicate pending WEKA tool call")
            call_id = f"weka_{ordinal}_{call['id']}"
            ordinal += 1
            pending[call["id"]] = call_id
            result.append({"type": "function_call", "call_id": call_id,
                           "name": call["function"]["name"], "arguments": call["function"]["arguments"]})
    if pending:
        raise ValueError("WEKA replay history contains unanswered synthetic tools")
    return result


def legacy_tool_overlay(messages):
    """Explicit synthetic treatment for legacy traces lacking tool annotations.

    A user segment after an assistant segment is assigned a benchmark tool pair.
    This is NOT a claim that the original traffic used a tool on that turn.
    """
    result = []
    for index, message in enumerate(messages):
        if (message.get("role") == "user" and result and result[-1].get("role") == "assistant"
                and not result[-1].get("tool_calls")):
            call_id = f"synthetic_{index}"
            result[-1] = {**result[-1], "tool_calls": [{"id": call_id, "type": "function",
                         "function": {"name": "recorded_tool", "arguments": "{}"}}]}
            result.append({"role": "tool", "tool_call_id": call_id, "content": message["content"]})
        else:
            result.append(message)
    return result


def snapshot_after_warmup(directory):
    """Serialize the first post-warmup scrape before workers send profiling traffic."""
    import fcntl

    path = Path(directory) / "vllm-before.prom"
    if path.exists():
        return
    with path.with_suffix(".lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not path.exists():
            with urllib.request.urlopen(os.environ["AGENTIC_CACHE_HINTS_METRICS_URL"], timeout=15) as response:
                temp = path.with_suffix(".part")
                temp.write_bytes(response.read())
                temp.replace(path)


class ServingHintsResponsesEndpoint(ResponsesEndpoint):
    """Enable native Responses tool pairs only for the explicitly selected A/B run."""

    def format_payload(self, request_info):
        payload = super().format_payload(request_info)
        arm = os.environ.get("AGENTIC_CACHE_HINTS_ARM")
        if arm is None:
            return payload
        if arm not in {"baseline", "hints"}:
            raise ValueError("AGENTIC_CACHE_HINTS_ARM must be baseline or hints")
        overlay = os.environ.get("AGENTIC_CACHE_HINTS_LEGACY_TOOL_OVERLAY") == "true"
        if lifecycle.enabled():
            payload = lifecycle.continuation_payload(payload, request_info)
        else:
            messages = legacy_tool_overlay(payload["input"]) if overlay else payload["input"]
            payload["input"] = responses_tool_items(messages)
        payload["cache_salt"] = "agentx-cache-retention-user"
        payload["session_id"] = f"{request_info.root_correlation_id or 'root'}/{request_info.conversation_id}"
        plan = freeinference.plan_for(request_info)
        if plan:
            freeinference.configure(payload, request_info, plan)
        else:
            payload["tools"] = [{"type": "function", "name": "recorded_tool", "strict": lifecycle.enabled(),
                                 "parameters": {"type": "object", "properties": {}, "additionalProperties": False}}]
        if not plan and os.environ.get("AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS"):
            # A bounded nonempty argument gives live models an explicit completion
            # target. Categories/durations remain benchmark annotations, not hints.
            payload["tools"][0]["parameters"].update(
                properties={"ready": {"type": "boolean", "enum": [True]}}, required=["ready"])
        if arm == "baseline":
            payload["priority"] = 0
        else:
            payload.pop("priority", None)  # Exercise the gateway's per-round policy.
        if directory := os.environ.get("AGENTIC_CACHE_HINTS_AUDIT_DIR"):
            if os.environ.get("AGENTIC_CACHE_HINTS_METRICS_URL") and str(request_info.credit_phase) == "profiling":
                snapshot_after_warmup(directory)
            audit = {"arm": arm, "legacy_synthetic_tool_overlay": overlay and not lifecycle.enabled(),
                     "tool_lifecycle": lifecycle.enabled(),
                     "source_task": bool(plan and request_info.previous_response_id and not request_info.is_final_turn),
                     "store": payload.get("store", False), "input_items": len(payload["input"]),
                     "previous_response_id": payload.get("previous_response_id"),
                     "source_trace_id": getattr(request_info, "source_trace_id", None),
                     "conversation_id": request_info.conversation_id,
                     "turn_index": getattr(request_info, "turn_index", None),
                     "request_id": getattr(request_info, "x_request_id", None),
                     "phase": str(getattr(request_info, "credit_phase", "")),
                     "session_id": payload["session_id"], "priority": payload.get("priority"),
                     "function_calls": sum(item.get("type") == "function_call" for item in payload["input"]),
                     "function_outputs": sum(item.get("type") == "function_call_output" for item in payload["input"]),
                     "last_input_type": payload["input"][-1].get("type", "message")}
            if payload.get("previous_response_id"):
                audit["simulated_tool"] = (freeinference.annotation(plan["calls"][request_info.turn_index - 1])
                                           if plan else lifecycle.simulated_tool(request_info.conversation_id,
                                                                                request_info.turn_index))
                audit["scheduled_delay_ms"] = request_info.turns[-1].delay
            with (Path(directory) / f"payload-audit-{os.getpid()}.jsonl").open("a") as stream:
                stream.write(json.dumps(audit) + "\n")
        return payload

    def _maybe_enable_usage_stream_options(self, payload, model_endpoint):
        # Responses terminal events already carry usage. The Chat-only
        # stream_options extension is rejected by the direct adapter.
        if os.environ.get("AGENTIC_CACHE_HINTS_ARM") is None:
            super()._maybe_enable_usage_stream_options(payload, model_endpoint)

    def build_assistant_turn(self, record):
        if lifecycle.enabled():
            for response in record.responses:
                event = response.get_json()
                if isinstance(event, dict) and (event.get("type") in {"error", "response.failed", "response.incomplete"}
                                                or event.get("status") in {"failed", "incomplete"}):
                    raise ValueError("Live tool replay requires a completed response before continuation")
        return super().build_assistant_turn(record)

    def _parse_streaming_event(self, json_obj, perf_ns):
        # Length-limited replay normally ends with response.incomplete. AgentX
        # 1.0.14 extracts usage only from response.completed; retain the actual
        # server usage for this valid terminal event without fabricating tokens.
        if os.environ.get("AGENTIC_CACHE_HINTS_ARM") and json_obj.get("type") == "response.incomplete":
            response = json_obj.get("response", {})
            if response.get("incomplete_details", {}).get("reason") == "max_output_tokens" and response.get("usage"):
                return ParsedResponse(perf_ns=perf_ns, data=None, usage=response["usage"])
        return super()._parse_streaming_event(json_obj, perf_ns)
