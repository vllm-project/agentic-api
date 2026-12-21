"""Verify the source join and the runner's named-tool settings without inference."""
import copy
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from benchmark_freeinference import tool_plan
from benchmark_cache_hints import tool_wait_usage
from test_benchmark_cache_hints import benchmark


class FreeInferenceTests(unittest.TestCase):
    def setUp(self):
        self.trace = {"id": "a", "requests": [{"stop": "tool_use", "hash_ids": [1]},
                       {"stop": "end_turn", "hash_ids": [1, 2], "think_time": 1.25}]}
        self.segment = {"trace": "a", "source_session": "origin", "first_step": 1, "turns": [
            {"turn": 0, "step": 1, "tool": "bash"}, {"turn": 1, "step": 2, "gap_ms": 1250}]}
        self.session = {"session_id": "origin", "requests": [
            {"step": 1, "block_ids": [1], "tool_definition_names": ["bash", "read"], "end_ms": 1000,
             "tool_calls": [{"name": "bash", "arguments": [["command", "git status"]], "category": "*Git/VCS",
                             "latency_ms": 1250, "subagent": None, "outcome": "error", "result_tokens": 12}]},
            {"step": 2, "block_ids": [1, 2], "tool_definition_names": ["bash", "read"], "start_ms": 2250,
             "step_trigger": "tool", "link_reason": "tool_call_id", "mutation": {"transition": "append"},
             "tool_calls": []}]}

    def test_plan_omits_outcomes_and_preserves_source_edges(self):
        plan = tool_plan(self.trace, self.segment, self.session)
        self.assertEqual(set(plan["catalog"]), {"bash", "read"})
        self.assertEqual(plan["calls"], [{"name": "bash", "arguments": {"command": "git status"},
                         "minimum_wait_ms": 1250, "provenance": "freeinference", "tool_category": "*Git/VCS"}])
        for change in ({"name": "other"}, {"arguments": [["unknown_parameter", "bad"]]},
                       {"arguments": [["command", "x"], ["command", "y"]]},
                       {"latency_ms": 1}, {"subagent": {"session_id": "child"}}):
            session = copy.deepcopy(self.session)
            session["requests"][0]["tool_calls"][0].update(change)
            with self.assertRaises(ValueError):
                tool_plan(self.trace, self.segment, session)
        self.trace["requests"][1]["think_time"] = 0.01
        with self.assertRaisesRegex(ValueError, "gap"):
            tool_plan(self.trace, self.segment, self.session)

    def test_tool_audit_includes_unreturned_calls(self):
        call = tool_plan(self.trace, self.segment, self.session)["calls"][0]
        rows = [{"request_id": "x", "phase": "profiling", "response_id": "r", "source_trace_id": "a",
                 "conversation_id": "a", "turn_index": 0, "source_call_matches": True, "status": "completed",
                 "next_tool": call, "response_end_ns": 1, "pending_call_ids": ["real"]},
                {"request_id": "y", "phase": "profiling", "response_id": "s", "source_trace_id": "a",
                 "conversation_id": "a", "turn_index": 1, "source_call_matches": True, "status": "completed",
                 "request_start_ns": 1250000001, "returned_call_ids": ["real"], "previous_response_id": "r"}]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root/"payload-audit-1.jsonl").write_text("\n".join(map(json.dumps, rows)))
            timing = root/"tool-timing-1.jsonl"
            timing.write_text("\n".join(map(json.dumps, rows)))
            self.assertEqual(tool_wait_usage(root, freeinference=True)["verified_tool_names"], {"bash": 1})
            rows[1]["source_call_matches"] = False
            timing.write_text("\n".join(map(json.dumps, rows)))
            with self.assertRaisesRegex(ValueError, "mismatched"):
                tool_wait_usage(root, freeinference=True)

    def test_no_timing_overrides_and_no_stateless_mode(self):
        args = ["--cache-hints", "--native-url", "http://localhost:9000", "--model", "m", "--output", "out",
                "--max-context-length", "99999", "--traces-jsonl", "cohort.jsonl", "--allow-cache-flush",
                "--reset-command", "restart", "--freeinference-source", "source"]
        self.assertEqual(benchmark.arguments(args).freeinference_source, Path("source"))
        for extra in [["--simulated-tool-waits", "2"], ["--legacy-tool-overlay"], ["--idle-gap-cap", "2"],
                      ["--stateless-replay"], ["--vllm-metrics-url", "file:///tmp/x"]]:
            with self.assertRaises(SystemExit):
                benchmark.arguments(args + extra)
