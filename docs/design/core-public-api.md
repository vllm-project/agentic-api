# Design: `agentic-server-core` Public API

> Status: Historical implementation proposal; current entry points are summarized below.
> References: [ADR-03](../adr/ADR-03_gateway_integration.md), [Issue #42](https://github.com/vllm-project/agentic-api/issues/42), [Praxis #354](https://github.com/praxis-proxy/praxis/issues/354)
> Owner: @ashwing (tool dispatch, loop control, streaming tee) + @maralbahari (base loop, store integration)

---

> Transport update (PR #540): the historical `call_inference` API below is no longer public.
> Typed execution uses internal `send_request`, `fetch_response_json`, and `response_lines` functions;
> callers pass explicit headers and configured limits. See [current architecture](https://github.com/vllm-project/agentic-api/blob/main/ARCHITECTURE.md)
> and [timeout policy](../guides/configuration.md#typed-upstream-timeouts). The PR #46 examples below
> describe the original design rather than the current transport API.
>
> API update (#549): `rehydrate_conversation` and `rehydrate_in_session` are now one `executor::rehydrate(request,
> exec, session)`, and `ResponseAccumulator::{new, from_stream, from_sse_lines}` are removed; `decode_upstream`
> decodes a complete upstream body. `executor::execute` is removed; run a turn with
> `ExecuteRequest::new(request, exec).run()`. The PR #46 sections below keep their original names.

## Current implementation

The phase plan and example traits below preserve the original proposal. They are not the current public interface.
Use these existing owners when embedding the library:

| Operation | Current owner |
| --- | --- |
| Construct shared services | `ExecutionContext::from_config`; inject direct inference with `with_direct_inference` |
| Run a Responses turn | `ExecuteRequest::new(request, exec).run()`; HTTP uses `run_http` for admission and background jobs |
| Split hydration and persistence | `rehydrate`, `upstream_request`, `decode_upstream`, and `commit` |
| Continue a retained session | `ResponseSession`, `ResponseSessionGroup`, and retained-response APIs |
| Normalize and execute tools | `ToolDeclaration`, `ToolHandler`, `GatewayExecutor`, and `ToolRegistry` |
| Ingest and deliver Responses events | `RoundIngestion`/`ResponseAccumulator`, then `StreamRelay`/`GatewayStreamAccumulator` |
| Access persisted resources | `ConversationHandler`, `ResponseHandler`, and `FileHandler` |

HTTP and direct vLLM share the Responses executor. The old `ToolContext`, `StreamTee`, and proposed provider traits
below were not adopted as public extension points. See the maintained
[architecture](https://github.com/vllm-project/agentic-api/blob/main/ARCHITECTURE.md),
[tool framework](tool-framework.md), and [inference contracts](shared-responses-library.md).

## Foundation: PR #46

[PR #46](https://github.com/vllm-project/agentic-api/pull/46) by @maralbahari implements the base executor loop for text-only stateful conversations:

| Function | File | What it does |
|----------|------|--------------|
| `execute()` | `executor/engine.rs` | Entry point — rehydrate → infer → persist |
| `rehydrate_conversation()` | `executor/engine.rs` | Load history from store, build enriched request |
| `call_inference()` | `executor/engine.rs` | Returns `impl Stream` of SSE lines (sync fn, not async — stream is lazy) |
| `persist_response()` | `executor/engine.rs` | Save response + items to store (takes handlers as explicit params) |
| `ResponseAccumulator` | `executor/accumulator.rs` | SSE state machine — collects stream into ResponsePayload |
| `ExecutionContext` | `executor/request.rs` | Runtime deps: handlers, HTTP client, LLM URL |
| `RequestContext` | `executor/request.rs` | Per-turn state: original + enriched request, IDs |

This design builds on top of PR #46 — it does not duplicate or replace that work.

---

## What This Design Adds

The base loop handles text messages. This design extends it with:

1. **Tool dispatch** — detect function_call items in output, execute via traits, loop back
2. **Loop control** — `LoopDecision` enum driving re-entry with iteration limits
3. **Streaming tee** — forward SSE to client in real-time while accumulating for tool detection
4. **Extended SSE events** — function_call, reasoning, file_search, web_search event types
5. **Tool executor traits** — MCP, web_search, vector_store as pluggable implementations
6. **Context compaction** — standalone and threshold-driven canonical item-history replacement

### Responses compaction extension

The executor exposes `compact_response()` alongside the normal `ExecuteRequest` path. Both standalone
`POST /v1/responses/compact` requests and automatic `context_management` use the same inference-backed summary
service. Public compaction items remain protocol types in stored or replayed item history; the upstream adapter renders
the latest canonical window as retained user messages plus an assistant summary because vLLM does not accept the
public `compaction` item type.

Automatic compaction runs after rehydration and is re-evaluated before every inference round, including rounds after
gateway-managed tool output. Its threshold therefore applies to the current resolved model-facing history, not only
the newest client input. Every summary call's usage is added to the final answer usage. The `context_management`
configuration is executor-only and is not forwarded to the upstream inference server.

---

## Implementation Phases

Each phase = one PR with tests. Phases are ordered by dependency.

### Phase 1: SSE Event Normalizer Module (lands on main — no PR #46 dependency)

**PR scope:** New `events/` module in `agentic-server-core` — separate from executor, no dependency on PR #46.

Per @maralbahari's feedback ([PR #46 discussion](https://github.com/vllm-project/agentic-api/pull/46#discussion_r3352104210)): the SSE event handling should be a **separate core module** to avoid bloating the accumulator. Design draws from PydanticAI's `StreamedResponse._process_event()`.

```
crates/agentic-server-core/src/
  events/
    mod.rs          // pub mod normalize; pub mod types;
    types.rs        // SSEEventType (28+ variants) + typed EventPayload enum
    normalize.rs    // normalize_sse_line(&str) -> EventFrame { event_type, payload }
```

- `EventFrame { event_type: SSEEventType, payload: EventPayload }` — typed output from raw SSE
- `normalize_sse_line()` — zero-copy where possible, maps `data: {...}` to typed frame
- Expanded `SSEEventType` covering all Responses API events
- Unit tests verifying correct parsing of function_call, reasoning, and tool-call events

```rust
pub enum SSEEventType {
    ResponseCreated,
    ResponseInProgress,
    ResponseOutputItemAdded,
    ResponseOutputItemDone,         // detect completed tool calls
    ResponseOutputTextDelta,
    ResponseOutputTextDone,
    FunctionCallArgumentsDelta,     // streaming function args
    FunctionCallArgumentsDone,      // complete function call
    ContentPartAdded,
    ContentPartDone,
    ReasoningSummaryTextDelta,
    ReasoningSummaryTextDone,
    ResponseCompleted,
    ResponseFailed,
    ResponseIncomplete,
    // Built-in tool events
    FileSearchCallSearching,
    FileSearchCallCompleted,
    WebSearchCallSearching,
    WebSearchCallCompleted,
    // Catch-all
    Other,
}
```

Once PR #46 merges, a follow-up PR refactors the accumulator to consume `EventFrame` instead of doing inline JSON parsing.

**Size:** ~300 lines | **Blocked by:** nothing (lands on main) | **Target:** 3rd merged PR

---

### Phase 2: Loop Control + Tool Dispatch (depends on PR #46)

**PR scope:** `executor/dispatch.rs`, `executor/tool_context.rs`, extend `engine.rs`.

Core contribution — the agentic loop re-entry mechanism:

```rust
pub enum LoopDecision {
    Continue(Vec<InputItem>),   // tool results to append, re-enter inference
    Done,                       // no tool calls, response is final
    Incomplete(String),         // max iterations or unrecoverable failure
}

pub async fn dispatch_tools(
    output: &[OutputItem],
    tool_ctx: &ToolContext,
    iteration: usize,
) -> ExecutorResult<LoopDecision>

/// Initially non-streaming only (returns Left). Streaming support added in Phase 3.
pub async fn execute_loop(
    request: RequestPayload,
    exec_ctx: Arc<ExecutionContext>,
    tool_ctx: &ToolContext,
) -> ExecutorResult<ResponsePayload>
```

`execute_loop` wraps PR #46's functions in a tool-dispatch loop:
1. Rehydrate (delegates to PR #46's `rehydrate_conversation`)
2. Call inference (delegates to PR #46's `call_inference` — returns stream lazily)
3. Accumulate response (via `ResponseAccumulator::from_stream`)
4. Check output for `OutputItem::FunctionCall` → `dispatch_tools` → loop or done
5. Persist final response (delegates to PR #46's `persist_response` with explicit handlers)

**Phase 2 is non-streaming only.** The tool loop inspects the full accumulated response before deciding. Streaming + tool dispatch (forwarding events to client while detecting tool calls) requires Phase 3's tee pattern.

`ToolContext` holds optional executor references:

```rust
pub struct ToolContext {
    pub mcp_executor: Option<Arc<dyn McpToolExecutor>>,
    pub web_search: Option<Arc<dyn WebSearchProvider>>,
    pub vector_store: Option<Arc<dyn VectorStoreClient>>,
    pub max_iterations: usize,
}
```

**Size:** ~400 lines | **Blocked by:** PR #46 merge | **Target:** first feature PR (Phase 2 of committer track)

---

### Phase 3: Streaming Tee (depends on PR #46)

**PR scope:** `executor/stream_tee.rs`, refactor `run_stream` path.

PR #46's streaming path accumulates everything before emitting to client. This replaces it with a tee:

```rust
pub struct StreamTee {
    client_tx: mpsc::Sender<String>,     // forward to client
    accumulator: ResponseAccumulator,     // detect tool calls
}

impl StreamTee {
    pub fn split(
        raw_stream: impl Stream<Item = Result<String, ExecutorError>>,
        conversation_id: Option<&str>,
    ) -> (BoxStream, impl Future<Output = ResponsePayload>)
}
```

Returns two handles:
- `BoxStream` — yields SSE events to client in real-time
- `Future<ResponsePayload>` — resolves when stream completes, contains accumulated output for tool detection

This enables the real-time streaming requirement from ADR-01 §3 — events should reach the client as they arrive, interleaved with the tool loop, rather than buffered until completion.

**Size:** ~300 lines | **Blocked by:** PR #46 merge | **Target:** feature PR

---

### Phase 4: Tool Executor Traits + Mock Implementations (depends on Phase 2)

**PR scope:** `tools/` module.

```rust
// Native async traits (Rust 1.75+, no #[async_trait] boxing needed)
pub trait McpToolExecutor: Send + Sync {
    fn execute(
        &self,
        tool_name: &str,
        arguments: &Value,
        server_config: &Value,
    ) -> impl Future<Output = Result<Value, ExecutorError>> + Send;
}

pub trait WebSearchProvider: Send + Sync {
    /// context_size: "low" | "medium" | "high" — controls result verbosity
    fn search(
        &self,
        query: &str,
        context_size: &str,
    ) -> impl Future<Output = Result<Value, ExecutorError>> + Send;
}

pub trait VectorStoreClient: Send + Sync {
    fn search(
        &self,
        store_id: &str,
        query: &str,
        max_results: u32,
    ) -> impl Future<Output = Result<Vec<Value>, ExecutorError>> + Send;
}
```

This PR includes mock implementations for integration testing (in-memory tool executors that return canned responses). Real implementations (MCP client, Brave search, Qdrant) come in later PRs.

**Note:** The dispatch layer routes by tool type: function calls → `McpToolExecutor`, file_search → `VectorStoreClient` (@franciscojavierarceo's OGX integration, PR #34), web_search → `WebSearchProvider`.

**Size:** ~500 lines | **Blocked by:** Phase 2 | **Target:** feature PR

---

## Design Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| D1 | `ToolContext` separate from `ExecutionContext` | Keeps PR #46's struct focused on inference; tool deps are additive |
| D2 | `LoopDecision` carries tool results directly | Avoids mutating shared state between dispatch and re-entry |
| D3 | Streaming tee as separate module, not refactor of accumulator | Preserves PR #46's non-streaming path unchanged |
| D4 | Traits for tool executors, not concrete types | Enables OGX (PR #34), mock testing, and future providers |
| D5 | Phase 1 lands on main independently of PR #46 | Separate `events/` module has no executor dependency — unblocks Phase 2 while #46 is still in review |
| D6 | Tool traits compatible with OGX (PR #34) | OGX is one backend behind the trait interface — doesn't constrain the dispatch API |

---

## Praxis Filter Mapping

How the complete pipeline maps to @leseb's proposed filter chain:

| # | Praxis Filter | Core Function | Phase | Owner |
|---|---------------|---------------|-------|-------|
| 0 | `request_validate` | `validate_request()` | Future | — |
| 1 | `response_store` (init) | `init_store()` | Future | — |
| 2 | `rehydrate` | `rehydrate_conversation()` | PR #46 | @maralbahari |
| 3 | `file_resolve` | `resolve_files()` | Future | @franciscojavierarceo |
| 4 | `tool_parse` | `parse_tools()` | Future | @franciscojavierarceo |
| 5 | `responses_proxy` | `call_inference()` | PR #46 | @maralbahari |
| 5.5 | `event_normalize` | `normalize_sse_line()` | Phase 1 | @ashwing |
| 6 | `stream_events` | `transform_stream()` / tee | Phase 3 | @ashwing |
| 7 | `tool_dispatch` | `dispatch_tools()` | Phase 2 | @ashwing |
| 8 | `mcp_tool` | `McpToolExecutor::execute()` | Phase 4 | @ashwing |
| 9 | `web_search` | `WebSearchProvider::search()` | Phase 4 | @franciscojavierarceo |
| 10 | `file_search` | `VectorStoreClient::search()` | Phase 4 | @franciscojavierarceo |
| 11 | `compact` | `compact_response()` / automatic context management | Implemented | — |
| 12 | `reasoning` | `summarize_reasoning()` | Future | — |
| 13 | `response_store` (resp) | `persist_response()` | PR #46 | @maralbahari |

---

## Open Questions

1. **`execute_loop` vs refactoring `execute`:** Should the loop wrapper be a new function or replace PR #46's `execute()`? Pending maralbahari's response on PR #46 review.
2. **Streaming tee ownership model:** `Arc<Mutex<>>` vs channel-based accumulation. Will prototype both in Phase 3 PR.
3. **ResponseStore trait unification:** PR #33 has separate `ConversationStore` + `ResponseStore`. Keep separate or unify? Defer until Phase 4 when we need to abstract over them.
