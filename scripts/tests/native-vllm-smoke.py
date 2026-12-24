#!/usr/bin/env python3
"""Qualify native and HTTP inference on one GPU using the shared cassette recorder.

Requires the Python vLLM revision pinned in Cargo.toml, recorder requirements, and
built agentic-server-native/agentic-server binaries. No existing server is touched.
The local search provider returns fixed data; inference, reasoning and tool parsing
use the real model. Captures are observations, not fabricated model output.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import signal
import socket
import sqlite3
import subprocess
import sys
import threading
import time

import httpx

ROOT = Path(__file__).resolve().parents[2]
RECORDER = ROOT / "crates/agentic-server-native/tests/cassettes/record_native.py"
MODEL = "Qwen/Qwen3-0.6B"
REVISION = "c1899de289a04d12100db370d81485cdf75e47ca"
ENGINE_ARGS = [
    "--max-num-seqs", "2",
    "--max-num-batched-tokens", "4096", "--gpu-memory-utilization", "0.06",
    "--enforce-eager", "--no-enable-prefix-caching",
]


def port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_for(predicate, description: str, timeout: float = 30) -> None:
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() >= deadline:
            raise RuntimeError(f"timed out waiting for {description}")
        time.sleep(0.1)


@contextmanager
def process(command: list[str], env: dict[str, str], log: Path):
    with log.open("w") as output:
        child = subprocess.Popen(command, env=env, stdout=output, stderr=subprocess.STDOUT,
                                 start_new_session=True)
        try:
            yield child
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
                try:
                    child.wait(timeout=45)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait(timeout=10)


def ready(client: httpx.Client, url: str, child: subprocess.Popen, log: Path) -> None:
    def probe() -> bool:
        if child.poll() is not None:
            raise RuntimeError(f"server exited ({child.returncode}); inspect {log}")
        try:
            return client.get(url, timeout=2).status_code == 200
        except httpx.HTTPError:
            return False
    wait_for(probe, url, 600)


class Search(BaseHTTPRequestHandler):
    calls = 0

    def do_GET(self):
        if not self.path.startswith("/v1/search?"):
            self.send_error(404)
            return
        type(self).calls += 1
        body = json.dumps({"results": {"web": [{
            "url": "https://example.com/qualification", "title": "Qualification marker",
            "description": "The native qualification marker is SAPPHIRE.",
            "snippets": ["The native qualification marker is SAPPHIRE."],
        }], "news": []}, "metadata": {}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def capture(url: str, directory: Path, env: dict[str, str]) -> None:
    for transport in ("json", "sse"):
        before = Search.calls
        destination = directory / f"qualification-{transport}.yaml"
        with (directory / f"recorder-{transport}.log").open("w") as log:
            subprocess.run([
                sys.executable, str(RECORDER), "--gateway", url,
                "--model", MODEL, "--proxy-port", str(port()),
                *(["--stream"] if transport == "sse" else []), "--output", str(destination),
            ], env=env, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=900)
        if Search.calls != before + 1:
            raise RuntimeError(f"expected one executed search, observed {Search.calls - before}")
        print(f"recorded {destination}", flush=True)


def events(response: httpx.Response):
    response.raise_for_status()
    for line in response.iter_lines():
        if line.startswith("data:") and line != "data: [DONE]":
            yield json.loads(line[5:])


def ongoing(client: httpx.Client, url: str):
    return client.stream("POST", f"{url}/v1/responses", json={
        "model": MODEL, "input": "Count upwards from 1, one number per line, without stopping.",
        "stream": True, "store": True, "temperature": 0, "max_output_tokens": 3000, "ignore_eos": True,
    })


def first_delta(frames) -> str:
    response_id = None
    for event in frames:
        if event["type"] == "response.created":
            response_id = event["response"]["id"]
        if event["type"] in ("response.reasoning_text.delta", "response.output_text.delta"):
            if response_id is None:
                raise RuntimeError("delta preceded response.created")
            return response_id
    raise RuntimeError("generation ended before its first text/reasoning delta")


def alive(pid: int) -> bool:
    try:
        # Linux-only process ownership probes. A zombie has stopped executing.
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except FileNotFoundError:
        return False


def group_stopped(group: int) -> bool:
    for stat in Path("/proc").glob("[0-9]*/stat"):
        try:
            fields = stat.read_text().rsplit(")", 1)[1].split()
            if fields[2] == str(group) and fields[0] != "Z":
                return False
        except FileNotFoundError:
            continue
    return True


def http_lifecycle(client: httpx.Client, url: str, engine: subprocess.Popen, directory: Path) -> dict:
    log = directory.parent / "http-engine.log"
    offset = len(log.read_text())
    with ongoing(client, url) as response:
        cancelled = first_delta(events(response))
    wait_for(lambda: "Aborted request(s)" in log.read_text()[offset:], "HTTP engine abort dispatch")
    if client.get(f"{url}/v1/responses/{cancelled}").status_code != 404:
        raise RuntimeError("HTTP disconnect was persisted as successful")
    with ongoing(client, url) as response:
        frames = events(response)
        failed = first_delta(frames)
        # This process group was created by process(), solely for this test.
        os.killpg(engine.pid, signal.SIGKILL)
        terminal = list(frames)
    if any(event["type"] == "response.completed" for event in terminal):
        raise RuntimeError("HTTP engine failure produced successful completion")
    if not any(event["type"] in ("error", "response.failed") for event in terminal):
        raise RuntimeError("HTTP engine failure did not reach the shared error path")
    if client.get(f"{url}/v1/responses/{failed}").status_code != 404:
        raise RuntimeError("HTTP engine failure was persisted as successful")
    engine.wait(timeout=30)
    wait_for(lambda: group_stopped(engine.pid), "HTTP engine workers to stop")
    return {"disconnect": cancelled, "abort_dispatch_observed": True, "failed_response": failed,
            "error_event_observed": True, "engine_group_stopped": True}


def native_lifecycle(client: httpx.Client, url: str, gateway: subprocess.Popen, directory: Path) -> dict:
    log = directory / "gateway.log"
    offset = len(log.read_text())
    with ongoing(client, url) as response:
        frames = events(response)
        cancelled = first_delta(frames)
        # Leave this stream unread while another request completes. This checks
        # isolation at the tested load, not a bound on upstream queued memory.
        parallel = client.post(f"{url}/v1/responses", json={
            "model": MODEL, "input": "Say OK briefly.", "max_output_tokens": 2048,
            "temperature": 0,
        })
        parallel.raise_for_status()
        if parallel.json()["status"] != "completed":
            raise RuntimeError("an unread stream prevented another request from completing")
        if "auto-aborting request due to dropped stream" in log.read_text()[offset:]:
            raise RuntimeError("slow-consumer stream was aborted before the peer completed")
    # The single-engine protocol does not acknowledge abort. Observe dispatch,
    # then absence of late output for this attempt while another request succeeds.
    wait_for(lambda: "auto-aborting request due to dropped stream" in log.read_text()[offset:],
             "native engine-client abort dispatch")
    observed = log.read_text()[offset:]
    abort = next(line for line in observed.splitlines()
                 if "auto-aborting request due to dropped stream" in line)
    abort_offset = offset + observed.index(abort)
    match = re.search(r'request_id="?([^"\s]+)', abort)
    if match is None:
        raise RuntimeError("abort dispatch did not identify the engine request")
    attempt = match.group(1)
    if client.get(f"{url}/v1/responses/{cancelled}").status_code != 404:
        raise RuntimeError("disconnected response was persisted as successful")
    healthy = client.post(f"{url}/v1/responses", json={
        "model": MODEL, "input": "Reply briefly with OK.", "max_output_tokens": 2048,
        "temperature": 0,
    })
    healthy.raise_for_status()
    if healthy.json()["status"] != "completed":
        raise RuntimeError("inference did not recover after downstream disconnect")
    time.sleep(1)
    if any(attempt in line and "dropping output for inactive request" in line
           for line in log.read_text()[abort_offset:].splitlines()):
        raise RuntimeError("late engine output after abort dispatch, during recovery or its grace window")

    # Kill only the engine launched by this gateway, while a new response is active.
    engine = int((directory / "engine.pid").read_text())
    if Path(f"/proc/{engine}/stat").read_text().rsplit(")", 1)[1].split()[1] != str(gateway.pid):
        raise RuntimeError("engine PID no longer belongs to this test's gateway")
    with ongoing(client, url) as response:
        frames = events(response)
        failed = first_delta(frames)
        os.kill(engine, signal.SIGKILL)
        terminal = []
        try:
            terminal.extend(frames)
        except httpx.RemoteProtocolError:
            # The composition root may close the connection during its bounded drain.
            pass
    if any(event["type"] == "response.completed" for event in terminal):
        raise RuntimeError("engine failure produced successful completion")
    exit_code = gateway.wait(timeout=45)
    if exit_code == 0:
        raise RuntimeError("gateway did not report the owned engine failure")
    wait_for(lambda: not alive(engine), "owned engine exit")
    # Workers are in the engine process group, which the native supervisor retains.
    wait_for(lambda: group_stopped(engine), "owned engine workers to stop")
    with sqlite3.connect(directory / "state.db") as database:
        if database.execute("SELECT COUNT(*) FROM responses WHERE id IN (?, ?)",
                            (cancelled, failed)).fetchone()[0] != 0:
            raise RuntimeError("interrupted generation was persisted as a successful response")
    return {"disconnect": cancelled, "abort_dispatch_observed": True,
            "no_late_engine_output_since_abort_dispatch": True, "engine_attempt": attempt,
            "observation_window": "abort_dispatch_through_recovery_and_1s_grace",
            "slow_consumer_peer_completed": True, "recovery_completed": True, "failed_response": failed,
            "gateway_exit": exit_code, "engine_group_stopped": True}


def gateway(args, mode: str, env: dict[str, str], directory: Path,
            upstream: tuple[str, subprocess.Popen] | None = None) -> None:
    directory.mkdir()
    home = directory / "home"
    home.mkdir()
    env = {**env, "AGENTIC_API_HOME": str(home)}
    if mode == "native":
        # Record the owned launcher PID without modifying installed vLLM code.
        wrapper = directory / "engine-python"
        wrapper.write_text(f"#!{args.python}\nimport os, sys\nfrom pathlib import Path\n"
                           f"Path({str(directory / 'engine.pid')!r}).write_text(str(os.getpid()))\n"
                           f"os.execv({args.python!r}, [{args.python!r}, *sys.argv[1:]])\n")
        wrapper.chmod(0o755)
        (home / "model.config").write_text(
            f"model = {json.dumps(args.model_path)}\nserved_model_name = {json.dumps(MODEL)}\n"
            'tool_call_parser = "qwen3_json"\nreasoning_parser = "qwen3"\n'
            'generation_config = "vllm"\nmax_model_len = 4096\n'
            f"python = {json.dumps(str(wrapper))}\nengine_args = {json.dumps(ENGINE_ARGS)}\n")
    address = f"http://127.0.0.1:{port()}"
    command = [str(args.bin_dir / ("agentic-server-native" if mode == "native" else "agentic-server")),
               "--gateway-host", "127.0.0.1", "--gateway-port", address.rsplit(":", 1)[1],
               "--db-url", f"sqlite://{directory / 'state.db'}?mode=rwc",
               "--llm-ready-timeout-s", "600"]
    if upstream:
        command.extend(["--llm-api-base", upstream[0]])
    log = directory / "gateway.log"
    with process(command, env, log) as child, httpx.Client(timeout=90) as client:
        ready(client, f"{address}/ready", child, log)
        if not args.lifecycle_only:
            capture(address, directory, env)
        if mode == "native":
            result = native_lifecycle(client, address, child, directory)
        else:
            assert upstream is not None
            result = http_lifecycle(client, address, upstream[1], directory)
        (directory / "lifecycle.json").write_text(json.dumps(result, indent=2) + "\n")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python", required=True, help="Python with the pinned vLLM installed")
    parser.add_argument("--model-path", required=True, help=f"Local {MODEL} snapshot at {REVISION}")
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="New directory for logs and captures")
    parser.add_argument("--gpu", default="6")
    parser.add_argument("--mode", choices=("native", "http", "both"), default="both")
    parser.add_argument("--lifecycle-only", action="store_true", help="Run cleanup probes without re-recording")
    args = parser.parse_args()
    args.python = str(Path(args.python).absolute())
    args.model_path = str(Path(args.model_path).resolve())
    if Path(args.model_path).name != REVISION:
        parser.error(f"--model-path must name the pinned snapshot {REVISION}")
    args.bin_dir = args.bin_dir.resolve()
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    env = {key: value for key, value in os.environ.items()
           if key not in ("AGENTIC_API_HOME", "LLM_API_BASE", "OPENAI_API_KEY", "OIDC_ISSUER", "OIDC_AUDIENCE")}
    gpu_uuid = subprocess.check_output([
        "nvidia-smi", f"--id={args.gpu}", "--query-gpu=uuid", "--format=csv,noheader",
    ], text=True).strip()
    if not gpu_uuid.startswith("GPU-") or "\n" in gpu_uuid:
        parser.error("--gpu must select exactly one GPU")
    env.update(CUDA_VISIBLE_DEVICES=gpu_uuid, OMP_NUM_THREADS="2", TOKENIZERS_PARALLELISM="false",
               RUST_LOG="info,vllm_engine_core_client::client::imp=debug", VLLM_NO_USAGE_STATS="1", DO_NOT_TRACK="1",
               YOU_API_KEY="local-qualification-fixture")
    search = ThreadingHTTPServer(("127.0.0.1", 0), Search)
    thread = threading.Thread(target=search.serve_forever, daemon=True)
    thread.start()
    env["YOU_API_BASE_URL"] = f"http://127.0.0.1:{search.server_port}"
    try:
        metadata = subprocess.check_output([args.python, "-c",
            "import importlib.metadata as m,json; print(json.dumps({n:m.version(n) "
            "for n in ('vllm','torch','transformers','xgrammar')}))"], env=env, text=True)
        packages = json.loads(metadata)
        if "gf2f9edcac" not in packages["vllm"]:
            raise RuntimeError("qualification requires the vLLM wheel matching Cargo's f2f9edcac pin")
        manifest = {"packages": packages, "gpu": args.gpu, "gpu_uuid": gpu_uuid, "model": MODEL,
                    "revision": REVISION, "engine_args": ENGINE_ARGS, "tool_parser": "qwen3_json",
                    "http_tool_parser": "hermes", "reasoning_parser": "qwen3", "max_model_len": 4096,
                    "generation_config": "vllm", "git": subprocess.check_output(
                        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()}
        (args.output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        if args.mode in ("native", "both"):
            gateway(args, "native", env, args.output / "native")
        if args.mode in ("http", "both"):
            upstream = f"http://127.0.0.1:{port()}"
            log = args.output / "http-engine.log"
            command = [args.python, "-m", "vllm.entrypoints.cli.main", "serve", args.model_path,
                       "--served-model-name", MODEL, "--host", "127.0.0.1", "--port", upstream.rsplit(":", 1)[1],
                       "--enable-log-requests", "--enable-auto-tool-choice",
                       "--tool-call-parser", "hermes", "--reasoning-parser", "qwen3",
                       "--max-model-len", "4096", "--generation-config", "vllm",
                       *ENGINE_ARGS]
            with process(command, env, log) as engine, httpx.Client() as client:
                ready(client, f"{upstream}/health", engine, log)
                gateway(args, "http", env, args.output / "http", (upstream, engine))
        if not args.lifecycle_only:
            subprocess.run([sys.executable, str(ROOT / "scripts/validate-cassettes.py"), str(args.output)],
                           check=True)
    finally:
        search.shutdown()
        search.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    main()
