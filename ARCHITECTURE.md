# Architecture

This document explains how `agentic-api` is put together: the crate boundaries, the
request lifecycle, and where to make a change for common contribution tasks. It
assumes you've read the crate overview in [AGENTS.md](AGENTS.md) and complements it —
AGENTS.md covers tooling and conventions, this document covers the mental model.

Background on *why* the system is shaped this way lives in the ADRs
([ADR-01](docs/adr/ADR-01_core.md), [ADR-02](docs/adr/ADR-02_response_store.md),
[ADR-03](docs/adr/ADR-03_gateway_integration.md)) and the design docs under
`docs/design/`. Those documents record proposals and drift over time; this document
describes the code as it exists today and will be kept current as the code moves.
Where a design doc's "as-built" notes and the code agree, this document just states
the outcome.

## Workspace layout

```
agentic-api/
  crates/
    agentic-server-core/   # "agentic_core" — pure Rust orchestration library
    agentic-server/        # axum HTTP/WS gateway + the `agentic` CLI launcher
    agentic-llm-d/         # split-execution state backend for the llm-d coordinator
    agentic-praxis/        # placeholder: future Praxis gateway adapter
    agentic-vllm/          # unpublished direct inference adapter for vLLM EngineCore
    agentic-server-native/ # unpublished gateway composition with a managed engine
    agentic-cli-docs/      # unpublished generator for the Rust CLI reference
```

- **`agentic-server-core`** (library crate name `agentic_core`) is where all domain
  logic lives: request/response types, SSE parsing, the agentic loop, tool framework,
  and the storage layer. It has no HTTP framework dependency.
- **`agentic-server`** is a thin transport layer: an axum binary that parses HTTP/WS,
  calls into `agentic_core`, and streams the result back. It also happens to host a
  second, unrelated binary — a CLI launcher (`agentic`) that spawns the gateway and a
  coding harness (Codex/Claude Code) as subprocesses for local use.
- **`agentic-llm-d`** is a separate axum backend for the llm-d coordinator, which runs
  inference itself. Its [router](crates/agentic-llm-d/src/lib.rs) exposes
  `/v1alpha/responses/hydrate` and `/v1alpha/responses/persist`, plus health/readiness
  probes. It uses `agentic_core` for state services and does not proxy or call a model.
- **`agentic-praxis`** is currently a placeholder. Per ADR-03, the intent is for it to
  wrap each `agentic-server-core` public function as an `HttpFilter` so Praxis can
  compose the agentic loop declaratively instead of going through `agentic-server`'s
  axum router. Nothing is implemented there yet.

The dependency direction is one-way: `agentic-server` and `agentic-llm-d` depend on
`agentic-server-core`, never the reverse. `agentic-server-core` has no axum dependency;
client-facing HTTP/WS transport belongs to the adapter crates, while upstream HTTP/SSE
I/O lives in core inference transport.

Core reuses `events::EventFrame` for HTTP and direct inference. The injected
`executor::inference::direct::DirectInferenceBackend` consumes the existing
`UpstreamRequest` projection and returns normalized events. `agentic-vllm` implements
that boundary using shared vLLM model preparation and EngineCore communication;
core and the existing server do not depend on this unpublished integration crate.
The unpublished `agentic-server-native` composes both libraries and owns a managed headless engine.
The CLI selects it without `--upstream`, loading startup model settings from `model.config`.
Native startup intersects configured `ModelCapabilities` with the adapter's supported profile before building
gateway state, so catalog display and shared request admission use the same restrictions.
Distributed contracts remain proposed in the
[shared inference and session contracts](docs/design/shared-responses-library.md).

## Request flow at a glance

```
Client ──HTTP/WS──▶ agentic-server (handler/*)
                        │
                        ▼
              agentic_core::executor::ExecuteRequest::run()
                        │
          ┌─────────────┼──────────────────────────┐
          ▼             ▼                           ▼
     rehydrate()   upstream call(s) + tool loop   persist()
   (storage read)  (vLLM, gateway tool execution)  (storage write)
                        │
                        ▼
                 SSE / JSON back to client
```

Persistence uses `sqlx` against a driver-agnostic `Any` pool backed by SQLite or
Postgres (`storage::pool`). The HTTP inference backend targets an upstream's stateless
Responses API. The direct backend prepares input through the shared vLLM Rust frontend
and calls EngineCore without an inference HTTP hop. Both use the same orchestration
and response assembly; vLLM owns model preparation and generation.

One Responses turn may contain several inference rounds, but it is exposed and
persisted as one response. The single-agent path is:

```
rehydrate history
      │
      ▼
create AgentPipeline + prepare tool-search state
      │
      ▼
build EngineOrchestration (ToolRegistry + response budget)
      │
      ▼
┌─▶ optional compaction ─▶ one upstream inference round
│                              │
│                              ▼
│                    AgentPipeline ingests JSON or SSE
│                    and relays public stream events
│                              │
│                              ▼
│                    resolve calls by ownership
│                       │               │
│                       │               └─ client-owned calls stay unresolved
│                       ▼
│             GatewayScheduler plans and executes calls
│             with bounded fan-out and ordered results/events
│                       │
│                       ▼
│                  classify_round
│              │            │             │
│              │            │             └─ client/incomplete/done: finalize
│              │            └─ append calls/results to continuation input
└──────────────┘  (`Continue`, at most 10 rounds)
      │
      ▼
finalize one public response + persist one turn
```

A mixed round may contain both ownership classes. Gateway-owned calls still execute
and are recorded, while the response returns the unresolved client-owned calls for the
client to resolve. Streaming uses the same round loop and projects it through one
continuous SSE lifecycle. With `multi_agent.enabled: true`, a response-level coordinator
schedules separate agent contexts through the same inference, tool, and delivery
boundaries; see [HTTP multi-agent execution](#http-multi-agent-execution).

## `agentic-server` — the transport layer

### Two binaries sharing one library

The crate produces a library plus two independent binaries. `src/lib.rs` exports
`agentic_cli`, `agentic_harness`, `agentic_output`, `agentic_process`, `app`, `auth`,
`handler`, `model_capabilities`, and `rate_limit`. On top of that:

| Binary | Entry point | Uses |
|---|---|---|
| `agentic-server` (the gateway) | `src/main.rs` | `app`, `auth`, `handler`, `model_capabilities`, `rate_limit`, plus shared `server.rs` and `startup/` configuration |
| `agentic` (the CLI launcher) | `src/bin/agentic.rs` | `agentic_cli`, `agentic_harness`, `agentic_output`, `agentic_process`, `model_capabilities` |

These are two unrelated concerns bundled in one crate. If you're working on request
handling, ignore `agentic_cli*`/`agentic_harness.rs`/`agentic_output.rs`/
`agentic_process.rs` entirely — they're the launcher that spawns the gateway binary and
a coding harness (Codex or Claude Code) as subprocesses for local, single-command use
(`agentic serve <model>`), and never touch the request path.

`model_capabilities.rs` is the one deliberate exception: it owns the Codex catalog
representation shared by the gateway and launcher. Core's `types/model_capabilities.rs`
owns `ModelOverride`, `ModelCapabilities`, and their validated settings. Its immutable override table is
shared through `Arc`, so cloning transport configuration does not copy every model entry. The gateway
uses the same configured values for the catalog and Responses admission; the launcher
parses the catalog through `CodexCatalogCapabilities` before writing an isolated Codex home.
Catalog display defaults do not become admission limits.

### `app.rs`, `server.rs`, `main.rs`

- **`app.rs`** (library) builds the router: `AppState` (the per-request-shared state:
  `exec_ctx: Arc<ExecutionContext>`, proxy state, readiness/websocket trackers, config)
  and `build_router_with_auth(state, server_config, authenticator)`, which wires every
  route and layers [request admission](#request-admission-authentication-then-rate-limits)
  onto the protected ones: optional OIDC auth (`auth::require_oidc`), then optional rate
  limiting (`rate_limit::enforce_rate_limit`).
- **`server.rs`** (library) owns process lifecycle: `build_state` (constructs
  `ExecutionContext::from_config`, i.e. where the DB pool actually gets created),
  `serve_gateway`/`serve_gateway_until_signal` (bind, serve, graceful shutdown with a
  bounded drain; the shutdown signal also stops background admission and jobs, and the
  drain waits for each job to record its row `failed`), and `run`/`run_with_llm` (standalone mode, optionally spawning a vLLM
  subprocess). It serves with `into_make_service_with_connect_info::<SocketAddr>()`, so
  middleware can read each connection's peer address.
- **`main.rs`** calls the shared `startup::main` entry point. `startup/` owns the `clap` CLI and
  flags/env/`config.toml` resolution. The native composition binary supplies its startup runner;
  the published server does not depend on the native integration crate.
- **`startup/server_settings.rs`** resolves the gateway admission settings from
  the `[server]` table: the request body size ceiling (`resolve_max_request_body_size`)
  and the per-caller rate limit (`resolve_rate_limit`, which returns `None` when no rate
  is set and rejects a burst without a rate). Each setting resolves as CLI argument >
  environment variable > configuration file > default, and an explicit CLI argument
  skips the lower sources, so a malformed inherited environment value cannot block
  startup. `generated_server_file_config` records the same environment variables when
  `startup/` generates a configuration file.

### HTTP handlers (`handler/http/`)

| Route | Handler | File |
|---|---|---|
| `POST /v1/responses` | `responses` | `handler/http/responses.rs` |
| `GET /v1/responses/{response_id}` | `retrieve_response` | `handler/http/responses.rs` |
| `DELETE /v1/responses/{response_id}` | `delete_response` | `handler/http/responses.rs` |
| `POST /v1/responses/{response_id}/cancel` | `cancel_response` | `handler/http/responses.rs` |
| `GET /v1/responses/{response_id}/input_items` | `list_input_items` | `handler/http/responses.rs` |
| `POST /v1/responses/compact` | `compact_response` | `handler/http/responses.rs` |
| `POST /v1/conversations` | `create_conversation` | `handler/http/conversations.rs` |
| `GET/POST/DELETE /v1/conversations/{id}` | Conversation CRUD | `handler/http/conversations.rs` |
| `POST/GET /v1/conversations/{id}/items` | Batch append and ordered listing | `handler/http/conversation_items.rs` |
| `GET/DELETE /v1/conversations/{id}/items/{item_id}` | Item retrieval and removal | `handler/http/conversation_items.rs` |
| `POST /v1/messages` | `messages` | `handler/http/messages.rs` |
| `POST /v1/messages/count_tokens` | `count_tokens` | `handler/http/messages.rs` |
| `GET /v1/models` | `models` | `handler/http/models.rs` |
| `GET /v1/models/{model}` | `retrieve_model` | `handler/http/models.rs` |
| `POST /v1/chat/completions` · `POST /v1/completions` | `chat_completions` · `completions` | `handler/http/chat_completions.rs` |
| `POST /v1/embeddings` | `embeddings` | `handler/http/embeddings.rs` |
| `POST /v1/audio/transcriptions` · `POST /v1/audio/translations` | `transcriptions` · `translations` | `handler/http/audio.rs` |
| `POST/GET /v1/files` | Upload and list files | `handler/http/file_search.rs` |
| `GET/DELETE /v1/files/{file_id}` · `GET /v1/files/{file_id}/content` | File metadata, deletion, and permitted content downloads | `handler/http/file_search.rs` |
| `POST/GET /v1/vector_stores` · `GET/DELETE /v1/vector_stores/{store_id}` | Vector-store CRUD | `handler/http/file_search.rs` |
| `POST/GET /v1/vector_stores/{store_id}/files` · `GET/DELETE /v1/vector_stores/{store_id}/files/{file_id}` | Attachments | `handler/http/file_search.rs` |
| `POST /v1/vector_stores/{store_id}/search` | Search indexed files | `handler/http/file_search.rs` |
| `GET /health` | `health` | `handler/http/models.rs` |
| `GET /ready` | `ready` | `handler/http/models.rs` |

The HTTP Responses handler parses a typed `RequestPayload` and always builds an
`ExecuteRequest` against `state.exec_ctx`. Both `store: true` and `store: false`
requests use input normalization, tool normalization, validation, and the tool loop.
Unmodeled top-level provider parameters, such as `chat_template_kwargs` and `top_k`,
are retained in `RequestPayload::extra` and borrowed by `UpstreamRequest` for forwarding
on each inference round. Known fields keep their typed validation and conversion;
gateway state controls and WebSocket event metadata are not provider extensions.
Extensions that conflict with rehydration or response assembly (vLLM's
`previous_input_messages` and `enable_response_messages`) are rejected from
`extra` by `validate_modeled_extensions()` instead of being forwarded.
`RequestPayload::ensure_supported_parameters()` checks explicit `[models]`
capabilities for the current request's exact model ID before history lookup or
inference, returning typed `UnsupportedParameterError` variants. The same check
runs at core admission, WebSocket preflight, and summary inference. Embedded and
split execution receive capabilities through core `Config` and `ExecutionContext`.
The native adapter supplies text-only input, disabled logprobs and cache controls/retention, and the supported
service tiers through this existing table; operator sampling and reasoning restrictions remain effective.
The deployment cache-options default applies when the selected model has no override.
WebSocket policy rejection precedes checkpoint acquisition, preserving the parent
for retry. Unknown effort/tier values and a malformed `top_logprobs` or penalty fail decoding
instead and follow the existing parse-error checkpoint cleanup.

`reasoning.effort`, `service_tier`, `top_logprobs`, and the presence and frequency penalties are modeled request fields.
`top_logprobs` preserves omission, explicit null, and signed integers through the
upstream conversion; its numerical limits remain upstream-owned. Direct Rust
construction must not place it in `extra`, which would bypass typed validation or
serialize duplicate keys. Actual response tiers and stored response snapshots retain
their existing string representation.

With `store: false` and no state IDs, execution does not rehydrate stored history or
persist the turn. Clients supply the complete item history in `input`, including
prior output items and tool call outputs. `previous_response_id` still loads an
available stored parent; `store: false` prevents the new response from being stored.
An explicit `conversation` loads its stored history, but `store: false` does not
append the new input/output items or store the response.

`UpstreamRequest` carries `store:false` whenever gateway storage is disabled.
Typed admission still rejects unsupported body shapes. Provider reasoning context
and opaque-state compatibility require coordinated backend work, tracked in
[#444](https://github.com/vllm-project/agentic-api/issues/444).

HTTP execution supplies request-scoped headers through `with_upstream_headers`, using
the proxy's existing end-to-end filter and authentication fallback. These headers
travel through every inference and compaction round, without entering stored state.
`run_http` polls the same stream-owned producer until the first client frame, allowing
initial upstream failures to retain their HTTP status and processed response headers.
Later failures remain SSE events. Embedded `run` callers keep lazy stream startup.

For a locally executed Messages turn, the handler passes the admitted request to
`MessagesRequestContext::execute`. Core prepares the request-scoped registry, then selects the JSON
or SSE loop. Pass-through requests reach the upstream through `agentic_core::proxy`.

### WebSocket transport (`handler/websocket/`)

`GET /v1/responses` upgrades to a WebSocket. Structurally this is not a one-shot
handler like the HTTP routes — `responses_ws_loop` is a long-lived session loop that
decodes typed create, injection, and steering messages and uses `ExecuteRequest::prepare_retained()`
to drive the same inference/tool loop and persistence APIs as HTTP. Requests with distinct
`stream_id` values run concurrently, while requests in the same lane remain FIFO;
requests without a `stream_id` share a default FIFO lane. The session admits at most
64 active or queued requests and 12 MiB of aggregate request data. WebSocket sessions
force `stream: true` and honor the requested `store` value. Because axum's built-in graceful shutdown
doesn't wait for upgraded connections, `AppState` carries a separate
`WebSocketTracker` so shutdown can drain in-flight sessions. `connection.rs` owns socket
reading, writing, and shutdown; `multiplexer.rs` owns bounded create admission and lane FIFO;
`control.rs` owns retained response routes and bounded task lifetimes. Its private
`control/injection.rs` handles live client tool outputs; `control/steering.rs` owns
accepted-batch lifecycle, pending outcomes, and successor handoff. Its private
`steering/admission.rs` decodes and resolves submissions, validates eligibility,
reserves capacity, and delivers acceptance or rejection against the same route state.
Lane advancement and automatic scheduling return `Result<(), WsError>`; successful idle scheduling is
`Ok(())`. The socket loop owns the disconnect decision and logs scheduling or task-join failures.
An automatic admission failure closes the unprepared target before its deferred cleanup runs.

Generating creates prepare the existing executor before starting a gated retained
owner. `PreparedRetainedResponse::start_gated()` allocates the response task;
the connection registers its route and relay before `ResponseRunOwner::activate()`
releases execution. The owner's `ResponseRunState` transitions from
`AwaitingRegistration` to `Running` to `Joined`. Ordinary core callers use
`PreparedRetainedResponse::start()` with `ResponseStartMode::Immediate`, which
creates no activation channel. Cancellation and joining remain separate operations.

`response.steer` targets a generating, single-agent response on the same
connection. The target supplies its lane; the steering envelope has no
`stream_id` or response settings. HTTP/SSE keeps ordinary Responses continuation
and exposes no steering operation. Multi-agent tool outputs use injection;
multi-agent steering is unsupported. Conversation-bound requests, compaction/context management,
unsupported client-call obligations, and non-generating prewarm targets are
outside the steering interface. Support is not inferred from a model-name prefix.

Validated `SteeringInput` wraps `ResponsesInput` and reuses its user messages and
text/image content types. Shared input types still represent files, but file execution is not supported
or qualified by this steering suite. `request.rs` checks original envelope/message fields
before shared decoding, while `SteeringInputEcho` retains bounded original JSON
for failed outcomes. This preserves rejected fields and explicit nulls that shared
message decoding can discard or normalize. Accepted input becomes ordinary user
`InputItem`s in the successor, not an output slot in the running response.
`ResponsesInput::into_canonical_items()` in `types/io/input/conversions.rs`
preserves submitted item variants; `normalized_model_input()` still runs at the
ordinary upstream request boundary.

The existing `SteeringTarget` owns `SteeringState` in `control.rs`. An optional
`SteeringBatch` groups its accepted queue, original-input echoes, and parent pin.
The state also owns an optional settings snapshot with a separate connection-level
12 MiB reservation, acquired even for unsteered targets. Periodic expiry and steering
admission release superseded snapshots only after observing a newer creation receipt
on the same lane; accepted batches keep theirs through commitment or failure. Settings
overflow disables steering for that target without cancelling the response. Closing
the state drops its settings reservation and transfers or drops the whole batch; terminal
paths do not clear its resources independently. Its admission
lifecycle is independent of the response task and terminal delivery:

| `SteeringPhase` | Meaning |
| --- | --- |
| `Running` | Parent execution is active; accepted updates wait for its safe completion boundary. |
| `Ready` | Parent execution has joined; continuation can be prepared when required client outputs are available. |
| `Reserved` | A validated successor owns the sealed batch; its publication decides commitment or failure. |
| `Closed` | Further admission is closed; retained input is released on commitment or returned through failed outcomes. |

Parent completion advances `Running` to `Ready`, so an eligible completed parent
can still accept steering. Fresh batch reservation advances `Ready` to `Reserved`;
publication or fenced failure closes it. Preparation checks the phase both before
and after its awaits. An automatic admission/preparation failure closes an
unreserved target before asynchronous cleanup can race another attempt. Delayed
completion callbacks cannot reopen a reserved or closed target. Route lookup also
checks for a newer published response in the same lane; another lane does not
supersede or consume the target's accepted input.

`SteeringQueue` in `executor/session/steering.rs`, re-exported by `session.rs`, owns
ordered accepted input and its byte reservations. A `ResponseCheckpointPin` retains the exact parent across failed
continuation attempts through the unified
`with_session(session, Option<&ResponseCheckpointPin>)`
API. Preparation copies canonical input without consuming admission; a consuming
`SteeringSuccessorReservation` checks the complete ordered batch again before
sealing it. A new admission during preparation invalidates that snapshot and
returns both owners for fresh preparation. Gated startup transfers the queue to
`SteeringSuccessorPublication`, which commits only with its exact sink's
`ResponseCreatedReceipt`, recorded after bounded enqueue and sequence commitment.
This proves publication to the relay queue, not peer receipt. Pre-creation failure
recovery requires cancelling and joining execution, then checking creation again.
`fail_before_creation()` releases the uncommitted canonical batch; the adapter
already owns the original inputs and IDs for failure delivery. Later failure after
creation cannot return or replay committed steering.

The retained sink's steering signal wakes `AgentPipeline` only at a safe item
boundary. The existing synchronous accumulator owns the completion proof described
below; the engine drains admitted gateway-executed tool batches before stopping
further inference. An intentional cut ends the parent as incomplete with reason
`steered`; natural completion can win. A completed client-executed call keeps the
ordinary completed parent and its required-output obligation.

The adapter uses the existing pending-call scanner to emit
`response.steer.pending` with function, custom, shell, and client tool-search output stubs. A matching same-lane
`response.create` supplies all required outputs without resending steering.
Pending stubs use the pinned parent's public tool declarations to distinguish custom and shell calls from their
normalized model-facing function representation. Namespaced functions retain their function obligation.
Rejected outputs preserve the queue and pinned parent for a corrected attempt;
partial rejected batches are not accumulated. Accepted updates are prepended in
order before the explicit create's input. That create uses its own settings and
defaults. Ordinary continuations that explicitly replace the tool list also select their own tool choice
or its default; a removed tool cannot retain the parent's forced selector. When no client output is required,
an automatic successor inherits the
immutable snapshot captured by `RequestPayload::continuation_settings()`, with
fresh execution budgets. The snapshot excludes canonical input and parent/conversation
routing. Active tool-search preparation restores this snapshot's tools from the public
effective catalog, including deferred definitions, rather than its private inference view.
Original configuration qualifies conversation and compaction restrictions
before those fields are removed.

Each target admits at most 32 steering inputs, with a 65-entry ordered outcome
queue and a shared 12 MiB connection budget for accepted raw input echoes and settings.
Settings are charged on first acceptance and refunded on successor publication or failure;
ordinary responses do not consume this budget. Unaccepted settings snapshots remain
bounded by the 128-route cap, inbound request ceiling, and route expiry. Only accepted
steering pins checkpoints beyond the session's ordinary latest-parent retention.
Overflow returns a routed `response.steer.failed` with `too_many_pending_steers`.
A separate 12 MiB allowance bounds failure echoes when the accepted-input budget is
full; outcome queue or failure-delivery exhaustion remains a transport overload.
`response.steer.accepted` acknowledges retained ownership, not application.
Typed accepted/pending/failed outcomes reuse `ResponseEventSink` and its sequence/flush barriers,
including after terminal delivery. Routes with accepted input remain retained;
unapplied input is disposed with the connection. Other lanes cannot consume it.
Superseded targets reject further steering rather than redirecting input.

WebSocket session admission allows multi-agent configuration with either `store` value,
including configuration inherited from a stored agent tree. The common multi-agent
validation still runs before and after restoring effective settings. Generating responses
register connection-local routes before their first event is relayed. Injection bypasses
create-lane FIFO and submits typed batches to the core `RunControl`; only the coordinator
validates call ownership and mutates agent histories.

`types/websocket.rs` owns the create/inject/steer client envelopes; create flattens the
shared `RequestPayload` and adds `generate` and `stream_id`. Injection accepts typed
function, shell, custom-tool, and discovery outputs. OpenAI duplex recordings establish
live function, shell, and discovery acceptance and preservation of custom outputs in
late rejections. Core validates output kind and call ownership. Live discovery reuses
the existing tool-search preparation and registry builder before the owning agent's next
round, preserving its inference-round budget.
Unknown and retained-completed targets return `response.inject.failed` with the documented
`response_not_found` and `response_already_completed` codes and unchanged typed input.
Malformed injection schema closes the connection after a generic validation error.
An already-resolved call instead returns `response.inject.failed` with `invalid_input`
and the submitted input, leaving the connection usable, as observed in the OpenAI capture.
Paired active recordings confirm atomic rejection of duplicate-within-batch and mixed
valid/unknown-call batches, successful valid-only resubmission, and live duplicate rejection.
Deterministic core and transport tests exercise the same decisions. A quiescent tree with pending client
calls completes and persists its checkpoint for continuation rather than waiting indefinitely
for socket input. Commands losing the finalization race return their input after commit.

The connection owns control and relay `JoinSet`s, at most 32 admitted controls with
12 MiB of aggregate serialized input, and 128 response routes. Completed routes expire
after 60 seconds or are evicted under capacity pressure; an admitted task pins its route
through acknowledgement relay. Control exhaustion closes the connection, with an overload
error when the bounded outbound queue can admit it. There is no overflow buffer.
`ResponseEventSink` retains the response's sequence owner and one-entry delivery queue
after execution. Accepted decisions enqueue acknowledgements through that same sink;
a typed flush barrier keeps terminal delivery ahead of the next create in its lane without
carrying dummy frame data or advancing the public sequence.
An independent socket writer drains the shared 64-entry queue with a ten-second send
deadline, so the reader never waits for a socket write. Failed acknowledgement delivery
is a transport failure, never an instruction to retry accepted input. Disconnect cancels
and joins response owners and admitted controls. Graceful shutdown drains ordinary active
creates and cancels live multi-agent runs, which could otherwise wait forever for new
client input after admission stops. Admitted acknowledgements retain their delivery leases.
Non-generating prewarm creates use local completion and apply continuation input through
the core's agent ownership validation before committing the updated tree, without inference.

OpenAI/gateway duplex recordings and deterministic tests cover injection workflows
and active edge cases. Steering has four categories recorded against both OpenAI and the gateway. The
[gateway WebSocket tests](crates/agentic-server/tests/responses_websocket_test.rs), including held built-in work,
required-output recovery, connection lifetime and successor publication failures, also compare the captured
causal contracts and replay recorded client workflows through real handlers with local model dependencies.
Those dependencies are explicitly synthetic: public duplex recordings do not contain upstream model HTTP
requests. A core executor companion replays captured interpreter work through the real tool supervisor with
a controlled provider. UUIDs, generated prose, token usage and model-dependent call counts are not parity keys.
Recorded gateway defects and probes that missed their prerequisites are classified separately; fixing the
gateway does not rewrite the original evidence. See the
[cassette recording guide](crates/agentic-server-core/tests/cassettes/README.md#mid-turn-steering-exploration).
Synthetic tests do not establish real-backend parity or load performance.
Full replay of independently recorded model and hosted-tool dependencies
and comparative resource measurements remain follow-up work; this implementation does
not advertise complete transport conformance.

Executor streams propagate downstream backpressure through a bounded event channel.
`[responses]` configures separate ceilings for upstream JSON bodies, upstream SSE
lines, retained response data, and client stream events. Wire ceilings default to
16 MiB each. Each request shares an 8 MiB retained-data budget across MCP discovery,
upstream rounds, and normalized gateway tool output. Ingestion charges logical retained
items rather than repeated SSE envelopes, so changing delta size does not change the
budget for the same output. These are logical limits, not total process memory bounds. MCP discovery participates in the same 16-permit
materialization window as gateway calls and is capped at 64 server declarations and
128 discovered tools per request.
The WebSocket transport queues only serialized, size-checked events, capped at the
configured `max_stream_event_bytes` including routing metadata, in its 64-entry outbound
queue. `handler/websocket/responses/event.rs` owns that envelope and its limit. The
executor receives the effective event ceiling after routing overhead and checks its
terminal event before persistence or session checkpoint publication. Local completion
validates both lifecycle events before persistence. A slow connection can retain up to
64 times the configured event ceiling in its outbound queue, in addition to executor
queues, parsed upstream payloads, and active response state. Authentication is
rechecked at request dispatch so queued work cannot start after identity expiry.
Errors are modeled by a dedicated `WsError` enum (`handler/websocket/error.rs`) rather
than reusing the HTTP JSON-error path, since some failure modes (a dead socket) must
not attempt to write a response.

### Opt-in core continuation sessions (`executor/session.rs`)

`session.rs` owns session-group admission and idle-slot lifecycle. Its private
`session/checkpoint.rs` owns checkpoints, pins, and continuation leases;
`session/steering.rs` owns accepted input, successor reservations, and publication.
The public types remain re-exported through `executor::session`.

Core callers can use `ExecuteRequest::with_session(session, pin)`, or pass `rehydrate` the session, to retain
response state without durable storage. The WebSocket multiplexer owns one
`ResponseSessionGroup` per connection and keeps one session per lane, including idle
lanes. No-session HTTP and split execution keep their existing behavior.

`pin: None` uses ordinary parent lookup. `Some(&ResponseCheckpointPin)` calls
`begin_pinned` with the exact owning session and `previous_response_id`, including
after a failed attempt has evicted the ordinary cache. Pinned attachment rejects
explicit conversation binding. `pin_response` shares the immutable latest checkpoint
and its existing byte reservation without occupying an execution slot. The pin
survives cache eviction but cannot reopen a closed session or retarget the parent.
Steering owns the pin through successor commitment or failure cleanup.

The connection retains at most 128 lanes (including the default lane), 32,768 items
and 16 MiB per checkpoint, and 32 MiB of aggregate serialized checkpoints. These are
retention ceilings, not measured process-memory bounds. New lanes receive an
immediate 429 once the lifetime lane limit is reached. Request-count and request-byte
overloads also return immediate 429 responses without mutating retained state, so
rejected work cannot invalidate an earlier accepted queued continuation. Ordinary
continuation validation errors execute in lane order and evict only a matching
referenced parent when routing is valid. Parent lookup happens when execution begins; accepted queues
do not reserve parent snapshots. Accepted steering separately retains its exact
parent pin and input across rejected matching continuations. Existing ordinary fork
and execution-failure eviction rules still apply. Disconnect aborts and joins
request tasks, waits for active leases to release pinned state, and drops the entire
connection group before the close handshake.

A `ResponseSession` owns one latest canonical checkpoint and one execution slot.
The executor pins a parent before inference and publishes completed or incomplete
state before exposing terminal completion. Failed continuations discard only a
referenced checkpoint owned by that session. Dropping the owner closes the session
and rejects late publication. Callers still cancel and join active work explicitly;
`wait_until_idle` waits for the execution lease to end, but does not cancel it.

`ResponseSessionGroup` allows independent serial members to find and pin each
other's latest checkpoints. Failed forks cannot evict the source member's state.
The group bounds lifetime member count, each checkpoint's items and serialized
bytes, and aggregate retained bytes. Shared parent references count once; replaced
parents still pinned by active work and prepared checkpoints awaiting persistence
remain charged until their last reference is released. Reservation happens before
durable writes, and failure or cancellation returns unused capacity. Replacement
requires room for both old and new snapshots until publication. These retention
budgets are not a bound on temporary allocations, execution copies or process
memory. Scheduling, FIFO queues and active-work limits remain caller concerns.

Response-scoped session history records reasoning, messages and calls in inference-round order,
then built-in call outputs. Public output is accumulated separately and is not
appended to retained history twice. Compaction replaces the canonical window while
preserving MCP discovery records needed for orchestration. Durable restoration
and replayed compaction input select the effective compacted window before validating current calls;
obsolete stored rows are not deleted or charged to that retained window.

For response-scoped session execution, `store: false` has no durable writes or
database fallback. A stored child of a transient parent persists the complete
canonical window without creating a row or dangling database reference for that
parent. Explicit `conversation_id` requests keep the existing durable Conversations
policy: only `store: true` appends through the conversation handler. Their session lease
still serializes execution without recording a second copy. Core commit supports
prewarming without inference; WebSocket `generate: false` uses that same session
rehydration and commit path.

### `handler/common.rs`

Transport helpers shared by the HTTP and WS handlers: body reading with a shared size
cap, generic JSON parsing, bearer-token extraction, SSE response wrapping, and
rendering an `ExecutorError` as a JSON error body.

### `auth.rs`

OIDC bearer-token authentication: discovery, JWKS fetch/cache/refresh, and the
`require_oidc` axum middleware layered onto protected routes in `app.rs`. The
WebSocket handler also reads the resulting `AuthenticatedPrincipal` extension directly,
to detect token expiry mid-session. `auth/api_key.rs` holds `require_api_key`, which
guards stored-response retrieval, deletion, input items, and cancellation, plus Conversations and their items
and Files/vector-store routes, when OIDC is off and `OPENAI_API_KEY` is set. These routes act on local storage
and never reach an upstream that would check the key. Direct inference applies the configured key guard to
all protected routes because it has no HTTP upstream to validate credentials.

### Request admission: authentication, then rate limits

`build_router_with_auth` applies `route_layer` to the protected routes twice. Axum runs
the layer added last first, so the rate-limit layer is added before the OIDC layer, and
every protected request is admitted in this order:

1. `auth::require_oidc` (when OIDC is configured) verifies the bearer token and inserts
   the `AuthenticatedPrincipal`, or rejects with 401 (503 if the identity provider is
   unavailable). In direct mode without OIDC, the configured API-key guard runs here instead.
2. `rate_limit::enforce_rate_limit` (when a rate is configured) charges the request to
   its caller's bucket, or rejects with 429.
3. Local storage routes also carry `auth::api_key::require_api_key` when OIDC is off and `OPENAI_API_KEY` is set:
   stored-response retrieval/deletion, `/input_items`, `/cancel`, Conversations and their items, and Files/vector stores.
4. The handler.

Authentication must come first because the limiter keys a bucket by the verified
principal whenever there is one. With OIDC, an unauthenticated request is rejected
before it can consume any caller's allowance.

`/health`, `/ready`, and the OpenAPI docs are public routes outside both layers. The
outermost `track_request` layer still records 401 and 429 responses in HTTP metrics.

### `rate_limit.rs`

Opt-in, per-process, in-memory rate limiting with one bucket per caller.

- **Algorithm.** `RateLimiter` implements GCRA, which is equivalent to a token bucket.
  Each bucket is a single theoretical arrival time in a `Mutex`-guarded map
  (`LimiterState::arrivals`). The critical section contains no `.await`.
- **Keys.** `RateLimitKey::for_caller` uses the OIDC principal (`issuer` + `subject`)
  when there is one. Otherwise it uses the connection's peer address from
  `ConnectInfo`, with IPv6 grouped by /64. That address is why `server.rs` serves with
  connect info.
- **What never chooses a bucket.** A bearer token or `x-api-key` the gateway does not
  verify, and forwarded-for headers. A client could vary them on every request.
- **Memory bound.** The key map holds at most `MAX_KEYS` callers. When it is full, idle
  buckets are swept at most once per `SWEEP_INTERVAL`. Callers beyond the cap share the
  `Overflow` bucket, which keeps memory bounded under key churn.
- **Rejections.** A rejection carries `retry-after`, `retry-after-ms`, and
  `x-ratelimit-*-requests` hints, all rounded up.
- **WebSocket.** The middleware charges the upgrade request. It also inserts a
  `RateLimitCharge` extension, which the Responses WebSocket handler uses to charge each
  `response.create` frame to the same bucket. A rejected frame is answered with an
  error event, and the connection stays open.

### `error_response.rs`

The single builder for errors the gateway raises itself rather than an upstream or the
executor: authentication failures (`auth.rs`) and rate limits (`rate_limit.rs`).
`GatewayError` carries the status, the OpenAI and Anthropic `error.type` values, and a
message. `ErrorFormat::for_path` picks the envelope: Messages routes answer in the
Anthropic format, with a generated `request_id` repeated in the `request-id` header;
every other route answers in the OpenAI format. Both envelopes are typed `Serialize`
structs, not ad hoc JSON. Callers add their own headers, such as `WWW-Authenticate` or
the retry hints. Executor errors keep going through `handler/common.rs`.

### Managed Agents sessions

`handler/http/agent_sessions` implements the conversation-only Agents Sessions transport.
Its private `request` module owns typed body decoding and field-error formatting shared by session, history-store
and memory routes; route handlers retain authentication, admission and delivery.
`ExecutionContext.agent_sessions` is the mode owner. It schedules independently owned
root-turn tasks with an owned `AgentRequestContext` containing the session, turn, and
agent identity. Each round converts the validated `AgentsRequestPayload` to a
`RequestPayload` and binds any history access to the admitted session. Both the
session ID and the access grant are internal and skipped during serialization.
`ExecuteRequest::run_agent_session` uses the shared preparation path.
`rehydrate_with_continuation` loads the session checkpoint through
`AgentSessionHandler::rehydrate` and applies the same input checks as Conversations.
`run_blocking` drives the shared tool registry, accumulator and relay.
`to_upstream_request` remains the single model-facing lowering boundary.
The shared `persist.rs` dispatches the session turn to its mode handler and `AgentStore`,
constructed and injected like `ResponseStore` and `ConversationStore`; an inference round's response ID
never becomes its storage address. The shared stream relay presents normalized events
with session and turn identifiers. There is no separate session SSE parser or output assembler.
The gateway stores a history function call next to its function call output before
the scheduler checks which calls still require client action. A client function
in the same turn continues to wait for its own output.

Agents uses two resource tables: `agent_sessions` and `agent_session_turns`, plus the shared
`items` table. Items retain the client-facing message or tool item through the existing codec;
`session_id`, `turn_id`, and `agent_id` identify its owner. An item cannot also belong to a
conversation. Rehydration reads applied items in `seq` order and builds the existing
`ResponseCheckpoint` in memory. There is no stored transcript snapshot or model-facing history copy.

Accepted input is stored once in `items`, marked `session_input_state = queued` or `held` while
waiting for execution or client tool results. Applying input updates those same rows, assigning
their sequence and publishing them in the same transaction as the required-action update.
Turn records retain idempotency keys and cancellation state, without request payloads. A terminal
transaction publishes output, retires cancellation and late tool results, and keeps queued messages.
Migration 0016 drops the former `agent_session_requests` table without preserving its queued
requests. Session deletion removes its turns and items.

[History stores](docs/api/agent-sessions.md#history-stores) are explicitly distinguished records in
`agent_sessions`. A standalone store has its own ID and nullable session-only columns, never an
invented session or agent ID. Store records hold only metadata and enrolled session IDs. Attachment
and session settings change in one transaction; removing or switching tools preserves membership.
Each turn records whether history was enabled at admission. History search/list/read queries the
existing published user and assistant items from those root turns, with tenant and live-resource checks.
Child transcripts are read through the subagent routes.
Deleting a store removes access through that store but leaves session items intact.
The history API uses `AgentSessionHandler` in `executor/modes/agent_sessions/stores`.
The model-facing `HistoryHandler`, function schemas, and `HistoryProvider` interface live in `tool/history`.
`AgentSessionHandler` implements the query interface and binds the authenticated access grant;
both API and tool queries reach the same `AgentStore`. The tool handler imports no executor
or storage implementation, and the mode remains the only caller of the session store.

[Memory stores](docs/api/agent-sessions.md#memory-stores) are the third record type in `agent_sessions`, without members.
Handler, mode, `AgentStore` and SQL are those of history stores and take the `AgentRecordType` as a parameter; only the
list order differs. Migration 0017 admits the type to the `agent_record_kind` constraint. A memory note is a row in
`items` whose `session_id` is its store. `note_path` and `note_revision` are its own columns: the primary key derives from
store and path, and each write is one statement that compares the revision. Queries for session items and item references
do not see notes, because they select by session or require `session_id IS NULL`.
The `memory` tool follows `history`: `MemoryHandler` and `MemoryProvider` live in `tool/memory`, `AgentSessionHandler`
implements the provider, and each turn binds a `MemoryAccess` grant for one store. Both tools attach their functions to the
registry through the same helper.
Memory writes and appends share the note revision check; a retry recomputes an append from the latest saved text.
The model-facing read/list/search/write/append contracts live in `types/agent_sessions/memory/tool`, while tool
declarations stay in `tool/memory`. API and tool operations use the same persisted notes.

Multi-agent sessions enter the existing `MultiAgentRun` through canonical `RequestPayload`.
`modes/agent_sessions/multi_agent` assigns public subagent/turn IDs and persists child output
through `AgentStore`; the shared registry remains the owner of scheduling, mailbox delivery,
limits, and continuation. `ResponseMetadata.multi_agent_tree` retains the existing coordinator
checkpoint; only the latest root turn keeps it. Migration `0017_agent_subagents.sql` adds nullable
`subagent_id`, `subagent_details`, and `checkpoint_seq` to `agent_session_turns`.
The first child turn retains its typed public identity for listing without a live event stream;
usage is aggregated from its existing turn records. The cursor selects only newly admitted input
after that checkpoint; session admission already owns those item rows, so persistence appends only
new execution output, including hosted function answers. Root and child turns use the same public-item conversion.
When the root parks for a client tool, the Sessions adapter atomically persists its completed items, hosted answers,
and a bounded copy of the existing tree before publishing `requires_action`. That recovery checkpoint retains the
actual live phases and the last completed canonical histories. The root turn remains `in_progress` while its children
run: after a crash, lease recovery fails that interrupted turn before rehydration reconciles active tree phases.
It cannot resume in-flight inference or repeat tool execution. Normal completion replaces this checkpoint with the
validated quiescent tree. Returning to the outer scheduler does not republish an unchanged required-action set.
Pending coordination items remain owned by the coordinator until completion,
with their original relay indexes. While child tasks run, admitted results pass through the existing session
input application and coordinator client-output router. Sessions children whose mailbox waits are
cleared at a client-tool boundary become runnable on continuation. Responses parents retain their
existing wait for child mail.

Root history queries filter on the root `agent_id`; child queries use their public subagent ID
in the same item column. Child completion and its public items commit atomically under the
root execution lease. The relay presents the Sessions coordination variants and suppresses
child token streams before allocating public presentation addresses. Their completed transcripts
are available through the child history routes; an upstream disconnect in a hidden child stream
fails that child without leaving a partial root-stream item. Responses still fails the response
if an upstream disconnect leaves a publicly presented child item unfinished. Shared per-agent
compaction checkpoints remain internal Session context and use the existing item codec and tree
continuation state; they are not emitted or listed as public Session items.
Cancellation reaches the tree owner between coordinator steps, so a pending storage write finishes;
it joins child tasks and preserves completed items before the session mode settles the root turn.
Interrupting a hidden child cancels its round at once; the presented root finishes its round first.
A root turn that ends without completing, through cancellation, failure, or recovery, closes the child
turns it left running; their pending items take the visibility chosen for the root turn's items. Rehydration reconciles the saved tree with its owning turn's terminal status before
accepting new input.

Execution and live delivery are process-local. Task ownership is independent of HTTP
connections, bounded by an execution semaphore, and joined on shutdown. Each subscriber has
a bounded event buffer plus the configured maximum serialized event size; lagging readers
receive an `error` event before termination. Waiting for client tools releases the inference
permit. Pending input admission has submission-count and retained-byte bounds. Cross-process live-event
delivery is not implemented. A renewable database owner lease fences execution writes.
After expiry, recovery fails interrupted execution without replaying tools, while stable
client-tool waits retain their required actions and resume the same turn on new input. See the
[Sessions guide](docs/api/agent-sessions.md) for supported fields and tool restrictions.

### The hard boundary: no direct storage access

**Nothing in `agentic-server`'s request-handling code (`handler/*`, `app.rs`,
`server.rs`) imports `agentic_core::storage` directly.** All persistence goes through
`AppState.exec_ctx: Arc<ExecutionContext>` — e.g. `ExecuteRequest::run()`,
`ConversationHandler::create()`, `persist_turn()`, `rehydrate()`,
`ExecutionContext::storage_ready()`. `ExecutionContext::from_config` is the only place
that constructs the storage handlers, and it does so precisely so callers don't need
to depend on the storage layer:

```rust
let conv_handler = ConversationHandler::new(ConversationStore::new(pool.clone()));
let resp_handler = ResponseHandler::new(ResponseStore::new(pool.clone()));
```

Two narrow, deliberate exceptions: the `agentic validate` CLI subcommand
(`src/bin/agentic.rs`) calls `storage::create_pool_with_schema` directly as a
connectivity pre-flight check, outside the request path; and integration tests /
benches under `crates/agentic-server/{tests,benches}` import `ConversationStore`/
`ResponseStore` directly for fixture setup and assertions. Production request-handling
code should never do either.

## `agentic-server-core` — the orchestration core

Per [AGENTS.md](AGENTS.md), the internal dependency direction is: `types/` owns
wire/domain data → `events/` parses upstream events → `tool/` owns tool discovery,
routing, and execution → `executor/` orchestrates across inference, tools, and
storage → `storage/` owns persistence. Handlers call executor APIs; the executor
coordinates `events`, `tool`, and `storage`; those share contracts through `types`.

In `src/` code, reuse `utils::common` for JSON serialization/deserialization and
fallback behavior. Do not call `serde_json` directly when an existing strict,
optional, or defaulting helper expresses the required policy; add a focused helper
there when the policy is reused. Direct `serde_json` use is fine in tests, fixtures,
and cassette tooling. Keep Serde wire-format attributes on the owning type.

`utils::http::read_bounded_body` is the shared bounded HTTP body reader used by OIDC discovery/JWKS,
the Codex model catalog, web-search providers, and file-search embeddings. It checks both `Content-Length`
and bytes actually received. Callers own decoding and translate `BoundedBodyError::{TooLarge, Transport}`
into their existing errors; inference retains its separate streaming framing and progress-timeout policy.

### Prefer established Rust patterns

Before adding a conversion helper, wrapper API, or state abstraction, search the
owning types and the standard Rust traits for an existing pattern. Use the
[standard conversion traits](https://doc.rust-lang.org/std/convert/) and consult the
[Rust Cookbook](https://rust-lang-nursery.github.io/rust-cookbook/) for established
recipes for common operations. Prefer code whose ownership, failure mode, and
lifecycle are visible in its types.

- Implement `From<T> for U` for an infallible, obvious, and value-preserving consuming
  conversion. This provides `Into<U>` automatically; implement `From` rather than
  implementing `Into` directly.
- Implement `TryFrom<T> for U` when validation or conversion can fail. This provides
  `TryInto<U>` automatically and keeps the error type with the destination contract.
- Use `AsRef`, borrowed accessors, or typed views for cheap borrowed conversions that
  should not consume or clone the value.
- Use iterator adapters such as `map`, `filter_map`, `flat_map`, and `collect` for
  collection conversion. Keep the per-item conversion on the item type instead of
  duplicating a variant match in each caller.
- Use newtypes to establish validated identities, indexes, names, and framed values at
  construction. `OutputIndex`, `NonEmptyToolName`, and `SseLine` are examples in this
  codebase.
- Use enums and exhaustive matches for closed state machines, `Option`/`Result`
  combinators for explicit absence and failure, and RAII guards for cleanup or
  cancellation tied to ownership.

Search `types/io/` before introducing a helper named `convert_*`, `into_*`, or
`append_*`. Existing examples include `TryFrom<&EventPayload>` for typed output items,
`From` implementations between wire/domain types, and
`OutputItem::to_input_item` for the deliberately optional continuation conversion.
An inherent conversion method is appropriate when the operation has domain policy
that the standard trait cannot express clearly, as with output variants that are
intentionally omitted from continuation input.

### `types/` — wire shapes, not behavior

This module's job is JSON ⇄ Rust type conversion and shape validation for the
Responses and Messages APIs. It is not where tool execution, state transitions, or DB
access happen — those live in `tool/`, `executor/`, and `storage/` respectively.
`types/io/input` also owns the one model-facing projection of input: every upstream request
goes through it, so it lowers the public records the model never read (search items, compaction checkpoints).

- **`types/request_response.rs`** — `RequestPayload` is the deserialized incoming
  request, and `UpstreamRequest` the outbound wire shape. Its upstream conversion,
  `to_upstream_request`, is implemented in the tool layer; see `tool/upstream.rs` below.
- **`types/model_capabilities.rs`** — shared model settings and resolution for catalog
  presentation and Responses admission. Only explicit overrides restrict requests;
  the catalog's default reasoning levels are presentation defaults.
- **`types/io/`** — `input.rs` (inbound message/tool-call/tool-result shapes,
  `ResponsesInput`), `output.rs` (outbound output items: messages, function calls, web
  search/MCP calls, reasoning — plus the `ApplyDone` trait described below), `tools.rs`
  (the normalized `FunctionTool` and `ToolChoice`, distinct from tool *declarations*),
  `reasoning.rs` (typed reasoning content, summaries, item status, and bounded opaque
  state), and `usage.rs` (token accounting structs). `ResponsesInput::model_input()` (through
  `normalized_model_input`) is the final model-visibility boundary used by `RequestPayload::to_upstream_request`.
  `input/search_history.rs` pairs search items (a client item by its `call_id`, a hosted output with the oldest open
  hosted call, whose item id is the model's call id) and lowers them. Replayed `mcp_call`, `web_search_call` and
  `code_interpreter_call` records are lowered by `normalized_model_input`, as stored ones are. It removes
  orchestration-only `McpListTools`, `CompactionTrigger`, and public collaboration input items. A persisted
  `Compaction` item is different: the latest checkpoint supersedes earlier model
  context and is converted into an assistant `output_text` summary, while canonical
  retained user messages and items after the checkpoint remain. This keeps rich
  continuation state available to orchestration without sending unsupported public
  item types to vLLM.
  Message-file conversion belongs to `input/file_text.rs`: supported inline UTF-8
  text files become model-facing text with their `prompt_cache_breakpoint` retained.
  Canonical history keeps the original file; unrelated file extensions are not copied
  onto the text part. `input/content.rs` holds the per-request lookup behind a
  `file_id` reference: `InputFileContent::to_text`, `InputImageContent::inline_file`
  and `ToolCallOutput::inline_files` replace an `input_file` with text or an
  `input_image` with a data URL, choosing the type from the stored filename's
  extension, while the client-facing part keeps its reference. The lookup starts
  from `executor/modes/files.rs` and is never stored.

- **`types/io/web_search.rs` and `types/io/code_interpreter.rs`** own model-facing web-search
  output shapes (`WebSearchResult`, `WebSearchPageContents`, `WebSearchToolOutput`) and interpreter
  output/status (`ExecutionOutput`, `ExecutionStatus`), alongside their public-item conversions.
  These crate-private types serve execution and replay without importing tool providers into `types/`.
  Web-search output is generic over optional provider metadata, which stays in the tool layer.

- **`types/io/output.rs`** owns `OutputItemPayloadError`, the error returned by output-item
  `TryFrom<&EventPayload>` conversions. `types/io/output/file_search.rs` owns the
  `SearchResult` to `FileSearchCallResult` conversion alongside the public result type.

- **`types/io/item.rs`** — `InOutItem` is the shared input/output union used by
  `ResponsesInput::Items`, conversation requests/resources, and retained history.
  Submitted history is decoded through the derived `InputItem` decoder, including
  typed web-search and MCP call records. `InOutItem` derives deserialization through
  `From<InputItem>`; upstream output decoding remains separate and can accept partial
  streaming shapes. Its request schema describes the same strict input contract. `into_canonical_items` preserves these public records, while
  `InOutItem::into_input_items` uses the existing output-to-input conversion and
  client-tool lowering for model history. Storage row markers and legacy decoding
  remain in `storage/`; there is no separate conversation-item enum.
  `InOutItem::admit_all` (`item/item_id.rs`) is the one check every item a client sends passes, whatever its kind,
  called once per endpoint that accepts items: Responses `input` in `ResponseHandler::resolve_input_items`, and
  Conversations `items` in `ConversationHandler::create` and `create_items`. As on `OpenAI`, an item's ID must
  begin with its kind's prefix, and a call or an output needs a non-empty `call_id` (`ClientCallId::validate`,
  the same rule the pending-call ledger applies) while repeated ones are accepted. A refusal is a `ClientItemError` with `OpenAI`'s code (`invalid_value`, `empty_string`), parameter
  (`input[N].id`, `items[N].call_id`) and message. Storage does not validate items, and upstream output is
  not admitted: an empty `call_id` in stored history is refused by the ledger when a turn continues it.
  Item retrieval and listing return `InOutItem` directly. `into_public` assigns the
  storage identity, gives an omitted status `OpenAI`'s value (a function call `in_progress`, an output
  `completed`) and expands shorthand messages on the returned item;
  serialization uses the item types themselves, without an item-response wrapper.
  `ResponsesInput::input_items` uses `InOutItem::as_input` to borrow submitted input
  items and project outputs. The existing compaction-window selection accepts these
  borrowed items, so estimation avoids copying message and image payloads and model
  construction moves owned projections.
- **`types/io/multi_agent.rs`** — public collaboration output items and agent-message
  content. Its `input` module defines replay forms with optional IDs; output IDs remain
  required. Agent-message content includes text, images, files, refusals and encrypted
  parts, preserving response content during replay. These wire types do not impose a
  storage policy; stored IDs restore metadata, while stateless requests supply the complete history.
- **`types/tools/params.rs`** — the tool **declaration** shapes a client sends:
  `ResponsesTool` (tagged enum: `Function`, `ToolSearch`, `Mcp`, `WebSearch`, `FileSearch`,
  `CodeInterpreter`, `Namespace`, `Custom`, `Unknown`) and each variant's param struct.
  This is a good concrete example of the module boundary: `ResponsesTool` is *defined*
  here as a pure wire shape; the Responses adapter converts it into the tool layer's
  `ToolDeclaration` (`tool/declaration.rs`, `responses_declarations`), and the
  declaration's behavior — `validate()` and `to_function_tools()` — is implemented on
  that one internal type in `tool/normalize.rs`, which delegates to per-type handlers.
  Types own the shape; tool owns what it means.
- **`types/tools/names.rs`** — the one constant for each built-in tool's model-visible name
  (`web_search`, `web_fetch`, `file_search`, `tool_search`, `shell`, `code_interpreter`). The same
  name is the registry key and, on `/v1/messages`, the gateway executor key; the tool layer and the
  Messages adapter import it from here. A declaration's wire tag can differ (`web_search_preview`).
- **`types/messages/`** — a separate, parallel type layer for the Anthropic Messages
  API (`MessagesRequest`, `ContentBlock`, etc.). `tools.rs` classifies declarations
  as function tools, supported native web search/fetch tools, or opaque provider
  tools. Supported native variants retain their original version from the shared
  capability tables in `tools/versions.rs`; classification and request validation use
  those same tables. Unknown versions retain their discriminator and extension fields
  without becoming supported native versions.
  New supported kinds extend the enum and its explicit deserialization/serialization
  mapping, then add the corresponding tool-layer conversion and validation.
  `ContentBlock` and `MessageParam` represent client input, upstream history, and thread checkpoints.
  `tool/messages.rs` owns aliases and call routing. `tool::registry_tools` converts Messages declarations
  into the shared `ToolDeclaration` used to build the request-scoped registry.
- **`types/event.rs`** — small status enums (`ResponseStatus`, `MessageStatus`).

#### Output-to-input conversion for continuation rounds

`types/io/output.rs::OutputItem::to_input_item` is the single semantic conversion
from a response output item to the input item seen by a later inference round. Code
that continues a response must use this method; it must not serialize an `OutputItem`
as input or introduce another match over `OutputItem` variants.

```text
current round Vec<OutputItem>
        │
        ▼
filter_map(OutputItem::to_input_item)   ← the conversion policy
        │
        ▼
ResponsesInput                         ← append only
        │
        ▼
ResponsesInput::model_input()          ← final upstream-visibility filter
```

`OutputItem::to_input_item` is used in two places, and neither adds its own conversion:

- The agent turn appends each round's output to the current request (`ResponsesInput`
  implements `Extend<InputItem>`) before the next round.
- `types/io/item.rs::InOutItem::into_input_items` uses the same method when
  rebuilding continuation input from persisted history. Already stored `InputItem`s
  pass through unchanged.

A completed assistant message can have no content parts when generation stops immediately.
Both client-submitted and stored history retain its ID and empty content array.
`ResponsesInput::normalized_model_input` converts that array to empty text so the model receives the assistant turn.

Every output item keeps its public type: messages, reasoning, function, custom and shell
calls, `file_search_call`, `web_search_call`, `mcp_call`, `code_interpreter_call`, tool-search calls and
outputs (client and hosted), compaction items, and MCP list metadata. History stores
exactly what the client received; the gateway's model-facing `function_call` /
`function_call_output` pairs exist only in the inference input.

Gateway execution appends the call's canonical public items for the next round; the
model-facing projection reconstructs their function calls and outputs. A turn's history is
built at persist from the request's own items and its public output.

`ResponsesInput::normalized_model_input` (`types/io/input/conversions.rs`) is the one place
that lowers public items for the model: custom and shell calls become function calls, and
`file_search_call`, `web_search_call`, `mcp_call` and `code_interpreter_call` become a function call and its
output through their existing typed conversions, including `types/io/output/file_search.rs`,
`types/io/web_search.rs` and `types/io/code_interpreter.rs`. A lowered gateway call takes the public item's ID as its
`call_id` and is rebuilt from the public item, so on continuation the model sees the
queries and sources of a web search (not the result text) and the combined logs of a code
run. File-search results retain their full passages at the call's original history position.
Hosted tool-search pairs are lowered by `SearchHistory::lower`.

### `events/` — parsing upstream SSE, and how to add a new event type

This module normalizes raw upstream SSE lines into typed frames, decoupled from the
executor so the accumulator doesn't do inline JSON parsing.

- **`types.rs`** — `SSEEventType` (the wire event's `type`, covering both OpenAI's and
  vLLM's naming, e.g. `response.done` vs `response.completed`), `EventPayload` (the
  typed, extracted payload — falls back to `Raw(Value)` for events not deeply parsed
  yet), `WireEvent` (the raw pass-through shape, used for re-serialization),
  `EventFrame { event_type, payload, wire }` (the normalized output), `SSEItemType`
  (output-item kind: reasoning, function call, MCP call, etc.).
- **`sse.rs`** — `SseLine` and `ClassifiedSseLine`. `SseLine::parse` performs only
  field-level SSE classification (`Data`, `Done`, or `Ignore`) and accepts the optional
  space after `data:`. Its redacted `Debug` implementation reports only payload size.
- **`normalize.rs`** — `normalize_sse_data_checked` parses one classified data payload
  into an `EventFrame` while preserving invalid-output-index errors for the ingestion
  policy. `extract_payload` dispatches to small per-event `extract_*` helpers. The
  public `normalize_sse_line` remains a convenience adapter for callers that do not
  need policy-aware errors.

**To add support for a new SSE event**, the touch points are, in order:
1. `events/types.rs` — add the `SSEEventType` variant, its wire-string mapping both
   directions, and (if it carries structured data) an `EventPayload` variant.
2. `events/normalize.rs` — extend `extract_payload` and add an `extract_*` helper if
   the payload needs real parsing (otherwise it can fall through to `Raw`).
3. Extend `executor/accumulator/`'s typed transition matches. Streaming callers enter
   through `RoundIngestion::push`; do not create a caller-specific validator or folding
   path.
4. If the event represents a client-executed function shape, extend the corresponding
   translator under `executor/translate/`. If it is gateway-synthesized, construct the
   typed `EventFrame` in `executor/gateway.rs` and present it with `StreamRelay::emit_local`.

### `executor/` — the loop, and the server's only door into storage

This is the layer `agentic-server` talks to. It owns the request lifecycle: rehydrate,
call inference, run the tool loop, persist. `agentic-server` never reaches past it.

- **`request.rs`** — `RequestContext` (per-turn state: original + enriched request,
  response/conversation IDs) and `ExecutionContext` (long-lived deps: storage
  handlers, HTTP client, gateway tool executors, LLM base URL). `ExecutionContext` is
  what `AppState` holds; it exposes `conv_handler`/`resp_handler` (the `modes/`
  handlers below), never the raw stores. See [original and enriched requests](#original-and-enriched-requests)
  for the two request copies' responsibilities.
- **`rehydrate.rs`** — `rehydrate()` loads prior history from either the
  conversation store or the response store depending on which ID the request carries,
  and builds the enriched `RequestContext`. Every source (a stored response, a session parent, or a
  conversation turn) leaves its `ResponseCheckpoint` on the context (`checkpoint`): the continued turn's
  metadata and its stored history rows. `prepare.rs` restores tool-search
  state after compaction from it without another storage read, and persistence extends it: a response's history
  is its parent's rows plus the new ones, so neither store reads the parent again. A conversation turn's response
  keeps the history the turn continued, as OpenAI does, while its items are appended after whatever the
  conversation holds when it is stored. A session keeps the same
  checkpoint type in memory, with the history items, as the next turn's parent. A conversation is read in one
  statement; a missing one is rejected with a 404 for both stored and unstored turns. Client-supplied item IDs are checked and resolved against storage
  in bounded query batches. Rehydration retains internal
  `InputItem::McpListTools` records so `ToolRegistry` can suppress repeated MCP
  discovery lifecycle output. After stored history and the new request input are
  combined, `pending_calls.rs` validates the complete continuation's function/custom
  call sequence. A request without stored history runs the same check when its input
  replays search items or MCP approval items, since the ledger owns how client search
  calls and outputs, and approval requests and answers, pair;
  tool search keeps only the rules it alone sees (item ids, hosted pairs, output status).
  Every call and call output must have a non-empty `call_id`, and each output must resolve
  an earlier call of the same item kind. As on `OpenAI` (the `call-ids` cassettes), a
  `call_id` may repeat: a repeated call adds nothing, a call is answered once any output for
  its `call_id` follows it, and further outputs are accepted. An output whose `call_id`
  matches no call is rejected with the `OpenAI` unknown-call error; a function/custom kind
  mismatch is an invalid request. Valid unresolved calls remain ordered by their original emission,
  and the first unresolved synchronous client-executed call produces the existing
  missing-output error. An async call (`async: true` on the call item) may stay
  unresolved; it ends neither the resolved prefix used by
  compaction nor the continuation. A compaction window (`model_items`) shows the model an async
  call that was still open at its checkpoint. `types/io/input/window.rs` owns the async-record
  retention rule used by request replacement, multi-agent compaction, and session histories.
  `executor/compaction/carry_over.rs` places the request's own retained records around its checkpoint.
  The retained-window scanner keeps every async
  call and the last output that answers it, outside the model view, so a further output still
  finds its call while repeated outputs do not accumulate. Durable single-agent continuation separately trims
  stored row references at automatic compaction, so this scanner does not guarantee retention across later stored
  turns; the tool-loop cassettes cover immediate and delayed results at that boundary. A compacted call's public form
  comes from stored history, not from the current tool declarations.
  Standalone and explicit-trigger compaction replace the request's own items, so they store some of them again, as the
  request supplied them. Before the compaction item (the answered call and its output leave the
  window together) go outputs that answer calls made before the request, and the request's own
  answered async calls with the last output for each; after it go the async calls the request
  made that are still open. A call already stored keeps its place, so no item or `call_id`
  repeats. Multi-agent runs route outputs through the pending-call ledger, which knows only
  the calls the gateway emitted, so there a further output for an async call the client
  supplied itself is rejected, with or without compaction. An async call answered before the
  checkpoint returns to the model view when a further output for it arrives after the
  checkpoint.
  Gateway-executed built-in tool calls are resolved and
  recorded within their originating round, so they do not remain pending at this
  boundary.
- **`upstream.rs`** — the narrow adapter between inference transport and the pipeline.
  It builds `UpstreamRequest`s, snapshots registry classification facts into an owned
  `TranslationContext`, passes the shared retained-data budget into ingestion, and
  chooses HTTP or the injected direct backend, passing JSON, SSE, or normalized
  events to `AgentPipeline`. Request preparation remains shared in `prepare.rs`.
- **`inference/http/`** — HTTP request encoding, transport, and SSE framing. `send_request`,
  `fetch_response_json`, and `response_lines` remain available to shared orchestration.
  Transport splits `data: ...` lines and stops at `[DONE]`; events own semantic parsing.
  The shared client built by `ExecutionContext::from_config` has a 10-second connect
  timeout. Streaming header waits and body reads use the existing progress window;
  JSON uses zero (no timeout) unless `upstream_json_timeout_seconds` sets a
  per-round bound, and there is no total deadline across rounds. Progress means
  wire bytes, not semantic tokens. Body byte ceilings remain enforced. See the
  [configuration guide](docs/guides/configuration.md#typed-upstream-timeouts) for the security tradeoff.
- **`inference/direct/`** — the injected runtime boundary, attempt identity,
  cancellation, idle/admission timeouts, and event-size enforcement. `agentic-vllm`
  loads tokenizer/template/parser resources once; its shared frontend renders and
  tokenizes each prepared request before direct EngineCore submission.
- **`pipeline.rs`, `pipeline/`** — `AgentPipeline`, the request-owned entry point for
  JSON, SSE, and normalized events. `RoundIngestion` owns the synchronous per-round semantic
  core; its `StreamRelay` (`relay.rs`, `relay/`) owns awaited, ordered client delivery
  across rounds.
- **`engine.rs`** — the top-level orchestrator: `ExecuteRequest`
  and `EngineOrchestration`, which owns the response byte
  budget, accumulated output/usage, and root `AgentTurn`. It advances the turn and
  applies response completion policy to its typed `RoundResult`/`RoundDecision`.
  The current single-agent path supplies `MAX_GATEWAY_TOOL_ROUNDS = 10` as a per-turn
  limit, not a future tree-wide collaboration limit. Also home to `run_compaction_trigger`,
  `run_blocking`, and `run_stream` (owns and polls the loop alongside its bounded event
  receiver, forwards events as SSE, and persists before yielding the terminal event).
  `engine/streaming.rs` owns cancellation, failure delivery, and terminal validation
  before persistence; `engine/streaming/producer.rs` drives the stream-owned
  orchestration future without spawning a nested producer task.
- **`engine/agent_turn.rs`** — execution for one agent: `AgentTurn` owns the tool
  registry and round counter and exclusively borrows its `AgentPipeline`. The response
  adapter retains the pipeline so error handling can recover its context and delivery
  state. `run_round` performs compaction, inference and built-in tool execution using
  the engine's shared budget, records canonical call/output history, and reports a
  typed outcome. It does not spawn agents or finalize/persist a public response.
- **`multi_agent.rs`** — scoped task ownership for engine-owned tree coordination.
  `RunOwner` bounds root/descendant tasks, supports interruption, and joins teardown.
  `multi_agent/registry.rs` holds parentage, current turn identity, logical phases and
  bounded canonical mailboxes. It reserves bytes through the shared response budget
  before mutation and settles turns with exactly one parent notification. Registry
  operations are synchronous; the coordinator must reconcile/join work before settlement.
  `multi_agent/pending_calls.rs` retains each client call's originating agent, turn and
  kind. It validates output batches before mutation, retains accepted outputs until
  transfer to canonical context, and keeps resolved IDs for duplicate detection.
  An async call's owner record says so: its owner does not wait for it
  (`awaiting_outputs` lists only synchronous calls), and repeated outputs for it are
  queued and transferred in order. Acceptance by this table does not itself resume an
  agent or decide visibility for superseded turns. It complements the existing
  single-history rehydration validator; neither public error mapping nor
  transport-specific batch policy is defined by it.
  `multi_agent/control.rs` provides opt-in live input through `RunControl::channel`
  and `ExecuteRequest::with_run_control`. It requires a streaming multi-agent
  inference request. Nonblocking admission bounds each batch's logical retained bytes
  and at most 32 outstanding commands, including unread decisions. Adapters must keep
  draining response events while awaiting decisions. The coordinator validates the
  whole batch, transfers outputs into canonical histories, invalidates stale compaction
  generations, and resumes a waiting owner only after all of its synchronous calls are
  resolved. A late async output owned by the root resumes an idle root with a fresh turn
  when it arrives live, and any settled root in a continuation request. An idle agent with a
  client output after its last produced item starts a fresh turn (`resume_unread_agents`) when
  the run starts, after live input, and whenever a turn settles or is interrupted. This covers
  an output that arrived while the agent's last round ran on older input: the round completes,
  the agent settles, and it starts again to read the output. A subagent starts only while
  `max_concurrent_subagents` allows (the root is not counted), and its answer then reaches its
  parent as mail. The rule reads stored history, so an output that arrives at the limit waits
  only for a free slot. A busy or waiting owner reads the output at its next turn. Interrupted
  and failed agents, and live interrupted owners, retain input without being restarted.
  Without a control endpoint, HTTP execution still completes at the client-output boundary.
  Finalization closes admission and rejects queued commands synchronously. `Finalizing`
  is distinct from successful persistence; a lost reply is an execution failure with
  unknown acceptance, never permission to retry silently. This core seam does not yet
  own WebSocket routing, wire acknowledgements, or completed-response retention;
  those belong to the connection adapter and retained event sink described above.
  `engine/multi_agent.rs` coordinates these components for HTTP responses with either `store` value.
  Canonical histories and pending calls remain owned by the coordinator; the pipeline never
  spawns subagents. Its `context`, `actions`, `rounds`, `delivery`, and `compaction`
  modules separate restoration, collaboration commands, scheduling, public output and
  explicit root compaction. The run owner cancels and joins tasks when a run finishes or
  its retained owner cancels it; dropping an HTTP stream aborts them without joining.
  Interruption takes effect at the current round boundary. The contracts are described below.
- **`persist.rs`** — `persist`, the one path from a finished turn to storage (`persist_turn`
  and `commit` are thin public wrappers). It applies the request's storage policy
  (`should_persist`: a no-session `store: false` turn is not written; a standalone
  compaction is always written), builds the turn's metadata and items, owns the session
  checkpoint and transient-parent promotion, and routes to `ConversationHandler` or
  `ResponseHandler` in `modes/`, which only write.
- **`compaction.rs`** — `compact_response()` (the explicit `/v1/responses/compact`
  path) and `maybe_compact_context()` (automatic, threshold-triggered, called from the
  round loop before each inference call and after a completed single-agent answer). Automatic compaction leaves
  `new_input_items` intact and emits a public compaction output through the existing relay. Its `CompactionItem`
  carries the summary and retained user messages; `ResponsesInput` expands that carried window only for the model.
  On a later single-agent continuation, `ResponseCheckpoint::continue_from_compaction` trims the referenced history
  rows to the latest compaction, so input-item listings begin there. Multi-agent continuation keeps public history
  and restores its separate tree; its coordinator currently compacts only before inference, without a final pass.
  All paths share `summarize_items`, which summarizes context and returns a typed `CompactedWindow`.
  `compaction/carry_over.rs` selects and places the request's own async records kept through compaction;
  tree replacement places async records before the checkpoint. MCP discovery is absorbed with the old window:
  it is absent from standalone compact output and must run again on continuation. The shared
  `ResponsesInput::mcp_list_tools` view in `types/io/input/window.rs` exposes only listings after the latest
  checkpoint, for tool-search preparation, discovery reuse, and registry lifecycle suppression. Loaded deferred
  tools remain in typed checkpoint metadata even when their search pair and discovery listing were summarized.
  Model visibility remains in `types/io/input/window.rs`.
- **`modes/conversation.rs`, `modes/response.rs`** — `ConversationHandler` and
  `ResponseHandler`. Thin, 1:1 wrappers around `storage::ConversationStore` /
  `storage::ResponseStore` that translate `RequestContext` into store calls and
  `StorageError` into `ExecutorError`. **This is the sanctioned boundary between the
  executor and the storage stores** — nothing above this layer touches
  `storage::conversation`/`storage::response` directly. Today they only cover what the
  pipeline and retrieval need. Each handler has one `rehydrate` and one `persist`; `persist` takes the turn's
  output items, its snapshot, and the `ResponseMetadata` that `persist.rs` builds, including any multi-agent tree.
  Lookups and retrieval are separate methods (`get`, `create`, `retrieve`, `validate_exists`);
  **any new CRUD operation
  beyond persist/rehydrate belongs here**, added as a new method that delegates to the corresponding store.
- **`modes/files.rs`** — `FileHandler`, the access seam to the gateway file store, next to the conversation and
  response handlers. Files API upload, listing, retrieval, content download, and deletion delegate through it to
  the executor's shared file service. One `resolve` returns the lookup for the input the
  model-facing request will lower; `upstream_request` calls it while building that body, and `execute.rs::prepare`
  builds the same body before tool preparation so a bad reference fails early. The lookup is used only by
  `normalized_model_input` and is never stored, checkpointed, or snapshotted. It reports a missing reference with
  `OpenAI`'s `Files [<id>...] were not found` envelope, and `upstream_request` checks the serialized body against
  the request body limit when it carries resolved file content.
- **`error.rs`** — `ExecutorError`, with the mapping methods (`http_status()`,
  `error_type()`, `into_response_body()`, ...) handlers use to render errors.

#### Original and enriched requests

`RequestContext` holds two `RequestPayload` values. Rehydration starts them from
the same client request. Choose the copy according to the operation:

- Use **`original_request`** for the current client's input and request policy:
  what the client supplied, whether to store the response, which response or
  conversation to continue, and which request settings to report publicly.
- Use **`enriched_request`** for the effective execution state: resolved history,
  inherited settings, prepared tool declarations, and the settings for the next
  model invocation. This copy changes as the tool loop progresses.

Neither rule means that all public metadata comes from the original copy or that
all persisted data comes from the enriched copy. Use the field-specific rules below.

##### Which source to use

| Operation | Read or modify | Reason and implementation |
|---|---|---|
| Validate the client's submitted fields and new input | The incoming `RequestPayload`, then `original_request` during rehydration | Check request policy before loading state. For example, reject simultaneous `conversation` and `previous_response_id`. |
| Decide whether a setting was omitted and may be inherited | `original_request.tools` and `original_request.tool_choice` during rehydration | An explicit tool list selects the client's own selector or its default. An omitted list may inherit stored tools. See `resolve_tools` and `resolve_tool_choice`. |
| Validate what will actually execute | `enriched_request` after rehydration and tool preparation | Inherited tools and restored history must also be valid; validating only the submitted fields misses them. |
| Append the current client's input to restored history | Read `original_request.input`; write the combined history to `enriched_request.input` | The original input contains this request's submission; the enriched input contains the model context. |
| Append tool calls/results, prepare reasoning, estimate context size, or compact model input | `enriched_request.input` | These operations affect the next inference round. Use the existing history/compaction helpers so canonical persistence state is updated consistently too. |
| Build the model request | `enriched_request.to_upstream_request(stream)` | The model needs resolved history, tools, and the current round's selector. Converting the original copy would omit inherited history and tool results. |
| Decide storage policy and route persistence | `original_request.store` and `original_request.conversation`, together with `ctx.continuation` | `should_persist` allows connection-local checkpoints for response-scoped sessions; explicit conversations honor `store: false`. Use that helper rather than checking either request's `store` field alone. |
| Identify the parent response publicly or in stored metadata | `original_request.previous_response_id` | Rehydration clears the enriched copy's parent ID after inlining its history. The public response still identifies its parent. Generated response/conversation IDs come from `RequestContext`. |
| Populate ordinary request-derived response fields | `original_request` through `StandardResponseFields::apply_request` and `RequestContext::inject_ids` | This covers fields such as `store`, `metadata`, `text`, and `max_output_tokens`; use the existing field-specific defaulting. Upstream-derived fields such as usage and the delivered `service_tier` come from execution results. So do the sampling values in `ResponseSampling`: the request only fills the ones the upstream did not report. |
| Populate public response `tools` | Active `ToolSearchState::public_response_tools()`, otherwise `enriched_request.tools`, through response metadata sanitization | Use effective public declarations, including inherited tools. Remove private MCP discovery/auth fields. The original list can be absent; the upstream list contains lowered function schemas. |
| Populate public response `tool_choice` | `RequestContext::public_tool_choice()`: `original_request.tool_choice`, falling back to `enriched_request.tool_choice` when absent | Preserve the submitted or inherited selector across the public lifecycle. Retain an inherited value on the original copy before relaxing the enriched selector; see below. |
| Store items/history | `new_input_items`, finalized output items, and the existing session/conversation persistence helpers | Neither request's entire `input` is a generic list of new rows to insert. Persisting enriched history wholesale would repeat prior items. |
| Store the selector for later continuation | Move `original_request.tool_choice`, falling back to `enriched_request.tool_choice`, in every response/conversation metadata writer | Use the same precedence as `RequestContext::public_tool_choice()`, taking ownership because execution is complete. Never save the temporary `auto` introduced by internal tool execution as the next request's default. |
| Store other effective settings for later continuation | `enriched_request.model`, `.tools`, and `.instructions` in `persist.rs::prepare_metadata` | Tool-search metadata supplies its own effective tools and loaded definitions. Persisting the original request wholesale would lose inherited settings and prepared tools. |
| Retrieve an already stored public response | The stored `responses.snapshot` when present | Preserve the public payload that was returned. Do not rebuild its selector from a later-round inference setting. |

##### Mutation and conversion boundaries

`original_request` retains the client input and request policy, but it is not an
immutable wire capture. The deliberate selector exception is
`RequestContext::relax_tool_choice()`: it replaces the enriched selector with
`"auto"`, or an `allowed_tools` selector with the same tools in `auto` mode (the
Responses API keeps that restriction for every round of a response), and moves the
previous resolved selector into the original request if that field was absent. Only
an `allowed_tools` list is cloned. After this step,
`original_request.tool_choice.is_some()` no longer proves that the client explicitly
supplied the field. Make inheritance and omission decisions during rehydration,
before this mutation. Persistence may also
move fields out of the context once execution is complete.

Apply per-round inference changes to `enriched_request` before calling
`to_upstream_request`. The conversion reads `self.tool_choice` and the other fields
on that payload; it does not accept a second selector argument. It creates a
separate `UpstreamRequest`, lowering tool declarations and selectors into the forms
the model understands and omitting gateway-managed state fields. It does not replace
`enriched_request.tools` with those lowered schemas. `upstream.rs` can then filter
withheld tools or append agent guidance to the temporary upstream request without
changing the retained public declarations or canonical history. When it withholds
tools, it also narrows an `allowed_tools` selector to the functions still sent: `none`
when the list allowed only withheld tools, and no selector when no tools are left.

`AgentPipeline` owns ingestion and delivery across inference rounds. Request settings
remain on `RequestContext`; the pipeline has no separate `tool_choice` field.

##### Example: required tool choice across two inference rounds

For a client request with `tool_choice: "required"`, a gateway-executed tool can
run in the first round and the model can answer in the second:

| Stage | `original_request.tool_choice` | `enriched_request.tool_choice` | Public response selector |
|---|---|---|---|
| First inference | `required` | `required` | `required` on creation events |
| After `relax_tool_choice()` | `required` | `auto` | `required` |
| Follow-up inference and completion | `required` | `auto` | `required` on the terminal event and final JSON payload |

If the client omitted the selector and inherited `required`, the original field
starts as `None`. Translation initially falls back to the enriched `required`.
Before the second round, `relax_tool_choice()` retains `required` on the original
copy, giving the same final two rows above. The JSON and streaming paths use the
same translation rule.

The stored response snapshot and `ResponseMetadata.effective_tool_choice` both retain
`required`. A new client request starts with fresh original and enriched copies. If
it continues this response and omits both `tools` and `tool_choice`, rehydration
restores `required`; its first model invocation must not inherit the previous
request's temporary `auto`. An explicit selector on the new request overrides the
stored value. An explicit replacement tool list with no selector uses the default
`auto`, so an inherited selector cannot refer to removed tools. These rules apply
to durable response continuation and transient session checkpoints; no previously
mutated request context is reused.

##### Example: inherited tools in public response metadata

A continuation can omit `tools`, leaving `original_request.tools == None`, while
rehydration restores a `web_search_preview` declaration into `enriched_request.tools`.
The next upstream request lowers that declaration to a function schema. Public
response metadata must still show `web_search_preview`: reading the original copy
would lose the inherited tool, and echoing `UpstreamRequest.tools` would expose the
internal function schema. This is why public `tools` uses the enriched declarations
(or the active tool-search projection), while public `tool_choice` prefers the
retained original selector. Always apply the existing metadata sanitization before
exposing those declarations.

#### HTTP multi-agent execution

`multi_agent.enabled` selects gateway orchestration; it is not forwarded to the
upstream model. Enabled requests accept either `store` value; the current validator
rejects `max_tool_calls`, `reasoning.summary`, and `reasoning.generate_summary`. These are gateway
validation rules, not a claim that every upstream provider has the same restrictions.
New requests without multi-agent configuration use single-agent execution;
continuations of a stored agent tree inherit its configuration.

```text
EngineOrchestration — one public response and persistence boundary
└─ MultiAgentRun — tree, admission, mailboxes, canonical histories, completion policy
   ├─ RunOwner — scoped round/compaction tasks, cancellation and joining
   └─ Per-agent execution
      ├─ AgentPipeline — context, tool-search state and round ingestion
      └─ AgentTurn / AgentExecutionState — registry, round progress and run_round
```

Parallel tool execution runs multiple calls within one agent's inference round.
Multi-agent execution gives each agent its own history, assignment, tool registry,
loaded tool definitions and round progress. The model requests collaboration through
canonical function tools; `actions.rs` handles spawning, messages, follow-up tasks,
waiting, interruption and listing. `max_concurrent_subagents` limits active descendant
turns across the whole tree, excluding the root; it does not fix the total number of
agents or collaboration calls in a response. Finished turns release capacity.
`guidance.rs` adds current identity, assignment, direct-child states and available
slots to each model round without storing that guidance in canonical history.

The coordinator alone mutates canonical agent state. Workers receive snapshots and
return typed outcomes. `AgentRegistry` records logical phases and mailbox contents;
waiting agents resume on mail or a wait deadline, without holding an inference task
open. Child completion notifies its parent once. A root final answer settles only the
root's turn: descendants continue until they finish or pause for client tool outputs.
Mail to an idle root is retained without restarting it. Root completion does not
implicitly interrupt descendants; interruption remains an explicit collaboration action.
The run shares a retained-data budget and accumulates inference/compaction usage, while separate retention, round
and runtime limits bound work. Teardown cancels and joins scoped tasks before the
terminal response decision is exposed.

**Client tool continuations.** Function, local shell, custom and tool-search calls
can suspend an agent for client execution. `PendingClientCalls` records each call ID,
item kind and owning agent turn outside the replaceable history prefix. A continuation
must supply outputs for every outstanding call; the batch is validated before any
agent history changes. Each accepted output goes only to its owner and resumes that
agent. A parent parked waiting for children stays asleep until mailbox delivery wakes
it; a new user message resumes the root.

Tool-search outputs restore discovered definitions into the requesting agent's tool
catalog, prepared in its `ToolSearchState` and then owned by its registry, before its next
registry and upstream request are built. Namespace
and custom declarations still use the existing canonical function normalization and
public-shape translators. MCP, web search and operator-enabled code interpreter execute in the gateway and append their
canonical call/output pairs during the round, so they require no client output
continuation. Client tool search retains its normal `parallel_tool_calls` validation; enabling
multi-agent execution does not bypass that rule.

Hosted tool search runs in the gateway like those tools. Its `tool_search` function is
the one `ToolType::ToolSearch`, gateway-owned because the declaration's `execution` is
`"server"`. Every tool-search definition enters one request-scoped inventory,
`ToolCatalog` (`tool/catalog.rs`): the declarations, then each completed
`tool_search_output` in history order (with `SearchHistory` and the pending-call ledger
checking the pairing), restored loads after compaction, and hosted results. Preparation
builds it, so an invalid history is a 400 before inference. The catalog owns the
model-visible name rule (`ToolCatalog::validate_declared_names`): preparation applies it to
the whole catalog, deferred definitions included, and every registry build applies it to
the request's declarations before it registers or discovers anything. The response's
`ToolRegistry` then owns the catalog, offers the model its loaded definitions, withholds the
deferred ones (the round's call check refuses a call to one before any tool runs, behind
ingestion's rejection), and runs a hosted search over it: deferred
functions, namespace members, and deferred MCP servers (as `mcp_<server_label>`, with the
members MCP discovery listed), excluding tools loaded by earlier responses. The search is
pure, so its `tool_search_output` is known when the call is planned: the scheduler gives
the call two public output indexes (a follow-up item), and later items in the round shift
by one, the inverse of an omitted refusal. After the round,
`ToolRegistry::load_searched_tools` loads the returned tools into the catalog, renders the
next round's offered tools, and adds client entries for loaded namespace members without
listing MCP servers again; `ToolSearchState` keeps only the public snapshot persistence
needs. A deferred MCP server stays declared with `loaded_tool_names`, which limits the
tools normalization sends upstream.

Stateless continuations rebuild each agent's catalog from the complete client-returned public history. Hosted
search outputs retain their `agent` attribution, so a child's call and output load tools only for that child;
only client-executed searches enter the pending-client-call ledger. MCP discovery records remain response-scoped,
including for children created with `fork_turns: "none"`, and are reused independently of a child's loaded subset.
`RequestPayload::to_upstream_request` builds its naming context directly from the request. Compaction uses that
existing namespace resolver with the source's known top-level functions before summarization. The summary offers
no tools and retains actual namespace members. Repeated compaction therefore preserves names without a separate
pipeline naming context or conversion API.

Code interpreter uses the same canonical function/tool loop in every agent. Agents
share the ready executor and its process-wide guest permits through `ExecutionContext`;
`max_concurrent_subagents` does not increase interpreter capacity. Its public
`code_interpreter_call` items and streaming events are attributed to the executing
agent and use the response-wide output indexes. Canonical call/output pairs survive
stored tree continuation, so submitting a sibling's client tool output does not
execute completed Python calls again. Feature, operator and readiness gates apply
before inference, including when the tool declaration is inherited from storage.

**Compaction.** Automatic compaction is per agent. `prepare_agent` uses
`RequestPayload::set_default_compact_threshold` to supply 100,000 estimated tokens when the first compaction policy
has no threshold or is absent; `RequestPayload` owns the shared policy lookup. A
`CompactionPlan` owns a resolved-prefix snapshot, agent identity and context generation.
Its completion replaces that prefix only when the generation still matches
(`CompactionCommit::Applied`); a stale result leaves current history intact. The commit returns the exact typed
checkpoint it inserted, so automatic and explicit callers do not search the resulting history for it. The
coordinator accounts for completed compaction work once even when the result is stale.
Pending calls, unresolved suffixes and new mail are not discarded by prefix replacement.

An explicit `compaction_trigger` in a Responses request uses
`MultiAgentRun::compact_root`: it restores the tree, applies supplied continuation
input and compacts the root's resolved prefix while preserving child histories and
pending calls. No agent tasks run during this operation. The resulting tree passes
through the same validation and persistence boundary as a normal multi-agent response.
This is distinct from the standalone `/v1/responses/compact` endpoint.

**Persistence and public output.** A versioned `StoredTreeSnapshot` contains agent
histories, phases, mailboxes, loaded tools and pending client calls.
`ValidatedTreeCheckpoint` checks its limits, identities and references before live
state is constructed or committed. `persist.rs` puts the tree in the turn's `ResponseMetadata` and calls the mode
handler's `persist`; transport handlers do not write storage directly, and tree persistence uses the existing
response/conversation stores. `ResponseMetadata.multi_agent_tree` restores execution state, while
`responses.snapshot` retains the terminal public response with optional file-search results for GET retrieval; continuation reads only the
former.

With `store:false`, HTTP execution writes no response, item, conversation, or tree rows.
Without stored IDs, `rehydrate::from_responses` normalizes the complete client-supplied
input without loading stored state or decoding a tree snapshot. The coordinator's
`history.rs` processes standard collaboration items, agent attribution and client tool
outputs using the existing registry, mailbox and pending-call types. It constructs
request-local agent contexts and resolves each client output by call ID and kind.
Historical interruptions settle after the interrupted round's public output has
been retained, before applying the next client input. That output remains in the
agent's history without restarting the interrupted turn; an explicit follow-up
can start a new turn.
When enabling multi-agent on a stored single-agent response or conversation,
attributed input is processed together with the complete resolved history, so
earlier user and assistant items remain available.
There is no private replay envelope or mandatory compaction at the response boundary.
Actual automatic per-agent compaction remains separate. Explicit stored parent IDs and
conversations can still restore an internal tree; `store:false` leaves the new turn unstored.

`collaboration::TranscriptSealer` protects inter-agent message text, using the same key
across requests so clients can return the gateway's encrypted messages in their input.
`AGENTIC_MULTI_AGENT_TRANSCRIPT_KEY` accepts a base64-encoded 32-byte deployment secret;
use the same key across replicas and restarts. The default key lasts for the current process.
Only the key survives stateless requests, not their histories, trees or pending calls.

The public transcript contains attributed `multi_agent_call` (`mac_`),
`multi_agent_call_output` (`maco_`) and `agent_message` (`amsg_`) items alongside each
agent's reasoning, messages and tool calls. Public collaboration items are not replayed
as model input; the coordinator retains canonical function calls, outputs and delivered
mail in private agent histories. `ResponsesInput::model_input` removes the public
collaboration items at the upstream boundary.

Both JSON and SSE use this coordinator. Streaming workers feed a bounded,
acknowledged channel into the existing response-wide `StreamRelay`.
`AgentRoundId` scopes source indexes; delivery's public-position mapping is shared
with final output assembly. The coordinator emits one response lifecycle and completes
items after canonical registration and public projection. Delivery does not become a
second response assembler. An item that agent frames already presented needs only
`output_item.done`. An item the coordinator creates itself, which no upstream frame
presented, gets its whole public lifecycle from `item_lifecycle.rs`. That module builds
each frame lazily from the completed item and decides per item kind, through an
exhaustive match, what streams between `output_item.added` and `output_item.done`.
The relay attributes and presents those frames. Gateway-call lifecycles
(`gateway/lifecycle.rs`) and the failed-listing stream (`engine/streaming.rs`) build their
`output_item.done` and in-progress status frames with the same builders (`item_done_frame`,
`item_status_frame`), and `list_tools_finished_event` picks a listing's final event on every path, so a
listing that carries an error ends with `response.mcp_list_tools.failed`.

**Recorded contract checks.** `tests/multi_agent_contract_test.rs` loads independently
recorded OpenAI and gateway YAML for review, proposals, mixed tools and client-executed
tools in both streaming and non-streaming modes. The typed comparison helper checks
call/agent relationships, lifecycle consistency and required tool kinds; the client
scenario also checks tool-search, discovered functions and custom tool continuations.
It permits model-dependent names, text, identifiers and action counts rather than
requiring byte-for-byte output equality. Unit tests use synthetic values; cassette
capture remains in the Python recorder and scenario shell script.

#### Responses pipeline and ownership boundaries

RFC [#241](https://github.com/vllm-project/agentic-api/issues/241) and issue
[#243](https://github.com/vllm-project/agentic-api/issues/243) established one path for
JSON, live SSE response bodies, and normalized direct events:

```text
inference/http/ ─complete JSON───────────┐
               └framed SSE─▶ SseLine────┤
inference/direct/ ─EventFrame───────────┤
                                        ▼
                                  AgentPipeline
                         │
                         ▼
                   RoundIngestion
                         │
                         ▼
              ResponseAccumulator
              (typed response state)
                         │ validated frame + typed call
                         ▼
              TranslationDispatcher
                (per-tool translators)
                         │ translated SSE frames
                         ▼
                   StreamRelay
                         │
                         ▼
              GatewayStreamAccumulator
                         │
                         ▼
                       client

EngineOrchestration surrounds the pipeline:
inference rounds → gateway execution → terminal policy → persistence
```

| Stage | Responsibility |
| --- | --- |
| HTTP inference (`inference/http/`) | HTTP I/O, request encoding, byte chunks, SSE framing, timeouts, and `[DONE]` detection. |
| Direct inference (`inference/direct/`, `agentic-vllm`) | Model/runtime preparation, per-round rendering/tokenization, engine submission, and conversion to existing events. |
| Event parsing (`events/`) | Classify one SSE line and normalize one data payload into an `EventFrame`. |
| Request pipeline (`pipeline.rs`) | Hold one request context, tool-search state, the response's stream relay, and the JSON/SSE/normalized-event entry points. |
| Round ingestion (`pipeline/ingest.rs`) | Process one body with one `ResponseAccumulator`, one `TranslationDispatcher`, and final response normalization. |
| Stream relay (`relay.rs`) | Own the client sink, presentation state, round offset, deferred buffer, and their limits; present local and upstream frames through one send path. |
| Agent execution (`engine/agent_turn.rs`) | Own the per-agent registry and round progress; perform inference/tool work and return typed round outcomes. |
| Orchestration (`engine.rs`) | Own agent execution, the shared response budget, response assembly, terminal policy, and persistence coordination. |

`AgentPipeline` currently lives for the complete public response. `EngineOrchestration`
creates the shared response budget and an `AgentTurn` that retains its own registry
and exclusively borrows the pipeline. Each turn step asks `upstream.rs` to run the
inference body through `run_with_json_body`, live `run_with_stream_body`, or `run_with_event_body`. A new
`RoundIngestion` is created for every body and consumed by finalization, while
`StreamRelay` and its `GatewayStreamAccumulator` survive across inference rounds.

For multi-agent execution, the engine owns tree coordination and schedules separate
agent execution contexts. Per-agent ingestion feeds typed frames through a bounded,
acknowledged channel into one response-wide `StreamRelay`. Its source-scoped index
mapping is shared with the engine's final response assembly; delivery does not assemble items.

The live runner polls one framed line, performs synchronous ingestion and translation,
then awaits delivery before polling the next line. This propagates bounded sender
backpressure to the upstream body. Ingestion remains inline; moving it to a worker is
the benchmark decision tracked by
[#245](https://github.com/vllm-project/agentic-api/issues/245).

The boundary contract is one owner and one path per concern:

- Strict and lenient validation use the same typed accumulator transitions; the policy
  selects validation/disposition rules and end-of-stream behavior.
- Output-item lifecycle state is scoped to one inference round and keyed by validated
  `output_index`. Item ID and kind must match on later events; active and completed
  slots remain distinct so index reuse and duplicate completion are rejected.
- Translation consumes validated `EventFrame`s, the accumulator's resolved item kind,
  and its typed function call view, and produces the public wire lifecycle for client-owned tools.
- Delivery consumes translated frames and provides ordered, awaited client emission
  across inference rounds.

Telemetry follows the same owners (`executor/telemetry/`; see
[Observability](docs/deploying/observability.md)). The `ExecutionSpan` guard finalizes
the `agentic.execute` span and the execution metrics together, exactly once, from `Drop`.
Instruments come from `ExecutorMetrics` on `ExecutionContext`. The first-data timings
share an `ExecutionClock`. The pipeline entry marks the first upstream line; multi-agent
rounds run on their own pipelines, which share the execution's clock. The client-facing
stream marks the first event and first output-text delta it yields to the transport, and
its `InstrumentedStream` wrapper measures delivery wait. For retained (WebSocket)
responses that stream is the event stream `ResponseEventSink::stream` returns. Stage timers wrap
the code that owns each stage. A refactor that moves one of these boundaries must move its
mark with it rather than add a second one.

#### `accumulator/` — typed response assembly

`ResponseAccumulator` owns validation, response lifecycle, typed output slots, delta
folding, terminal error/incomplete state, usage, and final `ResponsePayload` assembly.
`slot.rs` owns active/completed lifecycle and identity bindings; its private
`slot/identity.rs` resolves slots without mutation, and `identity.rs` extracts semantic
identities. `json.rs` owns strict JSON response-shape validation, decoding, and accounting.
`active.rs` dispatches exhaustively to per-kind state; `active/shell.rs` owns shell-command
streaming, and `active_text.rs` owns message parts and reasoning text/summary accounting.
`terminal.rs` owns terminal reconciliation, finalization, and steering cuts. Both JSON
and SSE use the same finalization state.

Shared `response.content_part.*` events identify an item by output index and item ID,
not by content type. Normalization parses a typed completed part; the existing slot
resolves whether it belongs to a message or an agent message. Each owner's state
validates the allowed content, duplicate completion and consistency with the final item.

Output items are constructed through their `TryFrom<&EventPayload>` implementations in
`types/io/output.rs`. Active slots fold deltas in place and use the type's `ApplyDone`
implementation when its completion event arrives. For an already parsed output-item
completion, the private `MergeDone` implementations in `accumulator/completion.rs`
merge the concrete item with its retained fields and buffers. `slot.rs` dispatches
to those implementations after validating identity and lifecycle. Finalization
promotes each completed typed item once and preserves validated output-index order.

`ActiveItem::validate_completion` also reports whether the observed completion
proves that in-flight work has settled. It uses the item's existing typed status
and content/identity validation; raw field-presence checks distinguish actual
fields from serde defaults. `SlotMap::complete` combines that evidence with
agreement between the submitted completion and the merged item. Its
`completion_uncertain` flag records inconsistent call IDs, unknown openings or
recovered snapshots. A steering boundary requires at least one observed slot,
no active slots and no uncertainty. Lenient done-only recovery without an opening
continues to ordinary terminal processing rather than authorizing an early cut.
Steering therefore extends the existing completion transitions and consuming
finalizer; it has no second parser, completion classifier or output-item hierarchy.
Only received usage is retained; a cut round may lack terminal usage accounting.

The pipeline's HTTP/SSE streaming entry is `RoundIngestion::push(ClassifiedSseLine)`.
It normalizes the data using the accumulator's fixed validation policy, then calls
`RoundIngestion::push_frame(EventFrame)`. Already normalized events enter at that
same method. Each frame goes through `ResponseAccumulator::process_event_frame` for validation
and assembly, then through the tool translator. When a sampled stop completes before an item
opens, ingestion supplies the missing message events and matching terminal snapshot. The message
goes through the usual output-index slots under either validation policy. `GatewayStreamAccumulator`
continues to own client sequence numbers and output offsets. Native adapters should
produce the existing `EventFrame`/`EventPayload`/`SSEEventType` representations; a second
inference-event enum or output-item assembler is unnecessary. `ExecutionContext::with_direct_inference`
selects the native backend for inference rounds and compaction. `decode_upstream` uses the same pipeline for buffered bodies.
For function events,
`accumulated_function_call(output_index)` exposes a borrowed typed call and its folded
arguments. `finish` applies SSE end-of-stream policy; `finalize` preserves the status
loaded from a complete JSON body.

When adding an output-item kind, extend its typed construction and completion logic in
`types/io/output.rs`, the variants and exhaustive dispatch in `accumulator/active.rs`,
and completed-item measurement in `executor/response_budget.rs`.

Retained-byte accounting stays in synchronous ingestion. `response_budget.rs` defines
one comprehensive `RetainedSize` measurement and `RetainedAccount` for charging growth
and reconciling completed items. Its private `response_budget/input.rs` implements
canonical input and accepted-steering measurement through that same trait. Every unbounded collection entry has a structural
charge, including empty JSON values and web-search queries; unrestricted string fields
such as message `role` and message content `type` count by length. Bounded enums,
including reasoning content kinds and item status, need no variable charge. Reasoning
text and summary parts each charge a container plus text bytes; opaque state charges
its decoded string bytes. Delta text and new part containers are charged before growth.
Completion uses the existing `ApplyDone`/`MergeDone` policy and measures its effect;
reasoning text/summary completion measures only the inserted part and its corresponding
streamed counter; shell command completion measures only its command and current buffer.
Both avoid rescanning preceding parts or static nested metadata. Full measurement is reserved
for item completion and final reconciliation. `slot.rs` charges supplied identities before
index insertion or late binding; IDs shared by a typed item and its indexes count once
logically, including pending kinds with no typed snapshot yet. `accumulator/details.rs`
charges retained terminal errors and incomplete reasons under the same JSON/SSE measurement.
The accumulator also merges the sampling values in each `EventPayload::Response`, so a stream
that steering cuts before its terminal event, or whose terminal event omits them, still reports them.
Charges are cumulative without refunds.
A rejected completion may temporarily allocate its single bounded wire payload before
ingestion drops the failed round.

#### `translate/` — tool-specific public-shape translation

`TranslationDispatcher` is a synchronous inline dispatcher. It owns per-call
translation state, classifies each validated function call from an owned
`TranslationContext`, and routes client-executed tools to their specific
`ToolTranslator` implementation:

- `FunctionHandler` → `FunctionTranslator`
- `CustomHandler` → `CustomTranslator`
- `ShellHandler` → `ShellTranslator`
- `CodexNamespaceHandler` → `FunctionTranslator` (a member call streams as a function call)
- `ToolSearchHandler` → `ToolSearchTranslator`

This is the reverse side of upstream canonicalization. The model emits the canonical
`function_call` shape. For a client-owned tool, its associated translator restores the
public Responses wire item and its SSE lifecycle (`output_item.added`, type-specific
delta/done events, and `output_item.done`). The ordinary function translator preserves
the function-call shape; custom, namespace, and tool-search translators restore their
specific public forms.

The private `HasTranslator` association lives in the executor so tool handlers do not
depend on SSE or executor types. `TranslationContext` is an owned snapshot of the
registry facts and request metadata needed for classification and restoration. It
provides each round's tool classification and owns final restoration of public tool
declarations, custom/namespace shapes, tool choice, and tool-search metadata.
`TranslationContext::is_client_call` is the one client-or-gateway decision the dispatcher and
the classification predicates read; the dispatcher then routes a client call by its `ToolType`.
A function call's public form (its `fc_` ID, `async` marker, namespace member name, and a
deferred function's self-namespace) is decided once,
on the model-visible name, by `function_call_rewrite`; `normalize_output_item` applies it
to typed output and `normalize_wire_item` to provider JSON (`item` frames and snapshot
`output`), so the stream and the final response cannot disagree. Upstream tool-search
output is checked by one `SearchOutputRules`: the JSON and SSE entry points use its strict
parse, unique `call_id`, and finished-call rule, and the typed output uses its `call_id` check
before projecting calls by the round's status. All three apply it to the calls
`is_client_tool_search` classifies as the client's search; a hosted search is the gateway's
own call.
Nonempty provider message IDs without the public `msg` prefix receive `msg_` during
translation. Message events and final JSON/SSE snapshots use the same public ID;
ingestion retains the provider's original identity for lifecycle validation, and
`RoundIngestion::finish` returns the round with it: `RequestContext::inject_ids` stamps the
response ID, conversation, and parent once on the payload, as `inject_wire_identity` does on
provider events that carry a `response`. Client
item-ID validation (`InOutItem::admit`) remains strict, so returned history can be submitted unchanged.
Output-text `logprobs` use the existing nullable-vector deserializer: missing and
null values become an empty vector and serialize as `[]`. Wire normalization uses
the same default so content parts agree with item and terminal snapshots;
populated log probabilities are preserved through continuation and storage.

Async client tools are marked from the same snapshot: the registry's async tool names
(`ToolRegistry::async_tool_names`) are copied into the context. The dispatcher creates each
call's translator with its `CallExecution`; for an async call, the function and custom
translators build the public `output_item.added`/`done` items from the typed accumulated call
and mark them with `mark_async_call`; final output and snapshot normalization take the marker
from the call rewrite, decided before namespace restoration renames the call.
Later stages read the marker from the call item itself.

Gateway-executed types (`Mcp`, `WebSearch`, `FileSearch`, and `CodeInterpreter`) are
classified as gateway calls by the dispatcher, which suppresses their canonical
upstream function-call lifecycle. `gateway.rs` owns their execution result mapping and
synthesizes their public item lifecycle because the gateway knows when execution
starts, completes, or fails. `GatewayStreamAccumulator` then assigns cross-round
sequence numbers and deduplicates response start events.
Events that arrive before a function name is known are buffered with a 256 KiB total
byte limit and replayed when the call resolves.

Shell functions are restored to `shell_call` and command SSE events for client
execution. Shell is not gateway-executed: `ShellHandler` deliberately does not
implement `GatewayExecutor`, so the gateway never runs shell commands on the
model's behalf. PR #264 removed the optional shell executor to keep execution on
the client; RFC #352 proposes a gateway-executed shell backend as future work.
The client executes each call and submits a `shell_call_output` item with the
same `call_id`.

#### `relay.rs` and `gateway_accumulator.rs` — continuous client SSE

`StreamRelay`, owned by `AgentPipeline` for the whole response, is the only owner of
the client sink, cross-round presentation state, the current round's output offset,
the deferred-frame buffer, and `RelayLimits`. Callers state a frame's origin by the
method they call; none of them passes a sender, accumulator, or offset:

| Method | Frames | Transforms |
| --- | --- | --- |
| `accept` | One translation from ingestion | Withhold terminal response events for the engine, defer or present each frame, then release what a moved defer window no longer hides. |
| `emit_upstream` | One translated provider frame | Restore the public response IDs (`RequestContext::inject_wire_identity`) and rebase the output index onto the round. |
| `emit_local` | Gateway-synthesized and multi-agent frames | None: they already carry public IDs and absolute indexes. |
| `release_deferred` | Deferred provider frames that a `Release` admits | As `emit_upstream`. |

`begin_round` sets the round's offset and rejects a new round while the previous round
still holds deferred frames. `emit_upstream` is the only place an output offset is applied.
Every method reaches the sink through one private `send`, which presents client SSE and
WebSocket response frames with `GatewayStreamAccumulator::present`: stamp and serialize on a
copy of the presentation state, which the sink commits once it accepts the frame. The relay's constructor fixes its
sink: `StreamRelay::client` for the bounded SSE channel, `response` for a retained
WebSocket response's `ResponseEventSink`, `agent` for a multi-agent round's
`AgentFrameSink`, and `detached` for collect-only and JSON execution. `AgentPipeline::new`
takes the configured relay, so the pipeline never handles a sender, and the request's upstream headers, which every
upstream call of the pipeline and of the round and compaction tasks it spawns sends.
Sequence and response-start deduplication state is committed after the sink accepts
the event, so a failed serialization, closed receiver, or cancelled send cannot consume
it. Enqueueing is not client receipt or playback acknowledgement, and this does not
make an interrupted pipeline resumable or support retrying an already rebased frame.

The relay defers provider frames at and after the first hidden gateway-call index, and
index-less frames while that window is open. The buffer keeps release order on entry:
indexed frames by output index, then index-less frames, each in arrival order.
`RelayLimits` bounds it by 1024 entries and 256 KiB of serialized wire data by default.
A single frame over the byte limit is rejected on its own terms, and no limit drops a
frame. A frame's charged size is refunded only when the sink accepts it, so a cancelled
or failed release keeps the remaining frames and their byte account. These limits are
separate from response assembly, retained session state, and total process memory. A
slow client applies backpressure through the bounded sink and never moves frames into
the deferred buffer.

`release_deferred` is the one release path. It runs when the defer window moves during
a stream; after gateway execution, once per output item, so each item's deferred frames
follow its synthesized gateway lifecycle; and, when an upstream round fails, before the
terminal event without executing gateway tools.

The Responses `BoxStream` owns its orchestration future directly. It polls that future
and the existing bounded event receiver on the consumer's task; there is no detached
producer, asynchronous abort reaper, or producer `JoinHandle`. When the consumer stops
polling, the orchestration future stops with it. Dropping an unpolled or active stream
synchronously drops its producer, active per-request tool futures, and continuation lease.
A multi-agent run is the exception inside that future: its rounds are tasks owned by
`RunOwner`. They progress only until the bounded frame channel is full, and dropping the
stream drops `RunOwner`, which aborts them without joining; each stops at its next await
point and its result is discarded. Remote services and shared HTTP/MCP connection drivers
still have their own lifetimes; dropping a local future does not undo external side effects.

Producer completion and panic both dispose of the producer future before draining
accepted events in order and exposing one outcome. Panic isolation uses `catch_unwind`
and a typed, static client error; it does not alter the process panic hook. On success,
the engine still validates terminal size and persists/publishes the checkpoint before
yielding completion. Cancellation during storage waits drops the pending persistence
future through the same owner. WebSocket responses run through the retained owner in
`engine/retained.rs`, which owns prepared response startup and the running task,
then cancels and joins execution explicitly; a multi-agent run cancels and joins its
rounds through the coordinator's cancellation arm.
Their `wait_until_idle` lease fences remain in place.

`executor/response_events.rs` retains the response's sequence owner and bounded
delivery queue after execution. Typed steering controls can follow terminal events
without restarting output-item assembly. Its monotonic boundary watch requests a
safe cut without cancelling started work. Creation receipts, execution outcome and
actual task joining are separate facts: only sink publication constructs a receipt,
and only `ResponseRunOwner::join()` marks the producer joined. The adapter uses
both facts to resolve a successor's accepted input exactly once.

`GatewayStreamAccumulator` carries only cross-round presentation state: monotonic
`sequence_number`s and deduplication of response start events. It holds no `OutputItem` assembly state and no sink. Sending is awaited before
ingestion continues, so sender closure or delivery failure propagates through the live
pipeline. After the producer finishes, `engine/streaming.rs` takes the state back from
the relay and renders the terminal event on a clone, which it discards if persistence
fails; cloning copies a few scalars.

#### `gateway.rs` — the tool-loop's building blocks

The round-by-round loop belongs to `engine.rs::EngineOrchestration`. `gateway.rs`
supplies the planning, execution, projection, and continuation helpers it calls each
round:
- `GatewayScheduler::plan` creates one slot per gateway-owned function call. Each slot
  owns the original item index, public output index, typed `GatewayBinding`, and
  lifecycle projection; a missing executor is represented by an explicit slot rather
  than omitted from a parallel vector. `GatewayScheduler::results_in_order` runs the planned
  calls as a `FuturesOrdered` and yields one `GatewayCallResult` per slot in model call order,
  each as soon as it and every earlier call have finished. A `tokio::sync::Semaphore` from
  `GatewayScheduler::execution_slots` limits active tool executions in that round using
  `tools.max_concurrent_gateway_calls`
  (default `5`, configurable through `AGENTIC_MAX_CONCURRENT_GATEWAY_CALLS`). This
  nonzero setting is carried by the owning `ExecutionContext` into each scheduler;
  the permits are local to the round, not a process-wide or cross-request limit.
  Completion may occur out of order, but results are delivered in model call order.
  `gateway/lifecycle.rs::drive_in_order` runs that stream in a producer joined with the
  event emitter: each result goes into a channel with one slot per call, so a slow client
  never stalls tool execution, and every started call is drained before the round returns,
  even after an error. The permit limit bounds execution, not the number of planned call
  futures waiting for permits.
- A normalized `web_search` function call may batch at most five queries. The JSON
  Schema advertises the ceiling and the handler enforces it again because normalized
  web search currently uses non-strict arguments. Provider searches acquire a shared
  handler semaphore initialized from `tools.max_concurrent_gateway_calls`, preventing
  batched calls from multiplying the configured outbound concurrency. Results remain
  collected in query order for the public `web_search_call.action.queries` projection.
- Each bound call first acquires its optional same-tool exclusion permit, then a
  round execution permit, then a materialization permit shared by cloned scheduler
  policies (also used by MCP discovery, with a limit of 16). Waiting for same-tool
  exclusion does not consume a round permit; waiting for materialization does. A call
  whose plan carries a `PlannedResult` (a hosted search, answered when it is planned) takes
  no permit and is never executed: its result is recorded within the same
  `agentic.tool.execute` span, bounded and budgeted like an executed output. The
  independent 60-second timeout wraps `GatewayBinding::execute` only after all
  permits are acquired. These permit waits do not count toward it, so it is not a
  deadline for the entire round or total call latency. Timeout, execution, and tool-config
  failures become failed tool outputs that can be fed back to the model instead of
  failing the whole response. A gateway-owned tool without an executable
  binding likewise produces an error tool call output.
- Parallel safety is a per-handler contract. `GatewayExecutor::supports_parallel_execution`
  defaults to `false`; registration turns that into a `GatewayBinding::self_exclusion`
  semaphore. The semaphore serializes only simultaneous calls to the **same
  model-visible tool name**. It never blocks different tools from running concurrently.
  MCP and web search opt into same-tool parallel execution.
- `max_tool_calls` admission lives in `gateway/admission.rs`. `AgentTurn` owns one
  `BuiltInToolCallBudget` per response, and `GatewayScheduler::plan_with_budget` admits
  gateway-executed calls in output order before any call runs, so concurrency cannot exceed
  the limit. A call over the limit is a refused slot: it never reaches its handler, opens no
  `agentic.tool.execute` span, and returns the limit message as its tool call output. The first
  refused call with a public item keeps its started item (`web_search_call` at `searching`,
  `code_interpreter_call` at `interpreting`); refused MCP calls and later refusals have no public item, and
  `public_item_index` keeps later public indexes contiguous for deferred frames. After a
  refusal, `AgentPipeline` withholds gateway-executed tools from later upstream requests
  without changing the persisted `enriched_request.tools`.
- Each scheduler slot retains its `GatewayEventPlan`; `gateway/lifecycle.rs`'s `emit_gateway_start_events` and
  `emit_gateway_completed_events` synthesize public lifecycle events for gateway-executed
  web search, MCP, and optional code-interpreter calls from those same slots. A code-interpreter
  call emits `output_item.added`, `code_interpreter_call.in_progress`, the
  `code_interpreter_call_code.delta`/`done` pair, `code_interpreter_call.interpreting`,
  `code_interpreter_call.completed`, and `output_item.done`, with indexes from the plan and
  sequence numbers from `StreamRelay`. The dispatcher suppresses the canonical upstream
  `function_call` lifecycle after classifying the call as gateway-executed. Native upstream
  `code_interpreter_call` items instead follow the accumulator's typed lifecycle and pass through;
  contradictory item kinds at one output index are handled by ingestion before translation. The
  ordinary path (`emit_calls_in_order`) announces the calls up to the first follow-up item (a
  hosted `tool_search_output`, from the call's `PlannedResult`), executes the round
  concurrently, and emits each completed/failed
  lifecycle in call order as soon as the call and every earlier one have finished; after a
  follow-up item it announces the calls up to the next one.
- Streaming may receive client-visible output interleaved with gateway calls. In that
  case `engine/agent_turn.rs::execute_round_output` executes the same `GatewayScheduler`
  concurrently while `gateway/lifecycle.rs::relay_round_events` walks the output items in
  order: each item's synthetic gateway lifecycle is presented as soon as its call finished
  (a call not announced up front is announced just before), followed by that item's
  deferred upstream frames through `StreamRelay::release_deferred` with `Release::Item`,
  which presents them at the item's `public_item_index`. Concurrency and wire ordering
  are therefore separate concerns.
- `public_output_items` is the public projection: custom function calls become
  `custom_tool_call`; gateway-owned internal function calls become their handler's
  public item (`web_search_call`, `mcp_call`, `code_interpreter_call`); client-owned
  function calls remain function calls. A gateway call no executor can run (a declared
  `file_search`) leaves the public output, like a hidden `max_tool_calls` refusal. The
  gateway's `function_call_output` results feed only the next round's model input;
  history stores the public items.

The round decision remains in `engine.rs`, after gateway execution:

| Decision | Condition and state transition |
|---|---|
| `RequiresClientAction` | At least one synchronous client-owned call or `mcp_approval_request` exists. Any gateway calls from the mixed round have already executed; their internal calls/results are recorded before returning. |
| `Done` | No gateway result and no client-owned call remains, or only async client calls remain on the last permitted round or after two consecutive async-only continuations. Finalize accumulated output and usage; a multi-agent turn finishes with the calls pending. |
| `Continue` | Gateway calls ran, or the only client calls are async (`ClientCalls`), and round budget remains. Append the upstream output plus gateway results, set `tool_choice: auto`, and infer again; pending async calls stay in the input, and `tool/async_execution.rs` adds a note after each one in the upstream copy. |
| `Incomplete` | Gateway calls ran on the tenth round. Record the final calls/results and return `status: incomplete` instead of leaving a dangling call. |

A call to an MCP tool that needs approval becomes an `mcp_approval_request` in one place, before the round looks for
client-owned calls: `ToolRegistry::request_approvals`, right after `ensure_loaded_calls`. The next request answers it
with an `mcp_approval_response`. History is the only approval state: `CallLedger` in `pending_calls.rs` tracks a request
like a client-owned call, whether the items come from a stored response, a conversation or the request itself. It
refuses a turn that does not answer every open request once, and rehydration keeps the approved requests whose call has
not run on `RequestContext::approved_mcp_calls`. `AgentTurn::run_approved_calls` runs those before the first inference
round, like any other gateway call, and their `mcp_call` items name the request in `approval_request_id`. Answering
approvals preserves that turn's `tool_choice` for its first inference round: `none` forbids new calls while still
allowing an approved call to run, and `required` still requires a new model call. The selector is relaxed only after
an inference round continues into another round.

`parallel_tool_calls` is an upstream model-generation preference, not a gateway
scheduler switch. It is forwarded to vLLM for all supported declaration mixtures and
defaults to `false` when omitted. Whatever calls the model emits are executed under
the per-round execution permit limit and each handler's same-tool safety policy.

#### `messages_context.rs` / `messages_loop.rs` / `messages_request.rs` / `messages_stream.rs` / `messages_tools.rs`

Messages sends Anthropic requests to the upstream `/v1/messages` endpoint. Both JSON and SSE
use the shared HTTP inference transport and execute admitted tool bindings through
`gateway::execute_gateway_call`. The round limit lives in
`executor/engine.rs` and the execution timeout in `executor/gateway.rs`, shared with Responses.

After a complete round, `messages_round.rs` decides whether to execute gateway tools, return client
calls (including pending MCP calls), or finish. It also owns the client-visible stop correction
and thread retention policy. Streaming can deliver text as it arrives, but a round must reach
`message_stop` before it can trigger tool execution or checkpoint publication.

```mermaid
classDiagram
    MessagesStreamAccumulator ..> MessagesEvent : ingests
    MessagesStreamAccumulator ..> IngestedEvent : returns
    MessagesStreamAccumulator ..> MessagesRoundDecision : completes round
    MessagesRoundDecision ..> ThreadRetention : selects checkpoint state
```

Both paths dispatch `types/messages/tool_call.rs`'s `MessagesToolCall` through
`messages_tools.rs`'s `execute_gateway_calls`, so admission, execution, and the
fed-back `tool_result`s cannot differ between them. Streamed arguments are parsed
once when consuming the buffered block; history and execution share that input,
with a typed error retained independently of the legacy empty history fallback.
Opaque history fields and block order are preserved. Budget admission and
history/tool-choice mutation keep their existing owners.

Calls are admitted sequentially in model order before any of them starts, then execute through
the same permit-acquisition path as Responses. Each round has a fresh window of
`tools.max_concurrent_gateway_calls` executions (default 5). Calls acquire their
binding's same-tool exclusion before a round slot, then a materialization permit from
the policy shared by the `ExecutionContext`. Aliases resolve to the same binding and
therefore share its exclusion. The 60-second execution timeout starts after all three
permits are acquired; permit waits are not part of that timeout. Refused calls and
missing handlers return error `tool_result`s without acquiring execution capacity.
Results remain in model call order even when later calls finish first, and a completed
call immediately releases capacity for a waiting call. The owning loop polls these
futures directly; dropping it releases active and partially acquired permits and drops
pending executions. Remote side effects are not undone by local cancellation.

This bounds active execution, not the number of waiting call futures, accumulated
content, or retained tool outputs. Those Messages resource limits remain tracked in
[#313](https://github.com/vllm-project/agentic-api/issues/313).

A native `web_search` declaration's `max_uses` is a request-wide budget of
searches, not of calls. The normalized tool sent upstream lets one call batch several
`queries`, so a call is charged for every query the handler would run, counted by the
handler's own argument parser. A call the remaining budget cannot cover is refused
whole with an error `tool_result` and leaves the budget untouched, so a later call that
fits still runs. A call whose arguments cannot be parsed performs no search and is not
charged.

A native `web_fetch` declaration is handled the same way (`tool/web_fetch`,
#408): the upstream sees an ordinary `web_fetch` function tool with a single `url`
argument, and the gateway executes the call. The Messages adapter
(`messages_request.rs`) checks the version, citations, cache settings, allowed callers,
and budget on the typed native declaration. The shared declaration conversion supplies
`WebFetchToolParam`; its `to_function_tools` path produces the upstream function schema.
`GatewayExecutors::require_web_fetch` is the one owner of the operator switch, used by
registry construction and by `count_tokens` alike. Ownership is request-scoped and
derived from the registry (`GatewayToolMap::for_registry`): the `web_fetch` name
is gateway-owned only when the request-scoped registry bound it to the gateway executor,
which only a native declaration does, so a client function that happens to be named
`web_fetch` stays client-owned. The fetch budget is separate from the search budget and
counted in fetches; every admitted call is charged whatever its outcome, and a call whose
arguments carry no URL is not. Two rules live in the loop rather than the handler because
only the loop holds the conversation: the budget, and the Anthropic rule that a URL must
already appear in a user message or a `tool_result` (including gateway `web_search`
and `web_fetch` results) before it can be fetched. The handler owns everything else — URL admission, the
address policy and DNS pinning applied to every redirect hop, domain filtering,
HTML-to-text extraction, the content limit, and the `max_concurrent_gateway_calls`
ceiling on fetches in flight — and answers documented failures in the
`web_fetch_tool_result_error` shape as a `ToolOutput` with a failure status, which the
loop reports as `is_error` without reading the output. Retrieval sits behind the
crate-private `WebFetchBackend` trait; the built-in HTTP backend is the default.

Both tools are executed in every version `types/messages/tools/versions.rs` lists (`NATIVE_WEB_SEARCH_VERSIONS`,
`NATIVE_WEB_FETCH_VERSIONS`; #419). Each `NativeToolVersion` records what its version
defines beyond the basic one, as Anthropic documents it, and the adapter reads those
fields rather than comparing version strings. A dynamic-filtering version's default
caller is code execution, so its declaration is accepted only when `allowed_callers`
includes `"direct"`, and is then rewritten into the basic version's function tool. The
fetcher keeps no cache and the gateway never calls a tool from code execution, so
`use_cache` and `response_inclusion` are accepted on the versions that define them; on
every other version of either tool they are refused. The registry seam
(`tool::declaration::web_search_config`) reads the shared settings of every listed
version, so a later version keeps its domain lists and location, and the rewrite itself
reports whether it changed a declaration, which is what `count_tokens` uses to decide
whether to forward the rewritten body.

Both loops take a `MessagesRequestContext`. `MessagesRoundInput` holds the conversation as
`Vec<MessageParam>`, the selected tool choice, the stream setting, and the remaining upstream
options. Native and MCP replay update that same conversation. Each inference round serializes it
with those options. Provider blocks and extension fields survive replay and thread rehydration.

`append_round` also changes a fulfilled forced `tool_choice` (`any`, or `tool`
matching a returned gateway call result) to `auto`. The first round retains the
client's selector; later rounds can answer from the tool result or choose another
tool. Parallel-use settings and extension fields remain intact. Rounds containing
client-executed function tools return before this mutation. Threaded requests retain
the resulting conversation in the independent Messages database store.

`MessagesToolChoice` models `auto`, `any`, `tool` with a non-empty name, and
`none` as an exhaustive enum. It retains parallel-use settings and flattened
extension fields. The context updates the selector in the round input when a forced call has
been fulfilled. Malformed gateway-tool requests return HTTP 400 before inference. Pass-through
requests retain their original bytes unless earlier gateway server-tool blocks need replay;
the upstream validates the forwarded request.

vLLM can label a completed, explicitly named tool call `end_turn`. The shared
request context accepts that stop only when the selected gateway tool appears in
the round. Streaming additionally requires `message_stop`; client-executed
function tools and truncated rounds remain terminal. A completed client-executed
`tool_use` is surfaced with public `stop_reason: tool_use`, correcting vLLM's
`end_turn` in JSON and the final SSE `message_delta`. The shared decision in
`messages_round.rs` marks completed mixed rounds as waiting for client results.
JSON and SSE return pending MCP calls alongside client-executed calls and defer MCP
execution. Native server-tool calls follow their existing terminal policy. The next user message must contain only
matching client `tool_result` blocks. Request preparation validates the pending calls
against the current registry before execution. Their results lead the new response and
refer to the previous call IDs; completed historical calls do not run again.

Internal gateway `tool_use` blocks never reach the client directly. Native calls stay
hidden when the stop reason does not permit execution. MCP calls use the same typed
call/result projection in JSON and SSE. A truncated round retains its stop reason
and executes no calls. A valid MCP call can be shown when the truncated round has
no client call. With client calls present, the gateway omits truncated MCP calls
from the response and checkpoint so the next request cannot resume them.
Invalid truncated arguments stay hidden. Invalid mixed-round arguments for `tool_use`
or the compatible `end_turn` fail the round before pending calls are published. Pending
terminal calls receive no result; gateway-processed calls return success or error
`mcp_tool_result` blocks. The internal assistant content fed back to the model retains
the original calls.

A call to a native server tool is shown rather than hidden (`messages_server_tools.rs`,
#409). When the client declared Anthropic's native `web_search` or `web_fetch`, each
call the gateway executes reaches the client as a `server_tool_use` block (id
`srvtoolu_gw_` plus the upstream `tool_use` id) and, after the round's other blocks, its
`web_search_tool_result` or `web_fetch_tool_result`. A call through an operator alias, a
plain function named `web_search`, and any call in a round the gateway does not run stay
hidden. `execute_gateway_calls` builds each native call's typed result block with its
`tool_result`, so JSON and SSE serialize one projection: the JSON loop returns the content
of every round, and the streaming accumulator holds the rest of a round once a native call
starts, releasing it in order at the round's end — the native calls as `server_tool_use`
blocks before they execute, or hidden when the round does not run them — then streams the
result blocks after execution.

The result block is the record of a call: the model's `tool_result` text is projected from
it on the live round and again on replay, so a returned turn reproduces the original rounds
exactly. `replay::replay_server_tool_blocks` runs at the start of both loops, in
`count_tokens`, and on the proxy path when a body carries a gateway id; it splits each
assistant message at the end of every run of result blocks into the round's `tool_use`
blocks and a user message of `tool_result`s, and refuses with HTTP 400 a gateway block that
is unpaired or repeated, or search content that does not open under the key. Replay is exact
for every round whose gateway calls were all shown. A hidden call leaves no block, so a round
that also ran one replays without it, and a round whose calls were all hidden leaves only its
other blocks, which join the next round; a fetch result carries its page text in the clear and
replays as sent. A search result carries the executor's result data sealed in
`encrypted_content` (`sealing.rs`: AES-256-GCM under a content key drawn per envelope by
HKDF from `AGENTIC_MESSAGES_RESULT_KEY`, or from a secret generated once per process; the
associated data binds the upstream id, the call's queries, and the result's position).
Results sealed under another key replay as a fixed note rather than failing the
conversation. A failed search shows its documented code, with the executor's detail
logged; a fetch result also carries the content type, truncation flag, and refusal message
the model read.

`MessagesUsage` reads known counters from each round's `usage`. `MessagesUsageTotals` folds them across
rounds, including hidden gateway rounds. The JSON message and final SSE `message_delta` report those
saturating sums. A streamed round counts its `message_start.usage` overlaid by its
`message_delta.usage`. Counters no round reported stay absent, the remaining `usage` fields
pass through from the final round, a single-round turn is returned unchanged, and a final
round that omits `usage` still reports the hidden rounds' counters. `usage.server_tool_use`
adds the gateway's successful native searches (one per query) and fetches to the counters
the upstream reported. When a JSON turn ends in an upstream error or round-budget
exhaustion, the error body's `usage` carries the counters observed up to that point
(committed rounds plus the failing round) as a partial total; no terminal round is
fabricated and no counter absent everywhere is invented. The error envelope itself marks
the turn incomplete, so the partial total needs no extra wire field.

`messages_connector.rs` normalizes connector declarations and replay within the existing
Messages request preparation. `McpServer` validates each local server's fields.
`tool/declaration.rs` converts matched servers and toolsets into `ToolDeclaration::Mcp`.
`ToolRegistry::build_with_handlers_guarded` discovers and registers enabled tools through the
same MCP client, outbound policy, bounded transport, materialization scheduler, and typed
bindings as Responses. JSON and SSE use those registered bindings for call ownership and
original MCP identities. The dispatch path retains shared call admission, scheduling, and
execution timeouts. Messages projects the result into its own wire blocks. The SSE
adapter retains the typed tool-call start block until serialization and emits the
call arguments separately in an `input_json_delta`.
Historical MCP blocks lower to ordinary upstream tool history without adding execution
bindings. Messages generation and token counting enter the shared preparation through
`ParsedMessagesRequest`. The request context retains the connector mode selected from
the admitted declarations and history, so discovery and replay share the same decision.
For thread continuations, selection uses the history and tool declarations restored from
the checkpoint. The counting input validates the fields it needs for local preparation
without requiring generation settings. Thread and pending-call admission belong to the
generation request.
Deferred definitions retain `defer_loading`; the explicit Messages hosted-search
version policy recognizes the regex and BM25 `20251119` declarations. An upstream-hosted search owns
loading and search, and the existing Messages accumulator folds its streamed arguments
for replay. See [MCP gateway integration](docs/design/mcp-gateway-integration.md) for the
connector contract and upstream support requirement.

`modes/messages_threads.rs` owns local Anthropic message-thread admission, rehydration,
exclusive continuation reservations, and bounded durable checkpoints.
`DecodedMessagesBody` decodes the HTTP body once for session scoping, routing, and
typed admission. For local generation, `ParsedMessagesRequest` carries the typed
`MessagesRequest`. Thread admission branches on its `thread` field. The shared
`ContentBlock` validates known blocks and preserves opaque provider blocks, including
media and upstream server-tool content. Explicit null and omission remain distinct
for create-only fields and retained block metadata.
`types/messages/thread.rs` defines the independent checkpoint, typed fixed-field
fingerprint, and error contracts. Checkpoints reuse `MessageParam`, `SystemPrompt`,
and `ToolParam`; MCP fingerprints exclude the authorization token by construction.
`storage/messages.rs` owns lease policy and cancellation; all thread queries live in
`storage/models/message_thread.rs`, with row-state and checkpoint-column conversions in `storage/types/`.
`ExecutionContext::messages` holds the Messages settings, replay key, and thread store.
The common schema verification and readiness paths include `message_threads`, its
columns, primary key, three CHECK constraints, and backend privileges. No Responses items, sessions, or stores are involved. The HTTP
adapter supplies the verified tenant and the received and forwarded headers. Thread admission
derives the owner, consumes the thread beta locally, and forwards the remaining betas. Core strips
`thread`, restores the checkpointed conversation, `system` and `tools`, and runs the Messages loop.
`modes/messages_threads/claude_code.rs` handles the explicit `claude-code-20250219`
compatibility extension: it removes reserved billing attribution before retaining
the prompt, permits unchanged repeated prompt/tool fields, and rejects mutations
before reserving the parent. This shares the same checkpoint and execution path
as ordinary Messages threads.

`events/messages.rs` normalizes upstream SSE data into Anthropic event kinds and block indexes.
`messages_stream/ingestion.rs` validates lifecycle order and updates the round state;
`messages_stream/blocks.rs` assembles content, including streamed citations. The wire adapter
in `messages_stream/wire.rs` handles client framing and index remapping. The runner publishes a
thread checkpoint before releasing the public terminal. Both loops decide retention from the
unfiltered round and remember fallback across rounds, so a hidden, truncated tool call cannot
seed a continuation. Publication consumes the parent's token-fenced lease
and inserts the child's checkpoint in one database transaction. Dropping an unfinished
reservation schedules a lease release in a `TaskTracker`; shutdown joins these
cleanup operations. A stale lease cannot publish a child or release its replacement.
The serving future polls expiry and renews active leases every ten seconds without
holding a database transaction across inference. See [the API guide](docs/api/index.md#messages)
for the five-minute lifetime, serialized-size budget, and crash recovery rules.

#### Background responses (`executor/background.rs`, `engine/background.rs`)

`background: true` on HTTP `POST /v1/responses` is taken by `ExecuteRequest::run_http`
before rehydration and runs as `ExecuteRequest::run_background`. Every other entry point
(WebSocket, split-execution hydration, `run`) still reaches the shared
`ensure_supported_parameters` check and rejects it. The work is split by ownership:

- **`executor/background.rs`** owns admission, ownership, cancellation, recovery, and
  shutdown, never inference. `BackgroundJobs` (one per `ExecutionContext`) holds two
  semaphores: `admitted` (`background_max_concurrent + background_max_queued` permits,
  taken with `try_acquire`, so a full instance answers `503` instead of buffering) and
  `running` (`background_max_concurrent`, awaited while a job is `queued`). There is no
  channel. A `std::sync::Mutex` registry maps response IDs to `CancellationToken`s
  (children of one shutdown token) and is locked only for map operations. Jobs run on a
  `TaskTracker`, which shutdown closes and awaits.
- **`engine/background.rs`** is the driver. After the same `prepare` a foreground request
  uses, it stores the turn as `queued` through `persist::enqueue_background` and spawns a
  supervisor. The supervisor waits for a run slot, claims the row, and runs `run_blocking`
  on a tracked task with a `BackgroundRun`, which keeps the admission `created_at` and makes
  persistence finish the queued row (`TurnOutput::Background`) instead of inserting one.
  It renews the lease while it waits, and stops the task on cancellation, shutdown,
  `background_timeout_seconds`, or a lost lease, by aborting and joining it. That drops the
  in-flight upstream request and gateway tool calls before the outcome is recorded. A
  panic arrives as a `JoinError` and becomes `failed`. The engine still owns the inference
  rounds, the tool loop, and persistence; there is no second execution loop.

The database row is authoritative, so instances that share one database (the Kubernetes
base runs two replicas) cooperate without a coordinator. Each status change is one
conditional `UPDATE` that names the statuses it may leave and its writer:

| Writer | May move | Condition |
|---|---|---|
| The owning job | `queued`→`in_progress`; `in_progress`→`completed`/`incomplete` (inside the persistence transaction); active→`failed` | `background_owner` matches |
| A client (cancel) | active→`cancelled` | none; the owner stops locally at once, or at its next renewal |
| Recovery | active→`failed` | `background_lease_expires_at < now` |

Terminal statuses are never left, so a race resolves to whichever update matches first;
a job that loses its row rolls back its item inserts and writes nothing. The owner renews
a 30-second lease every 10 seconds. Recovery runs at startup
(`ExecutionContext::from_config`) and lazily when a retrieval or cancellation reads an
active row with an expired lease; live instances, including this one, keep their jobs.
Retrieval reads by response ID with no principal check, like every stored-response route
([#107](https://github.com/vllm-project/agentic-api/issues/107)).

### `storage/` — persistence

- **`pool.rs`** — `DbPool = sqlx::Pool<sqlx::Any>`, driver-agnostic across SQLite and
  Postgres. `create_pool`/`create_pool_with_schema` and friends build and tune it
  (WAL mode + busy-timeout retry on SQLite, statement/lock timeouts on Postgres).
- **`backend.rs`** — `DatabaseBackend` (Postgres/Sqlite/Other) detection from a
  connection URL, plus URL redaction for safe logging.
- **`schema.rs`** — migrations and readiness (`PoolWithSchema::ensure_schema_ready`),
  including a path for a supervisor-managed schema that skips running migrations
  itself and just verifies compatibility. The PostgreSQL column/constraint/index contract lives in
  `schema/postgres.rs`; readiness probes live in `schema/readiness.rs`.
  See [Schema, migrations, and where data goes](#schema-migrations-and-where-data-goes).
- **`file_search.rs`** — portable file, vector-store, attachment, and chunk
  persistence. Migration `0011_file_search_vec_map.sql` owns the portable
  sqlite-vec row map; `storage/file_search/sqlite_vec_index.rs` owns per-store
  `vec0` virtual tables and index operations after the provider loads its trusted
  SQLite extension. Index staging and metadata publication share one
  `BEGIN IMMEDIATE` transaction. The default
  exact-search provider retains a 64 MiB serialized-corpus limit; sqlite-vec
  admits 256 MiB. Its keyword, hybrid, and filtered semantic paths use that
  same provider limit when they read chunks for exact ranking.
- **`conversation.rs` (tenant-scoped API)** — conversation and item CRUD. Item ownership is checked through
  the conversation so Responses-persisted items are visible too. Item writes share `lock_in_tx` with
  turn persistence, so concurrent writers get distinct sequence numbers.
  Removal detaches items rather than destroying history referenced by stored responses.
- **`models/` (private)** — one `sqlx::FromRow` row struct per table (`Conversation`, `Item`,
  `Response`) plus one SQL function per table operation (`create_in_tx`, `get`,
  `lock_in_tx`, ...). This is the literal DB row shape: JSON columns are still strings
  here. Query SQL is portable across SQLite and PostgreSQL; `lock_in_tx` is the one
  backend-specific operation, because SQLite has no row locks. `models/background.rs` holds the conditional
  updates on the background lifecycle columns of `responses` (`background_status`, `background_owner`,
  `background_lease_expires_at`, all `NULL` for a foreground response). `conversation::get_with_items` reads
  a conversation's `latest_response_id`, the latest turn's metadata, and its items in
  one `UNION ALL` statement and orders the items in Rust, so the database does not sort item data.
- **`types/`** — the only place stored JSON is read or written. Each column has one
  conversion pair:
  - `items.data` and `items.metadata`: `encode(&InOutItem) -> Item` writes the item's plain serde JSON and its
    typed `ItemMetadata { kind }` (input or output); `TryFrom<&Item> for InOutItem` reads them back. `data`
    never carries storage-only keys.
  - `responses.metadata`: `TryFrom<&ResponseMetadata> for String` and `TryFrom<&str> for ResponseMetadata`
    (effective settings, tool-search loaded tools, and a versioned multi-agent tree checkpoint).
  - `responses.snapshot`: `TryFrom<&ResponsePayload> for String` and `TryFrom<&str> for ResponsePayload`, the
    terminal response with full file-search results, for `GET /v1/responses/{id}`. Retrieval applies its own `include`.
  - typed conversation metadata on `ConversationData`.

  `ConversationSnapshot` carries a conversation's items and the `ResponseCheckpoint` a turn continues: the latest
  turn's ID and metadata, and the history rows, which the turn's response stores before its own items. Store rehydration fails if a row cannot be decoded; response rehydration also rejects missing
  referenced rows. It must not silently omit malformed reasoning from a continuation. `TryFrom<Response>`
  rejects malformed history references and effective metadata. Conversation rehydration also rejects a latest
  turn whose response is missing or belongs to another conversation. Storage errors omit parser diagnostics that
  could echo sensitive persisted fields.
  `InOutItem::into_input_items` turns a full
  history into the `Vec<InputItem>` used for continuation processing: stored
  `InputItem`s pass through, while stored `OutputItem`s go through
  `OutputItem::to_input_item()`. Every public item is retained in its public type, including `file_search_call`, `web_search_call`,
  `mcp_call`, and `code_interpreter_call`; `ResponsesInput::normalized_model_input` lowers them for the model
  ([What a turn persists](#what-a-turn-persists)). File-search results retain their passages so continuation can
  reconstruct the call and its evidence at the item's original position, after its reasoning.

  This conversion is **not** the model visibility boundary. The resulting enriched
  history still contains `InputItem::Compaction`, `InputItem::CompactionTrigger`, and
  `InputItem::McpListTools` for executor/registry decisions. Immediately before an
  upstream request, `RequestPayload::to_upstream_request` calls
  `ResponsesInput::normalized_model_input`: the latest compaction
  checkpoint is converted to an assistant summary and supersedes older context, while compaction triggers and MCP
  list-tools records and public collaboration items are removed. In particular, MCP
  list-tools remains available long enough for the registry to remember which server labels have already been listed,
  but it is never serialized to vLLM.
- **`conversation.rs`, `response.rs`, `agent.rs`** — `ConversationStore`, `ResponseStore`, and `AgentStore`: one
  typed function per operation, taking and returning `InOutItem` and storage types rather
  than rows (`create`, `get`, `rehydrate`, `persist`, and the item CRUD).
  `ResponseStore::get` decodes `ResponseData` at the store boundary; handlers and executor callers receive the
  typed value. Split commit reuses a checkpoint or, when its wire context omitted it, rehydrates the parent and
  resolves the turn's input against it.
  Conversation `rehydrate` is one query; response `rehydrate` reads the response row and then its
  history items. Conversation `persist` locks the conversation and appends the turn after whatever it holds
  then, as OpenAI does. A turn that answers the history's pending call fails with `conversation_locked` when another
  turn was stored since it rehydrated, because that turn had to answer the same call; writes run in one transaction
  via
  `pool.begin()` / `tx.commit()`. **These are not to be called outside `executor/` and `storage/`
  themselves.** The only sanctioned callers are `executor/modes/conversation.rs` and
  `executor/modes/response.rs`, and `executor/modes/agent_sessions.rs`, described above. (Integration tests and benches import
  them directly for fixtures — that's expected and fine; production code paths should
  not.)

Stored Responses snapshots are written in the same transaction as response history, into `responses.snapshot`.
Retrieval goes through `ResponseHandler::get_snapshot`, independently of upstream availability, and `input_items`
lists the history without the snapshot's output. Only the retrieval reads decode it (`ResponseStore::get_snapshot`, and
`get_input_items`, which counts its outputs), so a continuation, and a session checkpoint built from it, never
carries the parent's full response. A response stored without a snapshot, such as a `store: false` session checkpoint, remains
usable for continuation, but GET retrieval reports a conflict rather than fabricating status, usage, or output.

Stored responses are tenant-scoped. Every `ResponseStore` read and write takes the caller's tenant, and
`responses.tenant_id` records the owner; `get`, `delete`, child extension, rehydration, input-item listing, background
cancel, and background recovery all filter on it, so another tenant sees the same not-found as for a missing response.
`types/tenant.rs` derives the tenant from the verified OIDC principal as an opaque digest; requests authenticated with the
shared API key, or with authentication disabled, belong to `default_tenant`, and a client never chooses its tenant.
Conversations and their items are tenant-scoped too: the `/v1/conversations` handlers derive the caller's tenant, and
`ConversationStore` create, retrieve, update, delete, rehydration, item operations, and turn persistence take the
tenant. Rehydration and turn persistence treat another tenant's conversation as missing, a conversation turn's response
and items are written under the conversation's tenant, and background turn completion verifies the conversation belongs
to the response's tenant. Split execution carries the tenant in the signed `SplitContext`. Public item-ID lookups and
response history items are tenant-scoped to the response's owner.
Migration `0019_response_tenant_scoping.sql` assigns rows written before scoping to `default_tenant` because those rows
record no owner: API-key deployments keep access, while an OIDC principal receives not-found for its pre-upgrade
responses and conversations until an operator runs `agentic-server reassign-tenant --issuer <issuer> --subject <subject>
--response-id <id>...` or `--conversation-id <id>...`. That command reassigns the selected responses, their full
`previous_response_id` chain, and their history items, or the selected conversations with all of their responses, items,
and referenced history items, in one transaction; it refuses conversation turns selected by response ID, active
background responses, cross-conversation references, and rows owned by another tenant. Conversations created through
the HTTP routes before this scoping was enforced were stored under `default_tenant` and are recovered with
`--conversation-id`.

#### Enforcing storage ownership

Raw row models are not part of the public crate API; store pool accessors are private; `ResponseStore::get` returns `ResponseData`, so HTTP handlers and
executor callers cannot decode database columns themselves. Raw-row transaction and concurrency tests live
inside `storage/tests/`. Public integration tests use typed stores and inspect SQL only to verify persisted facts.

`scripts/check_storage_boundaries.py` runs in pre-commit and its CI job. It parses Rust syntax, excludes test-only
items, and rejects response/conversation store access outside their executor modes and request bootstrap, history JSON codecs in stores or models,
SQL outside storage or in the file-search service, duplicate default-tenant constants, Rust backup files, duplicate `ResponseCheckpoint` definitions,
and additional `persist*`/`rehydrate*` store entry points. This is an ownership check, not a Rust name resolver or a
proof that two arbitrary algorithms are equivalent; private modules and owner review enforce the remaining boundary.

`storage_contract_test` runs in Rust CI against SQLite and PostgreSQL. Its unchanged OpenAI recordings supply public
web-search, MCP, and code-interpreter records. It checks plain item JSON and typed metadata, order and identity through
both continuation paths, snapshot isolation, model-only lowering, and actual SQL statement budgets. The counter
observes SQLx query events and calibrates itself before assertions; a disabled logger fails the test. Budgets exclude
transaction control and connection housekeeping. They currently allow two statements for response rehydration, one
for conversation rehydration, three for persisting a continued response, and five/four for a SQLite/PostgreSQL
conversation persist. Complete executor turns are also measured: a `previous_response_id` turn allows five statements;
a plain-text conversation turn allows six/five on SQLite/PostgreSQL: one rehydration statement plus the five/four
persistence statements above. The response baseline includes the parent read still present in response persistence.
RFC #500's checkpoint follow-up can lower these budgets. A lower count is allowed. Increase a budget only with an
explicit owner-reviewed explanation.

The storage paths and the checks have explicit `.github/CODEOWNERS` entries. For merge enforcement, a repository
administrator must enable **Require review from Code Owners**, **Dismiss stale pull request approvals when new commits
are pushed**, and required successful checks for **pre-commit**, **rust**, and **postgres** in the `main` ruleset.
The inspected ruleset currently requires one approval but has code-owner review disabled and no required status
checks. Adding CODEOWNERS or a workflow does not itself change those repository settings.

The manually triggered `Storage performance` workflow runs the existing `storage_crud` Criterion benchmarks on the selected branch and `origin/main`
on the same runner, for 3, 30, and 300 history items. It uploads raw measurements and the statistical comparison as
`storage-performance`, and warns on reported regressions. Hosted runner timing is advisory: confirm a regression on a
stable machine before treating it as a timing gate.
For concurrency investigations, use the existing `storage_concurrent` benchmarks with matching database configuration. SQL budgets are deterministic CI gates; latency measurements
must include history size, concurrency, backend, and run variance before changing a hot path or adding a threshold.

#### What a turn persists

Stored history is the client-facing record of a turn: the items the client sent and the public output it received,
in that order. Model-facing shapes (the gateway's lowered `function_call` / `function_call_output` pairs, the assistant summary a
compaction item becomes, upstream-specific item forms) are never stored. They are built for each upstream request at the one
lowering point, `ResponsesInput::normalized_model_input`. `input_items`, conversation items, and continuation all read
the same rows, so they share one client-facing representation (`input_items` lists a turn's history without its own
output). File-search items retain their optional `results` expansion, even when the client did not request it.
`GatewayExecutor::public_output` selects its presentation on completion; stored-item retrieval uses the typed
`ApplyInclude` implementations. The presentation flag is not persisted, and history keeps the passages in the
same `FileSearchCall`. A change that stores a model-facing item, or a second copy of history in another shape,
breaks that contract.

One typed flow carries history through a turn:

- **Rehydrate.** Rehydration produces a `ResponseCheckpoint`: the parent's metadata and its ordered
  `history_item_ids`. The turn runs on it, and nothing reads the parent again to rebuild history.
- **Persist.** `write_turn` stores the request's own items, then the public output, and `ResponseStore::persist`
  extends the checkpoint's `history_item_ids` with the new rows. It re-reads only the parent row, to drop rows a
  deletion removed while the turn ran.
- **Sessions.** A WebSocket session publishes the same checkpoint in memory for the next turn on the connection. It
  is durable only when the request is stored; a stored child of an unstored parent stores the parent's history
  itself.
- **Background.** A background turn is stored when it is queued: `persist::enqueue_background` writes the request's
  items, the history it continues, and the `queued` snapshot through the same insert as `persist`, so `input_items`
  and continuation see its input while it runs. When the turn finishes, its job first takes the row
  (`background::hold_in_tx`, a write, so SQLite takes its write lock before the transaction reads), then appends the
  canonical items the turn added and its output to the history the row holds then, and stores the
  terminal snapshot. A cancelled or failed turn keeps its input and has no output. A conversation turn's items join
  the conversation only when it finishes, as OpenAI's do: enqueueing stores the input outside the conversation, under
  the IDs `persist::enqueue_background` assigns, and finishing adds that input and the output after whatever the
  conversation holds then and makes the turn the latest one.

What a continuation sees, and therefore what each turn's list holds, follows OpenAI's recorded behavior:

- **Compaction.** A single-agent continuation starts at the latest compaction a turn produced
  (`ResponseCheckpoint::continue_from_compaction` trims `history_item_ids`), so the list restarts at every
  compaction. Automatic compaction and `compaction_trigger` carry their retained user messages, including media,
  inside the compaction item; standalone `/v1/responses/compact` stores the window it built. Open async calls are not
  part of the item: automatic compaction keeps them as separate items next to it, and the standalone window returns
  them in their public form, so replaying the compaction item alone does not restore pending call IDs. A compacting turn keeps its own original input. Multi-agent continuations keep their full public history,
  with the agent tree in `responses.metadata`.
- **Compaction sent back as input.** `InOutItem::filter_for_compaction` decides what a turn stores of a request that
  carries a compaction. One from an unstored turn is used for that turn only: it and the items before it are not
  stored, except the user messages its window keeps. A stored compaction sent back stays history, and the stored
  window starts at it.
- **Items sent back by ID.** A client item that names a stored item takes the stored item's content, not what the
  client sent, and each occurrence gets its own history row, so a repeated public ID keeps every position. A stored
  turn may not resend an item the conversation or response chain it continues already holds: it gets the error for an
  ID repeated in its input, before inference. An unstored turn is not checked.
- **Deletion.** Deleting a response removes its rows from every descendant's `history_item_ids`, and a turn that
  was running at the time does not restore them.
- **Conversations.** A conversation turn stores the history it started from plus its own items, appended at commit
  after whatever the conversation holds then. A turn that answers a pending call, or runs with multi-agent enabled,
  must still continue the latest turn, and is refused with `conversation_locked` otherwise.

Evidence for each rule lives in the OpenAI and gateway cassettes (`compaction/`, `responses/`, `conversations/`). A
change to what is persisted needs the same: record OpenAI with the recorder, then the gateway, and assert both.

#### Schema, migrations, and where data goes

**One connection layer, portable queries.** The backend is chosen once, from the database URL: the default is a
SQLite file under `AGENTIC_API_HOME`; `DATABASE_URL` or the configured URL may select PostgreSQL. `pool.rs` owns
backend-specific connection tuning, and `schema.rs` owns backend-specific migration and verification steps.
Everything in `models/` is portable SQL over `sqlx::Any`: no backend checks, and no dialect functions such as
`json_each` or `json_array_elements_text`. `lock_in_tx` is the only exception. When a query seems to need
backend-specific SQL, restructure it (for example, two portable queries, or ordering in Rust) instead of branching.

**Migrations.** Schema changes are SQL files in `crates/agentic-server-core/migrations/`, embedded with
`sqlx::migrate!` and applied in order to both backends, so the DDL itself must be portable. Every database
migrates to the latest version on startup; supervisor mode (`AGENTIC_API_SCHEMA_READY`) instead verifies the
schema that an operator migrated.

- Never edit a migration that has been released. Add the next numbered file.
- Prefer `ALTER TABLE ... ADD COLUMN` / `DROP COLUMN` over rebuilding a table. Drop the indexes that use a column
  before dropping it.
- A column added to a table that may hold rows must be nullable or have a default. `NOT NULL` without a default is
  valid only in a migration that runs on an empty table (see below).
- After migrations, `apply_postgres_compatibility` widens the existing integer columns on PostgreSQL. Declare new
  integer columns as `BIGINT`.
- With each column change, update the row struct and its `models/` SQL, the conversion pair in `types/`, the
  supervisor-mode verification in `schema.rs` (the column list in `postgres_required_schema_column_count` and
  `REQUIRED_POSTGRES_SCHEMA_COLUMN_COUNT`), and the readiness probe in `schema/readiness.rs` if it writes that
  table.

**Incompatible data.** When a release changes how existing rows must be read, raise `MINIMUM_SUPPORTED_MIGRATION`
in `storage/schema/outdated.rs` to the migration that introduces the new format, instead of keeping decoders for the old format.
On startup, a database whose latest applied migration is older than that and whose persistence tables hold rows is
handled before migrating: the default SQLite database under `AGENTIC_API_HOME` is dropped and recreated, and any
other database (PostgreSQL, or an explicit `DATABASE_URL`) is rejected with an error telling the operator to reset
it, including in supervisor mode. A database an earlier release migrated but never wrote to migrates normally. A
migration at that version therefore always runs on empty tables.

The canonical file-search history fix does not change the schema or minimum supported migration. Earlier
file-search histories containing model-facing call/output pairs are unsupported; deployments with that history
must use fresh storage. Those histories are not migrated to the canonical item format.

**Column or metadata.** Each table has a typed JSON `metadata` column next to its ordinary columns. Decide where a
new piece of data goes by who reads it:

- `responses.metadata` holds what continuing a response needs: the model, effective tools, tool choice and
  instructions, tool-search loaded tools, and the multi-agent tree. Every continuation decodes it, and session
  checkpoints retain it, so keep it small.
- `items.metadata` holds storage facts about an item (its input/output kind), never item content. `data` is the
  item's plain serde JSON, with no hidden keys.
- Add a dedicated column when the data is read by a different path than continuation (for example,
  `responses.snapshot`, which only retrieval reads), is large, is filtered, joined, ordered, or indexed in SQL,
  needs a constraint (`NOT NULL`, a foreign key), or is updated on its own (for example, `history_item_ids`, which
  response deletion rewrites).
- Do not store a second copy of data another column already holds. For example, a response's output item IDs are
  not stored, because `snapshot` already contains the output.

### `tool/` — the tool framework

Wire shapes for tool declarations live in `types::tools` (see above); this module owns
the behavioral layer — routing, handler traits, normalization, and execution.

Every supported tool, whether client-owned or gateway-owned, implements `ToolHandler`.
That trait is the authority for validating a public declaration and normalizing it to
the fixed `FunctionTool` format understood by the upstream model. The outbound path is:

```text
public ResponsesTool declaration (read as a ToolDeclaration)
        │
        ▼
RequestPayload::to_upstream_request
        │
        ├─▶ ToolDeclaration::validate ──────────▶ ToolHandler::validate
        └─▶ ToolDeclaration::to_function_tools ─▶ ToolHandler::normalize
                                                     │
                                                     ▼
                                      canonical UpstreamTool::Function
```

`RequestPayload::to_upstream_request` is the only request-level seam that prepares
tools for vLLM. New callers must use it rather than rebuilding function schemas or
normalizing declarations in the executor. File search normalizes to a built-in
function contract and binds the request's configured vector stores. Code interpreter has a fixed
normalization contract in every build. Requests that declare it fail before
inference unless the binary includes the `embedded-code-interpreter` feature,
the operator enables it, and Eryx runtime readiness succeeds.

| Component | Responsibility |
| --- | --- |
| `ToolHandler` | Validate one supported public tool declaration and normalize it into one or more canonical model-visible `FunctionTool`s. |
| `ToolRegistry` | Provide the request's read-only name lookup for all available tools, including tool type, client/gateway ownership, server label, and any typed gateway binding. |
| Client `ToolTranslator` | Convert a validated canonical function call back to that client-owned tool's public output shape and SSE lifecycle. |
| `GatewayExecutor` and `gateway.rs` | Execute gateway-owned calls and map their start, completion, failure, result, and public output lifecycle. |
| `GatewayStreamAccumulator` | Project gateway and upstream lifecycle frames into one continuous, correctly indexed and sequenced client stream. |

- **`upstream.rs`** — the request's upstream view.
  `RequestPayload::to_upstream_request(&self, stream: bool, files: &ResolvedFiles)
  -> Result<UpstreamRequest<'_>, UpstreamRequestError>`, an inherent impl defined here because every step reads tool
  declarations, is the seam between the OpenAI-shaped request and vLLM's contract. It validates
  message content through `ResponsesInput::validate()` before normalization, then flattens Codex
  namespace tool members to model-visible names (into the tool layer's `ToolDeclaration`s),
  validates every declared tool (`ToolDeclaration::validate()`), and normalizes each
  supported model-visible tool to `UpstreamTool::Function`
  (`ToolDeclaration::to_function_tools()`). File search normalizes to a function taking `queries`;
  unknown typed declarations normalize to no upstream tool. A code interpreter
  declaration normalizes to a fixed function contract. The server request path
  checks runtime availability before it calls this conversion. Every
  declaration that does reach vLLM is `type: "function"`, because that's the only
  tool type it speaks. The conversion also resolves and validates `tool_choice`, lowers it once
  (`UpstreamRequest.tool_choice` holds the result), and applies `ResponsesInput::normalized_model_input`, the model
  projection: each `tool_search_call`/`tool_search_output` becomes the function call and output the model saw.
  It's called from `executor/upstream.rs`'s `model_request`, which builds the outbound request to vLLM.
  Input validation also runs before and after rehydration. It is separate from
  deserialization because raw proxy routing preserves unsupported content for the
  upstream to interpret; typed construction reports input and tool errors separately.
- **`declaration.rs`** — the protocol-neutral `ToolDeclaration`, the one concrete type the
  registry and the declaration helpers accept, and each API's conversion into it at its
  adapter boundary: `responses_declarations` (and `From<ResponsesTool>`) for the Responses
  wire enum, `registry_tools` for the Messages `ToolParam` blocks. What MCP discovery
  records on a declaration is propagated back into a Responses request's wire tools by
  `record_discovered_mcp_tools`, explicitly, where the request needs it for upstream use
  and persistence.
- **`normalize.rs`** — `validate()`, `tool_type()`, and `to_function_tools()` on
  `ToolDeclaration`. These are the declaration-level validation and normalization entry
  points used by `RequestPayload::to_upstream_request` on the converted declarations. Each supported variant's
  policy belongs to its corresponding `ToolHandler`: `FunctionHandler`,
  `ToolSearchHandler`, `McpHandler`, `WebSearchHandler`, `WebFetchHandler`, `FileSearchHandler`,
  `CodexNamespaceHandler`, `CustomHandler`, or `CodeInterpreterHandler`. Web search's fixed canonical builder
  is shared with `WebSearchHandler::normalize`; it remains one schema even though it has no
  per-declaration normalization state. The method name is plural because namespace and
  MCP declarations may expand to several model-visible function tools.
  The code interpreter normalizes to one fixed function contract in every build, while
  request validation rejects unavailable runtimes before upstream inference.
  Feature-enabled builds bind the ready private `CodeInterpreterExecutor` to the provider.
  `ResponsesTool::declares_async` (a property of the wire declaration) and
  `ToolDeclaration::declares_unsupported_async` answer which
  declarations make a tool async and which carry `async` where it is not accepted;
  `GatewayExecutors::validate_declarations` rejects the latter with its declared index.
- **`file_search/`** — `FileSearchHandler` normalizes the built-in declaration and
  projects typed call items and citations. Request preparation calls its `GatewayExecutor::prepare` hook to
  reject missing vector stores before JSON or SSE success. Citation validation uses the registry's
  gateway ownership; native upstream annotations survive unrelated requests and
  client-owned functions named `file_search`. Its shared `FileSearchService` handles
  file ingestion and semantic, keyword, and hybrid retrieval against
  injected `FileSearchRepository` and `FileBlobStore` implementations. The default
  repository uses `storage::file_search`, while the default blob store uses local
  files. `ExecutionContext::from_config` initializes these defaults; embedders may
  install a service with alternate providers. Files HTTP handlers delegate through `FileHandler`; vector
  store HTTP handlers access that handler's same service. See [file search](docs/api/file-search.md) for configuration,
  resource limits, and optional PDF ingestion.
- **`async_execution.rs`** — the model-visible hints for async client tools. A vLLM-served
  model stops at a call, so the gateway continues the response with the call pending.
  `FunctionHandler`, `CustomHandler`, and `CodexNamespaceHandler` normalization append
  the background-execution suffix to async tool descriptions, and
  `RequestPayload::to_upstream_request` calls `lower_async_calls`, which removes the public
  `async` marker from replayed calls and adds a `developer` note after each pending one.
  The texts equal the `upstream_hints` fixture, whose effect the recorder's `--sample` runs measured.
- **`handler.rs`** — the two traits every tool type reasons about:
  ```rust
  pub trait ToolHandler: Send + Sync {
      type ToolParams: Send + Sync;

      fn tool_type(&self) -> ToolType;
      fn validate(&self, params: &Self::ToolParams) -> Result<(), ToolError>;
      fn normalize(&self, params: &Self::ToolParams) -> Vec<FunctionTool>;
  }

  pub trait GatewayExecutor: ToolHandler + 'static {
      type ExecutionParams: Clone + Send + Sync + 'static;

      fn prepare<'a>(
          &'a self,
          params: &'a Self::ToolParams,
      ) -> Pin<Box<dyn Future<Output = Result<(), ToolError>> + Send + 'a>>;
      fn execute(
          &self,
          call_id: &str,
          tool_name: &str,
          arguments: &str,
          params: &Self::ExecutionParams,
      )
          -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>>;
      fn supports_parallel_execution(&self) -> bool;
      fn plan_gateway_events(
          &self,
          call: &FunctionToolCall,
          params: &Self::ExecutionParams,
      ) -> GatewayToolEventPlan;
      fn started_output(&self, call: &FunctionToolCall, params: &Self::ExecutionParams) -> Option<OutputItem>;
      fn public_output(
          &self,
          call: &FunctionToolCall,
          output: &ToolOutput,
          status: GatewayCallStatus,
          params: &Self::ExecutionParams,
      ) -> Option<OutputItem>;
  }
  ```
  `GatewayExecutor` requires `ToolHandler`: every executable gateway handler supports
  typed validation and normalization, but not every `ToolHandler` is gateway-executable.
  This inheritance is the ownership invariant: supported client and gateway tools
  share the same declaration contract before execution ownership matters.
  `ToolParams` describes the public declaration; `ExecutionParams` describes one
  model-visible executable entry. They intentionally differ for MCP: an
  `McpToolParam` declares a server, while an `McpDiscoveredToolParam` identifies one
  tool returned by that server. Gateway-owned registry types may also lack an executor
  entirely. Its `prepare()` hook validates request-scoped resources before inference; file search
  checks referenced vector stores here. Runtime hooks include `supports_parallel_execution()`, which
  controls same-tool self-exclusion, `plan_gateway_events()` creates the typed public
  lifecycle projection (and, for a tool that knows its result when planning, the
  `PlannedResult` recorded instead of executing), and `public_output()` shapes the
  completed/failed client-visible item. Every handler implements `started_output()` and
  `public_output()` itself, so every gateway call has a public item for the client and
  history; `plan_gateway_events()` defaults to `started_output()`. A web search executor
  registered with `GatewayExecutors::insert` builds its items with the public
  `web_search::started_output_item` and `web_search::output_item`. No hook builds model input: the gateway records
  the result's items, and the upstream projection lowers them.
  - **Client-owned** tools implement `ToolHandler` and have a translator association:
    see `function.rs` (`FunctionHandler`), `custom.rs` (`CustomHandler`), `codex.rs`
    (`CodexNamespaceHandler`), and `tool_search.rs` (`ToolSearchHandler`, for
    `execution: "client"`; `ToolSearchState` and `tool/catalog.rs` load replayed definitions,
    with `tool_search/validation.rs` checking search-specific rules the pending-call ledger
    cannot see). Their calls are returned for the client to resolve; the
    gateway does not execute them.
  - **Gateway-owned / built-in** tools implement both traits: see `web_search/mod.rs`
    (`WebSearchHandler`, backed by the configured `WebSearchProvider` in `web_search/you.rs`,
    `web_search/brave.rs`, `web_search/tavily.rs`, `web_search/searxng.rs`, `web_search/serply.rs`,
    `web_search/keenable.rs`, `web_search/sofya.rs`, or `web_search/searchapi.rs`) and `mcp/handler.rs` (`McpHandler`, backed by `mcp/client.rs`'s MCP protocol client and `mcp/pool.rs`'s connection
    pool).
    `web_fetch/mod.rs` (`WebFetchHandler`, Messages-only, backed by a `WebFetchBackend` —
    the built-in `web_fetch/http.rs` fetcher — with `web_fetch/policy.rs` for URL and
    address admission, `web_fetch/extract.rs` for HTML-to-text extraction, and the shared
    `domain_policy.rs` for the domain lists both web tools declare) follows the
    same pattern. Hosted tool search is bound to the request's catalog in `registry/hosted_search.rs`
    and supplies a planned call/output pair to the scheduler. These paths have no client translator association because the gateway owns
    their execution and public lifecycle.
- **`ownership.rs`** — `ToolOwnership::Client` versus
  `ToolOwnership::Gateway(Option<GatewayBinding>)`. A `GatewayBinding` combines the
  resolved executor, its typed `ExecutionParams`, and the optional same-tool semaphore
  derived from its parallel-safety declaration. A generic adapter checks the
  executor/parameter pair at construction and erases only that valid bound pair for
  heterogeneous registry storage. The scheduler therefore never handles untyped JSON
  configuration or downcasts. Keeping ownership explicit avoids inferring execution
  policy from whether a handler happens to be present.
- **`registry.rs`** — `ToolRegistry`, a request-scoped map from model-visible tool name
  to `ToolEntry { tool_type, server_label, ownership }`. Its responsibility is to keep
  the read-only catalog of every available model-visible tool for the request,
  including declared client tools, namespace members, built-ins, and discovered MCP
  tools. A lookup answers which tool type a name identifies and whether its ownership
  is `Client` or `Gateway`; a gateway entry may also carry its typed
  `GatewayBinding`. Its constructor,
  ```rust
  pub async fn build_with_handlers(
      tools: &mut [ToolDeclaration],
      executors: &mut GatewayExecutors,
  ) -> Result<Self, ToolError>
  ```
  is the stable entry point every caller uses to build a registry for a request —
  Responses passes the declarations `responses_declarations` converted from its
  `ResponsesTool`s and records discovery back with `record_discovered_mcp_tools`,
  Messages the `ToolDeclaration`s from `registry_tools` — **its signature should not
  change**. It resolves namespace
  members, inserts one entry per declared/discovered tool, and for `Mcp`/`WebSearch`
  pulls the actual executor from `GatewayExecutors` (discovering live MCP tools via
  `tools/list` in the process). The Messages dispatcher resolves the normalized call
  name to a binding and acquires the shared scheduler policy's permits before execution.
  The Responses `GatewayScheduler` resolves that binding into one call plan so
  execution, self-exclusion, item position, and lifecycle hooks cannot drift apart.
  `ToolRegistry::dispatch(call)` remains a direct, unscheduled routing helper.
  `ToolRegistry::requires_client_action(&OutputItem)`, implemented in `registry/client_action.rs`,
  decides whether a round must wait for the client. This ownership decision belongs to the registry;
  output-item types do not depend on the tool registry.
  After construction, consumers query this catalog for
  classification, ownership, and gateway bindings. `upstream.rs` snapshots its
  classification facts into a per-round `TranslationContext`, which translators use
  when restoring client-owned tool calls.

  MCP discovery history is also request-scoped registry state:
  `mcp_list_tools_items: IndexMap<String, Vec<McpListTools>>` groups records by
  `server_label`. Registry construction accepts the response's discovery history
  before materialization, so restored children can reuse the root's successful
  listing even when their forked message context omits it. Current declarations
  and allowlists still validate the tools exposed for execution. Successful listings,
  including empty listings, are reused for ordinary continuations. Expanding or
  removing `allowed_tools` keeps that discovery snapshot, as on OpenAI; narrowing
  permissions filters the available handlers. Compaction invalidates listings before
  the latest checkpoint, so the next continuation discovers the server's tools again.
  Preparation appends newly discovered listings to the parent request's enriched input,
  so subsequent restored agents reuse them without a separate discovery history. Each
  agent's model context still comes from its own stored history. This also applies when
  an MCP declaration is first added on a later turn. Discovery metadata
  does not activate an idle agent when the client returns its full history.
  Stateless agent restoration reconstructs the parent's loaded tool definitions at
  each spawn through `ToolSearchState`, so `fork_turns: none` removes messages without
  discarding inherited tool availability on a later client-tool continuation.
  Equivalent successful listings are suppressed in JSON and SSE; failed or changed discovery
  remains visible. Streaming clears the lifecycle records after their first emission.
  Returned public `mcp_call` history uses the common model-input conversion to
  recover its function-call/result pair using the current discovered binding,
  with retained listing names as a fallback. Alias assignment precedes request
  allowlist filtering so name collisions stay stable across continuations.
  Public records do not retain private inference call IDs; their public item ID
  identifies the reconstructed pair without changing client-owned call IDs.
- **`executors.rs`** — `GatewayExecutors`, a shared registry built once at startup and
  reused across requests. Configured MCP servers are the only lazily connected slot:
  clients and discovered handlers are created on demand and cached by `server_label`
  across requests; request-declared handlers are reused only within a request.
  With a retained successful listing, their connection is established only when
  a tool is invoked, so a passive continuation neither reconnects nor lists tools.
  `McpHandler` distinguishes spec-only, connected, and lazy connection states;
  members of a restored server share its initialization cell. Lazy connection and
  fresh discovery select the same trace-propagation policy: request-declared
  entries use `McpClientPool::from_request_entries` without propagated trace
  context or baggage; operator-configured entries use `from_config` with propagation.
  Fresh discovery remains eager. Client-returned schemas stay request-scoped; only actual remote
  discovery populates the configured-server discovery cache. The shared
  `WebSearchHandler` and the opt-in `CodeInterpreterExecutor` are built once at
  startup; the code interpreter is backed by an embedded Eryx sandbox, enabled
  by configuration, and the default config is disabled. These executors bind
  into the existing gateway scheduler, not a
  second tool loop. Client-owned
  tools (`function`, `custom`, `shell`, `namespace`) never touch this file; their registry
  entries are inserted with `ToolOwnership::Client` and no `GatewayExecutors`
  involvement. Shell is not gateway-executed: `ShellHandler` deliberately does
  not implement `GatewayExecutor`, so declaring a shell tool never grants the
  gateway permission to execute arbitrary commands (PR #264 removed the optional
  executor; RFC #352 proposes a gateway-executed shell backend as future work).

Shell item history is preserved publicly in storage. At the inference boundary,
stored shell calls lower into `shell` function calls through the standard
output-to-input conversion, and typed input conversions lower submitted shell
calls and outputs into their function-history forms. Call and output share one
`call_id`, just as declarations and explicit shell selectors are normalized to
their function representations. The client execution contract is described in
`docs/design/shell-tool.md`.

**To add a new tool type:**
1. Implement `ToolHandler`, including its typed `ToolParams`, for it.
2. If it's gateway-executed, also declare typed `GatewayExecutor::ExecutionParams`
   and implement `execute` — see `web_search/mod.rs`/`mcp/handler.rs`.
3. Wire it into `tool/normalize.rs`'s `validate`/`to_function_tools` match arms.
4. Wire it into `tool/registry.rs`'s `build_with_handlers` (an `insert_*_entry` call).
5. For a client-executed function shape, add its `ToolTranslator` and associate the
   handler in `executor/translate/client.rs`. Gateway-executed tools do not receive a
   translator association; their public events come from gateway lifecycle plans.
6. If it needs lazy per-request connection setup, add a slot to `GatewayExecutors` in
   `tool/executors.rs` and reference it from the registry's match arm for that type.

## `agentic-praxis`

Currently a placeholder (`src/lib.rs` is a comment describing intent). Per ADR-03, this
crate will eventually provide `HttpFilter` implementations, one per
`agentic-server-core` public function, composed into a Praxis filter chain with branch
support for tool-call looping — an alternative orchestrator to `agentic-server`'s axum
router, reusing the same core logic in-process.

## Quick reference: "I want to..."

| Task | Where |
|---|---|
| Add a new HTTP or WebSocket route | `agentic-server/src/handler/{http,websocket}/`, wire it in `app.rs`'s `build_router_with_auth` |
| Change request admission (authentication, rate limits, or gateway-raised errors) | The layer order in `app.rs`'s `build_router_with_auth`, then `auth.rs`, `rate_limit.rs`, or `error_response.rs`; startup settings in `startup/server_settings.rs` |
| Support a new upstream SSE event | `events/types.rs` → `events/normalize.rs` → `executor/accumulator/` → `executor/translate/` when the event needs public tool-shape translation |
| Add a new tool type | `tool/handler.rs` impl(s) → `tool/declaration.rs` (a `ToolDeclaration` kind and its view) → `tool/normalize.rs` → `tool/registry.rs` → `executor/translate/client.rs` for client-executed function shapes → `tool/executors.rs` for lazy gateway setup |
| Change gateway-round concurrency or lifecycle ordering | `executor/gateway.rs` (`GatewayScheduler`/event plans) + `executor/engine.rs` (round decision/ordered streaming) + `tool/ownership.rs` (typed binding and same-tool safety) |
| Change agent admission, mailbox wakeups or client continuation routing | `executor/engine/multi_agent/` + `executor/multi_agent/`; keep tree persistence in the existing mode handlers |
| Change single-agent steering admission or handoff | `handler/websocket/responses/control.rs` + `executor/session.rs` + `executor/engine/{execute,retained}.rs`; retain canonical input and publication ownership in core |
| Change the safe steering boundary | Existing completion validation in `executor/accumulator/{active,slot}.rs` + `executor/pipeline.rs` + `executor/engine/agent_turn.rs`; preserve one ingestion/finalization path and drain started tools |
| Change client streaming order, buffering, or backpressure | `executor/relay.rs` and `executor/relay/`; keep parsing in `events/` and response assembly in `executor/accumulator/` |
| Move streaming ingestion to a worker | Benchmark the equivalent inline and worker paths under [#245](https://github.com/vllm-project/agentic-api/issues/245) before changing executor placement |
| Feed response output into the next inference round | `types/io/output.rs::OutputItem::to_input_item`, appended with `ResponsesInput::extend` |
| Change continuation history visibility | `types/io/item.rs::InOutItem::into_input_items` → `types/io/output.rs::to_input_item` (preservation) → `types/io/input.rs::model_input` (upstream visibility; search items via `types/io/input/search_history.rs`) |
| Add a CRUD operation beyond persist/rehydrate | `executor/modes/conversation.rs` or `modes/response.rs`, backed by `storage/conversation.rs` / `storage/response.rs` |
| Change how output items are assembled from a stream | `executor/accumulator/` — extend the typed slot and transition matches through the existing `RoundIngestion` path |
| Add a new Responses/Messages wire field | `types/io/` or `types/messages/` — shape only, no behavior |

## Further reading

- [AGENTS.md](AGENTS.md) — module boundaries, lint/format rules, commit and PR conventions
- [TERMINOLOGY.md](TERMINOLOGY.md) — normative vocabulary for API/state/tool/streaming concepts
- [ROADMAP.md](ROADMAP.md) — project direction and near-term focus
- [docs/adr/](docs/adr/) — architecture decision records
- [docs/design/](docs/design/) — as-built design docs (tool framework, core public API, MCP integration, Codex integration)
