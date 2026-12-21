"""Offline checks for trace preservation and benchmark failure accounting."""

import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

SPEC = importlib.util.spec_from_file_location(
    "benchmark", Path(__file__).resolve().parents[1] / "benchmark-inference-backends.py"
)
benchmark = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benchmark)


class BenchmarkTests(unittest.TestCase):
    def test_profile_ttft_p70_excludes_warmup_and_requires_complete_samples(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            summary = {"request_count": {"avg": 3}, "time_to_first_token": {"unit": "ms", "p99": 98.4}}
            (root / "profile_export_aiperf.json").write_text(json.dumps(summary))
            rows = [{"metadata": {"benchmark_phase": phase},
                     "metrics": {"time_to_first_token": {"value": value, "unit": "ms"}}}
                    for phase, value in (("warmup", 999), ("profiling", 100), ("profiling", 10), ("profiling", 20))]
            profile = root / "profile_export.jsonl"
            profile.write_text("\n".join(map(json.dumps, rows)))
            stats = benchmark.collect_result(root, 0)["metrics"]["time_to_first_token"]
            self.assertAlmostEqual(stats["p70"], 52)
            self.assertEqual(stats["p99"], 98.4)
            profile.write_text("\n".join(map(json.dumps, rows[:-1])))
            self.assertNotIn("p70", benchmark.collect_result(root, 0)["metrics"]["time_to_first_token"])

    def test_simulated_wait_configuration_rejects_shortcuts_and_stateless_replay(self):
        base = ["--cache-hints", "--native-url", "http://localhost:9066", "--model", "model",
                "--traces-jsonl", "/tmp/traces.jsonl", "--max-context-length", "8192",
                "--output", "/tmp/comparison", "--reset-command", "reset-engine", "--allow-cache-flush"]
        args = benchmark.arguments(base + ["--simulated-tool-waits", "2", "5", "10"])
        self.assertEqual(args.simulated_tool_waits, [2, 5, 10])
        for extra in (["--stateless-replay"], ["--idle-gap-cap", "1"]):
            with self.assertRaises(SystemExit):
                benchmark.arguments(base + ["--simulated-tool-waits", "5", *extra])
        for invalid in ("nan", "inf", "-1", "0"):
            with self.assertRaises(SystemExit):
                benchmark.arguments(base + ["--simulated-tool-waits", invalid])

    def test_hint_dry_run_and_alternating_order(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "traces.jsonl"
            source.write_text('{"id":"trace","requests":[]}\n')
            common = ["--cache-hints", "--native-url", "http://localhost:9066", "--model", "model",
                      "--traces-jsonl", str(source), "--max-context-length", "8192", "--allow-cache-flush",
                      "--legacy-tool-overlay", "--reset-command", "restart", "--transport", "http",
                      "--concurrency", "8", "--repetitions", "2", "--dry-run", "--output", str(root / "out"),
                      "--first", "baseline"]
            policies = ["baseline", "hints"]
            self.assertEqual(benchmark.main(common), 0)
            plans = json.loads((root / "out" / "manifest.json").read_text())["plans"]
            self.assertEqual([plan["arm"] for plan in plans], policies + policies[::-1])

    def test_remote_configuration_keeps_secrets_out_of_artifacts(self):
        with tempfile.TemporaryDirectory() as temp, mock.patch.dict(os.environ, {"BENCHMARK_TOKEN": "test-secret"}):
            root = Path(temp)
            source = root / "source.jsonl"
            source.write_text('{"id":"trace","requests":[]}\n')
            argv = ["--cache-hints", "--http-url", "https://gateway.example/v1", "--model", "deepseek",
                    "--tokenizer", "/models/tokenizer", "--traces-jsonl", str(source),
                    "--max-context-length", "131072", "--output", str(root / "out"),
                    "--reset-command", "reset-engine", "--allow-cache-flush", "--legacy-tool-overlay",
                    "--api-key-env", "BENCHMARK_TOKEN", "--min-output-tokens", "2048",
                    "--temperature", "0.7", "--top-p", "0.8", "--presence-penalty", "1.5",
                    "--chat-template-kwargs", '{"enable_thinking":true}', "--dry-run"]
            args = benchmark.arguments(argv)
            command = benchmark.command(args, args.http_url, args.output, 2)
            extra = json.loads(command[command.index("--extra-inputs") + 1])
            self.assertEqual(extra["chat_template_kwargs"], {"enable_thinking": True})
            self.assertEqual((extra["temperature"], extra["top_p"], extra["presence_penalty"]), (0.7, 0.8, 1.5))
            self.assertEqual(args.min_output_tokens, 2048)
            self.assertEqual(benchmark.main(argv), 0)
            manifest = (root / "out" / "manifest.json").read_text()
            self.assertNotIn("test-secret", manifest)
            self.assertIn("BENCHMARK_TOKEN", manifest)
            self.assertIn("https://gateway.example", manifest)
            with mock.patch.object(benchmark.urllib.request, "urlopen") as urlopen:
                response = urlopen.return_value.__enter__.return_value
                response.status = 200
                response.read.return_value = '{"data":[{"id":"deepseek"}]}'
                benchmark.probe(args.http_url, args.model, os.environ[args.api_key_env])
                for call in urlopen.call_args_list:
                    self.assertEqual(call.args[0].get_header("Authorization"), "Bearer test-secret")

    def test_cache_hints_default_to_stored_continuations_and_support_both_transports(self):
        base = ["--cache-hints", "--native-url", "http://localhost:9066", "--model", "model",
                "--traces-jsonl", "/tmp/traces.jsonl", "--max-context-length", "8192",
                "--output", "/tmp/comparison", "--reset-command", "reset-engine", "--allow-cache-flush",
                "--transport", "http", "websocket"]
        for stateless in (False, True):
            args = benchmark.arguments(base + (["--stateless-replay"] if stateless else []))
            command = benchmark.command(args, args.native_url, args.output, 2)
            extra = json.loads(command[command.index("--extra-inputs") + 1])
            self.assertEqual(extra["store"], not stateless)
            self.assertEqual(extra["ignore_eos"], stateless)
            self.assertNotIn("presence_penalty", extra)
            self.assertEqual("--trajectory-start-min-ratio" in command, not stateless)
            self.assertEqual(args.transport, ["http", "websocket"])
            self.assertEqual(command[command.index("--system-idle-gap-cap-seconds") + 1], str(args.wall_timeout))
            self.assertEqual(command[command.index("--trace-idle-gap-cap-seconds") + 1], str(args.wall_timeout))
        args = benchmark.arguments(base + ["--compact-threshold", "24000"])
        argv = benchmark.command(args, args.native_url, Path("/tmp/arm"), 2)
        extra = json.loads(argv[argv.index("--extra-inputs") + 1])
        self.assertEqual(extra["context_management"], [{"type": "compaction", "compact_threshold": 24000}])
        args = benchmark.arguments(base + ["--idle-gap-cap", "10"])
        argv = benchmark.command(args, args.native_url, Path("/tmp/arm"), 2)
        self.assertEqual(argv[argv.index("--system-idle-gap-cap-seconds") + 1], "10")

    def test_cpu_uses_only_profiling_window_and_excludes_engine(self):
        records = [{"metadata": {"benchmark_phase": phase, "request_start_ns": start * 10**9,
                                  "request_end_ns": end * 10**9}}
                   for phase, start, end in [("warmup", 1, 9), ("profiling", 10, 12)]]
        samples = [{"unix": t, "monotonic": t, "processes": {
                    "gateway": {"pid": 1, "start_ticks": 1, "cpu_seconds": cpu, "rss_bytes": 1024},
                    "engine": {"pid": 2, "start_ticks": 2, "cpu_seconds": 100 * t, "rss_bytes": 2048}}}
                   for t, cpu in [(0, 0), (9.9, 50), (10.1, 50.1), (11.9, 50.9), (12.1, 51), (20, 100)]]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "profile_export.jsonl").write_text("\n".join(map(json.dumps, records)))
            (root / "cpu-samples.jsonl").write_text("\n".join(map(json.dumps, samples)))
            cpu = benchmark.profiling_cpu(root, ["gateway"])
            self.assertEqual(cpu["frontend_cpu_seconds"], 1)
            self.assertEqual(cpu["profiling_records"], 1)
            self.assertAlmostEqual(cpu["start_overhang_ms"], 100)
            self.assertAlmostEqual(cpu["end_overhang_ms"], 100)
            (root / "cpu-samples.jsonl").write_text("\n".join(map(json.dumps, samples[2:])))
            with self.assertRaisesRegex(ValueError, "do not bracket"):
                benchmark.profiling_cpu(root, ["gateway"])
            (root / "cpu-samples.jsonl").write_text("\n".join(map(json.dumps, [samples[0], *samples[2:]])))
            with self.assertRaisesRegex(ValueError, "500 ms"):
                benchmark.profiling_cpu(root, ["gateway"])
            records[0]["metadata"]["request_end_ns"] = 11 * 10**9
            (root / "profile_export.jsonl").write_text("\n".join(map(json.dumps, records)))
            with self.assertRaisesRegex(ValueError, "warmup requests overlap"):
                benchmark.profiling_cpu(root, ["gateway"])

    def test_split_preserves_order_nested_branches_and_hashes(self):
        traces = [
            {"id": "../../outside", "requests": [{"hash_ids": [1, 2], "in": 128,
                "out": 5, "branches": [{"requests": [{"hash_ids": [1], "out": 3}]}]}]},
            {"id": "second", "requests": [{"hash_ids": [2, 4], "in": 128, "out": 8}]},
        ]
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "traces.jsonl"
            source.write_text("\n".join(json.dumps(trace) for trace in traces) + "\n")
            provenance = benchmark.prepare_traces(source, root / "split")
            self.assertEqual(provenance["root_traces"], 2)
            self.assertFalse(provenance["matches_pinned_062126_256k"])
            self.assertEqual([json.loads(path.read_text()) for path in sorted((root / "split").glob("*.json"))], traces)
            self.assertEqual(sorted(path.name for path in root.iterdir()), ["split", "traces.jsonl"])

    def test_duplicate_roots_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            source = root / "traces.jsonl"
            source.write_text('{"id":"same","requests":[]}\n' * 2)
            with self.assertRaisesRegex(ValueError, "duplicate trace ID"):
                benchmark.prepare_traces(source, root / "split")

    def test_exit_zero_does_not_hide_request_failures(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            path = root / "profile_export_aiperf.json"
            base = {"request_count": {"avg": 10}, "error_request_count": {"avg": 0}}
            for extra in ({"error_request_count": {"avg": 1}},
                          {"context_overflow_count": {"avg": 1}},
                          {"request_count": {"avg": 0}},
                          {"was_cancelled": True}):
                with self.subTest(extra=extra):
                    path.write_text(json.dumps({**base, **extra}))
                    self.assertEqual(benchmark.collect_result(root, 0)["status"], "failed")
            path.write_text(json.dumps(base))
            self.assertEqual(benchmark.collect_result(root, 0)["status"], "ok")
            self.assertEqual(benchmark.collect_result(root, 1)["status"], "failed")

    def test_missing_metrics_are_failure_and_missing_latency_is_not_zero(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            result = benchmark.collect_result(root, 0)
            self.assertEqual(result["status"], "failed")
            benchmark.report(root, [{"name": "native", **result}])
            self.assertIn("n/a", (root / "comparison.md").read_text())
            self.assertIn("failed", (root / "comparison.md").read_text())

    def test_cpu_failure_preserves_exported_agentx_diagnostics(self):
        profiling_record = {"metadata": {"benchmark_phase": "profiling",
                                         "request_start_ns": 10**9, "request_end_ns": 2 * 10**9}}
        cases = [
            (0, 2, [], "no AgentX profiling request timestamps for CPU attribution"),
            (7, 2, [profiling_record], "CPU samples do not bracket the complete profiling interval"),
            (0, 0, [], "no AgentX profiling request timestamps for CPU attribution"),
        ]
        for returncode, errors, records, cpu_error in cases:
            with self.subTest(returncode=returncode, errors=errors, records=records), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                source = root / "traces.jsonl"
                source.write_text('{"id":"trace","requests":[]}\n')
                output = root / "comparison"
                exported = {"request_count": {"avg": 3}, "error_request_count": {"avg": errors},
                            "osl_mismatch_count": {"avg": 1, "unit": "requests"},
                            "metadata": {"scenario": "agentx"},
                            "error_summary": [{"error_details": {"type": "TimeoutError"}, "count": errors}]
                            if errors else []}

                def replay_fixture(command, directory, *args, **kwargs):
                    directory.mkdir()
                    (directory / "profile_export_aiperf.json").write_text(json.dumps(exported))
                    (directory / "profile_export.jsonl").write_text("\n".join(map(json.dumps, records)))
                    (directory / "cpu-samples.jsonl").write_text("")
                    return returncode, {}

                with (mock.patch.object(benchmark, "measure", side_effect=replay_fixture),
                      mock.patch.object(benchmark, "probe", return_value={"data": [{"id": "model"}]}),
                      mock.patch.object(benchmark.subprocess, "check_output", return_value=benchmark.AGENTX_VERSION),
                      mock.patch.object(benchmark.signal, "signal")):
                    code = benchmark.main([
                        "--native-url", "http://localhost:9066", "--native-frontend", "gateway=1",
                        "--model", "model", "--traces-jsonl", str(source), "--max-context-length", "61440",
                        "--concurrency", "1", "--output", str(output),
                    ])
                self.assertEqual(code, 1)
                result, = json.loads((output / "comparison.json").read_text())
                self.assertEqual(result["status"], "failed")
                self.assertEqual(result["returncode"], returncode)
                self.assertEqual(result["successful_requests"], 3)
                self.assertEqual(result["failed_requests"], errors)
                self.assertEqual(result["metrics"]["osl_mismatch_count"], exported["osl_mismatch_count"])
                self.assertEqual(result["error_summary"], exported["error_summary"])
                self.assertEqual(result["metadata"], exported["metadata"])
                self.assertNotIn("cpu", result)
                expected_problems = ([f"AgentX exited {returncode}"] if returncode else [])
                if errors:
                    expected_problems.append(f"{errors} request errors, 0 context overflows")
                self.assertEqual(result["problems"], [*expected_problems, cpu_error])
                markdown = (output / "comparison.md").read_text()
                self.assertIn(f"| r1-c1-native | failed | 3 | {errors} | 1.000 requests |", markdown)
                for problem in result["problems"]:
                    self.assertIn(problem, markdown)


if __name__ == "__main__":
    unittest.main()
