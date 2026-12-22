"""Prometheus deltas must exclude warmup and report generation-level rates."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from benchmark_vllm_metrics import COUNTERS, HISTOGRAMS, engine_metrics, histogram_quantile


def snapshot(n):
    lines = []
    for name, value in zip(COUNTERS, [n, n*100, n*5, n*10, 0], strict=True):
        label = '{finished_reason="stop"}' if name == "request_success_total" else ""
        lines.append(f"vllm:{name}{label} {value}")
    for name in HISTOGRAMS:
        lines.extend([f'vllm:{name}_bucket{{le="1.0"}} {n}', f'vllm:{name}_bucket{{le="+Inf"}} {n}',
                      f"vllm:{name}_count {n}", f"vllm:{name}_sum {n*.5}"])
    return "\n".join(lines) + "\n"


class EngineMetricsTests(unittest.TestCase):
    def test_histogram_boundaries(self):
        buckets = {.25: 1, .5: 1, 1.: 3, float("inf"): 4}
        self.assertEqual(histogram_quantile(buckets, 4, .5), .75)
        self.assertIsNone(histogram_quantile(buckets, 4, .95))

    @unittest.skipUnless(importlib.util.find_spec("prometheus_client"), "install the optional AgentX plugin")
    def test_two_generations_per_request_with_warmup(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "vllm-before.prom").write_text(snapshot(8))
            (root / "vllm-after.prom").write_text(snapshot(10))
            rows = [{"metadata": {"request_start_ns": 0, "request_end_ns": 10, "benchmark_phase": "warmup"}},
                    {"metadata": {"request_start_ns": 11, "request_end_ns": 2000000011, "benchmark_phase": "profiling"}}]
            (root / "profile_export.jsonl").write_text("\n".join(map(json.dumps, rows)))
            engine = engine_metrics(root)
            self.assertEqual(engine["requests"], 2)
            for hist in engine["histogram_estimates_seconds"].values():
                self.assertEqual(hist["p70"], .7)
                self.assertEqual(hist["p99"], .99)
            self.assertEqual(engine["requests_per_second"], 1)
            self.assertEqual(engine["cached_tokens"], 10)
            self.assertEqual(engine["hit_rate"], .05)
            self.assertEqual(engine["generated_tokens_per_second"], 10)
            (root / "vllm-after.prom").write_text(snapshot(1))
            with self.assertRaisesRegex(ValueError, "decreased"):
                engine_metrics(root)
            (root / "vllm-after.prom").write_text(snapshot(10).replace("vllm:prompt_tokens_cached", "ignored"))
            with self.assertRaisesRegex(ValueError, "disappeared"):
                engine_metrics(root)
