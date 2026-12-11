"""Check CPU attribution and reject misleading successes in the CPU benchmark."""

import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import benchmark_cpu

SPEC = importlib.util.spec_from_file_location(
    "benchmark_cpu", Path(__file__).resolve().parents[1] / "benchmark-agent-loop-cpu.py"
)
benchmark = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benchmark)


class CpuBenchmarkTests(unittest.TestCase):
    def test_timeout_terminates_and_joins_client(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp) / "run"
            command = [sys.executable, "-c", "import os,time; print(os.getpid(),flush=True); time.sleep(30)"]
            with self.assertRaises(TimeoutError):
                benchmark_cpu.measure(command, directory, {"test": os.getpid()}, ["test"], 0.3, 0.03)
            pid = int((directory / "client.log").read_text().strip())
            self.assertFalse(Path(f"/proc/{pid}").exists())

    def test_frontend_total_excludes_engine_and_sums_concurrent_rss(self):
        def sample(t, gateway_cpu, python_cpu, engine_cpu, gateway_rss, python_rss):
            return {"monotonic": t, "processes": {
                name: {"pid": pid, "start_ticks": 1, "cpu_seconds": cpu, "rss_bytes": rss * 2**20}
                for name, pid, cpu, rss in [("gateway", 1, gateway_cpu, gateway_rss),
                                           ("python", 2, python_cpu, python_rss),
                                           ("engine", 3, engine_cpu, 900)]}}
        samples = [sample(0, 1, 4, 100, 10, 20), sample(2, 1.5, 5, 300, 15, 10)]
        result = benchmark_cpu.summarize_samples(samples, ["gateway", "python"])
        self.assertEqual(result["frontend_cpu_seconds"], 1.5)
        self.assertEqual(result["frontend_mean_cores"], 0.75)
        self.assertEqual(result["frontend_peak_sum_rss_mib"], 30)
        samples[-1]["processes"]["gateway"]["start_ticks"] = 2
        with self.assertRaisesRegex(ValueError, "PID was reused"):
            benchmark_cpu.summarize_samples(samples, ["gateway", "python"])

    def test_exit_zero_and_fast_incomplete_tool_loop_are_not_success(self):
        turn = {"success": True, "task_correct": True, "tool_call_correct": True,
                "tool_calls_completed": 2, "initial_model_round_ms": 10,
                "continuation_round_latencies_ms": [10, 10]}
        report = {"summaries": [{"planned_turns": 2, "total_turn_input_tokens": 600,
                                 "total_turn_output_tokens": 200}],
                  "sessions": [{"turns": [turn]}]}
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "run.json").write_text(json.dumps(report))
            result = benchmark.collect(root, 0, {"frontend_cpu_seconds": 0.1}, 2)
            self.assertEqual(result["status"], "failed")
            report["sessions"][0]["turns"].append(dict(turn))
            (root / "run.json").write_text(json.dumps(report))
            self.assertEqual(benchmark.collect(root, 0, {"frontend_cpu_seconds": 0.1}, 2)["status"], "ok")
            report["sessions"][0]["turns"][1]["tool_calls_completed"] = 1
            (root / "run.json").write_text(json.dumps(report))
            self.assertEqual(benchmark.collect(root, 0, {"frontend_cpu_seconds": 0.1}, 2)["status"], "failed")


if __name__ == "__main__":
    unittest.main()
