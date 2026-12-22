"""Live mixed-tool serving-hint scenario; no fabricated gateway tool results."""
import json
import subprocess
import tempfile
import time

import yaml

from record_cassette import _wait_for_store_file
from serving_hints_scenario import (
    SALT, SESSION, completed_response, response_from_turn, run_workflow,
    validate_metadata, validate_turns,
)

DOCUMENT = "Release codeword: PAPAYA-7. Deployment owner: Avery. Inventory: 17 green widgets.\n"
COMMANDS = ["printf 'SHELL_OK\\n'", "printf 'SHELL_ERROR\\n' >&2; exit 7"]


def execute_shell(call):
    """Execute only the two fixed, harmless commands, preserving real exit status."""
    action = call["action"]
    if action["commands"] != COMMANDS:
        raise RuntimeError(f"Model did not request the allowlisted shell actions: {action}")
    outputs = []
    with tempfile.TemporaryDirectory(prefix="serving-hints-shell-") as directory:
        for command in action["commands"]:
            result = subprocess.run(["bash", "--noprofile", "--norc", "-c", command],
                cwd=directory, env={"PATH": "/usr/bin:/bin", "LANG": "C"},
                capture_output=True, text=True, timeout=3, check=False)
            outputs.append({"stdout": result.stdout, "stderr": result.stderr,
                            "outcome": {"type": "exit", "exit_code": result.returncode}})
    output = {"type": "shell_call_output", "call_id": call["call_id"], "output": outputs}
    if action.get("max_output_length") is not None:
        output["max_output_length"] = action["max_output_length"]
    return output


def run_mixed_workflow(client, url, args, stream, *, setup_url):
    uploaded = client.post(setup_url + "/v1/files", data={"purpose": "assistants"},
        files={"file": ("release-notes.md", DOCUMENT.encode(), "text/plain")})
    uploaded.raise_for_status()
    file_id = uploaded.json()["id"]
    created = client.post(setup_url + "/v1/vector_stores",
        json={"name": "serving-hints-mixed-tools", "file_ids": [file_id]})
    created.raise_for_status()
    store_id = created.json()["id"]
    _wait_for_store_file(client, setup_url, store_id, file_id)
    previous = None

    def send(input_value, tools, **fields):
        nonlocal previous
        body = {"model": args.model, "store": True, "stream": stream, "temperature": 0,
                "max_output_tokens": 1024, "parallel_tool_calls": False,
                "cache_salt": SALT, "session_id": SESSION, "tools": tools, "input": input_value,
                "chat_template_kwargs": {"enable_thinking": False},
                "instructions": "Execute the requested tool exactly once, then answer briefly using its actual output."}
        if previous:
            body["previous_response_id"] = previous
        if args.backend == "dynamo":
            body["nvext"] = {"agent_hints": {"osl": 128, "speculative_prefill": False}}
        body.update(fields)
        result = completed_response(client.post(url + "/v1/responses", json=body), stream)
        previous = result["id"]
        return result

    try:
        send("Search the web once for 'NVIDIA Dynamo agent hints priority'. Request only one result, "
             "then report its URL. Do not open additional pages.",
             [{"type": "web_search", "search_context_size": "low"}])
        send("Search the uploaded file for the release codeword and deployment owner. "
             "Report both from the search result.",
             [{"type": "file_search", "vector_store_ids": [store_id], "max_num_results": 1}],
             include=["file_search_call.results"])
        send("Use code interpreter to run this exact Python code once: print(sum(i*i for i in range(1, 8))). "
             "Then report the actual stdout.", [{"type": "code_interpreter", "container": {"type": "auto"}}])
        action = {"commands": COMMANDS, "timeout_ms": 1000, "max_output_length": 4096}
        shell = [{"type": "shell", "environment": {"type": "local"}}]
        result = send("Use the local shell tool exactly once with this exact action, preserving the two commands "
                      "and the semicolon within the second command: " + json.dumps(action), shell)
        calls = [item for item in result["output"] if item.get("type") == "shell_call"]
        if len(calls) != 1:
            raise RuntimeError("Expected one real shell invocation")
        output = execute_shell(calls[0])
        time.sleep(args.tool_delay)
        send([output, {"role": "user", "content": "Report both real stdout/stderr and exit codes. No more tools."}],
             shell, tool_choice="none")
        # The same stored session now delegates independent client-owned functions.
        args.caller_override = False
        summary = run_workflow(client, url, args, stream, previous_response_id=previous)
        return {**summary, "prelude_client_turns": 5}
    finally:
        client.delete(setup_url + f"/v1/vector_stores/{store_id}").raise_for_status()
        client.delete(setup_url + f"/v1/files/{file_id}").raise_for_status()


def validate_mixed_workflow(upstream_path, gateway_path, backend):
    upstream = yaml.safe_load(upstream_path.read_text())["turns"]
    gateway = yaml.safe_load(gateway_path.read_text())["turns"]
    responses = [turn for turn in gateway if turn["request"].get("path", "").endswith("/responses")]
    multi_gateway = [turn for turn in responses if turn["request"]["body"].get("multi_agent", {}).get("enabled")]
    multi_upstream = [turn for turn in upstream if any(tool.get("name") == "cache_probe"
                      for tool in turn["request"]["body"].get("tools", []))]
    summary = validate_turns(multi_upstream, multi_gateway, backend, lifecycle=True)
    priorities = validate_metadata(upstream, backend)
    previous = None
    items = []
    shell_outputs = []
    for turn in responses:
        body = turn["request"]["body"]
        if body.get("previous_response_id") != previous:
            raise RuntimeError("Mixed-tool workflow broke the stored continuation chain")
        if "priority" in body or body.get("nvext", {}).get("agent_hints", {}).get("priority") is not None:
            raise RuntimeError("Mixed workflow must let the gateway derive every priority")
        result = response_from_turn(turn)
        previous = result["id"]
        items.extend(result["output"])
        if isinstance(body["input"], list):
            shell_outputs.extend(item for item in body["input"] if item.get("type") == "shell_call_output")
    by_type = {kind: [item for item in items if item.get("type") == kind] for kind in (
        "web_search_call", "file_search_call", "code_interpreter_call", "shell_call", "function_call")}
    for kind, calls in by_type.items():
        if not calls or any(call.get("status", "completed") != "completed" for call in calls):
            raise RuntimeError(f"Missing or unsuccessful executed tool: {kind}")
    if not any(call.get("action", {}).get("sources") for call in by_type["web_search_call"]):
        raise RuntimeError("Web search returned no actual sources")
    if "PAPAYA-7" not in json.dumps([call.get("results") for call in by_type["file_search_call"]]):
        raise RuntimeError("File search did not retrieve the uploaded document")
    if not any("140" in output.get("logs", "") for call in by_type["code_interpreter_call"]
               for output in call.get("outputs", [])):
        raise RuntimeError("Code interpreter did not execute the requested calculation")
    if len(shell_outputs) != 1 or shell_outputs[0]["call_id"] != by_type["shell_call"][0]["call_id"]:
        raise RuntimeError("Shell result did not match its real invocation")
    expected = [
        {"stdout": "SHELL_OK\n", "stderr": "", "outcome": {"type": "exit", "exit_code": 0}},
        {"stdout": "", "stderr": "SHELL_ERROR\n", "outcome": {"type": "exit", "exit_code": 7}},
    ]
    if shell_outputs[0]["output"] != expected:
        raise RuntimeError("Shell outputs do not preserve actual stdout/stderr/exit status")
    return {**summary, "client_turns": len(responses), "http_exchanges": len(gateway),
            "inference_turns": len(upstream), "priorities": sorted(priorities),
            "tool_calls": {kind: len(calls) for kind, calls in by_type.items()},
            "web_search_provider": "keenable", "file_search_retrieval": "keyword",
            "code_interpreter_runtime": "eryx", "shell_execution": "allowlisted commands executed by client"}
