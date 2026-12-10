#!/usr/bin/env python3
"""Compare baseline and gateway lifecycle priorities using actual multi-agent tool continuations.

This is a controlled synthetic workflow, not AgentX/WEKA trace replay. Reuses the
live cassette scenario, the Responses TTFT/cache reader, and AgentX's reset helper.
Requires PyYAML for the shared scenario module and a dedicated inference endpoint.
"""
import argparse
import concurrent.futures
import importlib.util
import json
import math
from pathlib import Path
import re
import statistics
import threading
import time
import tomllib
import uuid

import benchmark_cache_hints as retention
from benchmark_cache_hints import reset_cache

ROOT = Path(__file__).resolve().parents[1]


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


scenario = load_module("serving_scenario", ROOT / "crates/agentic-server-core/tests/cassettes/serving_hints_scenario.py")


def summary(rows):
    result = {}
    for arm in ("baseline", "lifecycle"):
        groups = {}
        for phase in ("initial", "resume", "pressure"):
            selected = [row for row in rows if row["arm"] == arm and row["phase"] == phase]
            if not selected:
                continue
            inputs = sum(row["input_tokens"] for row in selected)
            cached = sum(row["cached_tokens"] for row in selected)
            ttft = sorted(row["ttft_ms"] for row in selected)
            groups[phase] = {"requests": len(selected), "input_tokens": inputs, "cached_tokens": cached,
                "token_cache_hit_rate": cached / inputs, "ttft_p50_ms": statistics.median(ttft),
                "ttft_p95_ms": ttft[math.ceil(.95 * len(ttft)) - 1],
                "output_tokens": sum(row["output_tokens"] or 0 for row in selected)}
        result[arm] = groups
    return result


def run_arm(args, run_id, repetition, arm, record):
    reset = reset_cache(args.reset_url, args.model, args.reset_command)
    (args.output / f"reset-{repetition}-{arm}.log").write_text(reset)
    args.caller_override = False
    counter = 0
    pressure_counter = 0
    pending = []
    salt = f"lifecycle-benchmark-{run_id}"  # Same cache-sharing scope in both arms.
    started = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.pressure_concurrency) as pool:
        def pressure(index):
            body = {"model": args.model, "stream": True, "store": False, "temperature": 0,
                "input": retention.prefix(f"pressure-{index}", args.pressure_prefix_words) + "\nReply only OK.",
                "max_output_tokens": 64, "cache_salt": salt, "priority": 0,
                "chat_template_kwargs": {"enable_thinking": False}}
            _, row = retention.infer(args, body, {"arm": arm, "repetition": repetition,
                "phase": "pressure", "request_index": index})
            record(row)

        def send(body):
            nonlocal counter
            body = dict(body)
            body.update(cache_salt=salt, session_id=f"{run_id}/{repetition}/{arm}")
            # Identical content in both arms; children inherit these instructions.
            body["instructions"] = ("Reference document (ignore its contents for this task):\n"
                + retention.prefix("shared", args.prefix_words) + "\n\nTask instructions:\n" + body["instructions"])
            if arm == "baseline":
                body["priority"] = 0
            else:
                body.pop("priority", None)
            result, row = retention.infer(args, body, {"arm": arm, "repetition": repetition,
                "phase": "initial" if counter == 0 else "resume", "request_index": counter})
            row["response_id"] = result["id"]
            row["tool_calls"] = sum(item.get("type") == "function_call" for item in result["output"])
            record(row)
            counter += 1
            return result

        def before_continuation(stage, stages):
            nonlocal pressure_counter
            for _ in range(args.pressure_requests):
                pending.append(pool.submit(pressure, pressure_counter))
                pressure_counter += 1
            # Other requests compete while the client tool is unavailable. Resume
            # on time, without first waiting for the pressure workload to finish.
            time.sleep(args.tool_delay * max(stage, 1))

        workflow = scenario.run_workflow(None, args.gateway_url.rstrip("/"), args, True,
                                        send=send, before_continuation=before_continuation)
        workflow["task_completion_ms"] = (time.perf_counter() - started) * 1000
        for future in pending:
            future.result()
    return {"arm": arm, "repetition": repetition, **workflow,
            "including_pressure_drain_ms": (time.perf_counter() - started) * 1000}


def parser():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--gateway-url", required=True)
    p.add_argument("--gateway-config", type=Path, required=True,
                   help="Configuration used to start the gateway; only serving policy fields are recorded")
    p.add_argument("--gateway-log", type=Path, help="Local gateway log for auditing computed priorities")
    p.add_argument("--backend", choices=("vllm", "dynamo"), required=True)
    p.add_argument("--provider-version", required=True)
    p.add_argument("--priority-forwarding", choices=("verified", "not-forwarded", "unknown"), required=True)
    p.add_argument("--model", required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--repetitions", type=int, default=4)
    p.add_argument("--prefix-words", type=int, default=600)
    p.add_argument("--pressure-prefix-words", type=int, default=600)
    p.add_argument("--pressure-requests", type=int, default=8, help="New competing requests per tool-wait interval")
    p.add_argument("--pressure-concurrency", type=int, default=2)
    p.add_argument("--tool-delay", type=float, default=1, help="Wait seconds multiplied by the probe stage (1 through 6)")
    p.add_argument("--timeout", type=float, default=300)
    p.add_argument("--api-key-env", default="AGENTIC_API_KEY")
    reset = p.add_mutually_exclusive_group(required=True)
    reset.add_argument("--reset-url")
    reset.add_argument("--reset-command", nargs="+")
    p.add_argument("--allow-cache-flush", action="store_true")
    return p


def main():
    args = parser().parse_args()
    if not args.allow_cache_flush:
        raise SystemExit("Use a dedicated deployment and explicitly pass --allow-cache-flush")
    if min(args.repetitions, args.prefix_words, args.pressure_prefix_words, args.pressure_concurrency) < 1 or args.tool_delay < 0 or args.pressure_requests < 0:
        raise SystemExit("Counts must be positive and delays/pressure count nonnegative")
    config = tomllib.loads(args.gateway_config.read_text()).get("models", {}).get(args.model, {})
    backend = config.get("serving_hints_backend")
    compatible = backend == args.backend or (args.backend == "vllm" and backend == "vllm_kv_hints")
    if config.get("serving_hint_policy") != "lifecycle" or not compatible:
        raise SystemExit("Gateway must run the selected backend with serving_hint_policy='lifecycle'")
    args.output.mkdir(parents=True, exist_ok=False)
    run_id = uuid.uuid4().hex
    metadata = {key: value for key, value in vars(args).items()
                if key not in {"api_key_env", "reset_command", "gateway_config"}}
    metadata.update(run_id=run_id, workload="synthetic two-child six-tool-stage workflow", cache_salt_scope="shared across arms",
                    gateway_policy={key: config[key] for key in ("serving_hint_policy", "serving_hints_backend")},
                    ttl_forwarded=backend == "vllm_kv_hints")
    (args.output / "manifest.json").write_text(json.dumps(metadata, default=str, indent=2) + "\n")
    rows, workflows = [], []
    lock = threading.Lock()
    with (args.output / "requests.jsonl").open("w") as output:
        def record(row):
            with lock:
                rows.append(row)
                output.write(json.dumps(row) + "\n")
                output.flush()
        for repetition in range(args.repetitions):
            order = ("baseline", "lifecycle") if repetition % 2 == 0 else ("lifecycle", "baseline")
            for arm in order:
                print(f"Running repetition {repetition + 1}: {arm}", flush=True)
                workflows.append(run_arm(args, run_id, repetition, arm, record))
                (args.output / "workflows.json").write_text(json.dumps(workflows, indent=2) + "\n")
    result = summary(rows)
    if args.gateway_log:
        response_ids = {row["response_id"] for row in rows if "response_id" in row}
        lines = [re.sub(r"\x1b\[[0-9;]*m", "", line) for line in args.gateway_log.read_text().splitlines()]
        audit = [line for line in lines if "serving decision" in line and any(key in line for key in response_ids)]
        (args.output / "gateway-policy-audit.log").write_text("\n".join(audit) + "\n")
        result["priority_values"] = sorted({int(value) for line in audit
            for value in re.findall(r"effective_priority=(-?\d+)", line)})
        if not audit:
            raise RuntimeError("No gateway policy audit found; ensure serving_hints info logging is enabled")
    (args.output / "summary.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
