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
