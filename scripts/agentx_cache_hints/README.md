# AgentX Responses tool mapping

This optional endpoint plugin extends the pinned `agentx-harness==1.0.14` used by
`scripts/benchmark-inference-backends.py`. Install it in a dedicated environment:

```bash
uv venv .venv-agentx
uv pip install --python .venv-agentx/bin/python -e scripts/agentx_cache_hints
.venv-agentx/bin/python -m unittest discover -s scripts/agentx_cache_hints
```

The plugin overrides AgentX's `responses` endpoint through its public plugin
registry. It is inactive unless the comparison runner selects a cache-hints arm.
It retains AgentX's loader, scheduler, reconstruction, tokenization, and streaming
metrics, while adding:

- Chat-format synthetic tool-pair conversion to Responses items, with stable IDs,
  preserved text/order, and rejection of unmatched calls/results.
- Identical per-user cache salt and per-session identity rules in both arms.
  Baseline priority is explicitly 0; treatment omits priority so the configured gateway lifecycle policy decides.
- Server usage extraction from length-limited `response.incomplete` events.
- Per-process payload audits proving the plugin ran and tool results were sent.

The legacy June 21 WEKA corpus has no tool-result annotations. The explicitly
selected `--legacy-tool-overlay` option assigns a synthetic tool pair to a user
segment following an assistant segment. It does not infer the original tool
boundaries or execute original tools. Text, trace timing, and corpus files stay
unchanged; protocol item boundaries and template token counts change. Both arms
use the same overlay. An enriched corpus can use its supplied annotations instead.

See [benchmark findings](../../docs/guides/serving-hints-benchmark.md) for benchmark commands and
interpretation. The real multi-agent cassette workflow is a separate execution test.

Cache comparisons export raw request/response records. A short decode budget can
end inside an automatic tool-call header before the server emits any content.
AgentX reports an empty-response error in this case. The comparison runner counts
its cache usage only when the raw HTTP 200 response proves an empty
`response.incomplete` with reason `max_output_tokens`, valid cache usage, and an
output-token count equal to the requested budget. Such a response has no TTFT
sample. A comparison whose only AgentX errors satisfy these checks is labelled
`partial_ttft`; original AgentX errors remain in the report. Missing raw evidence,
other errors, cancellation and context overflow remain failures. Trace token
budgets, sampling and histories are unchanged.
