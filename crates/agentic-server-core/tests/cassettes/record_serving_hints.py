"""Record a multi-agent tool workflow against a real vLLM or Dynamo upstream.

Capture both gateway-facing requests and upstream inference using the shared
recorder proxy. Validate each complete workflow before installing its cassettes.
"""
import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import subprocess
import socket
import time
import sys
import tempfile

import httpx

from record_messages_tool_choice import free_port, wait_for_gateway
from serving_hints_scenario import run_workflow, validate_workflow
from serving_hints_mixed import run_mixed_workflow, validate_mixed_workflow

HERE = Path(__file__).resolve().parent


@contextmanager
def capture_proxy(output, upstream, port):
    # The shared recorder has one FastAPI app. Each boundary needs its own process.
    with output.with_suffix(".proxy.log").open("w") as log:
        process = subprocess.Popen([sys.executable, str(HERE / "websocket_recorder.py"),
            "dependencies", "--upstream", upstream, "--output", str(output), "--port", str(port)],
            stdout=log, stderr=subprocess.STDOUT)
        try:
            for _ in range(100):
                if process.poll() is not None:
                    raise RuntimeError(f"Capture proxy exited: {output}")
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=0.3):
                        break
                except OSError:
                    time.sleep(0.1)
            else:
                raise RuntimeError(f"Capture proxy did not start: {output}")
            yield
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def record_case(args, staging, stream):
    mode = "streaming" if stream else "nonstreaming"
    prefix = f"{args.backend}-{args.scenario}-{mode}"
    mixed = args.scenario == "mixed-tools"
    backend = "vllm_kv_hints" if mixed and args.backend == "vllm" else args.backend
    upstream = staging / f"{prefix}-upstream.yaml"
    gateway = staging / f"{prefix}-gateway.yaml"
    with tempfile.TemporaryDirectory(prefix="agentic-serving-hints-") as directory:
        root = Path(directory)
        config = (f'[models.{json.dumps(args.model)}]\nserving_hints_backend = "{backend}"\n'
                  'tool_request_priority = 80\ntool_result_priority = 90\ndefault_request_priority = 20\n')
        if mixed:
            config = (f'[models.{json.dumps(args.model)}]\nserving_hints_backend = "{backend}"\n'
                      'serving_hint_policy = "lifecycle"\n[web_search]\nprovider = "keenable"\n')
        (root / "config.toml").write_text(config)
        ports = set()
        while len(ports) < 3:
            ports.add(free_port())
        proxy_port, gateway_port, client_port = sorted(ports)
        with capture_proxy(upstream, args.upstream, proxy_port):
            env = {key: value for key, value in os.environ.items()
                   if key in {"PATH", "HOME", "LANG", "LD_LIBRARY_PATH", "SSL_CERT_FILE", "SSL_CERT_DIR",
                              "ERYX_RUNTIME_CWASM", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"}}
            env.update(AGENTIC_API_HOME=directory, RUST_LOG="error,agentic_api::serving_hints=info")
            if mixed:
                env["AGENTIC_CODE_INTERPRETER_ENABLED"] = "true"
            log = staging / f"{prefix}.log"
            with log.open("w") as stdout:
                process = subprocess.Popen([str(args.binary.resolve()), "--llm-api-base", f"http://127.0.0.1:{proxy_port}",
                    "--gateway-host", "127.0.0.1", "--gateway-port", str(gateway_port), "--skip-llm-ready-check"],
                    env=env, stdout=stdout, stderr=subprocess.STDOUT)
                try:
                    token = os.environ.get(args.api_key_env)
                    headers = {"OpenAI-Beta": "responses_multi_agent=v1"}
                    if token:
                        headers["Authorization"] = f"Bearer {token}"
                    with httpx.Client(timeout=300, headers=headers) as client:
                        url = f"http://127.0.0.1:{gateway_port}"
                        wait_for_gateway(client, url, process, log)
                        with capture_proxy(gateway, url, client_port):
                            workflow = run_mixed_workflow if mixed else run_workflow
                            setup = {"setup_url": url} if mixed else {}
                            workflow(client, f"http://127.0.0.1:{client_port}", args, stream, **setup)
                finally:
                    process.terminate()
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
    validate = validate_mixed_workflow if mixed else validate_workflow
    summary = validate(upstream, gateway, args.backend)
    print(f"Validated {prefix}: {summary}", flush=True)
    return [upstream, gateway], summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scenario", choices=("multi-agent", "mixed-tools"), default="mixed-tools")
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--backend", required=True, choices=("vllm", "dynamo"))
    parser.add_argument("--upstream", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--provider-version", required=True)
    parser.add_argument("--runtime-notes", default="", help="Image digest, model revision and runtime flags")
    parser.add_argument("--api-key-env", default="UPSTREAM_API_KEY")
    parser.add_argument("--tool-delay", type=float, default=1)
    parser.add_argument("--output-dir", type=Path, default=HERE / "serving_hints")
    args = parser.parse_args()
    args.output_dir.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=f"record-{args.backend}-hints-"))
    print(f"Recording into {staging}", flush=True)
    with args.binary.open("rb") as binary:
        binary_digest = hashlib.file_digest(binary, "sha256").hexdigest()
    captures, summaries = [], {}
    for stream in (False, True):
        files, summary = record_case(args, staging, stream)
        captures.extend(files)
        summaries["streaming" if stream else "nonstreaming"] = summary
    subprocess.run([sys.executable, str(HERE.parents[3] / "scripts/validate-cassettes.py"), str(staging)], check=True)
    with args.binary.open("rb") as binary:
        if hashlib.file_digest(binary, "sha256").hexdigest() != binary_digest:
            raise RuntimeError("Gateway binary changed during recording; rerun with a stable binary")
    provenance = {"provider": args.backend, "version": args.provider_version, "model": args.model,
                  "gateway_binary_sha256": binary_digest, "workflows": summaries,
                  "runtime_notes": args.runtime_notes, "gateway_head": subprocess.check_output(
                      ["git", "rev-parse", "HEAD"], cwd=HERE, text=True).strip(),
                  "gateway_worktree_dirty": bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=HERE)),
                  "tool_delay_seconds_per_stage": args.tool_delay}
    for capture in captures:
        (args.output_dir / capture.name).write_bytes(capture.read_bytes())
    provenance_prefix = f"{args.backend}-mixed-tools" if args.scenario == "mixed-tools" else args.backend
    (staging / f"{provenance_prefix}-provenance.json").write_text(json.dumps(provenance, indent=2) + "\n")
    print(f"Installed two complete {args.backend} workflows, each with both capture boundaries.")
    print(f"Raw provenance and logs remain in {staging}; only YAML is installed.")


if __name__ == "__main__":
    main()
