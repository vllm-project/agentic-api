#!/usr/bin/env python3
"""Replay SemiAnalysis AgentX traces through native and HTTP-backed gateways.

Uses the pinned AgentX harness for reconstruction, scheduling, and metrics. This
script only prepares its file input, runs matched arms, and collects reports.
See crates/agentic-server/benches/client/response_provider/README.md.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time
import urllib.parse
import urllib.request

from benchmark_cpu import interrupted, measure, process, summarize_samples
from benchmark_cache_hints import cache_usage, linear_percentile, reset_cache, tool_wait_usage

AGENTX_VERSION = "1.0.14"
DATASET_SHA256 = "e39cd2ff3eba21d4a3664be51da743ac3d2149a1933898cafc7bfeac8147eeef"
METRICS = (
    "request_count", "error_request_count", "context_overflow_count",
    "time_to_first_token", "inter_token_latency", "request_latency",
    "request_throughput", "output_token_throughput", "input_sequence_length",
    "output_sequence_length", "osl_mismatch_count", "osl_mismatch_diff_pct",
)


def positive_int(value: str) -> int:
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def positive_seconds(value: str) -> float:
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise argparse.ArgumentTypeError("must be finite positive seconds")
    return number


def gateway_url(value: str) -> str:
    parsed = urllib.parse.urlsplit(value)
    if (parsed.scheme not in ("http", "https") or not parsed.hostname
            or parsed.username or parsed.password or parsed.query or parsed.fragment
            or parsed.path.rstrip("/") not in ("", "/v1")):
        raise argparse.ArgumentTypeError("use a gateway HTTP(S) origin, optionally ending in /v1")
    return urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, "", "", ""))


def json_object(value: str) -> dict:
    try:
        parsed = json.loads(value)
        if not isinstance(parsed, dict):
            raise ValueError("expected an object")
        json.dumps(parsed, allow_nan=False)
        return parsed
    except ValueError as error:
        raise argparse.ArgumentTypeError(f"expected a JSON object: {error}") from error


def arguments(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agentx", default="agentx", help="AgentX 1.0.14 executable in an isolated environment")
    parser.add_argument("--native-url", type=gateway_url, help="agentic-server-native gateway origin")
    parser.add_argument("--http-url", type=gateway_url, help="agentic-server gateway origin (not the vLLM server)")
    parser.add_argument("--native-description", default="Unverified native engine configuration")
    parser.add_argument("--http-description", default="Unverified HTTP engine configuration")
    parser.add_argument("--cache-hints", action="store_true", help="compare baseline/hints on one gateway using the AgentX endpoint plugin")
    parser.add_argument("--stateless-replay", action="store_true", help="opt out of live tool continuations in --cache-hints; replay reconstructed full histories with store:false")
    parser.add_argument("--compact-threshold", type=positive_int,
                        help="enable gateway automatic compaction at this estimated-token threshold for stored replay")
    parser.add_argument("--min-output-tokens", type=positive_int, default=64,
                        help="minimum live replay output budget, including warmup; raise for reasoning models (default: 64)")
    parser.add_argument("--chat-template-kwargs", type=json_object,
                        help="explicit model template JSON object for HTTP-backed gateways; no model-specific defaults")
    parser.add_argument("--api-key-env", help="environment variable containing the gateway Bearer token; requires --cache-hints")
    parser.add_argument("--transport", choices=("http", "websocket"), nargs="+", default=["http"],
                        help="client transport(s) to compare; WebSocket requires --cache-hints")
    parser.add_argument("--idle-gap-cap", type=positive_int,
                        help="optionally shorten globally idle replay gaps to this many seconds; cache-hints preserves waits by default")
    parser.add_argument("--freeinference-source", type=Path,
                        help="FreeInference directory with conversion provenance, pinned index and downloaded shards")
    parser.add_argument("--vllm-metrics-url", help="vLLM Prometheus endpoint to snapshot at profiling boundaries")
    parser.add_argument("--native-frontend-pid-file", type=Path,
                        help="read the local native gateway PID after each synchronous reset")
    parser.add_argument("--simulated-tool-waits", type=positive_seconds, nargs="+",
                        help="synthetic minimum tool waits in seconds, assigned deterministically per continuation; longer trace gaps are preserved")
    parser.add_argument("--reset-url", help="dedicated engine cache reset URL (POST before each cache-hints arm)")
    parser.add_argument("--reset-command", nargs="+", help="alternative synchronous reset argv, executed without a shell")
    parser.add_argument("--reset-timeout", type=positive_int, default=120,
                        help="seconds allowed for cache reset or restart, including model loading")
    parser.add_argument("--allow-cache-flush", action="store_true", help="confirm the engine is dedicated and may have its cache cleared")
    parser.add_argument("--trace-id", action="append", default=[], help="select whole trace IDs without changing their contents")
    parser.add_argument("--legacy-tool-overlay", action="store_true", help="explicitly synthesize tool pairs for legacy unlabelled trace turns; not original tool semantics")
    for arm in ("native", "http"):
        parser.add_argument(f"--{arm}-frontend", action="append", type=process, default=[],
                            help="NAME=PID; repeat for each local frontend worker to collect CPU")
        parser.add_argument(f"--{arm}-engine", action="append", type=process, default=[],
                            help="NAME=PID; reported separately from frontend CPU")
    parser.add_argument("--model", required=True, help="same served model ID on both gateways")
    parser.add_argument("--temperature", type=float, default=0, help="sampling temperature shared by both arms (default: 0)")
    parser.add_argument("--top-p", type=float, default=1, help="nucleus sampling probability shared by both arms (default: 1)")
    parser.add_argument("--presence-penalty", type=float,
                        help="optional HTTP-backed gateway extension; native gateways use model generation defaults")
    parser.add_argument("--tokenizer", help="tokenizer repository or local snapshot; defaults to --model")
    parser.add_argument("--tokenizer-revision", default="main", help="prefer an immutable revision or local snapshot")
    parser.add_argument("--traces-jsonl", type=Path, required=True, help="downloaded AgentX Weka traces.jsonl")
    parser.add_argument("--max-context-length", type=positive_int, required=True,
                        help="filter whole trajectories by recorded prompt+output size; leave template headroom")
    parser.add_argument("--concurrency", type=positive_int, nargs="+", default=[1, 4, 10], help="trajectory lanes per run")
    parser.add_argument("--duration", type=positive_int, default=900, help="profiling seconds per arm and concurrency")
    parser.add_argument("--warmup-per-lane", type=positive_int, default=10)
    parser.add_argument("--dataset-entries", type=positive_int, default=393)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--repetitions", type=positive_int, default=1, help="alternates arm order between repetitions")
    parser.add_argument("--first", choices=("native", "http", "baseline", "hints"))
    parser.add_argument("--grace-period", type=positive_int, default=120)
    parser.add_argument("--request-timeout", type=positive_int, default=600)
    parser.add_argument("--wall-timeout", type=positive_int, default=7200, help="hard wall-clock limit per subprocess")
    parser.add_argument("--output", type=Path, required=True, help="new artifact directory; never overwrites a run")
    parser.add_argument("--smoke", action="store_true", help="allow duration <900s for integration validation")
    parser.add_argument("--dry-run", action="store_true", help="prepare traces and commands without contacting gateways")
    args = parser.parse_args(argv)
    if not (0 <= args.temperature <= 2 and 0 < args.top_p <= 1
            and (args.presence_penalty is None or -2 <= args.presence_penalty <= 2)):
        parser.error("sampling requires temperature in [0,2], top-p in (0,1], and presence-penalty in [-2,2]")
    if args.native_url and args.presence_penalty is not None:
        parser.error("configure presence_penalty in the native model's generation_config.json, not request extensions")
    if args.cache_hints:
        if (bool(args.http_url) == bool(args.native_url) or bool(args.reset_url) == bool(args.reset_command)
                or not args.allow_cache_flush):
            parser.error("--cache-hints requires exactly one gateway URL, one reset URL/command, and --allow-cache-flush")
        if args.first not in (None, "baseline", "hints"):
            parser.error("--cache-hints --first must be baseline or hints")
        args.first = args.first or "baseline"
    else:
        if (args.first not in (None, "native", "http") or args.reset_url or args.reset_command
                or args.allow_cache_flush or args.legacy_tool_overlay or args.stateless_replay):
            parser.error("baseline/hints and cache reset options require --cache-hints")
        args.first = args.first or "native"
        if args.transport != ["http"]:
            parser.error("WebSocket comparison requires --cache-hints")
    if not args.native_url and not args.http_url:
        parser.error("supply --native-url and/or --http-url")
    if args.compact_threshold and (not args.cache_hints or args.stateless_replay):
        parser.error("--compact-threshold requires stored --cache-hints replay")
    if args.min_output_tokens != 64 and (not args.cache_hints or args.stateless_replay):
        parser.error("--min-output-tokens requires stored --cache-hints replay")
    if args.freeinference_source and (not args.cache_hints or args.stateless_replay or args.idle_gap_cap
                                      or args.simulated_tool_waits or args.legacy_tool_overlay):
        parser.error("--freeinference-source requires stored --cache-hints with unmodified recorded gaps and tools")
    if args.native_frontend_pid_file and (not args.cache_hints or not args.native_url or args.native_frontend):
        parser.error("--native-frontend-pid-file requires --cache-hints, --native-url and no --native-frontend")
    if args.vllm_metrics_url:
        parsed = urllib.parse.urlsplit(args.vllm_metrics_url)
        if (not args.cache_hints or parsed.scheme not in ("http", "https") or not parsed.hostname
                or parsed.username or parsed.password or parsed.fragment or parsed.query):
            parser.error("--vllm-metrics-url requires --cache-hints and an HTTP(S) URL without credentials")
    if args.idle_gap_cap is not None and not args.cache_hints:
        parser.error("--idle-gap-cap requires --cache-hints")
    if args.simulated_tool_waits is not None:
        if not args.cache_hints or args.stateless_replay:
            parser.error("--simulated-tool-waits requires stored --cache-hints replay")
        if args.idle_gap_cap is not None:
            parser.error("--simulated-tool-waits cannot be combined with --idle-gap-cap, which can skip tool waits")
        if max(args.simulated_tool_waits) >= args.wall_timeout:
            parser.error("simulated tool waits must be shorter than --wall-timeout")
    if args.chat_template_kwargs is not None and args.native_url:
        parser.error("configure the native model's chat template in model.config, not --chat-template-kwargs")
    if args.api_key_env:
        if not args.cache_hints or not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", args.api_key_env):
            parser.error("--api-key-env requires --cache-hints and an environment variable name")
        if not args.dry_run and not os.environ.get(args.api_key_env):
            parser.error(f"authentication environment variable {args.api_key_env} is unset or empty")
    if len(args.transport) != len(set(args.transport)) or len(args.concurrency) != len(set(args.concurrency)):
        parser.error("transport and concurrency lists must not contain duplicates")
    if args.native_url and args.native_url == args.http_url:
        parser.error("the two arms must use distinct gateway origins")
    if args.duration < 900 and not args.smoke:
        parser.error("AgentX requires >=900 profiling seconds; use --smoke for a shorter validation run")
    if args.wall_timeout <= args.duration:
        parser.error("--wall-timeout must exceed --duration to allow setup, warmup, and drain")
    for arm in ("native", "http"):
        entries = getattr(args, arm + "_frontend") + getattr(args, arm + "_engine")
        if entries and (not getattr(args, arm + "_url") or not getattr(args, arm + "_frontend")):
            parser.error(f"--{arm}-frontend and --{arm}-url are required for CPU measurement")
        if len(dict(entries)) != len(entries) or len({pid for _, pid in entries}) != len(entries):
            parser.error(f"{arm}: process labels and PIDs must be unique")
    args.output = args.output.resolve()
    args.traces_jsonl = args.traces_jsonl.resolve()
    args.tokenizer = args.tokenizer or args.model
    return args


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def prepare_traces(source: Path, destination: Path, selected: list[str] | None = None) -> dict:
    """Split HF JSONL into the individual JSON files the Weka file loader accepts.

    Keep corpus order and every trace field intact. AgentX owns schema validation,
    whole-trajectory context filtering, model mapping, and fork/join reconstruction.
    """
    destination.mkdir()
    digest = hashlib.sha256()
    count = 0
    tool_annotations = 0
    ids = set()
    with source.open("rb") as stream:
        for line_number, line in enumerate(stream, 1):
            digest.update(line)
            if not line.strip():
                continue
            trace = json.loads(line)
            if not isinstance(trace, dict) or not isinstance(trace.get("id"), str) or "requests" not in trace:
                raise ValueError(f"line {line_number}: expected a Weka trace object with id and requests")
            if trace["id"] in ids:
                raise ValueError(f"line {line_number}: duplicate trace ID {trace['id']}")
            ids.add(trace["id"])
            if selected and trace["id"] not in selected:
                continue
            pending = list(trace["requests"])
            while pending:
                request = pending.pop()
                pending.extend(request.get("requests", []))
                tool_annotations += int("tool_result" in request.get("input_types", []) or request.get("stop") == "tool_use")
            (destination / f"{count:06d}.json").write_bytes(line)
            count += 1
    if not count:
        raise ValueError("trace file contains no traces")
    if selected and set(selected) - ids:
        raise ValueError(f"unknown trace IDs: {sorted(set(selected) - ids)}")
    sha = digest.hexdigest()
    return {"source": str(source), "sha256": sha, "root_traces": count, "source_root_traces": len(ids),
            "selected_trace_ids": selected or [],
            "tool_result_annotations": tool_annotations,
            "matches_pinned_062126_256k": sha == DATASET_SHA256}


def command(args: argparse.Namespace, url: str, directory: Path, concurrency: int) -> list[str]:
    lifecycle = args.cache_hints and not args.stateless_replay
    extra = {"store": lifecycle, "temperature": args.temperature, "top_p": args.top_p,
             "ignore_eos": not lifecycle}
    if args.presence_penalty is not None:
        extra["presence_penalty"] = args.presence_penalty
    if args.chat_template_kwargs is not None:
        extra["chat_template_kwargs"] = args.chat_template_kwargs
    if args.compact_threshold:
        extra["context_management"] = [{"type": "compaction", "compact_threshold": args.compact_threshold}]
    result = [
        # AgentX cannot certify local corpus identity, even when its bytes match
        # the pinned HF download. Keep its scheduler but label these local runs
        # as custom comparisons, never official submissions.
        args.agentx, "profile", "--scenario", "agentx", "--unsafe-override",
        "--model", args.model, "--tokenizer", args.tokenizer,
        "--tokenizer-revision", args.tokenizer_revision,
        "--url", url, "--endpoint-type", "responses", "--endpoint", "/v1/responses",
        "--streaming", f"--use-server-token-count={str(lifecycle).lower()}", "--extra-inputs",
        json.dumps(extra),
        "--custom-dataset-type", "weka-trace", "--input-file", str(args.output / "traces"),
        "--max-context-length", str(args.max_context_length),
        "--num-dataset-entries", str(args.dataset_entries),
        "--random-seed", str(args.seed), "--concurrency", str(concurrency),
        "--benchmark-duration", str(args.duration),
        "--warmup-requests-per-lane", str(args.warmup_per_lane),
        "--warmup-grace-period", str(args.request_timeout),
        "--benchmark-grace-period", str(args.grace_period),
        "--request-timeout-seconds", str(args.request_timeout),
        "--cache-bust", "first-turn-prefix",
        "--no-gpu-telemetry", "--ui", "none", "--export-level", "raw" if args.cache_hints else "records",
        "--artifact-dir", str(directory),
    ]
    if lifecycle:
        # Live outputs cannot bootstrap an arbitrary mid-trajectory snapshot.
        result += ["--trajectory-start-min-ratio", "0", "--trajectory-start-max-ratio", "0"]
    if args.cache_hints:
        # AgentX's scenario otherwise advances globally idle timers after 10s.
        # A cap equal to the subprocess wall limit cannot shorten waits during
        # the run; an explicit smaller cap is useful for integration checks.
        result += ["--system-idle-gap-cap-seconds", str(args.idle_gap_cap or args.wall_timeout)]
        result += ["--trace-idle-gap-cap-seconds", str(args.wall_timeout)]
    return result


def probe(url: str, model: str, api_key: str | None = None) -> dict:
    headers = {"Authorization": f"Bearer {api_key}"} if api_key else {}
    with urllib.request.urlopen(urllib.request.Request(url + "/ready", headers=headers), timeout=10) as response:
        if response.status != 200:
            raise ValueError(f"{url}: gateway is not ready")
    with urllib.request.urlopen(urllib.request.Request(url + "/v1/models", headers=headers), timeout=10) as response:
        models = json.load(response)
    if model not in [item.get("id") for item in models.get("data", [])]:
        raise ValueError(f"{url}: served model {model!r} is missing")
    return models


def run_process(argv: list[str], log: Path, env: dict[str, str], timeout: int) -> int:
    with log.open("w") as output:
        process = subprocess.Popen(argv, stdout=output, stderr=subprocess.STDOUT, env=env, start_new_session=True)
        try:
            return process.wait(timeout=timeout)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()


def _add_profile_p70(directory: Path, metrics: dict, successful: int) -> None:
    """AgentX omits p70. Use linear interpolation on complete profiling samples."""
    keys = [k for k in ("time_to_first_token", "inter_token_latency") if metrics.get(k) and "p70" not in metrics[k]]
    profile = directory / "profile_export.jsonl"
    if not keys or not successful or not profile.is_file():
        return
    samples = {k: [] for k in keys}
    with profile.open() as stream:
        for line in stream:
            record = json.loads(line)
            if record.get("metadata", {}).get("benchmark_phase") != "profiling":
                continue
            for key in keys:
                sample = record.get("metrics", {}).get(key) or {}
                value = sample.get("value")
                if (sample.get("unit") == metrics[key].get("unit")
                        and isinstance(value, (int, float)) and math.isfinite(value)):
                    samples[key].append(value)
    for key, values in samples.items():
        if len(values) != successful or len(values) != metrics[key].get("count", successful):
            continue
        values.sort()
        metrics[key]["p70"] = linear_percentile(values, .7)


def collect_result(directory: Path, returncode: int) -> dict:
    path = directory / "profile_export_aiperf.json"
    result = {"returncode": returncode, "status": "failed", "metrics": {}, "problems": []}
    if not path.exists():
        result["problems"].append("AgentX did not write its metrics summary; inspect agentx.log")
        return result
    data = json.loads(path.read_text())
    result.update({"metrics": {key: data[key] for key in METRICS if key in data},
                   "metadata": data.get("metadata", {}), "error_summary": data.get("error_summary"),
                   "was_cancelled": data.get("was_cancelled", False), "summary": str(path)})
    successful = data.get("request_count", {}).get("avg", 0) or 0
    _add_profile_p70(directory, result["metrics"], successful)

    errors = data.get("error_request_count", {}).get("avg", 0) or 0
    overflows = data.get("context_overflow_count", {}).get("avg", 0) or 0
    # AgentX omits zero-valued error counters from its JSON export.
    result.update(successful_requests=successful, failed_requests=errors, context_overflows=overflows)
    if returncode:
        result["problems"].append(f"AgentX exited {returncode}")
    if not successful:
        result["problems"].append("no successful profiling requests")
    if errors or overflows:
        result["problems"].append(f"{errors} request errors, {overflows} context overflows")
    if result["was_cancelled"]:
        result["problems"].append("run was cancelled")
    if not result["problems"]:
        result["status"] = "ok"
    return result


def classify_empty_truncations(result: dict) -> None:
    """Keep AgentX's errors visible while qualifying a cache comparison with TTFT gaps."""
    empty = result["cache"]["empty_length_limited_responses"]
    if not empty:
        return
    result.setdefault("limitations", []).append(
        f"{empty} verified empty length-limited responses have server cache usage but no observable TTFT. "
        "AgentX's original request/error counts and metrics are retained; TTFT describes content-bearing requests only."
    )
    if (result["returncode"] == 0 and not result.get("was_cancelled")
            and result["cache"]["failed_profiling_requests_excluded"] == 0
            and result.get("failed_requests") == empty and result.get("context_overflows") == 0
            and result["problems"] == [
                f"{result['failed_requests']} request errors, {result['context_overflows']} context overflows"]):
        result["agentx_status"] = result["status"]
        result["agentx_problems"] = result["problems"]
        result["problems"] = []
        result["status"] = "partial_ttft"


def profiling_cpu(directory: Path, frontend_names: list[str]) -> dict:
    """Bracket the profiling requests with CPU samples, excluding harness setup.

    Use exported Unix timestamps rather than timezone-dependent summary strings.
    The at-most-one-sample boundary overhang is explicit in the result; the CPU
    window includes idle gaps between profiling requests and the final drain.
    """
    with (directory / "profile_export.jsonl").open() as stream:
        records = [json.loads(line) for line in stream]
    metadata = [record["metadata"] for record in records
                if record["metadata"].get("benchmark_phase") == "profiling"]
    if not metadata:
        raise ValueError("no AgentX profiling request timestamps for CPU attribution")
    start = min(item["request_start_ns"] for item in metadata) / 1e9
    end = max(item["request_end_ns"] for item in metadata) / 1e9
    if any(record["metadata"].get("benchmark_phase") == "warmup"
           and record["metadata"]["request_end_ns"] / 1e9 > start for record in records):
        raise ValueError("warmup requests overlap profiling; CPU cannot be attributed independently")
    with (directory / "cpu-samples.jsonl").open() as stream:
        samples = [json.loads(line) for line in stream]
    before = [i for i, sample in enumerate(samples) if sample["unix"] <= start]
    after = [i for i, sample in enumerate(samples) if sample["unix"] >= end]
    if not before or not after or before[-1] >= after[0]:
        raise ValueError("CPU samples do not bracket the complete profiling interval")
    selected = samples[before[-1]:after[0] + 1]
    result = summarize_samples(selected, frontend_names)
    result.update(window="first profiling request send through last profiling request completion",
                  profiling_records=len(metadata), start_overhang_ms=(start - selected[0]["unix"]) * 1000,
                  end_overhang_ms=(selected[-1]["unix"] - end) * 1000)
    # Detect missing telemetry rather than silently attributing setup/warmup CPU
    # to profiling. Normal polling is 100 ms; allow modest scheduling jitter.
    if max(result["start_overhang_ms"], result["end_overhang_ms"]) > 500:
        raise ValueError("CPU boundary samples are more than 500 ms from profiling")
    write_json(directory / "cpu-profile.json", result)
    return result


def report(output: Path, runs: list[dict]) -> None:
    write_json(output / "comparison.json", runs)
    replay = (
        "Stored Responses continuations use live tool calls and simulated tool waits. Token counts come from server usage."
        if any(run.get("tool_lifecycle") for run in runs) else
        "Stateless Responses replay sends full histories with store:false. Length estimates use the client tokenizer."
    )
    lines = [
        "# Gateway inference backend comparison", "",
        replay,
        "Client transport is recorded for each run; HTTP uses SSE and WebSocket uses response.create messages.",
        "AgentX replays traffic shape with synthetic content; it does not execute the original tools.",
        "Compare engine/model/template/cache settings in manifest.json before interpreting differences.",
        "Time-bounded replay can complete different request mixes. Inspect counts, lengths, errors, and per-request records.",
        "Output-length mismatches can reflect retokenization or generation differences and limit throughput comparisons.",
        "Local corpus runs are custom comparisons, not official AgentX submissions; inspect scenario metadata.",
        "Smoke runs are integration validation only, not performance conclusions.", "",
    ]
    latency_lines = [
        "| Run | Status | Requests | Errors | Output length mismatches | TTFT p50 | TTFT p70 | TTFT p95 | TTFT p99 | ITL p50 | ITL p70 | ITL p95 | ITL p99 | Output tokens/s |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for run in runs:
        metrics = run.get("metrics", {})
        def cell(key: str, stat: str = "avg") -> str:
            metric = metrics.get(key, {})
            value = metric.get(stat)
            if value is None:
                return "n/a"
            return f"{value:.3f} {metric.get('unit', '')}".strip()
        latency_lines.append(f"| {run['name']} | {run['status']} | {run.get('successful_requests', 'n/a')} | "
                     f"{run.get('failed_requests', 'n/a')} | {cell('osl_mismatch_count')} | {cell('time_to_first_token', 'p50')} | "
                     f"{cell('time_to_first_token', 'p70')} | {cell('time_to_first_token', 'p95')} | "
                     f"{cell('time_to_first_token', 'p99')} | {cell('inter_token_latency', 'p50')} | "
                     f"{cell('inter_token_latency', 'p70')} | {cell('inter_token_latency', 'p95')} | "
                     f"{cell('inter_token_latency', 'p99')} | {cell('output_token_throughput')} |")
    if any("vllm" in run for run in runs):
        lines += ["", "## vLLM inference", "",
                  "Each generation is counted, including summaries. Latency percentiles are histogram estimates.",
                  "Rates use the first profiling request to the final completion, including drain.", "",
                  "| Run | Generations | Requests/s | Output tokens/s | Cached/input | TTFT p50/p70/p95/p99 s | "
                  "Queue p50/p70/p95/p99 s | Prefill p50/p70/p95/p99 s | Generation latency p50/p70/p95/p99 s |",
                  "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
        for run in runs:
            if engine := run.get("vllm"):
                hist = engine["histogram_estimates_seconds"]
                cells = []
                for key in ("time_to_first_token_seconds", "request_queue_time_seconds", "request_prefill_time_seconds",
                            "e2e_request_latency_seconds"):
                    cells.append(" / ".join(f"{v:.3f}" if v is not None else "n/a"
                                            for v in (hist[key].get(q) for q in ("p50", "p70", "p95", "p99"))))
                lines.append(f"| {run['name']} | {engine['requests']} | {engine['requests_per_second']:.4f} | "
                             f"{engine['generated_tokens_per_second']:.2f} | {engine['hit_rate']:.2%} | "
                             + " | ".join(cells) + " |")
    if any("cache" in run for run in runs):
        lines += ["", "## Observed server cache usage", "",
                  "Token hit rate = sum(cached input tokens) / sum(input tokens), profiling requests only.",
                  "Missing usage is an error, never a zero hit rate. Salt/session mapping is identical in both arms.", "",
                  "Empty length-limited responses count only with verified raw terminal usage; their TTFT is unavailable.", "",
                  "| Run | Requests | Cached tokens | Input tokens | Token hit rate | TTFT samples | Empty truncations |",
                  "| --- | ---: | ---: | ---: | ---: | ---: | ---: |"]
        for run in runs:
            if cache := run.get("cache"):
                lines.append(f"| {run['name']} | {cache['requests']} | {cache['cached_tokens']} | "
                             f"{cache['input_tokens']} | {cache['token_hit_rate']:.2%} | "
                             f"{cache.get('ttft_requests', 'n/a')} | {cache.get('empty_length_limited_responses', 0)} |")
    if any("per_request_hit_rate" in run.get("cache", {}) for run in runs):
        lines += ["", "### Per-request KV-cache hit rates", "",
                  "Each request contributes one cached input / total input fraction with equal weight. "
                  "Percentiles use linear interpolation. The overall token hit rate above weights by input length.", "",
                  "| Run | Requests | Mean | p50 | p70 | p95 | p99 |",
                  "| --- | ---: | ---: | ---: | ---: | ---: | ---: |"]
        for run in runs:
            if rates := run.get("cache", {}).get("per_request_hit_rate"):
                cells = " | ".join(f"{rates[key]:.2%}" for key in ("mean", "p50", "p70", "p95", "p99"))
                lines.append(f"| {run['name']} | {run['cache']['requests']} | {cells} |")
    if any("tool_waits" in run for run in runs):
        lines += ["", "## Verified simulated tool waits", "",
                  "Waits are measured from the completed live call to its matching output request.",
                  "Warmup handoffs are counted separately and excluded from minimum-wait validation.", "",
                  "| Run | Verified waits | Warmup handoffs | Min wait ms | Median wait ms | Max wait ms |",
                  "| --- | ---: | ---: | ---: | ---: | ---: |"]
        for run in runs:
            if waits := run.get("tool_waits"):
                lines.append(f"| {run['name']} | {waits['verified_waits']} | {waits['warmup_handoffs']} | "
                             f"{waits['minimum_observed_ms']:.1f} | {waits['median_observed_ms']:.1f} | "
                             f"{waits['maximum_observed_ms']:.1f} |")
    if any("cpu" in run for run in runs):
        lines += ["", "## Frontend CPU during AgentX profiling", "",
                  "CPU excludes EngineCore and the replay client. The profiling window includes idle gaps and drain.",
                  "Setup/warmup is excluded except the reported boundary overhang (normally at most 100 ms per edge).",
                  "Requests are inference replays, not completed tool loops. Compare work counts and token lengths.", "",
                  "| Run | Status | Profiling requests | Frontend CPU s | CPU ms/request | Mean cores | Peak summed RSS MiB |",
                  "| --- | --- | ---: | ---: | ---: | ---: | ---: |"]
        for run in runs:
            if "cpu" not in run:
                continue
            cpu = run["cpu"]
            count = run.get("cache", {}).get("requests", run.get("successful_requests", 0))
            cost = f"{cpu['frontend_cpu_seconds'] * 1000 / count:.2f}" if count else "n/a"
            lines.append(f"| {run['name']} | {run['status']} | {count} | {cpu['frontend_cpu_seconds']:.3f} | "
                         f"{cost} | {cpu['frontend_mean_cores']:.3f} | {cpu['frontend_peak_sum_rss_mib']:.1f} |")
    lines += ["", "## Client end-to-end replay diagnostics", "", *latency_lines]
    for run in runs:
        for problem in run.get("problems", []) + run.get("limitations", []):
            lines.append("")
            lines.append(f"{run['name']}: {problem}")
    (output / "comparison.md").write_text("\n".join(lines) + "\n")


def main(argv: list[str] | None = None) -> int:
    signal.signal(signal.SIGTERM, interrupted)
    args = arguments(argv)
    args.output.mkdir(parents=True, exist_ok=False)
    dataset = prepare_traces(args.traces_jsonl, args.output / "traces", args.trace_id)
    if args.cache_hints and not dataset["tool_result_annotations"] and not args.legacy_tool_overlay:
        raise ValueError("selected traces lack tool annotations; use an enriched corpus or explicitly select --legacy-tool-overlay")
    arms = {name: {"url": getattr(args, name + "_url"), "description": getattr(args, name + "_description")}
            for name in ("native", "http") if getattr(args, name + "_url")}
    if args.cache_hints:
        source = "native" if args.native_url else "http"
        arms = {name: dict(arms[source]) for name in ("baseline", "hints")}
    # Hidden AIPERF overrides would invalidate matched runs. Use explicit CLI and
    # scenario defaults, with the same tool-shape setting in both subprocesses.
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("AIPERF_", "AGENTIC_CACHE_HINTS_"))}
    lifecycle = args.cache_hints and not args.stateless_replay
    env["AIPERF_DATASET_WEKA_TOOL_SHAPED_MESSAGES"] = str(args.cache_hints and not lifecycle).lower()
    if args.freeinference_source:
        from benchmark_freeinference import prepare_freeinference

        tools = prepare_freeinference(args.freeinference_source, args.output, dataset)
        dataset["freeinference"] = tools
        env["AGENTIC_CACHE_HINTS_FREEINFERENCE"] = tools["file"]
        env["AIPERF_DATASET_MMAP_CACHE_ENABLED"] = "false"
    if args.simulated_tool_waits is not None:
        env["AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS"] = json.dumps(args.simulated_tool_waits)
        env["AGENTIC_CACHE_HINTS_SEED"] = str(args.seed)
        # AgentX's mmap cache key does not include plugin timing annotations.
        env["AIPERF_DATASET_MMAP_CACHE_ENABLED"] = "false"
    manifest = {"harness": f"agentx-harness=={AGENTX_VERSION}", "dataset": dataset,
                "settings": {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
                "arms": arms, "client_transports": args.transport,
                "store": lifecycle, "tool_lifecycle": lifecycle,
                "tool_wait_policy": {"mode": "synthetic_minimum" if args.simulated_tool_waits else "recorded_gaps",
                                     "minimum_seconds": args.simulated_tool_waits,
                                     "seed": args.seed, "warmup": "AgentX accelerated warmup and handoff"},
                "output_policy": (("FreeInference named calls with sanitized arguments" if args.freeinference_source else
                                   "strict ready=true calls" if args.simulated_tool_waits else "strict empty-argument calls")
                                  + f" and final completion marker; EOS enabled; minimum {args.min_output_tokens} tokens"
                                  if lifecycle else "recorded decode budgets with ignore_eos"),
                "token_counts": "server usage" if lifecycle else "client tokenizer",
                "official_submission": False, "started_at_unix": time.time(), "plans": []}
    runs = []
    for repetition in range(args.repetitions):
        pair = ("baseline", "hints") if args.cache_hints else ("native", "http")
        order = [args.first, next(arm for arm in pair if arm != args.first)]
        if repetition % 2:
            order.reverse()
        for transport in args.transport:
            for concurrency in args.concurrency:
                for arm in order:
                    if arm not in arms:
                        continue
                    suffix = f"-{transport}" if args.transport != ["http"] else ""
                    name = f"r{repetition + 1}-c{concurrency}-{arm}{suffix}"
                    manifest["plans"].append({"name": name, "arm": arm, "transport": transport,
                                               "concurrency": concurrency,
                                               "command": command(args, arms[arm]["url"], args.output / name, concurrency)})
    write_json(args.output / "manifest.json", manifest)
    if args.dry_run:
        print(f"Prepared {len(manifest['plans'])} runs: {args.output / 'manifest.json'}")
        return 0
    version = subprocess.check_output([args.agentx, "--version"], text=True, env=env, timeout=60).strip()
    if version != AGENTX_VERSION:
        raise ValueError(f"expected AgentX {AGENTX_VERSION}, got {version!r}")
    if not args.cache_hints:
        for arm in arms.values():
            arm["models"] = probe(arm["url"], args.model)
    write_json(args.output / "manifest.json", manifest)
    try:
        for plan in manifest["plans"]:
            directory = args.output / plan["name"]
            print(f"Running {plan['name']}; log: {directory / 'agentx.log'}", flush=True)
            result = {"status": "failed", "metrics": {}, "problems": []}
            try:
                process_arm = ("native" if args.native_url else "http") if args.cache_hints else plan["arm"]
                frontend = getattr(args, process_arm + "_frontend")
                engine = getattr(args, process_arm + "_engine")
                run_env = dict(env)
                if args.cache_hints:
                    reset_result = reset_cache(args.reset_url, args.model, args.reset_command, timeout=args.reset_timeout)
                    (args.output / f"{plan['name']}-reset.txt").write_text(reset_result)
                    # A native reset command may start a fresh gateway. Verify
                    # that instance after the reset, before any replay traffic.
                    arm = arms[plan["arm"]]
                    api_key = os.environ[args.api_key_env] if args.api_key_env else None
                    arm["models"] = probe(arm["url"], args.model, api_key)
                    write_json(args.output / "manifest.json", manifest)
                    run_env["AGENTIC_CACHE_HINTS_ARM"] = plan["arm"]
                    if args.native_frontend_pid_file:
                        frontend = [("native-gateway", int(args.native_frontend_pid_file.read_text().strip()))]
                    if args.vllm_metrics_url:
                        run_env["AGENTIC_CACHE_HINTS_METRICS_URL"] = args.vllm_metrics_url
                    run_env["AGENTIC_CACHE_HINTS_AUDIT_DIR"] = str(directory)
                    run_env["AGENTIC_CACHE_HINTS_LEGACY_TOOL_OVERLAY"] = str(args.legacy_tool_overlay).lower()
                    run_env["AGENTIC_CACHE_HINTS_TOOL_LIFECYCLE"] = str(lifecycle).lower()
                    run_env["AGENTIC_CACHE_HINTS_MIN_OUTPUT_TOKENS"] = str(args.min_output_tokens)
                    run_env["AGENTIC_CACHE_HINTS_TRANSPORT"] = plan["transport"]
                    if api_key:
                        run_env["AGENTIC_CACHE_HINTS_API_KEY"] = api_key
                if frontend:
                    code, _ = measure(plan["command"], directory, dict(frontend + engine),
                                      [name for name, _ in frontend], args.wall_timeout, 0.1,
                                      env=run_env, log_name="agentx.log")
                else:
                    directory.mkdir()
                    code = run_process(plan["command"], directory / "agentx.log", run_env, args.wall_timeout)
                result = collect_result(directory, code)
                if args.vllm_metrics_url:
                    with urllib.request.urlopen(args.vllm_metrics_url, timeout=15) as response:
                        (directory / "vllm-after.prom").write_bytes(response.read())
                    for stage in ("before", "after"):
                        if b"vllm:time_to_first_token_seconds_count" not in (directory / f"vllm-{stage}.prom").read_bytes():
                            raise ValueError(f"missing vLLM TTFT histogram in {stage} scrape")
                if args.simulated_tool_waits is not None or args.freeinference_source:
                    result["tool_waits"] = tool_wait_usage(directory, freeinference=bool(args.freeinference_source))
                if args.cache_hints:
                    result["cache"] = cache_usage(directory, result.get("successful_requests", 0), tool_lifecycle=lifecycle)
                    if not lifecycle:
                        classify_empty_truncations(result)
                    mismatches = result["metrics"].get("osl_mismatch_count", {}).get("avg", 0) or 0
                    result["trace_output_budgets_matched"] = mismatches == 0
                    if mismatches:
                        result.setdefault("limitations", []).append(
                            f"{mismatches} output-length mismatches: live calls and final markers intentionally replace "
                            "recorded outputs, so this workload does not measure original decode throughput."
                            if lifecycle else
                            f"{mismatches} client-tokenized output-length mismatches. Tool framing and hidden tokens can "
                            "differ from visible output; these warnings alone do not establish how many tokens the engine decoded."
                        )
                if frontend:
                    result["cpu"] = profiling_cpu(directory, [name for name, _ in frontend])
                    expected = result.get("cache", {}).get("requests", result["successful_requests"])
                    if result["status"] in ("ok", "partial_ttft") and result["cpu"]["profiling_records"] != expected:
                        result["status"] = "failed"
                        result["problems"].append("profiling record count differs from the successful request count")
                if args.vllm_metrics_url:
                    from benchmark_vllm_metrics import engine_metrics

                    result["vllm"] = engine_metrics(directory)
            except (OSError, ValueError, RuntimeError, KeyError, TypeError, subprocess.SubprocessError) as error:
                # CPU attribution must not discard already-collected AgentX diagnostics.
                result["status"] = "failed"
                result["problems"].append(str(error))
            runs.append({"name": plan["name"], "arm": plan["arm"], "transport": plan["transport"],
                         "tool_lifecycle": lifecycle, "concurrency": plan["concurrency"], **result})
            report(args.output, runs)
    except KeyboardInterrupt:
        runs.append({"name": plan["name"], "status": "interrupted", "problems": ["interrupted by user"]})
        report(args.output, runs)
        return 130
    print(f"Report: {args.output / 'comparison.md'}")
    return int(any(run["status"] not in ("ok", "partial_ttft") for run in runs))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"error: {error}", file=sys.stderr)
        sys.exit(1)
