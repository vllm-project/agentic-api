"""Read cumulative vLLM Prometheus snapshots from an otherwise idle dedicated deployment."""
from collections import defaultdict
import json
import math
from pathlib import Path

HISTOGRAMS = ("time_to_first_token_seconds", "request_queue_time_seconds", "request_prefill_time_seconds",
              "request_decode_time_seconds", "request_inference_time_seconds", "e2e_request_latency_seconds",
              "inter_token_latency_seconds", "request_time_per_output_token_seconds")
COUNTERS = ("request_success_total", "prompt_tokens_total", "prompt_tokens_cached_total",
            "generation_tokens_total", "num_preemptions_total")


def read_snapshot(filename: Path):
    from prometheus_client.parser import text_string_to_metric_families

    values = defaultdict(float)
    for family in text_string_to_metric_families(filename.read_text()):
        for sample in family.samples:
            if not sample.name.startswith("vllm:"):
                continue
            name = sample.name.removeprefix("vllm:")
            if name in COUNTERS or name.rsplit("_", 1)[0] in HISTOGRAMS:
                key = (name, tuple(sorted(sample.labels.items())))
                if not math.isfinite(sample.value) or key in values:
                    raise ValueError(f"invalid or duplicate vLLM sample {key}")
                values[key] = sample.value
    return values


def histogram_quantile(buckets, count, quantile):
    """As with Prometheus, interpolate within each finite cumulative bucket."""
    if not count:
        return None
    target = count * quantile
    low = 0.0
    previous = 0
    for high, current in sorted(buckets.items()):
        if current >= target:
            # The +Inf bucket only supplies a lower bound.
            if not math.isfinite(high):
                return None
            return low + (high - low) * (target - previous) / (current - previous)
        previous, low = current, high
    raise ValueError("incomplete vLLM histogram")


def engine_metrics(directory: Path) -> dict:
    """Use server-side counter differences and client profiling boundaries including drain."""
    before, after = (read_snapshot(directory / f"vllm-{phase}.prom") for phase in ("before", "after"))
    counters = defaultdict(float)
    buckets = defaultdict(lambda: defaultdict(float))
    by_reason = defaultdict(float)
    if before.keys() - after.keys():
        raise ValueError("vLLM metrics disappeared during replay")
    for (key, labels), value in after.items():
        delta = value - before.get((key, labels), 0)
        if delta < 0:
            raise ValueError(f"vLLM cumulative metric decreased: {key}")
        if key.endswith("_bucket"):
            buckets[key[:-7]][float(dict(labels)["le"])] += delta
        else:
            counters[key] += delta
        if key == "request_success_total":
            by_reason[dict(labels).get("finished_reason", "unknown")] += delta
    for key in COUNTERS[:4]:
        if key not in counters:
            raise ValueError(f"missing vLLM metric {key}")
    n = counters["request_success_total"]
    prompt = counters["prompt_tokens_total"]
    cached = counters["prompt_tokens_cached_total"]
    if not n or not prompt or not 0 <= cached <= prompt:
        raise ValueError("missing engine requests or invalid cache totals")
    hist = {}
    for key in HISTOGRAMS:
        count = counters.get(key + "_count")
        if count is None and key in ("inter_token_latency_seconds", "request_time_per_output_token_seconds"):
            continue
        cumulative = [v for _, v in sorted(buckets[key].items())]
        if (count is None or buckets[key].get(math.inf) != count or key + "_sum" not in counters
                or sorted(cumulative) != cumulative):
            raise ValueError(f"missing or inconsistent vLLM histogram {key}")
        if key != "inter_token_latency_seconds" and count != n:
            raise ValueError(f"vLLM histogram count mismatch: {key}")
        hist[key] = {"count": int(count), "mean": counters[key + "_sum"] / count if count else None,
                     "p50": histogram_quantile(buckets[key], count, .5),
                     "p70": histogram_quantile(buckets[key], count, .70),
                     "p95": histogram_quantile(buckets[key], count, .95),
                     "p99": histogram_quantile(buckets[key], count, .99)}
    with (directory / "profile_export.jsonl").open() as stream:
        rows = [json.loads(line)["metadata"] for line in stream]
    prof = [x for x in rows if x["benchmark_phase"] == "profiling"]
    start = min(x["request_start_ns"] for x in prof)
    end = max(x["request_end_ns"] for x in prof)
    if any(x["request_end_ns"] > start for x in rows if x["benchmark_phase"] == "warmup"):
        raise ValueError("warmup overlaps the engine profiling measurements")
    seconds = (end - start) / 1e9
    return {"duration_seconds": seconds, "requests": int(n), "finish_reasons": dict(by_reason),
            "requests_per_second": n / seconds, "prompt_tokens": int(prompt), "cached_tokens": int(cached),
            "hit_rate": cached / prompt, "generation_tokens": int(counters["generation_tokens_total"]),
            "generated_tokens_per_second": counters["generation_tokens_total"] / seconds,
            "prompt_tokens_per_second": prompt / seconds, "preemptions": counters.get("num_preemptions_total"),
            "histogram_estimates_seconds": hist}
