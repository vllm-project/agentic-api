# AgentX Responses tool lifecycle replay

This optional plugin extends `agentx-harness==1.0.14` for
`scripts/benchmark-inference-backends.py --cache-hints`. Install it in a dedicated environment:

```bash
uv venv .venv-agentx
uv pip install --python .venv-agentx/bin/python -e scripts/agentx_cache_hints
.venv-agentx/bin/python -m unittest discover -s scripts/agentx_cache_hints
```

Stored continuations are the default. The plugin uses AgentX's existing live-response
session manager to carry `previous_response_id`. Each nonfinal request produces a
real `recorded_tool` call. After AgentX's scheduled delay, the next trace input
resolves that call with a `function_call_output`. The gateway observes dispatch,
tool wait, and resume, and restores the session's lifecycle measurements. No real
tool executes. By default, waits use the recorded gaps without additional delay.

Cache-hints profiling preserves idle waits by default. The runner overrides
AgentX's 10-second system-idle shortcut and 300-second per-trace idle shortcut
with the subprocess wall limit, so neither can fire during the run.
`--idle-gap-cap SECONDS` explicitly enables
shorter idle gaps for quick integration checks; it changes observed tool waits.

`--simulated-tool-waits 2 5 10 20` adds synthetic tool annotations and a minimum
wait for each stored continuation. A stable hash of the seed, conversation and
turn assigns a duration and a category (`shell`, `web_search`, `code_interpreter`
or `file_search`), identically in both arms. All categories use the simulated
`recorded_tool` function with a bounded `{"ready":true}` argument; they do not
execute the corresponding built-in tools. Longer recorded gaps and child
dependencies remain in effect. AgentX schedules the wait without occupying an
inference slot. Its accelerated warmup and initial profiling handoff retain their
existing timing; inspect those separately from subsequent profiling continuations.

The gateway receives an actual function call output with its live call ID after
the wait. Future durations and category annotations are not sent to the gateway.
The manifest records the timing policy; `tool-timing-*.jsonl` records actual call
IDs, response IDs, request start and response completion timestamps for checking
observed waits. The mmap dataset cache is disabled in this mode because its key
does not include plugin annotations. The mode requires stored replay and cannot
be combined with `--idle-gap-cap`.
The report validates matching call IDs and minimum waits between profiling
responses, and reports accelerated warmup handoffs separately. Missing timing
evidence or a shortened profiling wait fails the comparison.

The loader preserves trace scheduling and child dependencies. Replay starts at the
beginning of each trajectory; later turns use live assistant outputs instead of
synthetic placeholders. EOS is enabled and the output budget has a configurable
minimum (`--min-output-tokens`, default 64)
to allow a complete tool call. Calls require empty arguments, and final turns use
a constrained `{"done":true}` marker to finish without truncation. This is a
trace-derived custom workload, not an
unchanged AgentX submission. AgentX orchestrates child streams externally; they do
not exercise the gateway's own subagent coordinator.

Both arms use the same cache salt and session identity. Baseline sends priority 0;
treatment lets the gateway compute priority from observed lifecycle state. Payload
audits record stored continuations and tool results. Cache measurements come from
server usage, and failed or incomplete live responses fail the comparison.

Use `--transport http websocket` to compare HTTP/SSE and persistent WebSocket
connections against the same gateway. The WebSocket adapter feeds the existing
Responses event parser and timing pipeline, reuses one connection per conversation,
and closes it on completion, error, or cancellation. Both transports support the
native vLLM gateway and the HTTP-backed gateway.

Use `--compact-threshold` to enable gateway automatic compaction. Source trace
peak filtering remains separate from the live engine window; initial contexts and
individual additions must still fit. See the benchmark guide for selection rules.

Remote gateways use the same runner. Set the served `--model`, a matching
`--tokenizer` snapshot, and the gateway URL. `--api-key-env BENCHMARK_TOKEN` reads
the gateway Bearer token from that environment variable for probes, HTTP requests,
and WebSocket upgrades; the value is excluded from commands and manifests, and
request headers are redacted in exports. Cache reset authentication belongs in
your `--reset-command`; the gateway token is not sent to a separate reset service.
Increase `--reset-timeout` if a restart must reload a large model.

No model-specific template setting is forced. For an HTTP-backed gateway,
`--chat-template-kwargs '{"enable_thinking":false}'` is an explicit option when
supported by the model. Configure native gateway templates in `model.config`.
Reasoning models may need a larger `--min-output-tokens` and `--request-timeout`.
Set `--temperature` and `--top-p` explicitly when the model needs non-greedy
sampling; the runner applies the same values to both arms. `--presence-penalty`
is an optional HTTP-backed gateway extension. For native gateways, configure
`presence_penalty` in the model's `generation_config.json` instead.
Configure compaction-summary generation defaults in the engine as well.
The engine must support forced function calls, strict arguments, and the final
JSON schema; an incomplete response fails instead of continuing an invalid session.

The legacy June 21 WEKA corpus has no original tool-result annotations.
`--legacy-tool-overlay` explicitly permits treating its gaps as simulated tool
waits; it does not recover original tool semantics. Corpus files stay unchanged.

Use `--stateless-replay` for the previous full-history comparison. That mode maps
synthetic tool pairs to Responses items with `store:false`, preserving the trace's
decode budgets and using client token counts. Length-limited empty responses count
toward cache usage only when raw terminal events prove valid usage and exhaustion
of the requested budget; they have no TTFT sample. These runs are labelled
`partial_ttft`, with the original harness errors retained.

See [benchmark guide](../../docs/guides/serving-hints-benchmark.md) for commands and
interpretation. Live multi-agent cassette scenarios remain a separate execution test.

## Replay named FreeInference functions

For the converted FreeInference cohort, use `--freeinference-source DIR` alongside
`--traces-jsonl DIR/cohort.jsonl --cache-hints`. Run the benchmark script with the
plugin environment's Python. The directory contains the conversion's
`provenance.json` (cohort SHA-256, source sessions and steps), `pinned-index.json`
(relative shard paths and SHA-256 values), and the original
`release/*/traces/*.jsonl.zst` shards. A dry run verifies these inputs and writes
`freeinference-tools.json` with the selected calls. Protect that file like the
source dataset. This mode accepts linear, append-only segments with one linked
tool return at a time. Unknown functions, unsupported arguments, changed
catalogs, subagents and ambiguous joins fail validation.

The gateway sees a fixed subset of the session's available function names and
reconstructed parameter definitions for supported tools. Values are sanitized
strings from the public release, including placeholders. The task at the end
of the input asks the model to reproduce just the current call. A continuation
provides the live call's output followed by that short user task so automatic
compaction preserves it. There are no extra instructions about retention.
This measures replay with a prescribed action. It does not assess autonomous tool selection.
AgentX checks the generated name, arguments and call ID. A mismatch fails the run.
The recorded gap ends at the next model request and includes orchestration.
No command, browser action or other tool is executed. Output text remains synthetic.
Omit `--legacy-tool-overlay`, `--simulated-tool-waits`, `--stateless-replay`
and `--idle-gap-cap` in this mode.

### Compare lifecycle hints against priority zero

For lifecycle retention including per-tool history, configure the native gateway with
`serving_hint_policy = 'lifecycle'` and `serving_hints_backend = 'vllm_kv_hints'`.
Follow the [native scheduler instructions](../../crates/agentic-vllm/README.md#per-tool-retention-scheduler).
Run the existing paired benchmark with `--cache-hints --native-url URL`.
The baseline sends explicit priority zero. The hints arm lets the gateway set
priority and TTL. Use the same synchronous reset command before both arms.
It must leave the dedicated engine ready for requests. Repetitions alternate
the order. Client TTFT and inter-token latency include p50, p70, p95 and
p99. The runner derives p70 from the complete per-request profiling export
when AgentX omits it. Incomplete or mixed-unit samples leave it unavailable.

The reset script may write its new gateway PID to `--native-frontend-pid-file PATH`
for the existing Linux CPU sampler. That PID includes any in-process model
frontend work and excludes separate engine workers.

The overall KV-cache hit rate divides the sum of server-reported cached
input tokens by the sum of input tokens. The per-request table instead
computes `usage.input_tokens_details.cached_tokens / usage.input_tokens`
on each profiling response, then reports the unweighted mean and linearly
interpolated p50, p70, p95 and p99. Each request contributes one observation.
Both use server counts and exclude warmup. Missing usage or an empty
denominator is an error.

If the deployment exports vLLM Prometheus metrics, add
`--vllm-metrics-url http://127.0.0.1:PORT/metrics`. The native headless engine
requires an exporter for its vLLM registry. The inference URL still points at the
gateway. On Linux the first profiling worker takes a locked snapshot after warmup
and before dispatch. The runner takes a second one after drain. Use a dedicated
engine without unrelated traffic. The report counts all model generations,
including summaries, and interpolates histogram percentiles from the difference
between the two scrapes. An unbounded percentile is shown as unavailable.
TTFT on the inference side includes queueing. Client TTFT includes gateway
processing and any internal generations before the first streamed content.
