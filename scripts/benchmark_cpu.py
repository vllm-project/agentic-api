"""Linux process CPU accounting shared by the agent-loop and AgentX benchmarks."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import time


def interrupted(signum: int, frame: object) -> None:
    """Let the subprocess owner's finally block terminate and join its client."""
    raise KeyboardInterrupt


def positive(value: str) -> int:
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def process(value: str) -> tuple[str, int]:
    try:
        name, pid = value.split("=", 1)
        if not name:
            raise ValueError("empty name")
        return name, positive(pid)
    except ValueError as error:
        raise argparse.ArgumentTypeError("use NAME=PID") from error


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def read_process(pid: int) -> dict:
    # comm can contain spaces and parentheses. Fields after its last ')' start
    # at field 3; utime/stime include every thread, but not child processes.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    if fields[0] == "Z":
        raise RuntimeError(f"process {pid} became a zombie")
    return {"pid": pid, "start_ticks": int(fields[19]),
            "cpu_seconds": (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK"),
            "rss_bytes": int(fields[21]) * os.sysconf("SC_PAGE_SIZE")}


def snapshot(processes: dict[str, int]) -> dict:
    return {"monotonic": time.monotonic(), "unix": time.time(),
            "processes": {name: read_process(pid) for name, pid in processes.items()}}


def summarize_samples(samples: list[dict], frontend_names: list[str]) -> dict:
    first, last = samples[0], samples[-1]
    duration = last["monotonic"] - first["monotonic"]
    if duration <= 0:
        raise ValueError("CPU sample window must be positive")
    roles = {}
    for name, initial in first["processes"].items():
        values = [sample["processes"][name] for sample in samples]
        if any((value["pid"], value["start_ticks"]) != (initial["pid"], initial["start_ticks"])
               for value in values):
            raise ValueError(f"{name}: PID was reused during measurement")
        cpu = values[-1]["cpu_seconds"] - initial["cpu_seconds"]
        if cpu < 0:
            raise ValueError(f"{name}: CPU counter decreased")
        roles[name] = {"pid": initial["pid"], "cpu_seconds": cpu, "mean_cores": cpu / duration,
                       "peak_rss_mib": max(value["rss_bytes"] for value in values) / 2**20}
    cpu = sum(roles[name]["cpu_seconds"] for name in frontend_names)
    return {"duration_seconds": duration, "roles": roles,
            "frontend_cpu_seconds": cpu, "frontend_mean_cores": cpu / duration,
            "frontend_peak_sum_rss_mib": max(sum(sample["processes"][name]["rss_bytes"]
                                                for name in frontend_names) for sample in samples) / 2**20}


def measure(command: list[str] | None, directory: Path, processes: dict[str, int],
            frontend_names: list[str], timeout: float, interval: float,
            env: dict[str, str] | None = None, log_name: str = "client.log") -> tuple[int, dict]:
    directory.mkdir(parents=True, exist_ok=False)
    write_json(directory / "command.json", command)
    samples = [snapshot(processes)]
    child = None
    code = 0
    with (directory / log_name).open("w") as log, (directory / "cpu-samples.jsonl").open("w") as raw:
        raw.write(json.dumps(samples[0]) + "\n")
        try:
            if command:
                child = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT, start_new_session=True, env=env)
            deadline = time.monotonic() + timeout
            while True:
                time.sleep(interval)
                sample = snapshot(processes)
                samples.append(sample)
                raw.write(json.dumps(sample) + "\n")
                raw.flush()
                if child is not None and child.poll() is not None:
                    code = child.returncode
                    break
                if time.monotonic() >= deadline:
                    if child is not None:
                        raise TimeoutError(f"benchmark exceeded {timeout}s")
                    break
        finally:
            if child is not None and child.poll() is None:
                os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait()
    usage = summarize_samples(samples, frontend_names)
    write_json(directory / "cpu.json", usage)
    return code, usage
