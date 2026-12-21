# Direct vLLM integration

This unpublished library connects the Agentic API Responses executor to a headless
vLLM EngineCore using the shared Rust frontend. It owns model loading, per-round
request conversion, and native event conversion. Core owns request preparation,
history, tools, sessions, compaction, usage aggregation, and persistence.

The dependency points from this crate to core. The published core/server packages
do not depend on vLLM. The unpublished `agentic-server-native`
composition binary owns a headless engine using `vllm-managed-engine` and injects this backend into the shared gateway.
`agentic serve` and `agentic run codex` select it when `--upstream` is omitted. The source Python CLI's
`agentic-api run` delegates to `agentic serve`. Existing release wheels do not bundle the native binary.
See [configuration](../../docs/guides/configuration.md#direct-inference-in-source-builds) for `model.config` and setup.

## Model recipe and managed startup

`ModelConfig::load` reads TOML from the Agentic API home's `model.config`. The explicit model argument overrides
only the model field. Shared fields configure both engine startup and native frontend preparation; engine-only
arguments are forwarded to vLLM. Parser names are checked through vLLM's existing registry before spawning.
The runtime uses the physical model for assets and the optional served name for requests and catalog identity.

The composition binary registers signals before spawning, monitors engine exit during loading and serving, and
bounds startup and gateway drain. It retains the process group after launcher exit so surviving engine workers are
also stopped. It closes the frontend and reaps the owned engine on startup failure, timeout,
signal, frontend health failure, or gateway failure. The shared gateway exposes the local model catalog, observes vLLM readiness (including paused engines), and rejects HTTP-only
inference endpoints. Storage, request preparation, tool routing, the loop, and response assembly remain shared.

## Composition

Construct `EngineCoreClientConfig` for an already running headless engine, then
load the runtime once at application startup:

```rust,no_run
use std::sync::Arc;
use agentic_core::executor::ExecutionContext;
use agentic_vllm::{EngineCoreClientConfig, LoadModelBackendsOptions, VllmBackend};

async fn attach(
    context: ExecutionContext,
    engine: EngineCoreClientConfig,
) -> agentic_vllm::Result<(ExecutionContext, Arc<VllmBackend>)> {
    let backend = Arc::new(VllmBackend::connect(
        engine,
        LoadModelBackendsOptions::default(),
    ).await?);
    let context = context.with_direct_inference(backend.clone());
    Ok((context, backend))
}
```

The engine configuration carries transport/handshake addresses, engine count,
model name, and startup timeout. Use the same model identity and frontend assets
as the engine. `LoadModelBackendsOptions` configures tokenizer/template resources;
`VllmBackend::from_chat` accepts an application-configured `ChatLlm` for explicit
parser selection. The shared frontend renders and tokenizes every round, including
compaction requests. It does not reload the model resources per request.

When composing a gateway, set `config.model_capabilities = backend.model_capabilities(&config.model_capabilities)`
before building its `ExecutionContext` and transport state. The native binary does this at startup. This reuses
core's typed capability table for both early request rejection and catalog display, while retaining configured
sampling/reasoning restrictions. The adapter also validates programmatic requests at its own boundary.

On shutdown, stop admission, drop executor contexts, and drain/drop active
generations. Recover the backend with `Arc::try_unwrap`, then call
`VllmBackend::shutdown`. The shared frontend owns engine abort and runtime tasks;
dropping an unfinished generation drops its engine stream. Core also cancels the
attempt token on admission cancellation, timeout, stream error, or drop.

## Current supported profile

- One configured model; text messages and plain reasoning history.
- Function tools and custom/shell tools lowered through existing core conversions.
  Existing namespace resolution and gateway tool orchestration remain in core.
- Temperature, top-p, output-token limit, ignore-EOS, reasoning effort, parallel
  tool choice, and cache salt. Omitted sampling values remain omitted for vLLM's
  own defaults. Metadata and prompt-cache hints remain orchestration hints.
- Per-request vLLM stop controls. The shared text decoder matches `stop` strings across tokens,
  and EngineCore receives `stop_token_ids`. Set `include_stop_str_in_output` to retain a matched delimiter.
- Responses `text.format` supports `text`, `json_object`, and `json_schema`.
  The adapter validates the schema, resolves local references such as `#/$defs/Answer`,
  and checks the configured decoder's capabilities.
  It passes the schema to vLLM in declaration order for constrained decoding.
  The public response retains the schema name, description, and `strict` setting.
  A continuation uses its own format.
- Parsed text, reasoning, and function-call events; completed and incomplete
  outcomes; engine usage, including cache writes, converted once into core `ResponseUsage`.
- The same executor handles JSON/SSE delivery, continuation, and compaction.

Unsupported model/input/options fail before engine submission: multimodal input,
opaque or summarized reasoning replay, requested logprobs,
non-disabled truncation, prompt-cache controls (including `prompt_cache_retention`), non-default service tiers, upstream
extensions other than the stop controls above, and additional reasoning/text controls. Parser and tool
support also depend on the loaded frontend/model. This profile does not establish
Anthropic Messages parity, a gRPC adapter, or distributed cache routing.

The Codex launcher preserves the gateway's reasoning-summary capability; direct mode does not advertise summaries
or encrypted reasoning. Native request-validation failures retain their client error status and parameter, while
engine failures keep their internal diagnostics out of API responses.

## Version and validation limits

The workspace pins vLLM to `1d73d5fae37d0b126365d1712760407f6f23d809` from
[vLLM PR #38514](https://github.com/vllm-project/vllm/pull/38514) and carries its
required PCRE2 partial-matching patch. Applications composing this git dependency
must retain that root Cargo patch; Cargo does not inherit dependency workspace
patches. The headless engine must use the corresponding compatible protocol.

Adapter tests exercise native event/request conversion through shared assembly: reasoning, separate block/tool
index spaces, usage, terminal status and unsupported requests. Gateway tests run the shared vLLM frontend with a
token-level model double, HTTP handlers and SQLite. They replay JSON/SSE continuations and client tools, and cover
a gateway-executed web-search round, cumulative multi-round usage, disconnect cleanup, failure without retry or
successful persistence, and capability rejection before history lookup. They do not observe a real engine abort.

```bash
cargo test --locked -p agentic-vllm
cargo test --locked -p agentic-server-native --test structured_output
```

The [recorded native profile and live replay command](../agentic-server-core/tests/cassettes/README.md#native-responses-structured-output)
use Qwen2.5-0.5B-Instruct, vLLM Metal 0.34.0, XGrammar 0.2.8, `qwen3_json` tools and the `none` reasoning parser.
That evidence covers the recorded structured-output/client-tool scenarios. Live built-in-tool, reasoning-parser,
slow-consumer, cancellation and engine-failure qualification is provided by the
[native qualification runner and captures](../agentic-server-native/tests/cassettes/README.md).
The recorded CUDA profile uses Qwen3-0.6B at a pinned revision and the Python engine at the
`f2f9edcac` revision recorded in its manifest,
`qwen3_json`/`qwen3` native parsers, and an HTTP comparison using Python's `hermes`/`qwen3` parsers.
It records JSON/SSE reasoning, stored continuation, client tool results and gateway-owned search, and checks
abort dispatch, quiescence after disconnect, concurrent progress, and owned-process cleanup after engine failure.
The single-engine protocol provides no abort acknowledgement; the runner does not treat dispatch as one.

The executor awaits client delivery before polling another native event and adds
no queue. Its event and retained-response limits apply to the shared pipeline.
The pinned upstream engine client uses an internal unbounded output queue, so
those limits do not establish an end-to-end memory bound under slow consumers.
The queue fix belongs upstream in vLLM; see the [dependency and acceptance checks](../../docs/design/shared-responses-library.md#current-control-semantics).
Direct admission and event polling use the
existing idle timeout, not a total turn deadline; the gateway does not retry failed native inference automatically.

## Serving metadata

The direct adapter preserves request `cache_salt`, `session_id`, and native `priority`
when constructing the shared frontend `ChatRequest`. Lower vLLM priorities schedule
earlier; enable priority scheduling in the engine. The gateway's optional lifecycle
policy negates its generated score when `serving_hints_backend = "vllm"`, while caller
priorities remain unchanged. These scheduling fields alone do not provide KV retention. With
`vllm_kv_hints`, the adapter attaches the generated retention envelope to the shared
frontend’s prepared text request before EngineCore submission, retaining its
existing renderer and output processor. The engine must implement the matching
KV-hints protocol and retention executor. See
[serving hints](../../docs/guides/serving-hints.md).

### Per-tool retention scheduler

The [lifecycle policy](../../docs/guides/serving-hints.md#per-tool-history) combines
the initial hold with a refinement based on observed function waits. Keep
`serving_hint_policy = "lifecycle"` and `serving_hints_backend = "vllm_kv_hints"`.
Without `AGENTIC_RETENTION_SOCKET` the initial hold remains in effect.

The optional scheduler extension uses the pinned vLLM revision `1d73d5fae37d0b126365d1712760407f6f23d809`.
The Python extension uses its scheduler and allocator internals. Use one
local Unix engine with async scheduling and prefix caching. Set these variables
in the native gateway process, starting in the repository root.

```bash
export PYTHONPATH="$PWD/crates/agentic-vllm/python${PYTHONPATH:+:$PYTHONPATH}"
export AGENTIC_RETENTION_SOCKET="$(mktemp -d)/update.sock"
```

Append `"--async-scheduling", "--scheduler-cls", "agentic_tool_retention.ToolRetentionScheduler"`
to the model's `engine_args`. Use a fresh socket path per engine in a directory
owned by the engine user with mode 0700. The engine and gateway must share the
path. An existing socket prevents a second engine from taking over.

The adapter uses the parsed function name to look up prior waits. It leaves
tool parameters and argument deltas unchanged. On successful completion it sends
at most one small nonblocking datagram with the private attempt ID and bounded
priority and TTL. The scheduler keeps a bounded snapshot of the completed
request's eligible blocks. It drains updates on the scheduler thread before
allocation, subtracts elapsed time and revises only the same session's live
hold on a contiguous prefix. It never reserves a block or waits for the model.
Idle periods can delay processing until the next scheduling step. The extension
tracks up to 64 completed attempts and 16,384 eligible blocks per attempt.

Run the allocator tests with the pinned vLLM interpreter in
`crates/agentic-vllm/python` using `python -m unittest -v test_tool_retention`.
