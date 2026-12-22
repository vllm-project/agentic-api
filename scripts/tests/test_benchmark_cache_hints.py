"""Check observed cache accounting and whole-trace selection in the shared runner."""
import importlib.util
import copy
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from benchmark_cache_hints import cache_usage, empty_truncations, read_stream, tool_wait_usage

SPEC = importlib.util.spec_from_file_location("backend_runner", Path(__file__).resolve().parents[1] / "benchmark-inference-backends.py")
benchmark = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benchmark)


def stream_events(cached=50):
    usage = {"input_tokens": 100, "output_tokens": 3, "input_tokens_details": {}}
    if cached is not None:
        usage["input_tokens_details"]["cached_tokens"] = cached
    events = [{"type": "response.created"}, {"type": "response.in_progress"},
              {"type": "response.output_text.delta", "delta": ""},
              {"type": "response.output_text.delta", "delta": "OK"},
              {"type": "response.completed", "response": {"status": "completed", "usage": usage, "output": []}}]
    return [line for event in events for line in (f"data: {json.dumps(event)}\n".encode(), b"\n")]


class CacheTests(unittest.TestCase):
    def test_simulated_wait_audit_checks_real_ids_and_reports_warmup_separately(self):
        rows = [{"response_id": f"resp-{i}", "conversation_id": "trace", "status": "completed",
                 "phase": "warmup" if i == 0 else "profiling", "previous_response_id": f"resp-{i-1}" if i else None,
                 "pending_call_ids": [f"call-{i}"], "returned_call_ids": [f"call-{i-1}"] if i else [],
                 "next_tool": {"provenance": "synthetic", "minimum_wait_ms": 5000, "tool_category": "shell"},
                 "request_start_ns": start, "response_end_ns": end}
                for i, (start, end) in enumerate([(0, 10**9), (1100_000_000, 2*10**9), (7005_000_000, 8*10**9)])]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            path = root / "tool-timing-1.jsonl"
            for change, expected_error in [({}, None), ({"returned_call_ids": ["wrong"]}, "completed live call"),
                                            ({"request_start_ns": 6*10**9}, "shorter than"),
                                            ({"previous_response_id": "missing"}, "completed live call")]:
                path.write_text("\n".join(map(json.dumps, [*rows[:-1], rows[-1] | change])))
                if expected_error:
                    with self.assertRaisesRegex(ValueError, expected_error):
                        tool_wait_usage(root)
                else:
                    result = tool_wait_usage(root)
                    self.assertEqual(result["verified_waits"], 1)
                    self.assertEqual(result["warmup_handoffs"], 1)
                    self.assertEqual(result["median_observed_ms"], 5005)
                    self.assertEqual(result["tool_categories"], {"shell": 1})
            path.unlink()
            with self.assertRaisesRegex(ValueError, "no simulated tool waits"):
                tool_wait_usage(root)

    def test_empty_truncation_requires_raw_terminal_usage_and_has_no_ttft(self):
        response = {"status": "incomplete", "output": [], "incomplete_details": {"reason": "max_output_tokens"},
                    "usage": {"input_tokens": 100, "output_tokens": 9, "input_tokens_details": {"cached_tokens": 80}}}
        raw = {"metadata": {"benchmark_phase": "profiling", "x_request_id": "short"}, "status": 200,
               "payload": {"max_output_tokens": 9}, "error": {"type": "InvalidInferenceResultError",
               "message": "No responses with actual content"}, "responses": []}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            path = root / "profile_export_raw.jsonl"
            for invalid in (None, "http", "reason", "tokens", "cache", "content", "duplicate_terminal", "warmup"):
                record, terminal = copy.deepcopy(raw), copy.deepcopy(response)
                if invalid == "http": record["status"] = 500
                if invalid == "reason": terminal["incomplete_details"]["reason"] = "content_filter"
                if invalid == "tokens": terminal["usage"]["output_tokens"] = 8
                if invalid == "cache": terminal["usage"]["input_tokens_details"] = {}
                if invalid == "content": terminal["output"] = [{"type": "message"}]
                if invalid == "warmup": record["metadata"]["benchmark_phase"] = "warmup"
                event = {"name": "data", "value": json.dumps({"type": "response.incomplete", "response": terminal})}
                record["responses"] = [{"packets": [event] * (2 if invalid == "duplicate_terminal" else 1)}]
                path.write_text(json.dumps(record) + "\n")
                verified = empty_truncations(root, {"short"})
                if invalid is None:
                    self.assertEqual(verified["short"]["cached_tokens"], 80)
                    self.assertEqual(verified["short"]["output_tokens"], 9)
                    self.assertIsNone(verified["short"]["ttft"])
                    (root / "payload-audit-1.jsonl").write_text(json.dumps({
                        "function_outputs": 1, "last_input_type": "function_call_output"}))
                    rows = [{"metadata": {"benchmark_phase": "profiling"}, "metrics": {
                        "usage_prompt_tokens": {"value": 400}, "usage_prompt_cache_read_tokens": {"value": 200},
                        "time_to_first_token": {"value": 50, "unit": "ms"}}},
                        {"metadata": raw["metadata"], "error": raw["error"]}]
                    (root / "profile_export.jsonl").write_text("\n".join(map(json.dumps, rows)))
                    cache = cache_usage(root, 1)
                    self.assertEqual(cache["requests"], 2)
                    self.assertEqual(cache["token_hit_rate"], 280 / 500)
                    self.assertEqual(cache["ttft_requests"], 1)
                    self.assertEqual(cache["failed_profiling_requests_excluded"], 0)
                else:
                    self.assertEqual(verified, {}, invalid)
            path.unlink()
            self.assertEqual(empty_truncations(root, {"short"}), {})

    def test_empty_classification_preserves_agentx_errors_and_does_not_hide_other_failures(self):
        base = {"status": "failed", "returncode": 0, "failed_requests": 1.0, "context_overflows": 0,
                "problems": ["1.0 request errors, 0 context overflows"],
                "cache": {"empty_length_limited_responses": 1, "failed_profiling_requests_excluded": 0}}
        for changes in ({}, {"returncode": 1}, {"was_cancelled": True}, {"failed_requests": 2},
                        {"context_overflows": 1}, {"problems": ["missing summary"]},
                        {"cache": {"empty_length_limited_responses": 1, "failed_profiling_requests_excluded": 1}}):
            result = copy.deepcopy(base) | changes
            benchmark.classify_empty_truncations(result)
            self.assertEqual(result["status"], "failed" if changes else "partial_ttft")
            self.assertEqual(result["failed_requests"], changes.get("failed_requests", 1))
            if not changes:
                self.assertEqual(result["agentx_status"], "failed")
                self.assertEqual(result["agentx_problems"], base["problems"])

    def test_ttft_ignores_created_and_empty_deltas(self):
        times = iter([1.25, 1.5])
        _, row = read_stream(stream_events(), 1, clock=lambda: next(times))
        self.assertEqual(row["ttft_ms"], 250)
        self.assertEqual(row["latency_ms"], 500)

    def test_missing_usage_and_partial_responses_fail(self):
        for cached in (None, -1, 101, True):
            with self.assertRaises(RuntimeError):
                read_stream(stream_events(cached), 0)
        with self.assertRaises(RuntimeError):
            read_stream(stream_events()[:-2], 0)


    def test_observed_usage_weighted_and_warmup_excluded(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "payload-audit-1.jsonl").write_text(json.dumps({"function_outputs": 1, "last_input_type": "function_call_output"}))
            rows = [{"metadata": {"benchmark_phase": phase}, "metrics": {
                "usage_prompt_tokens": {"value": prompt}, "usage_prompt_cache_read_tokens": {"value": cached}}}
                for phase, prompt, cached in [("warmup", 1000, 1000), ("profiling", 100, 0), ("profiling", 300, 200)]]
            path = root / "profile_export.jsonl"
            path.write_text("\n".join(map(json.dumps, rows)))
            result = cache_usage(root, 2)
            self.assertEqual(result["token_hit_rate"], 0.5)
            self.assertEqual(result["input_tokens"], 400)
            rates = result["per_request_hit_rate"]
            self.assertAlmostEqual(rates["mean"], 1 / 3)
            for percentile in (50, 70, 95, 99):
                self.assertAlmostEqual(rates[f"p{percentile}"], (2 / 3) * percentile / 100)
            saved = [json.loads(line) for line in (root / "cache-requests.jsonl").read_text().splitlines()]
            self.assertEqual([x["token_hit_rate"] for x in saved], [0, 2 / 3])
            rows[1]["metrics"]["usage_prompt_tokens"]["value"] = 0
            path.write_text("\n".join(map(json.dumps, rows)))
            with self.assertRaisesRegex(ValueError, "no server input tokens"):
                cache_usage(root, 2)
            rows[1]["metrics"]["usage_prompt_tokens"]["value"] = 100
            self.assertEqual(result["requests_with_cached_tokens"], 1)
            rows.insert(1, {"metadata": {"benchmark_phase": "profiling"},
                            "error": {"type": "InvalidInferenceResultError"}, "metrics": {}})
            path.write_text("\n".join(map(json.dumps, rows)))
            result = cache_usage(root, 2)
            self.assertEqual(result["token_hit_rate"], 0.5)
            self.assertEqual(result["failed_profiling_requests_excluded"], 1)
            del rows[-1]["metrics"]["usage_prompt_cache_read_tokens"]
            path.write_text("\n".join(map(json.dumps, rows)))
            with self.assertRaisesRegex(ValueError, "missing/invalid"):
                cache_usage(root, 2)

    def test_missing_plugin_fails(self):
        with tempfile.TemporaryDirectory() as temp, self.assertRaisesRegex(ValueError, "plugin did not run"):
            cache_usage(Path(temp), 1)

    def test_live_cache_accounting_requires_stored_tool_continuations(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            audit = {"tool_lifecycle": True, "store": True, "previous_response_id": "resp-live",
                     "input_items": 1, "function_calls": 0, "function_outputs": 1,
                     "last_input_type": "function_call_output"}
            path = root / "payload-audit-1.jsonl"
            row = {"metadata": {"benchmark_phase": "profiling"}, "metrics": {
                "usage_prompt_tokens": {"value": 100}, "usage_prompt_cache_read_tokens": {"value": 80}}}
            (root / "profile_export.jsonl").write_text(json.dumps(row))
            for changes in ({}, {"store": False}, {"previous_response_id": None},
                            {"input_items": 3, "function_calls": 1}):
                path.write_text(json.dumps(audit | changes))
                if changes:
                    with self.assertRaisesRegex(ValueError, "stored continuations"):
                        cache_usage(root, 1, tool_lifecycle=True)
                else:
                    result = cache_usage(root, 1, tool_lifecycle=True)
                    self.assertEqual(result["stored_continuations_including_warmup"], 1)
                    self.assertEqual(result["token_hit_rate"], 0.8)

    def test_selection_preserves_whole_trace_and_corpus_digest(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            traces = [{"id": "a", "requests": []}, {"id": "b", "requests": [{"in": 100, "out": 10}]}]
            source = root / "source.jsonl"
            source.write_text("\n".join(map(json.dumps, traces)))
            all_traces = benchmark.prepare_traces(source, root / "all")
            subset = benchmark.prepare_traces(source, root / "subset", ["b"])
            self.assertEqual(subset["sha256"], all_traces["sha256"])
            self.assertEqual(subset["root_traces"], 1)
            self.assertEqual(subset["source_root_traces"], 2)
            self.assertEqual(json.loads((root / "subset/000000.json").read_text()), traces[1])


if __name__ == "__main__":
    unittest.main()
