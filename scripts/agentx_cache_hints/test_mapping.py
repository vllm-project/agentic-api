"""Run in the isolated plugin environment: python -m unittest discover -s scripts/agentx_cache_hints."""
import copy
import os
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from aiperf.endpoints.openai_responses import ResponsesEndpoint
from agentic_cache_hints import ServingHintsResponsesEndpoint, responses_tool_items, legacy_tool_overlay


def pair(call_id="call_turn_1"):
    return [{"role": "assistant", "content": "observed text", "tool_calls": [
        {"id": call_id, "type": "function", "function": {"name": "recorded_tool", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": call_id, "content": "recorded result"}]


class MappingTests(unittest.TestCase):
    def test_pairs_preserve_text_order_and_disambiguate_reused_ids(self):
        source = [{"role": "user", "content": "start"}, *pair(), *pair()]
        original = copy.deepcopy(source)
        result = responses_tool_items(source)
        self.assertEqual(source, original)
        self.assertEqual(result[:4], [source[0], {"role": "assistant", "content": "observed text"},
                         {"type": "function_call", "call_id": "weka_0_call_turn_1", "name": "recorded_tool", "arguments": "{}"},
                         {"type": "function_call_output", "call_id": "weka_0_call_turn_1", "output": "recorded result"}])
        self.assertEqual(result[5]["call_id"], result[6]["call_id"])
        self.assertNotEqual(result[2]["call_id"], result[5]["call_id"])
        self.assertEqual(responses_tool_items(source[:3]), result[:4])

    def test_invalid_history_rejected(self):
        for history in ([pair()[0]], [pair()[1]], [pair()[0], pair()[0], pair()[1]]):
            with self.subTest(history=history), self.assertRaises(ValueError):
                responses_tool_items(history)

    def test_native_responses_items_unchanged(self):
        native = [{"type": "function_call", "call_id": "native", "name": "f", "arguments": "{}"},
                  {"type": "function_call_output", "call_id": "native", "output": "value"}]
        self.assertEqual(responses_tool_items(native), native)

    def test_explicit_legacy_overlay_preserves_text_without_claiming_original_tools(self):
        source = [{"role": "user", "content": "start"}, {"role": "assistant", "content": "previous output"},
                  {"role": "user", "content": "next recorded input"}]
        original = copy.deepcopy(source)
        result = responses_tool_items(legacy_tool_overlay(source))
        self.assertEqual(source, original)
        self.assertEqual(result[1], source[1])
        self.assertEqual(result[-1]["output"], source[-1]["content"])
        self.assertEqual(result[-1]["call_id"], result[-2]["call_id"])
        self.assertEqual(responses_tool_items(source), source)

    def test_modes_and_inactive_endpoint(self):
        endpoint = object.__new__(ServingHintsResponsesEndpoint)
        request = SimpleNamespace(root_correlation_id="root", conversation_id="child")
        for arm in (None, "baseline", "hints"):
            payload = {"input": pair(), "model": "model"}
            with patch.dict(os.environ, {}, clear=True), patch.object(ResponsesEndpoint, "format_payload", return_value=payload):
                if arm:
                    os.environ["AGENTIC_CACHE_HINTS_ARM"] = arm
                result = endpoint.format_payload(request)
                if arm is None:
                    self.assertEqual(result, {"input": pair(), "model": "model"})
                else:
                    self.assertEqual(result["session_id"], "root/child")
                    self.assertEqual(result["input"][-1]["type"], "function_call_output")
                    self.assertEqual(result.get("priority"), 0 if arm == "baseline" else None)

    def test_length_limited_usage_is_server_reported(self):
        endpoint = object.__new__(ServingHintsResponsesEndpoint)
        event = {"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"},
                 "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 70}, "output_tokens": 10}}}
        with patch.dict(os.environ, {"AGENTIC_CACHE_HINTS_ARM": "hints"}):
            result = endpoint._parse_streaming_event(event, 123)
            self.assertEqual(result.usage.prompt_cache_read_tokens, 70)
            self.assertEqual(result.usage.prompt_tokens, 100)
            self.assertEqual(result.perf_ns, 123)


if __name__ == "__main__":
    unittest.main()
