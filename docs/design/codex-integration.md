# Design: Codex CLI Integration

> **Desktop setup:** See [Codex Desktop with local models](../guides/codex-desktop.md) for the tested Linux launch
> configuration. The typed executor normalizes freeform custom tools and rejects grammar-constrained declarations.
> The desktop guide documents the
> `apply_patch` workaround verified with Codex 0.153.4.

> **References:** [Issue #54](https://github.com/vllm-project/agentic-api/issues/54),
> [PR #67](https://github.com/vllm-project/agentic-api/pull/67)
> **Owner:** @haoshan98 for Codex compatibility. Latest `main` owns the shared tool framework lineage from PR #67.

---

## Summary

`agentic-api` can sit between Codex CLI and a vLLM-backed Responses-compatible model endpoint.

Codex can declare grouped tools with `type: "namespace"` and freeform tools with `type: "custom"`. Namespace members
and custom tools normalize to ordinary `type: "function"` declarations for inference. The gateway restores namespace
identity and raw custom input in client-facing calls and events, and preserves those public shapes in history.
Custom tools accept an omitted format or `{"type":"text"}`; grammar formats are rejected because the normalization
cannot preserve their constrained decoding.

The important split:

- **Codex compatibility:** preserve Codex request/response shapes, namespace identity, and continuation state.
- **Shared framework:** provide generic tool normalization, registry ownership, gateway execution, and tool-loop
  orchestration.

---

## Implemented Scope

The current integration supports the typed executor path:

- `ResponsesTool::Namespace` preserves the public Codex namespace declaration.
- `ResponsesTool::Custom` preserves supported freeform declarations; grammar formats and deferred custom loading are rejected.
- `CodexNamespaceHandler` owns Codex-specific namespace flattening and restoration.
- `RequestPayload::to_upstream_request()` flattens namespace function members to vLLM-compatible function tools.
- `RequestPayload::to_upstream_request()` lowers a custom tool to a function with one string field, `input`.
- Namespaced `tool_choice` values are rewritten to the same flat names sent upstream.
- `ToolRegistry` builds a request-scoped namespace map once and uses it for final payload and streaming event
  restoration.
- `GatewayExecutors` provides the shared web-search handler and builds request-scoped MCP handlers. The gateway executes
  those tools while namespace and custom calls remain client-executed.
- Stateful continuation stores effective tools, tool choice, instructions, and response/conversation linkage for later
  `previous_response_id` or `conversation_id` turns.
- WebSocket Responses execution uses the same typed executor path and restores namespace and custom tool-call events before sending
  them to clients.

HTTP Responses requests, including `store=false` with ordinary function declarations, use the typed executor
for input and tool normalization. Without state IDs, clients replay complete item history and the gateway does
not read or write stored state.

---

## Namespace Flattening

The model-visible namespace member format is:

```text
agentic_ns__{namespace}__{member}
```

Names at or below the upstream 64-character function-name limit retain that exact form. Longer generated names keep a readable prefix and replace the tail with a deterministic 16-hex fingerprint, producing exactly 64 characters. The request-scoped namespace map records the result, so restoration never depends on parsing either form.

For example, Codex can send:

```json
{
  "type": "namespace",
  "name": "mcp__agentic_fixture",
  "tools": [
    { "type": "function", "name": "add_numbers" }
  ]
}
```

The upstream request receives:

```json
{
  "type": "function",
  "name": "agentic_ns__mcp__agentic_fixture__add_numbers"
}
```

When the model calls that flat function, the gateway restores:

```json
{
  "type": "function_call",
  "namespace": "mcp__agentic_fixture",
  "name": "add_numbers"
}
```

---

## Collision Handling

The `agentic_ns__` prefix marks gateway-generated namespace member names. If any other declared tool registers the same function-call name as a namespace member (including a function, MCP tool, or normalized built-in), or if two distinct namespace members generate the same flat name, the typed executor rejects the request as invalid before upstream inference or gateway tool setup. Forwarding either shape would make a later model call ambiguous and impossible to restore reliably to `{ namespace, name }`. Custom tools also occupy model-visible function names. Name validation and registry construction reject ambiguous names before inference.

---

## Namespace Versus Custom Tools

These types differ at both the declaration and call boundaries:

| Property | `namespace` | `custom` |
|----------|-------------|----------|
| Declaration | A named group containing function members with JSON Schema parameters. | One named freeform tool; omitted or text format is supported, grammar formats are rejected. |
| Upstream request | Flatten each member to a model-visible `type: "function"` declaration. | Normalize to a function taking `{"input":"raw text"}`. |
| Model output | `function_call` with JSON text in `arguments`. | `function_call` internally; restored to `custom_tool_call` with raw text in `input`. |
| Streaming | `response.function_call_arguments.delta` and `.done`. | `response.custom_tool_call_input.delta` and `.done`. |
| Client result | `function_call_output`. | `custom_tool_call_output`. |
| Gateway execution | Never; the client owns the namespace member execution. | Never; the client owns the freeform tool execution. |

A client that declares a custom tool consumes the returned raw input, executes it locally, and submits a
`custom_tool_call_output` using the same `call_id`. On the stored WebSocket path, the gateway stores the assistant call
before exposing `response.completed`, so an immediate close cannot lose the continuation state.

A call cut off by the token limit is returned as `incomplete` with the raw input that arrived. The next turn needs no
output for it, and accepts one.

The upstream model decides whether to select a tool when `tool_choice` is `auto`. An explicit custom selector
resolves to the same model-visible function name. Client-version tool availability remains separate from gateway
support: a Codex version that sends grammar-constrained `apply_patch` needs the workaround in the
[desktop guide](../guides/codex-desktop.md), or a compatible function/text tool declaration.

---

## Compatibility Rules

The gateway should not detect requests by user agent, route, or "is this Codex?" heuristics. Compatibility is driven by
Responses tool shapes and execution semantics, so it can be always on.

| Shape | Behavior |
|-------|----------|
| `function` | Client-executed function tool. Preserve the declaration and return matching calls to the client. |
| `namespace` | Client-executed Codex grouping for function tools. Flatten members only for upstream requests, then restore returned calls. |
| `custom` | Client-executed custom tool. Normalize supported text input to a function and restore its public call; reject grammar formats. |
| `web_search_preview` | Gateway-executed built-in tool normalized to the web-search function tool. Without a usable provider, execution produces a failed tool result instead of returning the call for client execution. |
| `mcp` | Gateway-executed built-in tool. Normalize discovered MCP tools to model-visible function tools, execute calls with request-scoped MCP bindings, and expose public `mcp_call` items. Streaming emits `response.output_item.added`, `response.mcp_call.in_progress`, `response.mcp_call_arguments.delta`/`.done`, `response.mcp_call.completed` or `.failed`, and `response.output_item.done`. |
| `file_search` | Gateway-executed retrieval through the shared Files/vector-store service, with pre-inference store validation, public calls, citations, and retained passages for continuation. |
| `code_interpreter` | Gateway-executed when the binary includes `embedded-code-interpreter` and the operator enables a ready Eryx runtime; otherwise the declaration is rejected before inference. |
| Unknown tool | Recognized and skipped on the typed path; opaque fields are not preserved or executed. Eligible raw-proxy requests remain byte-transparent. |

For response items:

| Response item | Behavior |
|---------------|----------|
| `function_call` | Preserve optional `namespace`; restore flat namespace calls before returning to Codex. |
| `custom_tool_call` | Preserve raw `input`; return it to Codex for local execution. |
| `web_search_call` | Result from the gateway-executed web-search tool. |
| `mcp_call` | Result from a gateway-executed MCP tool with `server_label`, discovered tool `name`, JSON-string `arguments`, and `status`; successful calls contain `output`, while failures contain a structured `mcp_tool_execution_error`. |
| `file_search_call` | Gateway search queries and status, with passages selected by `include`; stored history retains the full results. |
| `code_interpreter_call` | Result from the opt-in gateway-executed Eryx tool, with the executed code, status, and bounded retained logs. |
| Unknown output item | Recognized as an unknown unit variant on the typed path; opaque fields are not preserved or executed. |

---

## Continuation

Codex tool calls returned for client execution must survive response-store continuation.

Expected rehydration shape:

```text
prior context + assistant tool call + Codex tool output + new input
```

On a turn that returns client-executed tool calls, storage keeps the assistant call item. On the next turn, Codex submits
the matching tool output item, and `previous_response_id` rebuilds the full sequence while preserving effective tool
metadata from the previous response unless the client explicitly overrides it.

History stores public file-search, web-search, MCP, and code-interpreter call items. At the inference boundary,
`ResponsesInput::normalized_model_input` reconstructs function calls and outputs from them; model-facing pairs
are never persisted separately. File search retains passages at the call's original position after its reasoning.
MCP list-tools records remain available to registry preparation for discovery reuse, then `ResponsesInput::model_input`
removes them from model input. Compaction invalidates listings before its latest checkpoint.

---

## Custom-tool verification and harness setup

Run the existing deterministic contracts from the repository root:

```bash
cargo test -p agentic-server-core --test custom_tool_test
cargo test -p agentic-server --test responses_websocket_test \
  test_websocket_custom_tool_round_trip_and_continuation
```

They cover function normalization, restored JSON/SSE custom calls, grammar rejection, and continuation with
`custom_tool_call_output`. For a live smoke test, start an HTTP-backed gateway and set `MODEL_ID` to the served model:

```bash
curl --fail-with-body http://127.0.0.1:9000/v1/responses \
  -H 'Content-Type: application/json' \
  -d '{"model":"MODEL_ID","input":"Call echo_raw with exactly CUSTOM_RAW_OK.","tools":[{"type":"custom","name":"echo_raw","description":"Emit the requested raw token."}],"tool_choice":{"type":"custom","name":"echo_raw"},"store":true}'
```

A successful call returns `custom_tool_call` with raw `input`; the model sees a function accepting an `input`
string. Do not add a grammar format to this request. For paired provider recordings, use the existing
[custom-tool recorder](https://github.com/vllm-project/agentic-api/blob/main/crates/agentic-server-core/tests/cassettes/README.md#custom-tool-gateway-and-openai).

The Rust launcher creates an isolated Codex home and an authoritative model catalog:

```bash
agentic run codex --upstream http://127.0.0.1:8000 --model MODEL_ID
```

See [harness CLI testing](../guides/harness-cli-testing.md) for setup and
[Codex Desktop](../guides/codex-desktop.md) for the tested `apply_patch` workaround.
For direct inference, build `agentic-server-native` and configure `model.config` as described in
[configuration](../guides/configuration.md#direct-inference-in-source-builds).

A WebSocket prewarm with `generate: false` acknowledges the input locally without inference and retains it for
continuation on that connection. Its `store` setting controls durable storage. The current regression is:

```bash
cargo test -p agentic-server --test responses_websocket_test \
  test_websocket_generate_false_prewarm_retains_context_without_inference
```

---

## Image Capability Resolution

Codex decides whether a request may carry image content by reading its **local** model catalog. When the entry for the
selected model does not list `image` in `input_modalities`, Codex strips image content client-side and sends a
placeholder instead. A vision-capable upstream is therefore not enough on its own: the catalog Codex reads has to say
the model accepts images.

Two catalogs exist and they must agree:

| Catalog | Produced by | Consumed by |
|---|---|---|
| `GET /v1/models?client_version=<ver>` | `handler/http/models.rs` | Codex refreshing its model list, and both `agentic` launchers |
| `$CODEX_HOME/model_catalog.json` | `agentic_harness::prepare_codex_home` (and `scripts/agentic-codex.sh`) | Codex reading an isolated session home |

### Resolution order

The gateway resolves `input_modalities` for every served model in this order:

1. An explicit `[models."<served-model-id>"] input_modalities` override in `~/.agentic-api/config.toml`.
2. Recognized upstream metadata: `capabilities: ["image"]` on the upstream `/v1/models` entry.
3. A conservative text-only fallback.

An explicit `["text"]` override wins over upstream image metadata, which is how a vision model gets pinned to text.
Capabilities are never inferred from a model name — an unrecognized capability string such as `vision` or `multimodal`
resolves to text-only. `supports_image_detail_original` stays `false`: the gateway does not relay image detail hints.

### How the launchers stay consistent

`agentic run codex` and `agentic harness codex` both fetch `GET {gateway}/v1/models?client_version=<ver>` before
writing the isolated home, and take the selected model **and** its modalities from that one response. The client
version is read from the Codex binary itself (`codex --version`, honoring `AGENTIC_CODEX_BIN`); set
`AGENTIC_CODEX_CLIENT_VERSION` to skip the probe where it cannot run. Only the modalities are copied — the isolated
catalog keeps its launcher-specific settings (`shell_type: "local"`, an omitted `apply_patch_tool_type`, and a
token-based truncation policy), which intentionally differ from the HTTP catalog.

`scripts/agentic-codex.sh` copies the gateway catalog verbatim, so it inherits the resolved modalities with no change.

### Failure behavior

A launcher never writes a catalog it could not verify. If the gateway cannot be reached, rejects the request, returns
an undecodable catalog, or does not list the selected model, the launch fails with an actionable error instead of
writing text-only metadata:

- Transport errors, `5xx`, `408`, `425`, `429`, and an empty catalog are retried until the readiness budget expires
  (`--llm-ready-timeout-s`/`--llm-ready-interval-s`; 30s/250ms when attaching to a running gateway).
- `401`/`403` fail immediately with a hint to pass `--api-key`. **A gateway behind OIDC now requires a credential for
  `agentic harness codex`**, because `/v1/models` is a protected route.
- A served, non-empty catalog that does not list the selected model is retried for 10 seconds and then fails, naming
  the models the gateway does serve. A catalog listing other models proves the upstream is warm, so a missing model is
  treated as a configuration error rather than a cold start.
- Catalog responses larger than 1 MiB are rejected.

### Regenerating existing session homes

`agentic run` and `agentic harness` create a fresh session home per invocation, so they pick up resolved modalities
automatically. A persistent home does not: delete and regenerate any `model_catalog.json` written before this change
(for example a directory pinned with `AGENTIC_CODEX_HOME`, or a hand-written `-c model_catalog_json=...` file), or
Codex will keep reading the stale text-only entry.

---

## Reasoning Level Resolution

Codex offers the reasoning effort levels its **local** model catalog lists. The gateway resolves
`supported_reasoning_levels` for every served model:

1. An explicit `[models."<served-model-id>"] supported_reasoning_levels` override in `~/.agentic-api/config.toml`.
2. The default `["low", "medium", "high"]` for a model without an override.

A configured list is advertised in the order it is written, so a model whose chat template accepts `low`, `high`, and
`max` declares exactly those:

```toml
[models."zai-org/GLM-5.3-Flash"]
supported_reasoning_levels = ["low", "high", "max"]
```

Levels use the shared effort vocabulary (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). Each level's Codex-facing
description comes from a fixed per-level table in `model_capabilities.rs`, not from configuration. An empty list, a
repeated level, and an unknown level name are rejected at startup with the offending file and line.

Explicit lists also constrain `reasoning.effort` on Responses requests for the same model. The fallback display list
does not constrain requests. Core's `types/model_capabilities.rs` owns the shared settings and resolver; see
[Responses capability policies](../api/index.md#model-capability-policies) for admission behavior.

A launcher reads `input_modalities` and `supported_reasoning_levels` from the same gateway catalog response and writes
them into the isolated catalog, so `agentic run codex` offers what the gateway advertises. A gateway that predates
`supported_reasoning_levels` keeps working: the launcher writes the default levels. The isolated catalog's
`default_reasoning_level` is `medium` when the advertised levels include it, otherwise the first advertised level.

---

## Out Of Scope

- Raw proxy namespace flatten/restore.
- Gateway-side model aliasing.
- A gateway-side Codex runtime.
- Executing Codex namespace tools in the gateway. Codex still owns client-side tool execution.
