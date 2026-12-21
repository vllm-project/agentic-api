"""Cache measurements for the existing AgentX comparison runner."""
import json
import os
import random
import time
from pathlib import Path
from statistics import median
import subprocess
import urllib.request


def reset_cache(url: str | None, model: str, command: list[str] | None = None, *, timeout: int = 120) -> str:
    if command:
        result = subprocess.run(command, text=True, capture_output=True, timeout=timeout, check=True)
        return result.stdout + result.stderr
    request = urllib.request.Request(url, data=json.dumps({"model": model}).encode(),
                                     headers={"Content-Type": "application/json"}, method="POST")
    with urllib.request.urlopen(request, timeout=timeout) as response:
        if response.status not in (200, 204):
            raise ValueError(f"cache reset failed: HTTP {response.status}")
        # Qualified runtimes acknowledge completion synchronously. Do not
        # accept a generic asynchronous endpoint that merely schedules a reset.
        body = response.read().decode()
        if body and body.strip().startswith("{"):
            result = json.loads(body)
            if result.get("success") is False or result.get("status") in ("error", "failed"):
                raise ValueError(f"cache reset rejected: {body}")
        return body or f"HTTP {response.status}\n"


def empty_truncations(directory: Path, failed_ids: set[str]) -> dict:
    """Verify usage-only completions from raw SSE without inventing a first token."""
    path = directory / "profile_export_raw.jsonl"
    verified = {}
    if not path.exists() or not failed_ids:
        return verified
    with path.open() as stream:
        for line in stream:
            record = json.loads(line)
            metadata = record["metadata"]
            request_id = metadata.get("x_request_id")
            error = record.get("error") or {}
            if (request_id not in failed_ids or metadata.get("benchmark_phase") != "profiling"
                    or record.get("status") != 200 or error.get("type") != "InvalidInferenceResultError"
                    or "No responses with actual content" not in error.get("message", "")):
                continue
            events = [json.loads(packet["value"]) for chunk in record["responses"]
                      for packet in chunk["packets"]
                      if packet["name"] == "data" and packet["value"] != "[DONE]"]
            terminal = [event for event in events if event.get("type") in {
                "response.completed", "response.incomplete", "response.failed", "error"}]
            if (len(terminal) != 1 or terminal[0]["type"] != "response.incomplete"
                    or any(event.get("delta") for event in events)):
                continue
            response = terminal[0]["response"]
            usage = response.get("usage") or {}
            limit = record.get("payload", {}).get("max_output_tokens")
            prompt = usage.get("input_tokens")
            cached = (usage.get("input_tokens_details") or {}).get("cached_tokens")
            if (response.get("status") != "incomplete" or response.get("error")
                    or response.get("output") != []
                    or (response.get("incomplete_details") or {}).get("reason") != "max_output_tokens"
                    or type(limit) is not int or limit <= 0 or type(usage.get("output_tokens")) is not int
                    or usage["output_tokens"] != limit
                    or type(prompt) is not int or type(cached) is not int or not 0 <= cached <= prompt):
                continue
            if request_id in verified:
                raise ValueError("duplicate raw record for an empty truncated response")
            verified[request_id] = {"metadata": metadata, "input_tokens": prompt, "cached_tokens": cached,
                                    "output_tokens": limit, "ttft": None, "empty_length_limited": True}
    return verified


def linear_percentile(ordered: list[float], fraction: float) -> float:
    """Interpolate between adjacent observations, using the AgentX sample convention."""
    pos = fraction * (len(ordered) - 1)
    low = int(pos)
    high = min(low + 1, len(ordered) - 1)
    return ordered[low] + (pos - low) * (ordered[high] - ordered[low])


def cache_usage(directory: Path, expected_requests: int, *, tool_lifecycle: bool = False) -> dict:
    audits = [json.loads(line) for path in directory.glob("payload-audit-*.jsonl")
              for line in path.read_text().splitlines()]
    if not audits:
        raise ValueError("AgentX cache-hints endpoint plugin did not run; install scripts/agentx_cache_hints")
    if not any(item["function_outputs"] > 0 for item in audits):
        raise ValueError("replay emitted no tool-result items; it did not exercise tool-dependent priorities")
    if tool_lifecycle and any(
        not item.get("tool_lifecycle") or not item.get("store")
        or (item.get("previous_response_id") and (
            item["function_outputs"] != 1 or item["function_calls"]
            or item["input_items"] != (2 if item.get("source_task") else 1)))
        or (item["function_outputs"] and not item.get("previous_response_id"))
        for item in audits
    ):
        raise ValueError("live replay must send stored continuations containing exactly the pending tool result")
    records = []
    failed = 0
    failed_ids = set()
    with (directory / "profile_export.jsonl").open() as stream:
        for line in stream:
            record = json.loads(line)
            metadata = record["metadata"]
            if metadata.get("benchmark_phase") != "profiling":
                continue
            if record.get("error"):
                failed += 1
                if request_id := metadata.get("x_request_id"):
                    failed_ids.add(request_id)
                continue
            metrics = record.get("metrics", {})
            prompt = metrics.get("usage_prompt_tokens", {}).get("value")
            cached = metrics.get("usage_prompt_cache_read_tokens", {}).get("value")
            if type(prompt) is not int or type(cached) is not int or not 0 <= cached <= prompt:
                raise ValueError("missing/invalid server cache usage on a profiling request")
            records.append({"metadata": metadata, "input_tokens": prompt, "cached_tokens": cached,
                            "ttft": metrics.get("time_to_first_token")})
    if not records or len(records) != expected_requests:
        raise ValueError("server cache usage count differs from successful profiling requests")
    truncated = {} if tool_lifecycle else empty_truncations(directory, failed_ids)
    records.extend(truncated.values())
    prompt = sum(record["input_tokens"] for record in records)
    cached = sum(record["cached_tokens"] for record in records)
    if any(record["input_tokens"] <= 0 for record in records):
        raise ValueError("no server input tokens on a profiling request")
    for record in records:
        record["token_hit_rate"] = record["cached_tokens"] / record["input_tokens"]
    rates = sorted(record["token_hit_rate"] for record in records)
    distribution = {f"p{p}": linear_percentile(rates, p / 100) for p in (50, 70, 95, 99)}
    distribution["mean"] = sum(rates) / len(rates)
    (directory / "cache-requests.jsonl").write_text("".join(json.dumps(record) + "\n" for record in records))
    return {"requests": len(records), "input_tokens": prompt, "cached_tokens": cached,
            "token_hit_rate": cached / prompt, "source": "verified profiling response usage",
            "per_request_hit_rate": distribution,
            "content_requests": expected_requests, "empty_length_limited_responses": len(truncated),
            "failed_profiling_requests_excluded": failed - len(truncated),
            "ttft_requests": sum(record["ttft"] is not None for record in records),
            "requests_with_cached_tokens": sum(record["cached_tokens"] > 0 for record in records),
            "stored_continuations_including_warmup": sum(bool(item.get("previous_response_id")) for item in audits),
            "payloads_with_tool_results_including_warmup": sum(item["function_outputs"] > 0 for item in audits),
            "payloads_ending_in_tool_result_including_warmup": sum(
                item["last_input_type"] == "function_call_output" for item in audits)}


def tool_wait_usage(directory: Path, *, freeinference: bool = False) -> dict:
    """Validate simulated waits against completed calls, independently of cache gains."""
    rows = [json.loads(line) for path in directory.glob("tool-timing-*.jsonl")
            for line in path.read_text().splitlines()]
    if freeinference:
        audited = [json.loads(line)["request_id"] for path in directory.glob("payload-audit-*.jsonl")
                   for line in path.read_text().splitlines()]
        if not audited or sorted(audited) != sorted(row["request_id"] for row in rows):
            raise ValueError("missing FreeInference request timing evidence")
        for row in rows:
            if row["status"] != "completed" or not row.get("source_call_matches") or not row.get("response_id"):
                raise ValueError(f"incomplete or mismatched FreeInference call for request {row['request_id']}")
    by_response = {row["response_id"]: row for row in rows if row.get("response_id")}
    waits = []
    categories = {}
    names = {}
    handoffs = 0
    for row in rows:
        if row["phase"] != "profiling" or not row.get("previous_response_id"):
            continue
        previous = by_response.get(row["previous_response_id"])
        if (previous is None or previous["status"] != "completed"
                or not previous.get("pending_call_ids")
                or previous["pending_call_ids"] != row["returned_call_ids"]
                or previous["conversation_id"] != row["conversation_id"]):
            raise ValueError("simulated tool output does not match a completed live call")
        annotation = previous.get("next_tool")
        if freeinference and (previous["source_trace_id"] != row["source_trace_id"]
                              or previous["turn_index"] + 1 != row["turn_index"]):
            raise ValueError("FreeInference continuation skipped or changed source turns")
        if not annotation or annotation.get("provenance") != ("freeinference" if freeinference else "synthetic"):
            raise ValueError("missing simulated tool annotation")
        elapsed_ms = (row["request_start_ns"] - previous["response_end_ns"]) / 1e6
        if elapsed_ms < 0:
            raise ValueError("simulated tool output arrived before its call completed")
        # AgentX accelerates warmup and places its handoff on the shared trace
        # clock. Report those transitions separately, never as validated minima.
        if previous["phase"] != "profiling":
            handoffs += 1
            continue
        if elapsed_ms + 20 < annotation["minimum_wait_ms"]:
            raise ValueError("simulated tool wait was shorter than its scheduled minimum")
        waits.append(elapsed_ms)
        category = annotation["tool_category"]
        categories[category] = categories.get(category, 0) + 1
        if freeinference:
            name = annotation["name"]
            names[name] = names.get(name, 0) + 1
    if not waits:
        raise ValueError("no simulated tool waits between profiling responses were verified")
    result = {"verified_waits": len(waits), "warmup_handoffs": handoffs,
              "minimum_observed_ms": min(waits), "median_observed_ms": median(waits),
              "maximum_observed_ms": max(waits), "tool_categories": categories}
    if freeinference:
        result["verified_tool_names"] = names
    return result


TOKEN_EVENTS = {
    "response.output_text.delta",
    "response.reasoning_text.delta",
    "response.reasoning_summary_text.delta",
    "response.function_call_arguments.delta",
}


def read_stream(lines, started, clock=time.perf_counter):
    """Measure the first generated delta, ignoring response lifecycle events."""
    first = None
    completed = None
    data = []

    def consume():
        nonlocal first, completed
        if not data or "\n".join(data) == "[DONE]":
            data.clear()
            return
        event = json.loads("\n".join(data))
        data.clear()
        kind = event.get("type")
        if kind in TOKEN_EVENTS and event.get("delta") and first is None:
            first = (clock() - started) * 1000
        if kind in {"error", "response.failed", "response.incomplete"}:
            raise RuntimeError(f"Inference did not complete: {kind}")
        if kind == "response.completed":
            completed = event["response"]

    for raw in lines:
        line = raw.decode("utf-8").rstrip("\r\n")
        if not line:
            consume()
        elif line.startswith("data:"):
            data.append(line[5:].removeprefix(" "))
    consume()
    if completed is None or completed.get("status") != "completed":
        raise RuntimeError("Missing completed response; refusing partial measurements")
    if first is None:
        raise RuntimeError("No generated delta; TTFT is unavailable")
    usage = completed.get("usage") or {}
    cached = (usage.get("input_tokens_details") or {}).get("cached_tokens")
    inputs = usage.get("input_tokens")
    if type(cached) is not int or type(inputs) is not int or not 0 <= cached <= inputs or inputs == 0:
        raise RuntimeError("Valid cached_tokens/input_tokens are required; enable upstream cache reporting")
    return completed, {"ttft_ms": first, "latency_ms": (clock() - started) * 1000,
                       "input_tokens": inputs, "cached_tokens": cached,
                       "output_tokens": usage.get("output_tokens")}


def open_url(url, token, timeout, body=None, method=None):
    headers = {"Accept": "text/event-stream" if body else "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    payload = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        if body.get("multi_agent", {}).get("enabled"):
            headers["OpenAI-Beta"] = "responses_multi_agent=v1"
        payload = json.dumps(body).encode()
    request = urllib.request.Request(url, data=payload, headers=headers, method=method)
    return urllib.request.urlopen(request, timeout=timeout)


def infer(args, body, metadata):
    started = time.perf_counter()
    metadata = dict(metadata)
    if "tool_finished_at" in metadata:
        metadata["tool_wait_s"] = started - metadata.pop("tool_finished_at")
    with open_url(args.gateway_url.rstrip("/") + "/v1/responses",
                  os.environ.get(args.api_key_env), args.timeout, body) as response:
        output, metrics = read_stream(response, started)
    return output, {**metadata, **metrics, "finished_at": time.perf_counter(),
                    "hints": {key: body[key] for key in ("priority", "cache_salt", "session_id") if key in body}}


def prefix(seed, words):
    rng = random.Random(seed)
    return f"Document {seed}: " + " ".join(f"word{rng.randrange(100000)}" for _ in range(words))
