"""Check observed cache accounting and whole-trace selection in the shared runner."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from benchmark_cache_hints import cache_usage, read_stream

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
