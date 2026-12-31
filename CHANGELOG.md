# Changelog

All notable changes to Agentic API are documented here.

## [Unreleased]

### Upgrade notes

- `agentic_core`'s `AllowedTool` changes from a `type_`/`name` struct to an enum by entry kind; embedders that build
  or match `allowed_tools` entries should read the `agentic_core` entry under Changed.
- Responses stored by earlier versions with `allowed_tools` entries still continue. A response stored by this version
  may hold an entry such as `{"type":"shell"}`, which an earlier version cannot read, so roll back only with fresh
  response storage or after those responses expire.
- A response to a request with `top_logprobs: -1`, which vLLM accepts, is stored with `-1`, where it used to hold `0`
  (#434). An earlier version cannot read that value, so the same rollback condition applies to those responses.
- `agentic_core`'s `ResponsesConfig` gains `upstream_json_timeout`; struct literals must set it or use
  `..ResponsesConfig::default()`.
- `agentic_core`'s `ResponsesConfig` and `ProxyState` gain an upstream breaker, and `FailureCategory` a variant;
  embedders that build them with struct literals or match `FailureCategory` exhaustively should read the
  `agentic_core` breaker entry under Changed.

### Added

- Agents API memory stores and notes: `/v1/agents/memory_stores` creates, lists, retrieves and updates stores, and
  `/v1/agents/memory_stores/{id}/notes` keeps their notes with revisions and conflict handling (#689). Sessions accept
  the `memory` tool, which searches, lists, reads and writes the notes of one store. Migration 0017
  admits the stores to `agent_sessions` as a third record type and the notes to `items`.
- Added SearchApi as a selectable `web_search` provider with `AGENTIC_WEB_SEARCH_PROVIDER=searchapi` and
  `SEARCHAPI_API_KEY`. SearchApi returns Google results through its REST API. `language` maps to Google's `hl` plus
  the `lr=lang_xx` result-language restrict where Google supports one; recency-filtered responses can carry opaque
  `google.com/goto` redirect links, which the domain filter checks against the real host in the `domain` field and
  drops when that field is missing.
- Opt-in upstream circuit breaking (#646). With `[responses] upstream_breaker_failure_threshold` or
  `AGENTIC_UPSTREAM_BREAKER_FAILURE_THRESHOLD` set, that many consecutive connect failures, timeouts or configured
  statuses (`upstream_breaker_failure_statuses`, default `502`, `503`, `504`) within
  `upstream_breaker_window_seconds` open the circuit for `upstream_breaker_open_seconds`. While it is open, inference
  requests are rejected without contacting the upstream: HTTP requests that have not streamed yet receive `503` with
  `retry-after` and `retry-after-ms`, in the OpenAI format with code `upstream_circuit_open` or the Anthropic format
  with `api_error`; a stream already under way, a WebSocket `response.create` and a background job report the error
  in their failure event or failed response. Off by default. New instruments:
  `agentic.upstream.circuit.state` and `agentic.upstream.circuit.transitions`.
- Native Responses inference supports vLLM stop strings, stop token IDs, and including the matched delimiter in output.
- Native Responses inference supports `presence_penalty` and `frequency_penalty`, which it used to reject (#434).
- `[responses] upstream_json_timeout_seconds` (`AGENTIC_UPSTREAM_JSON_TIMEOUT_SECONDS`) puts an opt-in limit on one
  non-streaming upstream round. The send, headers and body share one deadline. A round still waiting for headers or a
  successful body fails with `LLM timeout` (`504` on a non-streaming request); an upstream error status keeps its
  status with an empty body. The default, 0, keeps today's unbounded behavior (#654).
- Responses accepts the client-executed `computer` tool (#676). The model receives a `computer` function, its call is
  returned as a `computer_call`, and the client answers with a `computer_call_output` screenshot. `tool_choice` and
  `allowed_tools` accept `{"type":"computer"}`. `multi_agent` requests reject the tool. In `agentic_core`,
  `ResponsesTool`, `ToolDeclaration`, `ToolType`, `ToolChoice`, `BuiltInTool`, `InputItem` and `OutputItem` gain
  variants for it.
- Non-streaming Responses requests support MCP approval (#668). A call to a tool that `require_approval` gates ends the
  response with an `mcp_approval_request`; an `mcp_approval_response` in a later request, sent with
  `previous_response_id` or in the same `conversation`, runs the call or tells the model it was refused.
  `require_approval: "always"` and tools listed under both `always` and `never` are accepted. Streaming and
  `multi_agent` requests still return `400` for a gated tool. In `agentic_core`, `InputItem`, `OutputItem`,
  `ToolError`, `UnsupportedParameterError` and `ClientCallKind` gain variants, `RequestContext` gains
  `approved_mcp_calls`, and `McpApprovalPolicyError` loses `ConflictingTool`.
- `tool_choice` of type `mcp`, with or without `name`, and `allowed_tools` entries of type `mcp` are supported on
  Responses. The upstream receives the functions the server's discovered tools are offered as, and the response
  echoes the selector as sent. An undeclared server, or a single selector naming a tool the server does not offer,
  returns the Responses API's `400`. An `allowed_tools` selector in `auto` mode whose entries allow nothing runs as
  `none`.

### Changed

- `agentic_core`: `AllowedTool`, an entry of an `allowed_tools` tool choice, is an enum by entry kind (#550, #616):
  `Function { name }`, `Custom { name }`, `BuiltIn(BuiltInSelector)`, `Mcp { server_label, name }`,
  `ImageGeneration`, or `Other(UnknownAllowedTool)` for a type the gateway does not know, kept as sent. It is
  `#[non_exhaustive]`. The built-in tools (`types::tools::BuiltInTool`) carry their wire type and model-visible name
  in one definition, which the built-in tool name constants and the selectable entry types derive from.
  `ToolChoice::is_supported` is removed, as are `UnsupportedParameterError::McpToolChoice` and
  `types::request_response::TOOL_CHOICE_PARAM`: an MCP selector is no longer rejected at admission. A request that
  names a server or tool it does not offer fails with `ToolError::ToolChoiceNotFound`, whose `ToolChoiceSelector` is
  `McpServer` or `McpTool`.
- `agentic_core`: `ResponsesConfig` has an `upstream_breaker: UpstreamBreakerConfig` field and `ProxyState` a
  private breaker, so neither can be built with a struct literal that omits them; use `..ResponsesConfig::default()`
  and `ProxyState::new`. `ExecutionContext::upstream_breaker` returns the context's breaker, which
  `ProxyState::with_upstream_breaker` shares with forwarded routes. `ExecutorError::UpstreamCircuitOpen` and
  `FailureCategory::UpstreamCircuitOpen` are new variants. `ProxyRequest::try_forward` returns a breaker
  rejection to the caller and `proxy::circuit_open_response` answers it. `utils::http` adds `insert_retry_after`,
  `retry_after_seconds` and `retry_after_millis` (#646).
- `agentic_core`: the request's upstream lowering is defined in the tool layer (#550).
  `RequestPayload::to_upstream_request` and `tool_declarations` keep their names and signatures;
  `UpstreamRequestError` moves from `types::request_response` to `tool::UpstreamRequestError` (`tool::upstream`).
  `UpstreamRequest.tool_choice` now holds the choice already lowered for the upstream (shell, computer, file search, web
  search and custom selectors, and the custom and built-in entries of `allowed_tools`, as function selectors), so a
  `DirectInferenceBackend` receives it lowered; serializing it no longer lowers it, and
  `ToolChoice::normalized_for_upstream` is removed. `tool::declares_async(&ResponsesTool)` becomes
  `ResponsesTool::declares_async(&self)`.
- `agentic_core`: `temperature`, `top_p`, `presence_penalty`, `frequency_penalty` and `top_logprobs` move from
  `StandardResponseFields` into its `sampling: ResponseSampling`, as options that are `None` until the upstream or the
  request supplies a value (#434). The JSON fields are the same. `EventPayload::Response` carries the values the
  upstream reported in a new `sampling` field. A `DirectInferenceBackend` reports its values in the `response` of its
  lifecycle events; a value it does not know should be absent or `null` there. A serialized `ResponsePayload` shows the
  API default for such a value, so remove that field.
- `presence_penalty` and `frequency_penalty` are typed fields of `RequestPayload` and `UpstreamRequest`, no longer
  entries in `extra` (#434). The gateway now rejects a value that is not a number or `null` with a `400`.

### Fixed

- Responses report the sampling values the model server used (#434). An omitted `temperature` or `top_p` shows the
  served model's default, where it used to show `1.0`, and `presence_penalty`, `frequency_penalty` and `top_logprobs`
  show the values in effect, where they used to show `0`. JSON, SSE, WebSocket and stored responses agree, over HTTP
  and native inference. A value the model server does not report falls back to the request's, then the API default.
- A `service_tier` the model server reports as `null`, as SGLang does, shows as `default` in every stream event, not
  only in the final response, and a failed background response keeps the tier its model server reported (#434).
- An `allowed_tools` `tool_choice` keeps limiting the model after a gateway tool runs: later rounds of the response
  send the same tools in `auto` mode, where they used to send `auto` and offer every declared tool. The Responses API
  keeps the restriction for the whole response.
- `tool_choice` with `allowed_tools` reads the entries the Responses API reads (#616): `shell`, `code_interpreter`,
  `web_search`, `web_search_preview` and `file_search` without `name` select the declared built-in tool and reach
  the model as its function selector. A missing `name`, a `name` on a built-in entry, and `namespace` or
  `tool_search` entries fail with the API's first sentence; an undeclared shell or code interpreter fails with the
  API's "not found in 'tools' parameter" sentence. `image_generation` entries are parsed and then rejected: the
  gateway has no image generation tool. Unknown entry types are still forwarded as sent,
  where the Responses API rejects them.
- A call to a namespaced client function whose bare name matches a built-in or custom tool on the same request, such as
  `inventory.web_search` beside `web_search`, is returned to the client as its `function_call`. The gateway no longer
  runs it as the built-in tool or rewrites it as a `shell_call` or `custom_tool_call` (#676).

## [0.11.0] - 2026-12-04

### Upgrade notes

- This release includes Rust source compatibility changes. Review the `agentic_core` migration entries below;
  embedders must adapt removed constructors/helpers, typed tool fields, and file-resolution calls.
- Back up persisted state before upgrading. Migrations `0013_file_search_purpose.sql` and
  `0014_background_responses.sql` extend file metadata and stored responses. The pre-migration-9 history
  restriction from 0.10.0 still applies when upgrading older databases.
- Databases containing earlier model-facing file-search call/output pairs require fresh storage before upgrading.
  That history is unsupported and is not migrated or automatically reset; the schema and minimum supported
  migration are unchanged. See [container storage guidance](docs/deploying/container.md) (#619).
- Create Conversations explicitly before referencing them, and send only new items when continuing a stored
  response. Unknown conversation IDs and duplicated stored-history items are now rejected before inference.
- When OIDC is disabled and `OPENAI_API_KEY` is set, every Conversations route now requires that key as a bearer
  token. This closes an authentication gap; Conversations still use the shared default tenant (#590).
- Explicit per-model `supported_reasoning_levels` now constrain Responses requests as well as the Codex catalog.
  Review configured levels before upgrading (#512).
- Direct vLLM inference is a source-build capability: `agentic-server-native` and `agentic-vllm` remain unpublished,
  and release wheels do not include the native binary. `agentic serve` and `agentic run codex` select direct mode
  without `--upstream`; pass `--upstream URL` for an HTTP inference server. The Python launcher's
  `agentic-api serve --model ...` retains its managed HTTP mode. See
  [direct inference setup](docs/guides/configuration.md#direct-inference-in-source-builds).

### Added

- Added direct vLLM inference alongside the HTTP backend. The unpublished `agentic-vllm` adapter uses the shared
  Rust frontend for model preparation, parsing, and EngineCore communication, while `agentic-server-native`
  manages a headless engine from `model.config`. Both backends feed normalized `EventFrame` values into the same
  Responses executor, reusing tools, state, JSON/SSE/WebSocket delivery, continuation, and compaction (#382).
- Added native Responses structured output with `json_object` and ordered `json_schema`, local schema-reference
  resolution, decoder validation, and per-turn format selection. Native capability admission and the Codex catalog
  share the adapter's text-only profile; unsupported options fail before inference. Recorded CUDA and Metal
  qualification covers defined model/parser profiles, including structured output, reasoning, client tools,
  gateway search, and lifecycle checks. The pinned engine client's unbounded output queue remains an upstream
  limitation; this does not establish an end-to-end memory bound under slow consumers (#592, #606).
- Added Messages MCP connectors through explicit `mcp_toolset` declarations, with Streamable HTTP discovery,
  JSON/SSE `mcp_tool_use` and `mcp_tool_result` blocks, token-count preparation, mixed client-tool handoff, and
  thread continuation. Credentials are excluded from inference and checkpoints. Deferred loading requires
  upstream-hosted Anthropic tool search; the newer pinned-catalog beta is unsupported. Paired live
  Anthropic/gateway reference recordings remain outstanding (#425).
- Added per-model Responses capability policies for sampling, logprobs, reasoning effort, service tiers,
  and prompt-cache options/retention, shared with Codex model-catalog configuration (#512).
- Added `tool_choice: {"type": "web_search"}` to select the declared gateway-executed web search tool (#586).
- Added the `purpose` filter to `GET /v1/files`, including cursor pagination within the filtered set (#577).
- Added optional PDF ingestion to container builds with
  `--build-arg CARGO_FEATURES=agentic-server/file-search-pdf` (#572).
- Added Keenable as a selectable `web_search` provider with `AGENTIC_WEB_SEARCH_PROVIDER=keenable`. It works without
  an API key through Keenable's public endpoint; `KEENABLE_API_KEY` switches to the keyed endpoint (#507).
- Resolve Responses message `input_image` and `input_file` `file_id` references from the Files API when the
  gateway builds the model-facing request, so stateless backends receive the referenced media inline. Stored
  history, compaction windows, and multi-agent tree snapshots keep the client's reference and resolve it again
  on each request; a reference part must not also carry its inline field (`image_url`, `file_data`, or
  `file_url`), an `input_image` must reference a stored file with an accepted image filename, a missing file
  returns `OpenAI`'s `Files [<id>] were not found` 404, and resolved content counts toward the request body
  limit. A `file_id` in a structured function/custom tool call output is resolved the same way, while other
  tool-output parts pass through unchanged. Upload purpose `vision` is now accepted (#536, #356).
- Added background mode for HTTP `POST /v1/responses` (#496, #357). `background: true` validates and prepares the request as
  a foreground request would, stores it as `queued` with its input items, and returns at once; a supervised job runs
  it on the same engine path and appends its output to the `completed` or `incomplete` result, or records `failed`.
  `input_items` and `previous_response_id` see the input while it runs and after it is cancelled or fails; in a
  conversation, the input and output join it when the response finishes, as OpenAI's do.
  `GET /v1/responses/{response_id}` reports the current status, and the new `POST /v1/responses/{response_id}/cancel`
  cancels a queued or running response (cancelling twice returns the same response; cancelling a finished one returns
  `400`). Admission is bounded per instance by `[responses] background_max_concurrent` (default 16) and
  `background_max_queued` (default 64), with `503 background_capacity_exceeded` beyond both, and each job by
  `background_timeout_seconds` (default 1800); each has an `AGENTIC_BACKGROUND_*` environment override. Instances that
  share a database own their jobs through a renewable lease, so cancellation and deletion work from any instance and a
  stopped instance's rows become `failed`. Graceful shutdown records running and queued jobs `failed`. Migration
  `0014_background_responses.sql` adds three nullable columns to `responses`. `background` with `store: false`,
  `stream: true`, or `multi_agent`, and `GET` of a background response with `stream=true`, return `400` for now
  (`store: false` and streaming are tracked in #608); WebSocket and split-execution hydration still
  reject `background: true`. `GET` with `stream=true` of any other response returns OpenAI's `400`, and
  `starting_after` without it is ignored. `background_options` is rejected with `400 unsupported_parameter` instead
  of being forwarded upstream.
- Added one tenant-scoped session id on `/v1/messages` and `/v1/messages/count_tokens` (#488, #159).
  `x-claude-code-session-id` and `X-Session-ID` must agree or the request fails with HTTP 400 before any upstream
  call. The gateway forwards `X-Session-ID`, which vLLM reads as the request's `session_id`, set to a SHA-256 of the
  verified OIDC principal (or the default tenant) and the client's id, so a client's own `X-Session-ID` no longer
  reaches the upstream unchanged. With neither header, `vllm_xargs.session_id` in the body is scoped the same way.
- Added Sofya as a selectable `web_search` provider with `AGENTIC_WEB_SEARCH_PROVIDER=sofya` and `SOFYA_API_KEY`.
  Domain filters and `freshness` (including date ranges) are forwarded to Sofya's own parameters (#560).
- Added a four-agent file-search playground demo and improved progress reporting (#518).

### Changed

- Native Messages web search/fetch versions can be delegated to the upstream with
  `MESSAGES_UPSTREAM_SERVER_TOOLS` or `[messages_gateway] upstream_server_tools`. Listed versions retain their
  declarations, calls, and result blocks on generation and token-count routes; the default remains gateway
  execution (#573).
- Responses now type, forward, echo, and persist `safety_identifier`; continuations use their own value (#569).
- Non-null `programmatic_tool_calling` is rejected with `400 unsupported_parameter` rather than forwarded.
  Conflicting vLLM history extensions, `previous_input_messages` and `enable_response_messages`, are also rejected
  except for their documented empty/disabled forms (#570, #580).
- Rust embedders constructing `FileSearchCall` must use `FileSearchCall::new(id, status, queries, results)`
  instead of a struct literal because the presentation flag is private. Set `agent` on the returned call when
  needed; use `ApplyInclude` on its `OutputItem` to select public results.
- Canonical file-search history requires fresh storage when upgrading a database containing the earlier
  model-facing file-search pairs. That old history is unsupported. The schema and minimum migration are unchanged.
- Files API endpoints delegate upload, listing, retrieval, content download, and deletion to `FileHandler`.
  `FileHandler::service` now returns `ExecutorResult` and reports unavailable persistence at that boundary (#619).
- Storage and Conversations handlers share `DEFAULT_TENANT_ID`, and `ResponseStore` reads use one row lookup,
  without changing wire behavior or error envelopes (#615).
- Model-facing web-search and code-interpreter output shapes now live in `types/io`, shared by execution and
  canonical-history lowering without a dependency from those shapes on tool providers. These types remain
  crate-private and wire output is unchanged (#618).
- OIDC discovery/JWKS, Codex model catalogs, web-search providers, and file-search embeddings share
  `utils::http::read_bounded_body` with caller-specific decoding and error mapping; body limits and wire behavior
  are unchanged (#612).
- The `SearchResult` to `FileSearchCallResult` conversion lives beside the result type in
  `types/io/output/file_search.rs`; file-search result content and wire behavior are unchanged (#621).
- `RequestPayload::to_upstream_request` now takes the per-request resolved-file lookup
  (`&ResolvedFiles`) built with `FileHandler::resolve`. Embedders calling it directly must resolve the
  payload's `file_id` references first, or pass an empty map when the payload has none.
- `executor::upstream_request` is now async: it resolves the `file_id` references in the input it lowers
  from its `ExecutionContext`. Callers await it, and the lookup no longer lives on `RequestContext`.
- Files API rows now follow the recorded `OpenAI` behavior: only `vision` uploads can be downloaded
  (`400 Not allowed to download files of purpose: <purpose>` otherwise), any unusable file ID is reported as
  `404` `No such File object: <id>` naming `id`, `after`, or `before`, and upload rule failures use
  `invalid_request_error` with `code: null`. These failures are `FileSearchError` row variants rendered by
  `ExecutorError`; `ExecutionContext.file_search` is replaced by the `FileHandler` that owns the one service
  (`FileHandler::new`, `FileHandler::service`).
- Typed streaming inference uses `STREAMING_CHUNK_TIMEOUT_S` for response headers as well as body progress.
  The configured shared HTTP client has a fixed 10-second connect timeout; JSON waits remain unbounded and
  streaming has no total deadline. See [the timeout tradeoff](docs/guides/configuration.md#typed-upstream-timeouts).
  The Rust `executor::call_inference` re-export and `inference::call_inference`/`call_inference_limited` helpers
  are removed; transport is internal to the typed executor and receives explicit headers and configured limits (#540).

- An MCP declaration's `require_approval` is now typed (`McpApprovalPolicy`) and parses the Responses API filter
  object as well as `"always"` and `"never"` (part of #145). There is still no approval step, so a request is
  accepted only when no tool it can call needs approval: `"never"`, or a filter whose `never.tool_names` lists every
  tool discovery returns (narrow `allowed_tools` if needed). A discovered tool the filter gates fails the request
  with a 400 naming the server and tool; `"always"`, `read_only` filters, and a tool listed under both `always` and
  `never` are rejected by request validation. Before, any object form failed to deserialize. A filter is echoed and
  stored as the Responses API echoes it: both sides, `null` when absent, each with `read_only` (`null` when absent)
  and `tool_names` (`[]` when absent). Recordings of every form against OpenAI and the gateway are in
  `tests/cassettes/mcp/mcp-approval-*`.
  `agentic_core`: `McpToolParam::require_approval` is `Option<McpApprovalPolicy>` instead of `Option<String>` (#520).
- `agentic_core`: one `executor::rehydrate(request, exec_ctx, session)` replaces `rehydrate_conversation` and
  `rehydrate_in_session` (#549). Pass `None` for a turn outside a session, or `Some(&session)` for a session turn,
  which begins there for the request's `previous_response_id`. `RequestPayload::multi_agent_enabled` is added.
- `agentic_core`: `ResponseAccumulator::new`, `from_sse_lines`, `from_stream`, and `mark_incomplete`, and
  `GatewayStreamAccumulator::process_sse_line` are removed (#549); no request path called them. Decode a complete
  upstream body with `executor::decode_upstream(ctx, UpstreamBody::Sse(..))` (or `UpstreamBody::Json`), which validates
  the stream strictly where the removed helpers skipped malformed frames. To stamp a relayed line, normalize it with
  `events::normalize_sse_line` and pass the frame to `GatewayStreamAccumulator::process_event`.
- `agentic_core`: `GatewayStreamAccumulator::process_event` no longer takes an `output_offset`: the accumulator
  only numbers events and deduplicates response start events, and the stream relay rebases an upstream frame's
  `output_index` onto its round before presenting it. Embedders that rebased through it add the offset to
  `wire.output_index` themselves (#549).
- `agentic_core`: `ResponseAccumulator::from_json(body)` and `finalize(model, instructions)` no longer take a
  conversation id or `previous_response_id`, and the payload they produce carries neither: the executor stamps
  the response's public identity. Embedders that passed them set `conversation` and `previous_response_id` on the
  returned `ResponsePayload` (#549).
- `agentic_core`: `ExecutionContext::new` and its `with_metrics`, `with_responses_config`, `with_model_capabilities`,
  `with_gateway_executor` and `with_messages_upstream_server_tools` builders are removed, with
  `GatewayExecutors::from_env` and `WebSearchHandler::from_env` (#549); only tests called them. Build a context with
  `ExecutionContext::from_config`, then set its public fields (`context.metrics = ..`), register an executor with
  `context.gateway_executors.insert(..)`, or set a Messages result key with `with_messages_result_key`. Tests build one
  with `agentic_core::test_support::TestContext`, behind the new off-by-default `test-support` feature.
- `agentic_core`: the `executor::execute` shim, `GatewayStreamAccumulator::new` and its `Default` impl,
  `AgentRegistry::new` and `PendingClientCalls::new` are removed (#549); only tests and benches called them. Run a
  turn with `ExecuteRequest::new(request, context).run()` and build an accumulator with
  `GatewayStreamAccumulator::with_max_stream_event_bytes`; only the executor constructs `AgentRegistry` and
  `PendingClientCalls`.
- `agentic_core`: `FunctionTool.type_` is now `FunctionToolType`, a single-variant enum for `"function"`
  (#550). The JSON it serializes to is unchanged; deserializing a `FunctionTool` now rejects any other `type`,
  and the OpenAPI document gains a `FunctionToolType` component. Build one with
  `type_: FunctionToolType::Function`.
- `agentic_core`: `ResponsesTool::original_type` and the `types::messages::tool_seam` constants
  `WEB_SEARCH_EXECUTOR` and `WEB_FETCH_EXECUTOR` are removed (#550); nothing outside the crate used them. A
  tool's wire `type` is its `ResponsesTool` serde tag, and the built-in tool names are `"web_search"` and
  `"web_fetch"`.
- `agentic_core`: `McpClient::call_tool` takes its arguments as `Option<serde_json::Map<String, Value>>`, so a
  non-object cannot be passed, and `McpError::InvalidArguments` is removed (#550). `McpError` is not
  `#[non_exhaustive]`, so an exhaustive `match` on it must drop that arm. The MCP tool handler still reports a
  non-object as "MCP tool arguments must be a JSON object" (#613).
- `agentic_core`: `ToolSearchHandler::request_has_state` and `WebSearchAction::as_search` are removed (#550); only
  tests called them. Match `WebSearchAction::Search(search)` instead of `as_search` (#613).
- `agentic_core`: the `TryFrom<&EventPayload>` conversions of output items (`OutputMessage`, `FunctionToolCall`,
  `ToolSearchCall`, `CustomToolCall`, `CompactionItem`, `ShellCall`, `McpListTools`, `McpCall`, `ReasoningOutput`)
  fail with `types::io::output::OutputItemPayloadError` instead of `ExecutorError`; the message is unchanged
  ("parse error: …"). `OutputItem::requires_client_action(&ToolRegistry)` becomes
  `ToolRegistry::requires_client_action(&OutputItem)` (#550, #620).
- `agentic_core`: unused helpers (`utils::common::deserialize_from_str_or_default`,
  `deserialize_from_string_opt_or_default`, `deserialize_from_string_opt`, `proxy::proxy_request`,
  `McpClientPool::from_params`, `StorageError::is_conversation_conflict`) and test-only storage helpers
  (`StorageError::is_not_configured`, `ConversationStore::pool`, `storage::create_pool_with_sqlite_config`,
  `storage::create_pool_with_schema_and_sqlite_config`) are removed (#551). Use `proxy_request_with_path`,
  `McpClientPool::from_params_with_allowed_hosts`, `create_pool_with_configs`, and
  `create_pool_with_schema_and_configs` directly, and match `StorageError::NotConfigured`.

### Fixed

- Required the configured API key on all Conversations routes when OIDC is disabled (#590).
- Rejected unknown Conversations instead of creating them implicitly, and rejected repeated stored-history item
  IDs with `400` before inference instead of duplicating state or failing during persistence. Unstored turns retain
  their replay behavior (#531, #562).
- Accepted the broader input-item ID prefixes supported by the recorded Responses contract, and corrected the
  unknown `tool_choice` error to list only its string alternatives (#553, #559).
- Preserved `cache_salt` on compaction summary requests and unified checkpoint/compaction state, including pending
  tool obligations and public item replay (#506, #543).
- Preserved observed partial Messages token usage on JSON upstream-error and round-budget-exhaustion paths, and
  recorded a stream ending without `message_stop` as failed in telemetry (#575, #576).
- Avoided quadratic copying while accumulating Messages stream deltas (#537).
- Rejected web-search freshness date ranges whose end precedes their start (#526).
- Treated the CORS wildcard origin as allow-any instead of panicking, and fixed Windows SQLite URL compilation
  (#584, #581).
- File-search continuations keep each round's reasoning before its call and retrieved context, including stored
  conversations and streamed responses (#619, #482).
- File-search results require `include` in public output while remaining available for continuation and retrieval.
  Missing or deleted vector stores return HTTP 404 before inference, including streaming requests (#619).
- A streamed `compaction_trigger` turn's `response.created` and `response.in_progress` events no longer carry a
  `completed_at` time; it is `null` until the response completes, as on every other response (#549).
- Multi-agent automatic compaction counts a compaction item that carries its window as that window, as
  single-agent compaction does, so an agent that continues a compacted history compacts at the same threshold (#549).
- A multi-agent response whose MCP server failed to list its tools streams `response.mcp_list_tools.failed` for that
  listing, as a single-agent response does, instead of `response.mcp_list_tools.completed` (#549).
- Function calls in the `output` of an upstream `response.*` snapshot event take their public id and `async` marker
  from the same rules as the final output, decided on the model-visible name before the namespace is restored (#549).
- A non-streaming upstream response that holds a hosted `tool_search` call is no longer rejected for that call's
  shape, `call_id`, or unfinished status. A hosted search is the gateway's own call, as it already was for a
  streamed response; a client-executed search's shape, `call_id`, and status are checked on both (#549). A
  non-streaming response whose search calls repeat an item id is now rejected, as a streamed one already was, so
  the gateway no longer publishes two hosted `tool_search_call`/`tool_search_output` pairs with one id.

### Testing

- Added recorded file-search history and deletion scenarios against OpenAI and the gateway, with reasoning-order,
  retained-passage, failed-call continuation, and missing-store regression coverage (#619).
- Recorded OpenAI's handling of the `store: false` replays of hosted call items that the existing scenarios do not
  cover: an inline `code_interpreter_call`, and the `mcp_call`, `web_search_call` and `code_interpreter_call` items
  of a stored response sent back by `id`, as returned and as `item_reference` (`STORE_FALSE_SUITE=hosted-calls`,
  with a characterization test; follow-up to #492).

### Documentation

- Added EDOT/Elastic OTLP export and Kubernetes NodePort/L4 ingress guidance, a security reporting policy, and
  a capability matrix tied to implemented Responses behavior (#588, #587, #495, #605).
- Updated setup, API, architecture, and roadmap documentation for both inference backends, background jobs,
  Messages MCP/native tools, and continuation validation; refreshed bundled website guides and CLI references.

## [0.10.0] - 2026-11-09

### Upgrade notes

- Back up persisted conversation state before upgrading. A database containing history from before migration 9
  is incompatible with this release. The gateway automatically recreates its default SQLite database, discarding
  that history; explicitly configured SQLite/PostgreSQL databases are rejected until reset or replaced.
  Empty databases migrate normally. See the storage compatibility entry below before rolling out.
- Rust source builds require Rust 1.98.1. Public Rust types and storage APIs have changed; review the migration
  notes below when embedding `agentic-server-core`.

### Added

- Added the Files and vector-store HTTP APIs, document ingestion, and the Responses `file_search` built-in tool.
  File metadata, searchable chunks, and blob storage use injectable `FileSearchRepository` and `FileBlobStore`
  contracts. The defaults use SQL metadata and local files; sqlite-vec is available for semantic search, and
  keyword/hybrid retrieval and optional PDF ingestion share the same service. Search results are opt-in through
  `file_search_call.results`; explicit file citations survive JSON, streaming, persistence, and continuation
  (#483, #484, #485, #486, #513). PostgreSQL/pgvector indexing remains separate and is not part of this release.
- Added opt-in durable Messages threads with SQLite/PostgreSQL checkpoints, incremental continuation, and a
  Claude Code compatibility mode. Send the documented `message-threads-2026-08-12` beta on each applicable turn.
  Thread state is independent of Responses conversations; the basic beta contract is documented and gateway
  behavior is covered by replay tests, while live Anthropic reference parity remains qualified (#508).
- Added Responses WebSocket multi-agent execution and single-agent mid-turn steering with bounded admission,
  ordered successor input, retained tool obligations, and disconnect handling. Vision scenarios require a
  vision-capable upstream; protocol replay does not establish successful model completion in every capture
  (#407, #445).
- Added asynchronous client function/custom tools and namespace members. Calls marked `async: true` can remain
  pending while the gateway continues inference, including through compaction and multi-agent continuation.
  Synchronous client tools continue to require their outputs before resuming (#428).
- Added `DELETE /v1/responses/{id}` and paginated `GET /v1/responses/{id}/input_items`, with recorded management
  lifecycle and continuation coverage (#466).
- Added opt-in per-caller request rate limiting for HTTP API requests and WebSocket `response.create`, with
  OIDC identity or verified connection identity, bounded caller tracking, and retry/rate-limit headers (#458).
- Added streaming passthrough for audio transcription/translation, embeddings passthrough, and
  `GET /v1/models/{model}` upstream retrieval (#430, #440).
- Added request, execution-stage, delivery, and Messages gateway-tool metrics with a local Collector smoke test;
  propagated trace context and baggage to MCP calls (#375, #453, #473).
- Added the Agentic API playground and expanded source-backed website quickstarts and CLI references (#426, #446).

- Returned the native web search and web fetch calls the gateway runs on `/v1/messages` to the client, as Anthropic
  returns them (part of #409): each executed call is a `server_tool_use` block (id `srvtoolu_gw_<upstream id>`)
  followed by its `web_search_tool_result` or `web_fetch_tool_result`, over JSON and SSE, and
  `usage.server_tool_use` counts the searches (one per query) and fetches that ran. Claude Code's web search now
  shows its sources and search count through the gateway. A later turn that sends the blocks back reaches the
  upstream as the rounds it saw, with the same ids and result text, on `/v1/messages` (with or without a gateway
  tool) and `/v1/messages/count_tokens`; an unpaired or repeated gateway block, or altered search content, is refused
  with HTTP 400.
  Search page text travels sealed in `encrypted_content`; set `AGENTIC_MESSAGES_RESULT_KEY` (at least 32 random
  bytes) on every replica to keep results readable across restarts and replicas, since results sealed under another
  key reach the model as a note that they are no longer available. A web fetch result also carries the content
  type, truncation flag, and refusal message the model read. The model now reads native search results without the
  provider's `metadata`, and a failed native search as its documented error code. Calls through
  `MESSAGES_GATEWAY_TOOL_ALIASES`, a plain function named `web_search`, and a call in a round the gateway does not
  run stay hidden. The JSON response now carries the content of every round, as the stream did.
- Made the reasoning effort levels of the Codex model catalog configurable per model
  (`[models."<served-model-id>"] supported_reasoning_levels = ["low", "high", "max"]`), instead of
  hard-coding `low`/`medium`/`high` for every model (#358). The configured order is preserved,
  descriptions come from a fixed per-level table, and a model without the setting keeps
  `["low", "medium", "high"]`. Empty lists, repeated levels, and unknown level names are rejected
  at startup with the offending file and line. The launcher reads the advertised levels from the
  same gateway catalog response, so `agentic run codex` offers them too.
- Accepted the later versions of Claude's native server tools on `/v1/messages` and `/v1/messages/count_tokens`:
  `web_search_20260209` and `web_search_20260318`, and `web_fetch_20260209`, `web_fetch_20260309`, and
  `web_fetch_20260318` (#419). These versions add dynamic filtering, which calls the tool from Anthropic's code
  execution by default; the gateway does not run code execution, so a declaration whose `allowed_callers` includes
  `"direct"` runs exactly as the basic version, and one without it is rejected with HTTP 400 that names
  `allowed_callers` and the reason, as Anthropic's API answers for models without programmatic tool calling.
  `use_cache` (`web_fetch_20260309` and later) is honoured because the built-in fetcher keeps no cache of fetched
  pages, and `response_inclusion` (the `_20260318` versions) is accepted because it only affects results that code
  execution consumed; either setting on a version that does not define it is rejected with HTTP 400, as is a version
  the gateway does not list. In `agentic_core::types::messages::tool_seam`, `NATIVE_WEB_SEARCH_VERSIONS` and
  `NATIVE_WEB_FETCH_VERSIONS` list the versions as `NativeToolVersion` entries recording what each defines, and
  `NativeToolVersion::find` looks a declared type up.
- Added SearXNG as a selectable backend for the gateway-owned `web_search` tool (#326, part of #291). Select it
  with `AGENTIC_WEB_SEARCH_PROVIDER=searxng` or `[web_search] provider = "searxng"` and point
  `AGENTIC_WEB_SEARCH_BASE_URL` or `[web_search] base_url` at a self-hosted instance; the endpoint is mandatory
  (an absolute `http(s)` URL without a query or fragment, sub-path mounts allowed) and the server refuses to start
  without it. No API key is needed; `SEARXNG_API_KEY` (or the variable named by `api_key_env`) is sent as a `Bearer`
  token only when set. Web and news results come from one `format=json&categories=general,news` request per query,
  split by category. The gateway adapts the shared tool contract: `allowed_domains` / `blocked_domains` and the
  model's `include_domains` / `exclude_domains` are enforced client-side on a label boundary, `count` is applied
  client-side after filtering, `freshness` maps to `time_range` (date ranges are ignored), `language` is normalized
  to SearXNG's `xx` / `xx-YY` form, `safesearch` maps to `0` / `1` / `2`, and `country` plus the You.com-specific
  arguments are ignored. A `403` is reported as the JSON format being disabled, and a `429` explains SearXNG's
  bot-detection limiter, which rejects the gateway's `Accept-Encoding`-free requests unless its address is on
  `pass_ip`; neither is retried. The SearXNG provider uses a dedicated client with redirects disabled: a "bang"
  query (`!!g`, `!ddg`, ...) makes SearXNG redirect to the named external engine before it looks at `format=json`,
  and the gateway reports that 3xx as a failed `web_search_call` rather than following it out of the configured
  instance. Each SearXNG `metadata[]` entry carries `"provider": "searxng"`. Concurrency inherits
  `max_concurrent_gateway_calls`.
- Added Serply as a selectable `web_search` provider with `AGENTIC_WEB_SEARCH_PROVIDER=serply` and `SERPLY_API_KEY`
  (#381). `language` maps to Google's `hl` plus the `lr=lang_xx` result-language restrict where Google supports one.
- Added Claude's native `web_fetch_20250910` server tool as a gateway-executed tool on `/v1/messages` and
  `/v1/messages/count_tokens` (#408). The declaration is rewritten into an ordinary `web_fetch` function tool for the
  upstream, and the gateway fetches the page the model names and feeds the text back to the model as a
  `tool_result`. `max_uses` is a request-wide budget of fetches charged for
  every admitted call, `allowed_domains` / `blocked_domains` match on the host and apply to every redirect hop, and
  `max_content_tokens` cuts the text at an approximate four bytes per token below the 1 MiB tool output cap. Only a
  URL that already appeared in a user message or a tool result can be fetched; non-public addresses (loopback,
  private, link-local, cloud metadata, carrier-grade NAT) are refused directly, through DNS, and through redirects,
  with connections pinned to the checked addresses and made directly, without environment proxies, under the default
  policy; every fetch is bounded in time, size, and redirects, and at most `max_concurrent_gateway_calls` fetches run
  at once. Failures reach the model as the documented
  `web_fetch_tool_result_error` codes. `citations` enabled is rejected with HTTP 400; a plain function named
  `web_fetch` stays client-owned. Operators tune or disable the fetcher with `[web_fetch]` in
  `config.toml` or `AGENTIC_WEB_FETCH_ENABLED`, `AGENTIC_WEB_FETCH_ALLOW_PRIVATE_NETWORKS`,
  `AGENTIC_WEB_FETCH_MAX_RESPONSE_BYTES`, and `AGENTIC_WEB_FETCH_TIMEOUT_SECS`.
- Accepted user-message `input_file` parts that carry an inline UTF-8 text file in `file_data` (#469). The typed
  Responses executor decodes base64 `file_data` identified as text, by a text media type (`text/*`,
  `application/json`, `application/xml`, `application/yaml`, any `+json` or `+xml` type, and text `application/*`
  types such as JavaScript, TypeScript, shell, SQL, and TOML) or by a `filename` with a common text or source
  extension or a name such as `Dockerfile`, which decides for raw base64 and for any media type other than PDF,
  image, audio, or video, and sends it
  upstream as an `input_text` part, prefixed with `File: <filename>` when a filename is given, so text-only models
  can read it. Stored history and compacted windows keep the original `input_file`; the text is re-inlined on each
  continuation. On typed paths, `file_id`, `file_url`, binary or PDF data, invalid base64, and non-UTF-8 content
  are still rejected with HTTP 400 and a specific reason. Eligible raw `store: false` proxy requests are unchanged
  and still reach the upstream byte for byte. No file is fetched and no dependency is added.
- Added gateway-executed (hosted) `tool_search` on the Responses API (#448). A request that declares
  `{"type": "tool_search"}` without `execution` or with `execution: "server"` has the gateway run the search in the
  same response, over deferred functions (`defer_loading: true`), namespaces with deferred members, and `type: "mcp"`
  servers with `defer_loading: true` (searched as the namespace `mcp_<server_label>`). The model calls `tool_search`
  with `paths` and an optional `query`, which keeps tools whose name or description contains it, ignoring case; the
  loaded tools join the round and persist across `previous_response_id`, conversations, WebSocket sessions,
  compaction, and multi-agent, and across a `store: false` replay that sends back the search items. Each search adds
  a `tool_search_call` and a `tool_search_output` item with `execution: "server"` and `call_id: null`, streamed as
  `output_item.added`/`done` only, and does not count toward `max_tool_calls`. `tool_search` with no deferred tool,
  deferred MCP with `execution: "client"`, and a `tool_choice` naming an unloaded deferred tool are rejected with
  HTTP 400. `[mcp_servers]` entries accept `defer_loading` and `description` as defaults. `execution: "client"` is
  unchanged.
  A replay that also sends back a hosted MCP response's `mcp_call` items still fails on vLLM, as before, and one that
  refers to a stored `mcp_call` by `id` leaves it out of the model's input: replayed gateway calls are not converted
  to model input yet.

### Changed

- Source builds now require Rust 1.98.1. The workspace declares and CI checks this MSRV, including the optional
  embedded interpreter dependency requirements (#379).
- Storage compatibility: databases containing history from before migration 9 are no longer accepted. The
  default SQLite database is recreated automatically; operators of explicitly configured SQLite/PostgreSQL
  databases must reset incompatible state before startup. Back up conversation state before upgrading.
  Item kind now lives in typed `items.metadata`, every row has a public ID, and the retrievable response lives
  in `responses.snapshot` rather than continuation metadata (#501, #502, #503, #505).
- Rust API migration: history uses `InOutItem` and one typed persistence/rehydration path, with public items kept
  distinct from model-facing projections. Update exhaustive matches for file-search output and typed reasoning.
  `OutputTextContent.annotations` now contains `OutputAnnotation`; match `FileCitation` for supported citations and
  preserve `Other` for extension kinds. `FileSearchCallResult` fields are optional. Embedders should use
  `ExecutionContext::with_file_search_service` when sharing a custom service between HTTP routes and execution
  (#465, #483, #486, #501, #502, #505, #513).
- Conversation turns append atomically instead of rejecting a concurrent turn merely because another response
  advanced the conversation. Repeated public IDs retain separate stored occurrences (#455, #503).
- Typed HTTP `store: false` requests run gateway tools and multi-agent execution without writing a durable
  response. Unsupported background/prompt parameters fail admission with typed errors (#456, #475, #476).
- Preserved `service_tier`, `prompt_cache_retention`, and `prompt_cache_options` through typed execution and
  compaction, and preserved public built-in tool declarations in response metadata (#389, #412, #413, #436, #451).
- Enforced `max_tool_calls` for single-agent Responses and shared configured tool-scheduling limits on Messages
  execution (#422, #437).

- `agentic_core`: `NATIVE_WEB_SEARCH_TYPE` and `NATIVE_WEB_FETCH_TYPE` still name the basic versions, which are no
  longer the only versions the Messages gateway executes; code that compares a declared type with them should look it
  up with `NativeToolVersion::find` in `NATIVE_WEB_SEARCH_VERSIONS` or `NATIVE_WEB_FETCH_VERSIONS` (#419). On
  `/v1/messages` and `/v1/messages/count_tokens`, a `web_search` declaration that sets `use_cache`, which no web
  search version defines, or `response_inclusion` before `web_search_20260318` is rejected with HTTP 400 instead of
  being ignored; a basic version whose `allowed_callers` omits `"direct"` is refused in the message shape every
  version uses, which names the type, `allowed_callers`, and the reason; and the refusal of an unlisted `web_search_*`
  version now lists the supported versions.
- The domain lists of `web_search` and `web_fetch` declarations are one shared type, `DomainFilters` (formerly
  `WebSearchFilters`, the same two fields), matched by one shared policy module that also validates a `web_fetch`
  entry as a host name (`web_search` keeps its non-empty-entry rule in the Messages adapter); the request and
  response wire shapes are unchanged, and the OpenAPI component is named `DomainFilters`.
- `agentic_core`: `ToolOutput` carries an explicit success/failure status set by the handler, which the Messages
  loop reports as `is_error`; the request-scoped tool registry and the declaration helpers take one concrete
  `ToolDeclaration`, which each API converts to at its adapter boundary (`responses_declarations` for the Responses
  wire tools, `registry_tools` for Messages), so `ResponsesTool` is a pure wire enum without the Messages-only
  `web_fetch` variant and without declaration behaviour; discovered MCP tools reach a Responses request through
  `record_discovered_mcp_tools`.
- `WebSearchProviderKind` gains a `Searxng` variant (`"searxng"`) with no default endpoint, `SEARXNG_API_KEY` as its
  conventional key variable, and no provider concurrency ceiling; `WebSearchProviderKind::ALL` lists it after
  `Tavily`, so the operator-facing "expected one of" message is now `you, brave, tavily, searxng`.
  `agentic_core::tool::SEARXNG_BASE_URL_HINT` and `validate_searxng_base_url` carry the operator-facing rules for
  the mandatory endpoint (absolute `http(s)` URL with a host and no query or fragment), shared by the startup check
  and the provider.
- A Responses request whose MCP server cannot list its tools now fails, as the Responses API does, instead of
  continuing with a failed `mcp_list_tools` item and no tools from that server (#448). JSON requests get HTTP 424
  with `type: "external_connector_error"`, `code: "http_error"`, and `param: "tools"`; streaming requests get the
  listing's `response.mcp_list_tools.failed`, an `error` event, and `response.failed`. A continuation whose history
  already holds a successful listing for that server keeps going. An MCP server whose `allowed_tools` matches none
  of its tools is no longer rejected with HTTP 400; its listing is empty and the response completes. An MCP
  `tool_choice` (`{"type": "mcp", ...}`) is rejected with HTTP 400 `unsupported_value` on `tool_choice` instead of
  a generic parse error.
- Replayed tool-search history is checked the same way on every path (#448). A `store: false` request carrying
  `tool_search_call` / `tool_search_output` items now runs the pending-call check a `previous_response_id` or
  conversation continuation runs, so a duplicate client `call_id` or output, an output with no call, or a client
  search or other synchronous call without its output gets that check's HTTP 400 (for example "No tool call found
  for function call output with call_id …" with `param: "input"`) instead of a `tool error: invalid tool config: …`
  message; a request without search items is unchanged. A hosted `tool_search_call` whose item id equals another
  call's `call_id` is rejected (`duplicate tool_search_call call_id`), since the model would otherwise see two calls
  with one id. A `function_call` whose `namespace` equals its `name`, that no declared namespace maps, and whose
  name is a top-level function the request declares or a search output in its input loaded reaches the model
  unqualified, as a searched top-level function does; a compaction summary, which declares no tools, uses its
  source request's functions. Any other call keeps its namespace, since a namespace may hold a member of its own
  name. Compaction's token estimate counts a search output as the text the model reads
  (functions with their schemas, namespaces by name and description), as it already did during a response.
  `agentic_core`: `CodexNamespaceHandler::resolve_input` takes the request's top-level function names
  (`&HashSet<&str>`) between the namespace map and the input.
  `CodexNamespaceHandler::validate_namespace_collisions` is removed: the tool catalog owns the model-visible name
  rule, which the registry applies to every request's declarations and tool search to its whole catalog, with the
  same messages.
- An MCP declaration with `connector_id`, or a `require_approval` other than `"never"`, is now rejected with request
  validation (`McpHandler::validate`) instead of during MCP discovery, with the same message: a streaming HTTP or
  WebSocket request gets the error before its stream starts instead of an error event in the stream. A request with
  several invalid declarations or inputs may now get this error first.

### Fixed

- Registered the configured file-search service as the built-in tool executor at server startup. File uploads
  and direct search no longer succeed while Responses search reports the service as unavailable (#513).
- Preserved native upstream annotations when the gateway does not own `file_search`, including when a
  client function has the same name. Added OGX-guided shared citation fixtures and official OpenAI client checks
  for Unicode offsets, split markers, unknown IDs, result inclusion, storage, and continuation (#513).
- Made Responses orchestration advance with client stream consumption and gave ordered client delivery one
  bounded owner, preserving cancellation, backpressure, and terminal response assembly (#386, #423).
- Rejected malformed Messages block payloads before assembly and preserved future Messages parameter variants
  through the appropriate passthrough paths (#411, #510).
- Corrected PostgreSQL conversation upserts and preserved cache breakpoints when inlining text files (#467, #481).
- Aligned output-item validation and public Responses shapes with recorded/Open Responses acceptance contracts,
  including typed reasoning and corrupt-history failures (#384, #432, #487).

## [0.9.0] - 2026-09-30

### Added

- Added an OpenAI-compatible Conversations API with conversation and item CRUD, metadata updates, cursor pagination,
  and atomic initial-item creation. Stored Responses items can be managed through conversations (#351, #370).
- Added `GET /v1/responses/{response_id}` for stored response payloads, preserving output, status, usage, and IDs
  without another upstream request. History-only and legacy records return 409 because they lack a retrievable
  snapshot (#354).
- Added opt-in multi-agent HTTP Responses execution for stored requests with `multi_agent.enabled: true`. The gateway
  can coordinate subagents, stream their work as one response, and resume their stored tree through
  `previous_response_id`; it validates the stored tree and enforces a shared response budget (#372, #373).
- Added opt-in gateway-executed `code_interpreter` using isolated Linux workers and a `code_interpreter_call` output
  lifecycle. Building with `embedded-code-interpreter` also requires the documented runtime setup and operator
  enablement; default builds do not register the tool (#368).
- Added Tavily as a selectable `web_search` provider with `AGENTIC_WEB_SEARCH_PROVIDER=tavily` and `TAVILY_API_KEY`
  (#329).
- Passed `/v1/chat/completions` and `/v1/completions` through to the configured upstream, including streaming
  responses and upstream status codes (#369).
- Added execution-level OpenTelemetry spans for Responses and Messages, including inference rounds, gateway tool
  calls, compaction, persistence, delivery, and upstream trace-context propagation (#349).

### Changed

- Rust API migration: `InputItem` and `OutputItem` include multi-agent item variants, and Responses streaming
  event types include agent attribution and collaboration events. Downstream exhaustive matches must handle the
  new variants. `WebSearchProviderKind::ALL` is now a `&'static [Self]` slice (#329, #372).
- Preserved `prompt_cache_key` across typed Responses execution, gateway tool rounds, and internal compaction;
  callers must supply it again on a later request if they want it on that continuation (#347).
- Disabled Nagle's algorithm on accepted gateway connections to avoid delayed small SSE and WebSocket frames (#380).

### Fixed

- Rejected incomplete or malformed upstream Messages streams before built-in tool dispatch or successful
  completion, including missing starts or stops, invalid block indexes, duplicate events, and malformed SSE data
  (#345, #396).
- Counted every search in a batched Messages `web_search` call against `max_uses`; a call that would exceed the
  remaining budget is refused in full (#391).
- Hid unexecuted gateway-executed tool calls from terminal Messages results (#346).
- Prevented `store: false` HTTP continuations of stored Responses from writing a durable child response (#387).

## [0.8.0] - 2026-09-19

### Added

- Added opt-in OpenTelemetry traces and HTTP metrics with OTLP HTTP/protobuf export, optional gzip compression,
  incoming W3C trace context, trace-correlated local logs, and deadline-bounded shutdown. Telemetry is disabled
  by default; enable signals with `OTEL_TRACES_EXPORTER=otlp` and/or `OTEL_METRICS_EXPORTER=otlp`. Request spans
  remain open through response-body completion or disconnect, and cancellation is distinguished from handler
  panics. See [the observability guide](docs/deploying/observability.md) for configuration (#341).
- Verified image preservation through the Responses gateway end to end (#253): integration coverage for mixed
  text/image ordering, multiple images per turn, client-executed `view_image` tool output, `previous_response_id`
  continuation, `conversation_id` rehydration, stateless `store: false` proxying, and compaction of retained
  image-bearing user messages, over both the HTTP and WebSocket transports.
- Recorded paired image cassettes — client → OpenAI as the reference and client → gateway → vLLM serving
  `Qwen/Qwen2.5-VL-3B-Instruct` — for a text-and-image message, two interleaved images, a `previous_response_id`
  follow-up, and a client-executed tool returning an image through a structured `function_call_output`, each
  streaming and non-streaming. Replay coverage compares request shape, completed-response structure, the streaming
  event lifecycle, and the history the gateway forwards on continuation; model wording is never compared (#253).
  The cassette recorder accepts `--input-file` for the first of several turns and sends a tool handler's list of
  content parts as a structured output array.
- Added automated Docker Hub release and nightly container publishing, with optional 30-day nightly tag retention
  when `DOCKERHUB_CLEANUP_ENABLED=true` and the credential has tag-read and tag-delete permissions (#322, #337).
- Added typed per-model input-modality overrides to `config.toml`
  (`[models."<served-model-id>"] input_modalities = ["text", "image"]`), validated at startup:
  unknown modality names, empty lists, duplicates, and image-only lists are rejected with the
  offending file and line (#252).
- Added Brave Search as a selectable backend for the gateway-executed built-in `web_search` tool (#294, Phase 2 of #291).
  Select it with `AGENTIC_WEB_SEARCH_PROVIDER=brave` or `[web_search] provider = "brave"` and supply `BRAVE_API_KEY`;
  the endpoint defaults to `https://api.search.brave.com` and can be overridden with `AGENTIC_WEB_SEARCH_BASE_URL`
  or `[web_search] base_url`. Web and news results come from one request per query. The gateway adapts the shared
  tool contract: `allowed_domains` / `blocked_domains` and the model's `include_domains` / `exclude_domains` are
  enforced client-side on a label boundary, `count` is clamped to Brave's maximum of 20, `freshness` is rendered in
  Brave syntax, `language` maps to `search_lang`, and the You.com-specific `livecrawl`, `livecrawl_formats`,
  `crawl_timeout`, and `boost_domains` arguments are ignored. Rejected credentials and HTTP 429 responses fail the
  `web_search_call` without an automatic retry, naming the key variable or the upstream `Retry-After` value and never
  echoing the secret. Each Brave `metadata[]` entry carries `"provider": "brave"`.
- Added `[web_search] max_concurrent_queries` and `AGENTIC_WEB_SEARCH_MAX_CONCURRENT_QUERIES` to cap concurrent
  provider requests inside one batched search. Brave defaults to `1` for its free-plan rate limit; You.com keeps
  inheriting `max_concurrent_gateway_calls`. The effective ceiling is the smallest of the gateway limit, this
  override, and the provider's own ceiling.

### Changed

- Bounded Tokio runtime shutdown to 1 second after request draining, followed by a separate 3-second telemetry
  shutdown deadline. In-flight blocking work no longer keeps process exit waiting indefinitely (#341).
- Modeled `refusal` as an assistant-history content part so OpenAI-style history replays through the typed
  Responses executor instead of being rejected as unmodeled (#253).
- Changed Rust input-content APIs (#263): `InputTextContent`, `InputImageContent`, and `InputFileContent` now retain
  unmodeled fields in `extra`. Use `InputTextContent::new(text)` or supply `extra: Default::default()` when migrating
  struct literals. `InputContent` gains `Refusal(RefusalContent)` and replaces the unit `Unknown` variant with
  `Unknown(String)`; update exhaustive matches and constructors. `Unknown` cannot be serialized and typed execution
  rejects it with the original content type in the error. Existing content-type re-export paths are preserved.
- Rust `agentic_core::config::Config` struct literals must now provide `responses: ResponsesConfig::default()`
  (or validated custom limits). `ExecutionContext::new` keeps its signature and defaults; use
  `ExecutionContext::with_responses_config` to override them. `ExecuteRequest::with_max_stream_event_bytes` and
  `GatewayStreamAccumulator::with_max_stream_event_bytes` add explicit delivery limits; existing constructors and
  `call_inference` remain available, with `inference::call_inference_limited` exposing a custom SSE-line limit.
- Response-size failures now use `ExecutorError::ResourceLimitExceeded { limit, max_bytes }`; `ResourceLimit` is
  re-exported from `agentic_core::executor`. Callers classifying size failures should handle this typed variant
  instead of inspecting error messages (#304).
- Modeled the Codex model catalog and the upstream model listing as typed Rust structs instead of
  untyped JSON, and reported an undecodable upstream `/v1/models` payload as `502` rather than
  serving it as an empty catalog (#252).
- `agentic run codex` and `agentic harness codex` now resolve the model and its input modalities
  from a single gateway catalog snapshot before writing an isolated Codex home, retrying a warming
  gateway and failing with an actionable error when the catalog cannot be fetched or does not list
  the selected model. A gateway behind OIDC now requires `--api-key` for `agentic harness codex`.
  `agentic_harness::prepare_codex_home` requires the resolved modalities and is no longer public
  (#252).
- `WebSearchProviderConfig` is now `#[non_exhaustive]` and gains `provider` and `max_concurrent_queries` fields;
  construct it with `WebSearchProviderConfig::new(api_key, base_url)` plus the `with_provider` and
  `with_max_concurrent_queries` builders. Downstream crates that built it with a struct literal must switch to the
  constructor; field reads and `Default` are unchanged. `WebSearchProviderKind` gains a `Brave` variant, `FromStr`
  (case-insensitive), `default_base_url`, `default_max_concurrent_queries`, and `config_name`;
  `WebSearchHandler::from_config` builds the handler for the selected provider and `GatewayExecutors::from_config`
  uses it. With `provider` unset, You.com behavior, configuration, and model-facing output are unchanged; a generated
  `config.toml` now records `provider = "you"` and leaves `api_key_env` unset so provider switches select the matching
  default credential variable.

### Fixed

- Reported accumulated token usage across all hidden gateway-executed Messages tool rounds instead of reporting
  only the final inference round, for both JSON responses and streaming responses (#325).
- Fixed Python release setup, fixture readiness, and portable wheel builds; validate Linux x86_64, macOS Intel,
  and macOS Apple Silicon wheels in CI. Included the package description and documentation links in PyPI
  metadata (#305, #307, #309).
- Built public container dependencies before Docker Hub authentication so repository-scoped credentials can
  publish releases, and skipped unchanged nightly publications using recorded successful commit status (#337).
- Rejected message content the typed Responses executor cannot convey — unmodeled part types and empty part arrays,
  alongside the existing `input_file` rejection — with a `400` naming the offending part, instead of forwarding a
  synthetic `{"type": "unknown"}` part or silently dropping it. Modeled parts keep their unmodeled extension fields
  through the typed path, so a message is never mutated in transit, never means something different on the typed
  path than on the raw `store: false` path, and is never persisted with content the client did not send (#253).
- Counted an image referenced by `file_id` as retained context during compaction, matching inline images (#253).
- Followed MCP `tools/list` pagination to discover tools beyond the first page, including opaque empty cursors;
  reject repeated cursors and bounded-pagination failures instead of exposing partial discovery (#311).
- Accounted for unrestricted output role/type/status strings, empty web-search query entries, pending or late-bound
  item identities, and terminal error details in response limits. Kept reasoning-part and shell-command completion
  accounting linear for sequential multipart streams (#304).
- Charged the Responses retained-byte budget for logical output (text, arguments, annotations, nested JSON, and one
  structural charge per retained entry, including empty JSON values) instead of raw upstream SSE line bytes, so fine-grained
  chunking, coarse chunking, and non-streaming JSON consume identical budget, and empty or done-only parts are charged as they arrive (#288, #304).
- Replaced the fixed 1 MiB Responses WebSocket event ceiling with the configured `max_stream_event_bytes`; the
  executor now validates the terminal `response.completed` event against the WebSocket transport limit, including
  `stream_id` routing metadata, before persisting the response or publishing a session checkpoint (#304).
- Added independent, validated `[responses]` limits for upstream JSON bodies, upstream SSE lines, retained output, and
  client stream events, with a typed `ResourceLimitExceeded` error that maps upstream overflows to HTTP 502 (#288).
- Resolved Codex image capabilities consistently: the HTTP model catalog and both launcher modes
  now advertise the same resolved `input_modalities`, so a vision-capable model no longer has image
  content stripped client-side because an isolated catalog hardcoded `["text"]`. Existing persistent
  Codex session homes must be regenerated to pick this up (#252).

### Testing

- Extended the pinned Codex 0.149.1 smoke with actual PNG attachments through both launcher modes, exact upstream
  image-byte assertions, and a text-only negative control. The smoke replays the committed vision recording without
  live API credentials (#261).

## [0.7.0] - 2026-09-14

### Added

- Added client-executed shell tools with typed `shell_call` and `shell_call_output` items, incremental command
  streaming, explicit tool selection, and stored-history continuation (#264).
- Added a configurable serialized request size limit for HTTP bodies and WebSocket messages through
  `--max-request-body-size-bytes`, `AGENTIC_MAX_REQUEST_BODY_SIZE_BYTES`, or `[server] max_request_body_size_bytes`,
  retaining the 10 MiB default (#260).
- Added the Agentic API website, versioned documentation navigation, contributor profiles, and automatic website
  deployment after crate releases (#272, #285, #287).

### Changed

- Refactored `web_search` into a typed provider contract and module split (`tool/web_search/{mod,args,you}`) as
  the extension seam for further providers (#291): provider responses now normalize into `WebSearchResult` /
  `WebSearchProviderMetadata` instead of forwarding raw You.com JSON, and the provider trait exposes a
  `max_concurrent_requests` ceiling that bounds query fan-out. The model-facing tool output keeps You.com's field
  names and the public `web_search_call.action.sources` list is unchanged, but the normalization contract is now
  explicit: cosmetic `thumbnail_url` / `original_thumbnail_url` / `favicon_url` and unknown fields are dropped, keys
  follow the typed struct order, `null` and empty fields are omitted, and each query has a metadata object even
  when the provider omits metadata or returns `null`. Its `query` falls back to the submitted query; absent
  `search_uuid` and `latency` remain omitted. This intentionally changes the model-facing output from
  `metadata: [null]` to `metadata: [{"query": "..."}]` in that case. An invalid `freshness` fails fast with a
  tool config error instead of a provider round trip. The You.com response body and aggregate tool-output size
  limits are unchanged. `WebSearchProviderConfig` keeps its existing public shape, gains a `new` constructor, and
  redacts the API key in `Debug` output; provider selection and per-provider concurrency configuration are
  deferred to the first additional provider.


- Unified Responses JSON and SSE processing under `AgentPipeline`, sharing synchronous ingestion, typed output-item
  assembly, tool-call translation, lifecycle validation, and ordered client delivery (#274).
- Introduced `MessagesRequestContext` for the Messages tool loop, preserving unmodeled upstream fields while
  centralizing request mutation and web-search budgets (#249).
- Changed Rust integration APIs: Messages loops now accept `MessagesRequestContext`, the public `function_sse` module
  was removed, and gateway configuration uses `GatewayOptions`. Downstream crate consumers must adapt affected
  integrations (#249, #274, #260).

### Fixed

- Made stream delivery cancellation-safe, committing lifecycle and sequence state only after successful delivery and
  bounding deferred events by count and bytes (#302).
- Finished Messages inference rounds at `message_stop`, and allowed Messages to answer after forced tool use
  (#290, #296).
- Preserved incomplete upstream terminal status when an SSE completion event carries an incomplete response (#277).
- Honored Responses WebSocket storage settings with bounded connection-local sessions (#257).
- Applied the configured streaming chunk timeout to stalled upstream error-body reads in Responses streaming and
  Messages tool-loop requests (#286).

### Testing

- Added opt-in Python wheel publishing through PyPI Trusted Publishing, using the declared Cargo workspace version,
  and rejected duplicate PyPI and crates.io releases before building (#301).
- Expanded shell-tool replay and continuation coverage, shared-ingestion lifecycle checks, WebSocket session and
  storage tests, request-size boundary tests, and stalled upstream error-body regressions.

## [0.6.0] - 2026-09-09

### Added

- Added the build-only `agentic-api` Python distribution with `serve`, `doctor`, and version commands, packaged Rust
  gateway binaries, local or remote vLLM launch modes, wheel validation, and Linux and macOS release artifacts (#201).
- Added end-to-end parallel tool calling for typed Responses requests, including forwarding the model-generation
  preference, bounded concurrent execution for gateway-executed built-in tools, batched web searches, stable output
  ordering, and per-call failure isolation (#181, #214).
- Added attached Claude Code and Codex workflows with isolated model and provider configuration and recorded CLI
  coverage (#210).
- Added configurable streaming chunk timeouts for Responses and Messages streams, with a ten-minute default (#221,
  #227).
- Added an `agentic-llm-d` split-execution backend with authenticated hydrate and persist endpoints for the llm-d
  coordinator (#216).
- Added deployment guides and replay coverage for NVIDIA Dynamo and llm-d Kubernetes upstreams, including persistent
  PostgreSQL storage in the kind guide (#184, #207, #212).
- Added a benchmark suite comparing WebSocket, HTTP/SSE, and HTTP/JSON Agentic API flows with direct vLLM across tool
  loops, function selection, and stateful conversation workloads (#185).
- Added a repository-local pull request review skill with explicit wire-format and replay-cassette checks (#228).
- Added client tool search support with typed tool discovery, deferred tool materialization, stateful continuation, and
  recorded streaming, non-streaming, and WebSocket coverage (#186).
- Added concurrent Responses WebSocket multiplexing with per-request `stream_id` routing, FIFO ordering within each
  stream, and bounded concurrency across streams (#240).
- Added compile-time OpenAPI 3.1 schema generation and checked-in schema validation for the HTTP API (#229).
- Added pinned SGLang conformance recordings, replay coverage, and launch and recording guidance (#267).

### Changed

- Forwarded typed Responses reasoning configuration upstream and preserved complete streamed reasoning content,
  summaries, and opaque state (#219, #225).
- Replayed persisted plaintext reasoning safely during continuation while rejecting opaque-only state that vLLM cannot
  consume (#222).
- Preserved MCP list-tools records in item history for discovery lifecycle decisions while excluding them from model
  input, preventing repeated public discovery items on later turns (#214).
- Improved Rust and container CI caching, test setup, and path filtering to shorten release validation (#205).
- Clarified client-executed and gateway-executed tool roles in Codex integration documentation (#230).
- Documented executor streaming ownership and validation boundaries, with a repository review skill for enforcing the
  architecture (#246).
- Updated the execution architecture documentation to match the current scheduler and llm-d backend (#270).
- Preserved the typed `ignore_eos` extension when forwarding Responses requests to vLLM (#268).

### Fixed

- Rejected continuations that omit required function call outputs instead of proceeding with unresolved call IDs
  (#214).
- Preserved MCP and web-search public item types during mixed built-in tool rounds (#214).
- Removed connection-nominated hop-by-hop headers from proxied requests and responses as required by HTTP semantics
  (#217).
- Required a healthy packaged gateway before `agentic-api doctor --mode local` reports success (#223).
- Rebuilt workspace crates after `cargo-chef` dependency cooking so container binaries carry current source and package
  metadata (#208, #209).
- Hardened split execution with atomic duplicate persistence, strict relayed-response validation, independent secret
  validation, bounded hydrate and persist payloads, stable error envelopes, and graceful shutdown error propagation
  (#235).
- Rejected relayed responses with missing, reused, or unstable tool call IDs before persistence, while preserving the
  reserved response ID for corrected retries (#237).
- Aligned relayed SSE validation with provider-compatible event shapes while continuing to reject inconsistent
  lifecycles and terminal items (#236).
- Forwarded Responses `text` generation settings through typed execution paths while preserving provider-specific
  stateless proxy payloads and JSON Schema property order (#231, #234).
- Bounded WebSocket queues, response data, gateway tool results, and MCP discovery and transport payloads so concurrent
  response streams cannot grow memory without limit (#240).
- Enforced CLI readiness deadlines across probes and retry sleeps, including stalled and late-success cases (#265).
- Cleaned up model subprocesses when startup is interrupted or fails during readiness and database initialization
  (#266).
- Preserved upstream error headers and content types on non-streaming Responses errors (#250, #262).
- Accepted upstream SSE `data:` fields with or without an optional separating space (#269).
- Rejected unsupported message file content on typed Responses paths instead of silently dropping it (#258).
- Excluded image bytes from compaction token estimates while continuing to count surrounding text (#255, #259).
- Treated negative upstream `sequence_number` sentinels as unspecified while preserving otherwise valid streaming
  events (#267).
- Made web-search action construction fallible so empty query lists return a typed error instead of panicking (#230).

### Testing

- Added matched OpenAI and gateway cassettes for reasoning and parallel tool calling, replay tests for Dynamo, a generic
  cassette validator, Python package and wheel test suites, and dedicated CI jobs for the new release paths.
- Strengthened multi-round cassette assertions for public stream ordering and stabilized Python readiness retry coverage
  across supported interpreter versions (#242, #247).
- Added regression coverage for structured `input_text` items that omit an explicit message type (#150, #248).

## [0.5.0] - 2026-08-25

### Changed

- Preserved Claude Code Messages transport fidelity across the gateway.
- Updated You.com web search integration to use GET query parameters.
- Aligned deployment and harness documentation with the 0.4.0 release.

### Testing

- Fixed web search test hangs in CI.

## [0.4.0] - 2026-08-23

### Added

- Added the Agentic API harness CLI for running Codex and Claude Code against Agentic API.
- Added home-based configuration and typed tool settings for standalone deployments.
- Added support for Codex CLI remote compaction V2.
- Added Kubernetes deployment guidance and architecture documentation.

### Changed

- Improved handling of Codex and Claude harness upstream configuration and compatible reasoning effort values.
- Preserved unsupported parallel tool calls through serialized upstream requests.
- Hardened MCP configuration and startup behavior.
- Improved Kubernetes health and readiness behavior for read-only container roots.

### Testing

- Added native Codex and Claude harness coverage and expanded compatibility tests.

## [0.3.0]

Initial documented release.
