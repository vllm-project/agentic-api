#!/usr/bin/env python3
"""Measure local frontend CPU while the existing Responses client runs agent loops.

This does not start or stop model servers. Supply every frontend worker PID;
EngineCore PIDs are measured separately and excluded from frontend CPU totals.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import signal
import time

from benchmark_cpu import interrupted, measure, positive, process, write_json


def collect(directory: Path, code: int, cpu: dict, rounds: int) -> dict:
    report = json.loads((directory / "run.json").read_text())
    summary = report["summaries"][0]
    turns = [turn for session in report["sessions"] for turn in session["turns"]]
    planned = summary["planned_turns"]
    correct = sum(turn["success"] and turn["task_correct"] and turn["tool_call_correct"] for turn in turns)
    calls = sum(turn["tool_calls_completed"] for turn in turns)
    responses = sum(int(turn["initial_model_round_ms"] is not None)
                    + len(turn["continuation_round_latencies_ms"]) for turn in turns)
    problems = []
    if code != 0:
        problems.append(f"client exited {code}")
    if correct != planned or len(turns) != planned:
        problems.append(f"only {correct}/{planned} planned turns completed correctly")
    if calls != planned * rounds or responses != planned * (rounds + 1):
        problems.append("model/tool round counts differ from the fixed workload")
    return {"status": "ok" if not problems else "failed", "problems": problems,
            "planned_turns": planned, "correct_turns": correct, "tool_calls": calls,
            "model_responses": responses, "input_tokens": summary["total_turn_input_tokens"],
            "output_tokens": summary["total_turn_output_tokens"],
            "cpu_ms_per_correct_turn": cpu["frontend_cpu_seconds"] * 1000 / correct if correct else None,
            "cpu_ms_per_model_response": cpu["frontend_cpu_seconds"] * 1000 / responses if responses else None,
            "correct_turns_per_cpu_second": correct / cpu["frontend_cpu_seconds"]
            if cpu["frontend_cpu_seconds"] else None, **cpu}


def markdown(output: Path, rows: list[dict]) -> None:
    write_json(output / "comparison.json", rows)
    lines = ["# Frontend CPU during agent loops", "",
             "CPU totals include the explicitly supplied frontend processes and exclude EngineCore and the client.",
             "One core means one CPU second per wall second. RSS sums can count shared pages more than once.",
             "Warmup and idle baseline are separate. Raw CPU is not baseline-subtracted.",
             "Failed rows are not evidence of an efficiency advantage. Inspect correctness, token and round counts.", "",
             "| Run | Sessions | Status | Correct/planned turns | Tool calls | Frontend CPU s | CPU ms/correct turn | Mean cores | Peak summed RSS MiB |",
             "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for row in rows:
        cost = row["cpu_ms_per_correct_turn"]
        lines.append(f"| {row['name']} | {row['sessions']} | {row['status']} | "
                     f"{row['correct_turns']}/{row['planned_turns']} | {row['tool_calls']} | "
                     f"{row['frontend_cpu_seconds']:.3f} | {f'{cost:.2f}' if cost is not None else 'n/a'} | "
                     f"{row['frontend_mean_cores']:.3f} | {row['frontend_peak_sum_rss_mib']:.1f} |")
    (output / "comparison.md").write_text("\n".join(lines) + "\n")


def main() -> int:
    signal.signal(signal.SIGTERM, interrupted)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", type=Path, required=True, help="compiled response_provider bench executable")
    parser.add_argument("--gateway-url", required=True, help="Responses gateway base URL ending in /v1")
    parser.add_argument("--model", required=True)
    parser.add_argument("--arm", required=True)
    parser.add_argument("--frontend", action="append", type=process, required=True, help="NAME=PID; repeat for workers")
    parser.add_argument("--engine", action="append", type=process, default=[], help="NAME=PID; excluded from frontend total")
    parser.add_argument("--sessions", nargs="+", type=positive, default=[1, 4, 10])
    parser.add_argument("--turns", type=positive, default=10, help="logical turns per session, each with fresh state")
    parser.add_argument("--tool-rounds", type=positive, default=2)
    parser.add_argument("--repetitions", type=positive, default=2)
    parser.add_argument("--seed", type=int, default=20261209)
    parser.add_argument("--transport", choices=["sse", "websocket"], default="sse")
    parser.add_argument("--timeout", type=positive, default=1800, help="wall timeout per batch")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    processes = dict(args.frontend + args.engine)
    if len(processes) != len(args.frontend + args.engine) or len(set(processes.values())) != len(processes):
        parser.error("process labels and PIDs must be unique")
    if len(set(args.sessions)) != len(args.sessions):
        parser.error("session levels must be unique")
    frontend_names = [name for name, _ in args.frontend]
    args.output.mkdir(parents=True, exist_ok=False)
    write_json(args.output / "manifest.json", {
        **{key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        "started_unix": time.time(), "cpu_accounting": "Linux process utime+stime; all threads, excludes children",
        "sample_interval_seconds": 0.1, "frontend_labels": frontend_names,
        "workload": "client-executed function tools; stored Responses continuation within each logical turn",
    })
    base = [str(args.client.resolve()), "--model", args.model, "--workload", "transport",
            "--transport-rounds", str(args.tool_rounds), "--provider",
            "agentic-api-http" if args.transport == "sse" else "agentic-api",
            "--agentic-url", args.gateway_url, "--seed", str(args.seed), "--timeout-seconds", "120"]
    rows = []
    # Warm every measured batch size before collecting CPU samples. Benchmark
    # output preserves all individual Responses events without live stdout I/O.
    for sessions in args.sessions:
        warmup = args.output / f"warmup-c{sessions}"
        command = base + ["--sessions", str(sessions), "--requests-per-session", "1", "--output-dir", str(warmup)]
        code, cpu = measure(command, warmup, processes, frontend_names, args.timeout, 0.1)
        result = collect(warmup, code, cpu, args.tool_rounds)
        if result["status"] != "ok":
            write_json(args.output / "failure.json", result)
            raise RuntimeError(f"warmup failed: {result['problems']}")
    measure(None, args.output / "idle", processes, frontend_names, 5, 0.1)
    for repetition in range(args.repetitions):
        levels = args.sessions if repetition % 2 == 0 else list(reversed(args.sessions))
        for sessions in levels:
            name = f"{args.arm}-r{repetition + 1}-c{sessions}"
            directory = args.output / name
            print(f"Running {name}", flush=True)
            command = base + ["--sessions", str(sessions), "--requests-per-session", str(args.turns),
                              "--output-dir", str(directory)]
            code, cpu = measure(command, directory, processes, frontend_names, args.timeout, 0.1)
            rows.append({"name": name, "arm": args.arm, "sessions": sessions,
                         **collect(directory, code, cpu, args.tool_rounds)})
            markdown(args.output, rows)
    return int(any(row["status"] != "ok" for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
