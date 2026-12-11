"""Adapt WEKA replay to live Responses continuations and simulated tool waits.

AgentX owns session state, response IDs, branch dependencies and end-to-start
delays. No tool is executed here: its next scheduled input resolves the live
function call returned by the preceding inference request.
"""
import os

from aiperf.common.enums import ConversationContextMode
from aiperf.dataset.loader.weka_trace import WekaTraceLoader


def enabled():
    return os.environ.get("AGENTIC_CACHE_HINTS_TOOL_LIFECYCLE") == "true"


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
                    # Initial/fresh contexts may contain inherited historical
                    # messages. Later turns retain only their new input; the
                    # preceding assistant output comes from live inference.
                    if index and not turn.reset_context and turn.raw_messages:
                        turn.raw_messages = [item for item in turn.raw_messages
                                             if item.get("role") != "assistant"]
        return conversations


def continuation_payload(payload, request_info):
    """Resolve exactly the live pending call, never a reconstructed call ID."""
    previous = request_info.previous_response_id
    if previous:
        if len(request_info.turns) < 2:
            raise ValueError("Stored continuation is missing its live assistant turn")
        calls = [item for item in request_info.turns[-2].raw_messages or []
                 if item.get("type") == "function_call"]
        if (len(calls) != 1 or calls[0].get("name") != "recorded_tool"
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
