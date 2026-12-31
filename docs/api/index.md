# API Reference

See [Agents sessions](agent-sessions.md) for managed conversation sessions, live events,
client-tool continuation, and saved turn history. [History stores](agent-sessions.md#history-stores)
let an agent find the original message in another enrolled session.

See [Files, vector stores, and file search](file-search.md) for document ingestion,
retrieval, and the Responses `file_search` built-in tool.

Inference can use an HTTP upstream or the source-built
[direct vLLM backend](../guides/configuration.md#direct-inference-in-source-builds).
Direct mode keeps the same Responses API and local state/tool services. HTTP
pass-through inference routes (Chat Completions, completions, embeddings, audio,
and Messages) return `501 unsupported_endpoint` in direct mode.

## Authentication

Inbound authentication is optional. When the gateway starts with both `OIDC_ISSUER` and `OIDC_AUDIENCE`, every
`/v1/*` HTTP route and the `/v1/responses` WebSocket upgrade require an OIDC `Authorization: Bearer <token>`.
`/health` and `/ready` remain public. Supplying only one OIDC setting is a startup error.

The gateway treats `OIDC_AUDIENCE` as the complete audience trust set: every `aud` value must equal it, and any
present `azp` value must also equal it. It also validates the token signature, issuer, subject, expiration, and
not-before time. The identity token is consumed at the gateway boundary instead of being forwarded to the inference
service. WebSocket sessions reject new `response.create` messages after the validated token expires.

Missing or rejected credentials return `401 Unauthorized` with `WWW-Authenticate: Bearer`. OpenAI-compatible routes
use this envelope:

```json
{
  "error": {
    "message": "invalid bearer token",
    "type": "authentication_error",
    "param": null,
    "code": "invalid_token"
  }
}
```

`/v1/messages` and `/v1/messages/count_tokens` use the Anthropic-compatible envelope:

```json
{
  "type": "error",
  "error": {
    "type": "authentication_error",
    "message": "invalid bearer token"
  },
  "request_id": "req_019..."
}
```

The same `req_`-prefixed identifier is returned in the `request-id` response header.

A JWKS refresh failure returns `503 Service Unavailable`, without `WWW-Authenticate`, so clients can distinguish an
identity-provider dependency failure from rejected credentials. See
[OIDC bearer authentication](../design/oidc-bearer-authentication.md) for configuration and key-cache behavior.
For a complete GitHub-backed deployment example, see
[GitHub authentication with Dex](../deploying/github-oidc.md).

## Rate limits

Per-caller request rate limiting is off unless `server.rate_limit_requests_per_minute` is set in the configuration
file, or `AGENTIC_RATE_LIMIT_REQUESTS_PER_MINUTE` or `--rate-limit-requests-per-minute` is given. A caller may send
`rate_limit_burst` requests at once (default: the per-minute rate) and then one request every
`60 / rate_limit_requests_per_minute` seconds.

Each request is charged to a caller the gateway can verify:

1. the OIDC token's issuer and subject, when OIDC is configured;
2. otherwise the connection's peer address. An IPv6 address counts as its /64 network, since one host commonly holds a
   whole /64.

A bearer token or `x-api-key` never chooses the bucket. A shared API key does not identify individual callers,
and HTTP executor routes may call the upstream with the gateway's own key. Rate limiting therefore uses the
verified connection identity when OIDC is disabled, regardless of the supplied credential.
Forwarded-for headers are not trusted either, since any client can set them. Behind a proxy or ingress, every request
arrives from the proxy's address, so all callers share one bucket. Enable OIDC to enforce per-caller limits against
untrusted clients. A WebSocket's `response.create` messages are charged to the caller of its upgrade request.

Every API route is limited except `/health`, `/ready`, and Swagger. A limited request never reaches the upstream.
It receives `429 Too Many Requests` with these headers:

| Header | Value |
| --- | --- |
| `retry-after` | Whole seconds until the caller's next request is allowed |
| `retry-after-ms` | The same wait in milliseconds |
| `x-ratelimit-limit-requests` | The configured requests per minute |
| `x-ratelimit-remaining-requests` | `0` |
| `x-ratelimit-reset-requests` | Time until the caller's full burst is available again, such as `1.5s` or `2m3s` |

The body uses the OpenAI format:

```json
{"error": {"message": "rate limit exceeded; retry after 2 seconds", "type": "rate_limit_error", "param": null, "code": "rate_limit_exceeded"}}
```

`/v1/messages` and `/v1/messages/count_tokens` answer in the Anthropic format, with the same `req_` identifier in the
`request-id` header:

```json
{"type": "error", "error": {"type": "rate_limit_error", "message": "rate limit exceeded; retry after 2 seconds"}, "request_id": "req_..."}
```

On the Responses WebSocket, the upgrade request is charged, and so is each `response.create` the client sends. A
limited create receives an `error` event with `status: 429` and the same `type` and `code`, and the connection stays
open. `response.steer` and `response.inject` act on a response that was already admitted and are not charged, nor are
continuations the gateway starts itself.

The limit is kept in each process's memory: with N replicas, a caller can send up to N times the configured rate. The
gateway tracks up to 100,000 callers. When that many are tracked, it forgets idle callers at most once a second, and new
callers share one bucket until a sweep frees room.

## Upstream circuit open

When the opt-in [upstream circuit breaker](../guides/configuration.md#upstream-circuit-breaking) is open, an inference
request is answered at once without contacting the upstream. A request that has not streamed anything yet receives
`503 Service Unavailable` with `retry-after` (whole seconds) and `retry-after-ms`, both rounded up. On `/v1/responses`:

```json
{"error": {"message": "the upstream circuit is open and the request was not sent; retry after 30 seconds", "type": "upstream_error", "code": "upstream_circuit_open"}}
```

The request was never sent. A call that did reach for the upstream and failed keeps its own answer: the upstream's
status, including its own `503`, or `502`/`504` with code `upstream_error` on `/v1/responses` and `llm_unavailable`/
`llm_timeout` on the forwarded routes. Only the code tells a rejected request from a failed one. The forwarded OpenAI
routes, such as `/v1/chat/completions`, use `"type": "api_error"` with the same code, as their other gateway errors
do. `/v1/messages` answers in the Anthropic format, where the message says the circuit is open:

```json
{"type": "error", "error": {"type": "api_error", "message": "the upstream circuit is open and the request was not sent; retry after 30 seconds"}}
```

A response that has already streamed an event, for example a later round or an MCP tool listing, reports the same
error in its failure event. So does a WebSocket `response.create`, and a background job stores it in its failed
response. None of these carry headers, so the wait is in the message.

## Chat Completions and Embeddings

### `POST /v1/chat/completions` · `POST /v1/completions` · `POST /v1/embeddings`

Agentic API owns the stateful agentic APIs; it does not own the Chat Completions or Embeddings contracts. These
paths are forwarded to `{LLM_API_BASE}` verbatim, so clients on those endpoints keep working when the gateway is
deployed as the entry point in front of an inference stack. Request and response bodies are relayed unchanged,
including `tools` and returned `tool_calls`; streaming responses are relayed as they arrive, and the upstream
status code and headers are preserved.

There is no state, no continuation, and no gateway tool loop on these routes: server-side tool execution is a
Responses and Messages capability. Inbound authentication, the request-body ceiling, and CORS apply as they do
to every other `/v1/*` route; the configured upstream credential is injected only when the caller supplies none.

## Models

### `GET /v1/models` · `GET /v1/models/{model}`

With HTTP inference, `GET /v1/models` returns the upstream model list unchanged. Codex clients, which send `client_version`, receive
it in the Codex catalog shape instead.

`GET /v1/models/{model}` returns one entry of that list exactly as the upstream wrote it. vLLM serves no
per-model route, so the gateway answers from `/v1/models` instead of forwarding the request. Model IDs that
contain `/`, such as `meta-llama/Llama-3.1-8B-Instruct`, work with the slash encoded or not. A model the upstream
does not list returns 404 with the error code `model_not_found`, and an upstream error is returned unchanged.
Both routes are stateless and use the same authentication as every other `/v1/*` route.

In direct mode, the model list and individual entry come from the configured native
runtime instead of an upstream HTTP request. The Codex catalog applies the native
adapter's capability profile, including text-only input and no reasoning summaries.

## Audio

### `POST /v1/audio/transcriptions` · `POST /v1/audio/translations`

Both routes forward the client's multipart upload to `{LLM_API_BASE}` verbatim, with its boundary and every form
field unchanged, and relay the upstream's answer as is: JSON or text according to `response_format`, and server-sent
events as they arrive when the form sets `stream=true`. The upload is streamed to the upstream rather than held in
memory, but the request-body ceiling still applies to the whole multipart body: an upload whose declared length is
over the limit is rejected with `413` before the upstream is called, and one sent without a declared length is cut
off with `413` once it passes the limit. Raise `max_request_body_size_bytes` for audio files above the 10 MiB
default. These routes are stateless pass-through, with the same authentication as every other `/v1/*` route.

## Responses

### `POST /v1/responses`

HTTP Responses requests always use the typed executor for input/tool normalization
and the tool loop. With `store:false` and no state IDs, clients supply the complete
item history; the gateway neither rehydrates nor persists the turn. A stored
`previous_response_id` or explicit `conversation` still supplies prior history,
but `store:false` does not store the response or append conversation items. An
unstored response ID cannot be retrieved or used for HTTP continuation.

Create a conversation with `POST /v1/conversations` before using its ID. An unknown
`conversation` returns `404` for both stored and unstored turns; it is not created
implicitly. When continuing with `conversation` or `previous_response_id`, send
only the new input and required client tool outputs. With `store: true`, resending
an item whose ID is already in that history returns `400 invalid_request_error`
with `param: "input"` before inference. This duplicate-history check does not
apply to `store: false` turns.

With the HTTP inference backend, unmodeled top-level provider parameters, such as `chat_template_kwargs` and `top_k`,
are forwarded unchanged on each inference round. Their interpretation belongs to
the upstream provider. Known request fields still use the gateway's validation and
normalization rules. `store:false` is also forwarded to the upstream on every
inference round. Caller authentication and end-to-end routing headers are preserved;
hop-by-hop headers are filtered. An upstream HTTP error before the first streaming
event retains its status, body, and headers, including `Retry-After`.

Direct inference instead validates against its
[supported native profile](../guides/configuration.md#direct-inference-in-source-builds);
unrecognized upstream extension fields are rejected before engine submission.

Both vLLM backends accept `stop`, `stop_token_ids`, and `include_stop_str_in_output`. For example,
with `"stop": ["END"]`, the assistant's streamed and stored text ends before the first `END`.
With the OpenAI Python SDK, pass these vLLM fields in `extra_body`, such as `extra_body={"stop": ["END"]}`.
When a stop fires before the first output item, the gateway returns one completed assistant message with
`content: []`. A stream adds and finishes that message without emitting text deltas. A stored continuation
retains the same message ID and empty content in its input items. With `store: false`, append the
returned message unchanged to the next request's `input`, followed by the next user message.

Full upstream body compatibility remains a separate capability: typed execution
rejects unsupported file/audio input and text formats, prepares plaintext reasoning
for vLLM, and rejects encrypted-only reasoning that vLLM cannot replay. Reasoning
context and compatible opaque state support are tracked in
[#444](https://github.com/vllm-project/agentic-api/issues/444).

Multi-agent HTTP requests also support `store:false`. Send the complete history:
append returned output items unchanged to your input, followed by new messages or
matching client tool outputs. Re-declare `multi_agent` and the desired tools on each
request. Without `previous_response_id` or `conversation`, the gateway uses this
submitted input without loading stored history, and `store:false` skips persistence.
There is no separate checkpoint request or mandatory response-boundary compaction.
The coordinator routes public history and client tool outputs to their agent owners;
public collaboration items are not forwarded directly to the inference engine.
Encrypted `agent_message` contents remain opaque to clients. For returning these
messages across gateway restarts or replicas, configure the same
`AGENTIC_MULTI_AGENT_TRANSCRIPT_KEY` everywhere (a base64-encoded 32-byte secret);
the default key lasts for the current process. Automatic per-agent compaction remains
enabled; the explicit `compaction_trigger` extension is unsupported in this mode.

Executor-backed requests accept at most 64 MCP server declarations and 128
discovered MCP tools. MCP discovery metadata shares the request's retained
response budget (`[responses] max_retained_bytes`, default 8 MiB) with upstream
rounds and gateway tool output.

A client that replays a response's items (`store: false`) may send back its `tool_search_call` and
`tool_search_output` items. They are checked as a continuation's history is, so a malformed client search history gets
the same error with `store: false` as after a `previous_response_id`, and the model sees each pair as the function call
and output it saw live. Replayed `mcp_call`, `web_search_call`, and `code_interpreter_call` items, sent inline or by
`id`, are lowered from the public item into the function call and output the model sees on a `previous_response_id`
continuation.

#### Selecting web search

Declare `{"type": "web_search"}` in `tools` and set
`tool_choice: {"type": "web_search"}` to force the gateway-executed search tool.
The gateway translates that selector to the model-facing `web_search` function
and returns public `web_search_call` items. The selector accepts only `type`;
extra fields are rejected. The configured search provider must be available, and
the upstream model must support function tool selection. See
[Web search providers](../guides/web-search.md) for provider configuration.

#### Hosted tool search

`{"type": "tool_search"}` without `execution`, or with `execution: "server"`, makes the gateway run tool search
itself. Mark functions, namespace members, or whole `type: "mcp"` servers with `defer_loading: true`; the model sees
only their names and descriptions (an MCP server as `mcp_<server_label>`, described by `server_description`) until it
loads them. The model passes `{"paths": [...], "query"?: "..."}`: each path loads a deferred function, the deferred
members of a namespace, or an MCP server's tools, and a `query` keeps only the tools whose name or description contains
it, ignoring case. Unknown paths load nothing. Each search returns a `tool_search_call` and a `tool_search_output` with
`execution: "server"` and `call_id: null`, then the round continues with the loaded tools; tools loaded by an earlier
response are not offered again. Searches do not count toward `max_tool_calls`, and `parallel_tool_calls` may be true.
A deferred MCP server is listed at the start of a response as usual. As in the Responses API, if any declared MCP
server cannot list its tools (unreachable, an HTTP error, not an MCP server, or unauthorized), deferred or not, the
request fails: HTTP 424 with `type: "external_connector_error"`, `code: "http_error"`, and `param: "tools"` for JSON;
for a stream, the failed `mcp_list_tools` lifecycle, an `error` event, and `response.failed`. A continuation whose
history already holds a successful listing for that server keeps going, since the Responses API does not list it
again. An `allowed_tools` filter that matches none of the server's tools is not a failure: the listing is empty.
A `tool_choice` of type `mcp` forces a tool from a declared server: `{"type": "mcp", "server_label": "docs", "name":
"search"}` forces that tool, and without `name` the model must call one of the server's tools. An `allowed_tools` entry
of type `mcp` allows the server's tools, or only the named one. The upstream receives the functions the server's tools
are offered as; the response echoes the selector as sent. After a tool runs, later rounds of the response use `auto` for
a single selector, while an `allowed_tools` selector keeps limiting the model to its tools in `auto` mode, as the
Responses API does for every `allowed_tools` selector. As in the Responses API, a server not declared in `tools` returns
`400` with `MCP server '<label>' not found in 'tools' parameter.` before any MCP listing, and a single selector naming a
tool the server does not offer (unknown, or removed by the server's `allowed_tools`) returns `Tool choice '<name>' MCP
tool not found for MCP server '<label>'`; both carry `param: "tool_choice"` and no code. An `allowed_tools` entry naming
no offered tool allows nothing; when no entry allows anything, `mode: "auto"` runs as `tool_choice: "none"` and `mode:
"required"` returns `400`. On a deferred server, only the tools a search has loaded are offered: a single selector that
would pick an unloaded tool returns `400` (`tool_choice targets a function before its definition is loaded`), where the
Responses API returns `500`. vLLM accepts an `allowed_tools` selector in `required` mode without forcing a call, so a
selector without `name` on a server with several tools, or an `allowed_tools` entry in `required` mode, may complete
without one.
`execution: "client"` keeps client-executed search unchanged. Operator-configured `[mcp_servers]` entries may set
`defer_loading` and `description` as defaults; with `defer_loading = true`, a request that uses the server must declare
hosted tool search or set `defer_loading: false`, and the defaults appear in the response's `tools` echo.

#### MCP approval

A call to an MCP tool that needs approval (`require_approval`, see the
[configuration guide](../guides/configuration.md)) does not run. The response completes with an `mcp_approval_request`
item holding the server, the tool and the arguments. Answer it in a later non-streaming request, with
`previous_response_id` or in the same `conversation`:

```json
{
  "model": "MODEL",
  "previous_response_id": "resp_...",
  "input": [{"type": "mcp_approval_response", "approval_request_id": "mcpr_...", "approve": true}]
}
```

An approved call runs with the arguments of the stored request before the model continues, and counts toward
`max_tool_calls`; its `mcp_call` item carries the `approval_request_id`. A refused call never runs, and the model
reads the refusal with the optional `reason`.

A turn answers every open request of the history it continues, each once: a request left open or answered twice
returns `400`, as on OpenAI. Two turns that both continue the asking response are separate histories: each can approve
the call, and each approval runs it. A `conversation` request must declare the MCP server again. With `store: false`,
send the `mcp_approval_request` item back together with its answer. Streaming and `multi_agent` requests do not support
approval yet: `require_approval: "always"` and an `mcp_approval_response` return `400` with
`code: "unsupported_value"`, before history lookup or tool discovery.

#### Multi-agent

`multi_agent: {"enabled": true, "max_concurrent_subagents": 3}` makes the
gateway orchestrate subagents for one response and return attributed
`multi_agent_call`, `multi_agent_call_output`, and `agent_message` items.
`max_concurrent_subagents` defaults to 3 and must be positive. Multi-agent
requests reject `max_tool_calls` and reasoning summaries, and run over HTTP JSON,
SSE, and WebSocket.
Continue a stored agent tree with `previous_response_id`, or replay the complete
item history with `store:false` as described above. See
[HTTP multi-agent execution](https://github.com/vllm-project/agentic-api/blob/main/ARCHITECTURE.md#http-multi-agent-execution).

#### Async client tools

`async: true` on a `function` or `custom` tool, including a function member of a
`namespace`, lets the model keep working after it calls that tool; the client returns
the output later on the original `call_id`, as in
[OpenAI async tool calling](https://developers.openai.com/api/docs/guides/async-tool-calling).
Calls to async tools carry `async: true`, in the response and in the streamed
`response.output_item.added`/`done` items. Requests that declare an async tool, or replay
an async call, always run through the executor; the llm-d split-execution backend rejects them.

The gateway matches the recorded OpenAI behavior:

- A follow-up request may omit the outputs of pending async calls; a synchronous call
  left unanswered is still rejected (`No tool output found for function call <id>.`).
- An async call accepts repeated and conflicting outputs, and the model receives each one.
  An output whose `call_id` matches no call returns `400`, `param: input`,
  `No tool call found for function call output with call_id <id>.`
- Whether a call is async is read from the call itself, so re-declaring the tool without
  `async` does not change a pending call.
- `async` on a namespace itself, on `shell`, on `tool_search`, or on a gateway-executed tool
  returns `400`, `code: unknown_parameter`, `param: tools[<index>].async`.
- Multi-agent mode with `parallel_tool_calls: true` and an async tool returns `400`,
  `code: unsupported_value`, `param: multi_agent`. The gateway defaults
  `parallel_tool_calls` to `false`, so only an explicit `true` conflicts.
- A response whose only client calls are async continues: the model answers in the same
  response. A synchronous client call in the same round ends the response, as before.

A model served by vLLM stops at a tool call and does not know `async`. The gateway
therefore runs another inference round with the call pending, and adds two hints to the
request it sends the model server: the async tool's description says that it runs in the
background, and a `developer` note follows each async call whose output has not arrived.
The note names the tool and `call_id` only when each is a plain identifier.
Without them the model tends to invent the pending result. The gateway does not store or
return the hints: responses to a request with async tools echo the client's own tool
declarations. The model's own reasoning output can still quote or paraphrase a hint.
After compaction, by any of its triggers, an async call whose output has not arrived stays
in the model context, so its output can still arrive. An output delivered in the request that
compacts is stored with the summarized history, so its call is no longer reported as pending,
and a further output for that call reaches the model after the call. This holds over HTTP
with `previous_response_id`, over a WebSocket session, and in multi-agent runs for calls the
gateway emitted; in multi-agent mode, a further output for an async call that the client
supplied in its own input is rejected with `400`. If the model
keeps calling async tools instead of answering, the gateway stops after two such rounds in a
row.

In multi-agent mode, a late async output is new information for the agent whose call it
answers. In a continuation request it starts a new root turn; in a live WebSocket run, only
once the root has finished its turn. A subagent that has finished its turn (not one that was
interrupted or failed) starts a new turn as soon as `max_concurrent_subagents` allows, and its
answer reaches its parent as mail; an idle root reads that mail at its next turn. An agent
that is still busy reads the output at its next turn. When the output arrives during the
agent's last round, that round ran without it, so the agent runs once more after the round
ends its turn (a subagent once a slot is free). For the root this means a streamed response can
contain a message with `phase: final_answer` followed by the root's next answer.

Differences from OpenAI:

- `async` is accepted for every served model; the gateway does not know which models
  support it natively, and the emulation above does not require support.
- When the model emits an async call after a gateway-executed tool call in the same
  round, the stream delivers the async call after that tool completes, keeping output
  indexes in order. Async calls before or without gateway calls stream immediately.

#### Prompt-cache controls and service tiers

`prompt_cache_key` is forwarded unchanged on HTTP and WebSocket requests,
gateway tool rounds, automatic compaction,
standalone `/v1/responses/compact` requests, and summary inference requested by
a `compaction_trigger` input item.

- The key is scoped to the current request. A continuation using
  `previous_response_id` must send it again to remain in the same upstream
  cache group.
- An absent or `null` key is omitted upstream.
- The same request-scoped behavior applies when `/v1/responses/compact` loads
  history through `previous_response_id`. The key is not echoed in responses.

Compaction summary requests (automatic, `compaction_trigger`, multi-agent, and
`/v1/responses/compact`) carry the current request's `cache_salt` the same way:
it is not taken from a `previous_response_id`.

The configured upstream decides whether a request receives a cache hit.

Typed execution supports the mode/TTL subset of `prompt_cache_options` from the
[OpenAI SDK request contract](https://github.com/openai/openai-python/blob/b7a1990353baec896ee5e04b40b9f2dc2925a4f5/src/openai/types/responses/response_create_params.py),
checked on October 11, 2026. The object accepts optional `mode` (`"implicit"` or
`"explicit"`) and `ttl` (`"30m"`) members. Omitted members remain omitted, including
an empty object; the gateway inserts no defaults. Present members must be non-null.
The top-level absent or `null` object is treated as unset by typed execution.

Cache options are rejected by default. After verifying mode and TTL support for a
served model, an operator can enable forwarding for its exact ID in `config.toml`:

```toml
[models."qualified-model"]
prompt_cache_options_supported = true
```

This setting overrides `[responses] prompt_cache_options_supported`; models without
an override use that deployment default, which is `false` unless configured. Qualify
all models using the fallback before setting it to `true`. This is an operator
assertion, not model-name detection or a capability probe. Disabled options return
`400` with `param: "prompt_cache_options"` and `code: "unsupported_parameter"`
before history lookup, tool discovery, or inference. The typed parser rejects
`prewarm`, `comparison_response_id`, unknown members, invalid mode/TTL values, and
non-object options even when forwarding is enabled. `prompt_cache_options` and
`prompt_cache_retention` are independent: when allowed, both are forwarded without
translating either into the other.

An accepted typed object is forwarded through HTTP JSON/SSE, WebSocket execution,
gateway tool rounds, multi-agent execution, automatic compaction,
`compaction_trigger` summary inference, and standalone `/v1/responses/compact`.
Options are request-scoped: a continuation restores items but does not inherit its
parent's top-level options. Send them again when needed. Existing
`prompt_cache_breakpoint` fields on modeled content parts are preserved; the
gateway does not insert or relocate breakpoints or replace explicit mode with
implicit mode. In the upstream explicit-mode contract, a request without explicit
breakpoints does not use prompt caching. Cache writes, TTL enforcement, and cache
reuse remain upstream responsibilities.

Typed Responses objects echo the current request's options in JSON, response-bearing
SSE/WebSocket events, and stored response snapshots. An absent or top-level `null`
request value is echoed as `null`; an empty object stays empty. This is request
metadata, not proof of upstream acceptance or a cache hit. Standalone compaction
objects do not echo options.

| Path | Mode/TTL handling | Continuation behavior |
| --- | --- | --- |
| HTTP JSON/SSE and WebSocket | Object forwarded when enabled; absent/null omitted upstream; current request echoed in Responses objects | Top-level options are not inherited |
| Gateway tool rounds and multi-agent execution | Current request's options retained in every inference round | Current request scope |
| Automatic, trigger, and standalone compaction | Current request's options forwarded to summary inference | Loading a previous response does not inherit its options |

`prompt_cache_retention` accepts the legacy `"in_memory"` and `"24h"` values.
An allowed explicit value is forwarded through HTTP JSON/SSE, WebSocket execution,
gateway tool rounds, multi-agent execution, automatic compaction,
`compaction_trigger` summary inference, and `/v1/responses/compact`.
Continuations restore item history but do not inherit a previous request's
retention policy: send it again when needed. Missing or `null` values are omitted.
Invalid values
return `400` before inference. This is request forwarding; response-object
retention echoing is outside its scope.

Retention support depends on the configured upstream and model. The gateway
sets no retention default, manages no KV-cache lifetime, and does not translate
retention into `cache_salt` or `prompt_cache_options.ttl`. See the
[OpenAI prompt caching guide](https://developers.openai.com/api/docs/guides/prompt-caching).
Forwarding is not a capability guarantee: the
[vLLM Responses request contract](https://github.com/vllm-project/vllm/blob/840c7c2f4bc72c7c55edb2dea6d23f9a9c9734e0/vllm/entrypoints/openai/responses/protocol.py)
checked on October 1, 2026 does not define `prompt_cache_retention`, so this field should not be
used to configure vLLM cache lifetime. Set `prompt_cache_retention_supported = false`
for a model whose deployment cannot honor it.

`service_tier` is also request-scoped. HTTP and WebSocket requests,
gateway tool rounds, automatic compaction, standalone
`/v1/responses/compact` requests, and `compaction_trigger` summary inference
forward an allowed explicit value unchanged. An absent or `null` value is omitted
and not inherited by a continuation. The actual tier from the final answer inference
is returned to the client and retained in the stored response snapshot; it may differ
from the requested value. The gateway does not select a tier or silently retry with
another one. In multi-agent execution, the last root-agent answer inference determines
the returned tier; child-agent and post-answer summary tiers do not override it, and
a missing final root tier clears any earlier value. The tier is read from the upstream's
finished response, because OpenAI's opening events can still say `auto`. vLLM has no tiers
and repeats the request's value, or `auto`. When the finished response reports none,
steering stops the inference before it, or the gateway fails the response itself, the
response shows `default`. Standalone compaction reports the tier of its summary inference when present.

#### Reported sampling values

A response's `temperature`, `top_p`, `presence_penalty`, `frequency_penalty`, and
`top_logprobs` show the first of these that exists:

1. The value the upstream reports for the inference. For a field the request omits, vLLM
   reports the default it applied, from the served model's generation config or its own.
   Its Python server also reports the engine's adjustments: `top_p` is `1` at
   `temperature: 0`, and a positive `temperature` is at least `0.01`. The native backend
   reports the values before these adjustments.
2. The value in the request.
3. The API default: `1` for `temperature` and `top_p`, `0` for the others.

Steps 2 and 3 do not show that the upstream applied the value. For example, vLLM reports
`top_logprobs` only when `include` has `message.output_text.logprobs`; otherwise the
response repeats the request's value although no log probabilities were computed.

JSON, SSE, WebSocket, and stored responses follow the same rule. When a response takes
several inference rounds, the last round supplies the values; in multi-agent execution,
the root agent's last round does. A `compaction_trigger` response reports its summary
inference, which runs without the request's sampling values, so step 2 does not apply.
Automatic compaction does not change the values reported for the answer.

A background response without an upstream result, the opening events of a multi-agent
stream, and a failure the gateway raises itself start at step 2. Such a failure can
therefore differ from its stream's opening events, which show the upstream's values.
A WebSocket response to `generate: false`, which runs no inference, has none of these fields.

`max_output_tokens` is the limit the request set, or `null`, as in the Responses API.
When the request sets no limit, vLLM instead reports the one it resolved for each
inference from the model's configuration and the context left.

#### Model capability policies

Responses admission and the Codex catalog share the
[`[models."<served-model-id>"]` configuration](../guides/configuration.md).
Admission selects explicit capabilities by the current request's exact `model`,
including on continuations. A configured `supported_reasoning_levels` list governs
both catalog display and allowed request values. The catalog's fallback levels do
not restrict models without an explicit list. Other limits are opt-in, except for
the deployment fallback governing cache options.

The request parser models these fields explicitly. Known effort and tier values
follow the [Responses API](https://developers.openai.com/api/reference/resources/responses/methods/create):

- `reasoning.effort`: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`.
- `service_tier`: `auto`, `default`, `flex`, `scale`, `priority`, `fast`, or `ultrafast`.
- `top_logprobs`: a signed 64-bit integer or `null`. Omission remains omission;
  explicit `null` remains `null` upstream. The gateway applies no universal `0..20`
  range: vLLM also accepts `-1` subject to its configured logprobs limit. See the
  [vLLM parameter validation](https://github.com/vllm-project/vllm/blob/5039f736e612ae637099eba3fa645031d416ef53/vllm/sampling_params.py#L925).
- `presence_penalty` and `frequency_penalty`: a number or `null`, which is omitted upstream.
  The gateway applies no range.

Unknown effort/tier strings and a malformed `top_logprobs` or penalty now fail request decoding,
even without a model policy. This is stricter than the previous string/extension
forwarding. Actual upstream response tiers and stored response metadata keep their
existing string representation. Rust callers must set the typed `top_logprobs`
field; admission rejects the same name in `extra` to prevent duplicate keys and
validation bypass. Clients continue to send the field at the JSON top level.

Configured capability checks run before history lookup, tool discovery, or inference
for HTTP JSON/SSE and WebSocket. A violation returns HTTP `400` or a WebSocket
`error` event with `type: "invalid_request_error"` and the affected `param`.
The code is `unsupported_value`, except disabled cache options use
`unsupported_parameter`. The same validation runs before summary inference;
standalone compaction uses the model and fields in its own request.

WebSocket typed admission rejections preserve the transient parent for retry, including
model-policy limits and unsupported gateway parameters (`background` or `prompt`). Decode
errors follow the existing checkpoint cleanup rules instead: an unknown effort or
tier, or a malformed `top_logprobs` or penalty, can evict the matching parent. Correcting such
a request may therefore require resending history. An upstream rejection after
local admission retains its ordinary transport error behavior, including account
and regional tier restrictions; configured support does not establish live availability.

#### Content-part cache breakpoints

The pinned SDK defines `prompt_cache_breakpoint: {"mode": "explicit"}` on
[input text](https://github.com/openai/openai-python/blob/b7a1990353baec896ee5e04b40b9f2dc2925a4f5/src/openai/types/responses/response_input_text_param.py),
[images](https://github.com/openai/openai-python/blob/b7a1990353baec896ee5e04b40b9f2dc2925a4f5/src/openai/types/responses/response_input_image_param.py), and
[files](https://github.com/openai/openai-python/blob/b7a1990353baec896ee5e04b40b9f2dc2925a4f5/src/openai/types/responses/response_input_file_param.py).
These are content-part fields, distinct from the request-scoped mode/TTL options.
The gateway preserves them as content extensions; upstream support and validation
remain required. It also forwards explicit `null` and future breakpoint values
unchanged on supported parts, without interpreting them as valid cache policies.

| Path or transformation | Breakpoint handling |
| --- | --- |
| HTTP JSON/SSE | Text/image part boundaries and order are preserved; no boundary is inserted on unmarked parts |
| Stored and WebSocket history | Boundaries remain attached to restored content, including after a durable WebSocket reconnect or local `generate: false` completion |
| Image defaults and client tool normalization | Adding image `detail: "auto"` or lowering custom outputs to function outputs preserves content extensions, including structured text/image/file tool outputs |
| Gateway tool rounds and multi-agent history forks | Original text/image boundaries remain in every inference round that carries those items |
| Standalone, automatic, and trigger compaction | Summary inference receives original boundaries; retained user parts keep theirs; boundaries on replaced content are not moved to the generated summary |
| Inline UTF-8 text message files | Supported base64 `file_data` becomes model-facing `input_text` in place, retaining its cache breakpoint; canonical and stored history keep the original `input_file` |
| Unsupported message files or unknown content on typed routes | File IDs/URLs, unsupported non-text files, invalid base64/UTF-8, and unknown content types are rejected before inference or storage |

Text-file inlining prefixes decoded text with `File: <filename>` when a filename
is present. Only the shared `prompt_cache_breakpoint` extension is carried onto the
new text part; file-only extension fields stay on the original file in history.
This preserves a boundary at the same content position, without claiming identical
provider tokenization or cache reuse before and after conversion.

Restoring a marked content part does not inherit its parent's top-level
`prompt_cache_options`: repeat those options on a new request when needed.
Explicit mode without breakpoints stays explicit and does not gain an implicit
fallback. Compaction may replace the marked content; replay the complete compacted
window rather than assuming the old prefix is still present. The gateway does not
recalculate cache boundaries, move them to summaries, or establish cache hits.
This matrix is covered with deterministic mock-upstream tests, without claims
about live-model reuse or TTL enforcement.

#### Responses capability matrix

This matrix contributes to [#314](https://github.com/vllm-project/agentic-api/issues/314)
and [#330](https://github.com/vllm-project/agentic-api/issues/330).

| Control | Forwarding and history | Local rejection / evidence |
| --- | --- | --- |
| `prompt_cache_key` | Current request only, including tool and summary calls; absent/null omitted. | Invalid non-string values; [#412](https://github.com/vllm-project/agentic-api/pull/412). |
| vLLM `cache_salt` | Compaction summaries use the current request's salt. Omitted or null values stay omitted, including when loading history through `previous_response_id`. | A non-string salt on `/v1/responses/compact` returns HTTP 400. [#543](https://github.com/vllm-project/agentic-api/pull/543) |
| `safety_identifier` | Current request only, including tool and summary calls; forwarded unchanged and echoed on the Responses object; absent/null omitted. | Invalid non-string values. |
| `prompt_cache_options` | Qualified mode/TTL forwarded; Responses objects echo current options. Continuations do not inherit them. | Disabled forwarding, invalid shapes/values, unknown members; [#436](https://github.com/vllm-project/agentic-api/pull/436) and capability tests. |
| `prompt_cache_retention` | Allowed legacy values forwarded independently of options and salt; no continuation inheritance. | Invalid values or explicit model restriction; [#413](https://github.com/vllm-project/agentic-api/pull/413) and capability tests. |
| Content breakpoints | Supported parts retain boundaries through history and normalization, including inline text files; explicit mode stays explicit. | Unsupported message files/content; [#467](https://github.com/vllm-project/agentic-api/pull/467). |
| `service_tier` | Allowed current request tier forwarded; actual final answer/root tier retained in response and storage. | Unknown values or configured exclusion; upstream account/region errors preserved; [#389](https://github.com/vllm-project/agentic-api/pull/389) and capability tests. |
| `metadata` | Forwarded unchanged on the current request and retained in the response snapshot. | Non-string members. |
| `truncation` | Forwarded unchanged; an omitted value is reported as `disabled` in the response. | Non-string values. |
| `parallel_tool_calls` | Forwarded; an omitted value is sent as `false`, matching the gateway default. | Non-boolean values. |
| `include` | Forwarded unchanged; `file_search_call.results` also decides whether retained passages are returned. | Non-string entries. |
| `tool_choice` | String variants and object selectors are normalized and forwarded; an MCP selector is forwarded as the server's discovered functions. | Unknown variants, undeclared tool names and MCP servers; capability and WebSocket tests. |
| Unmodeled provider extensions | `top_k`, `min_p`, `seed`, `stop`, `user`, `stream_options`, and other unknown members travel through `extra` and are forwarded unchanged. | The upstream decides whether to honor them; the response does not report them. |
| Sampling, logprobs, reasoning effort | Known typed values forwarded subject to explicit model limits; top-logprobs omission/null preserved. The response reports [the sampling values used](#reported-sampling-values). | Type/enum errors and configured limits; capability and WebSocket retry tests. |
| Cache-read/write usage | Upstream-reported reads and writes accumulate across inference rounds; missing writes remain omitted, explicit zero retained. | No inferred writes or billing; [#421](https://github.com/vllm-project/agentic-api/pull/421). |

Deterministic tests verify gateway admission, forwarding, and error propagation.
Qualify cache behavior and supported parameters against the deployed model.

#### `max_tool_calls`

`max_tool_calls` limits the built-in tool calls one response may dispatch: web
search, MCP calls, and code interpreter share one limit across every inference
round. Listing MCP tools and client-executed function, custom, shell, and
computer calls do not count. A dispatched call counts even when it fails. The behavior matches the
OpenAI reference recordings under `crates/agentic-server-core/tests/cassettes/max_tool_calls`.

- The value must be an integer from 1 to 9223372036854775807. Other values return
  `400` with `param: "max_tool_calls"` and code `integer_below_min_value`,
  `integer_above_max_value`, or `invalid_type`, on direct and executor-backed HTTP
  requests and on WebSocket requests.
- A call over the limit is not executed. The model receives
  `{"error":"UserError: Reached tool call limit of N"}` as its tool call output, and later
  rounds of the response no longer offer gateway-executed built-in tools. An `allowed_tools`
  `tool_choice` then names only the tools still offered, and runs as `none` when it allowed
  only gateway-executed built-in tools. One refused call stays in the output: the first refused
  `web_search_call` ends at `searching` or `code_interpreter_call` at `interpreting`,
  without a completed event. Refused MCP calls and every other refused call are
  omitted. The response still completes normally.
- Every response echoes `max_tool_calls` (`null` when unset). The value applies
  to one response and is not inherited through `previous_response_id`.
- The gateway enforces the limit and does not forward it upstream. Multi-agent
  requests reject it.

#### Background mode

`background: true` on `POST /v1/responses` runs the response after the request
returns. The gateway validates and prepares the request exactly as a foreground
request, so request errors still return `400` at once. It then stores the
response and returns it with `status: "queued"`, `background: true`, and empty
`output`. Poll [`GET /v1/responses/{response_id}`](#get-v1responsesresponse_id)
until the status is terminal, or stop it with
[`POST /v1/responses/{response_id}/cancel`](#post-v1responsesresponse_idcancel).

```text
queued ──► in_progress ──► completed | incomplete | failed
   │             │
   └─────────────┴──► cancelled
```

The request's input items are stored when the response is queued, as a finished
turn stores them. `input_items` lists them, and `previous_response_id` continues
from them, while the job runs and after the response is cancelled or fails; such a
continuation sees the input and no output. The job runs the same engine path as a
foreground request, including gateway-executed tools, and appends the turn's output
when it finishes, so a completed or incomplete background response is an ordinary
stored response. In a `conversation`, the input and output join the conversation
together when the response completes or is incomplete, after any turn that
finished first; a cancelled or failed response leaves the conversation unchanged.
`input_items` lists the input meanwhile, under the IDs the conversation later
holds. `created_at` keeps the admission time.

The `background-edges` recordings show the same on OpenAI and the gateway when
other requests meet a background response:

- Deleting it, queued or running, returns `200` and stops it; retrieval,
  `input_items`, and cancel then return `404`.
- A foreground turn in the same conversation completes at once. The background
  turn's items follow it when the background turn finishes, and each turn's
  `input_items` lists the history it started from.
- When a background turn and a foreground turn answer the same pending call and
  the foreground turn finishes first, the conversation keeps both answers, the
  background turn's last.

One ordering differs. When the background turn finishes first while the
foreground turn still runs, OpenAI leaves the background turn's items out of the
conversation and keeps the foreground turn's answer. The gateway adds the
background turn's items when it finishes and refuses the foreground turn with
`400`, `code: "conversation_locked"`, as it refuses the later of two foreground
turns that answer one call. This is tracked in
[the background follow-up issue](https://github.com/vllm-project/agentic-api/issues/608).

| Request | Result |
| --- | --- |
| `store: false` | `400`, `code: "unsupported_value"`, `param: "store"` |
| `stream: true` | `400`, `code: "unsupported_value"`, `param: "stream"` |
| `multi_agent.enabled: true`, also when inherited from `previous_response_id` | `400`, `code: "unsupported_value"`, `param: "multi_agent"` |
| Running and queued jobs already at the limits below | `503`, `type: "server_error"`, `code: "background_capacity_exceeded"` |
| The gateway is shutting down | `503`, `type: "server_error"`, `code: "server_shutting_down"` |

OpenAI also runs `store: false` background responses: the `background` recording
shows `200` with `status: "queued"`, and OpenAI's background guide says it stores
such a response temporarily, without saying for how long. It also streams a
background response created with `stream: true`, and replays or resumes that
stream from `starting_after` while the response runs (the `background-stream`
recording). The gateway does not do either yet; both are tracked in
[the background follow-up issue](https://github.com/vllm-project/agentic-api/issues/608),
which the `store` and `stream` errors above link.

`background_options` (`completion_window`, `continuation_id`) is not supported:
any value other than `null` returns `400` with `code: "unsupported_parameter"` and
`param: "background_options"`, and the member is never forwarded upstream. A
background response runs at once, as with OpenAI's default `soonest` window.

Limits apply per gateway instance and are set in the `[responses]` table or the
environment (the environment wins):

| Setting | Environment | Default | Meaning |
| --- | --- | --- | --- |
| `background_max_concurrent` | `AGENTIC_BACKGROUND_MAX_CONCURRENT` | `16` | Jobs that run at once; at least `1` |
| `background_max_queued` | `AGENTIC_BACKGROUND_MAX_QUEUED` | `64` | Admitted jobs that wait as `queued`; `0` admits only running jobs |
| `background_timeout_seconds` | `AGENTIC_BACKGROUND_TIMEOUT_SECONDS` | `1800` | Run time per job from `in_progress`; at least `1`. A job past it is `failed` |

The instance that admitted a job owns its row and renews a 30-second lease on it
every 10 seconds. Cancellation and deletion work from any instance that shares the
database: the owner stops a cancelled or deleted job at once when the request
reaches it, or at its next renewal otherwise. A row whose lease expired belongs to
an instance that stopped; it becomes `failed` with `code: "server_error"` when the
gateway starts or when the response is retrieved or cancelled. Instances that share
a database need clocks within a few seconds of each other. A graceful shutdown stops
admission and records every running and queued job `failed` within the shutdown
drain. Jobs are not resumed after a restart.

#### Unsupported request parameters

Typed execution cannot honour a reusable `prompt` reference, `background_options`,
or `background: true` outside HTTP `POST /v1/responses`, so it rejects them with
`400` and `type: "invalid_request_error"` instead of silently dropping them. The
check runs before history lookup, tool discovery, storage, or inference. None of
these members is forwarded to the upstream. `background_options` is rejected on
every path when it is not `null`, with `code: "unsupported_parameter"`.

`programmatic_tool_calling` is also unsupported. Any non-null value returns
`400`, `code: "unsupported_parameter"`, and `param: "programmatic_tool_calling"`
before history lookup or inference. It is not forwarded to the upstream;
omission and `null` are accepted.

| Path | `background` | `prompt` |
| --- | --- | --- |
| HTTP `POST /v1/responses` | `true` runs in [background mode](#background-mode); absent, `null`, or `false` runs in the foreground; any other value returns `code: "invalid_type"`, `param: "background"` | Absent or `null` accepted; any other value returns `code: "unsupported_parameter"`, `param: "prompt"` |
| WebSocket and split-execution hydration | Absent, `null`, or `false` accepted; `true` returns `code: "unsupported_value"`, and any other value returns `code: "invalid_type"`, both with `param: "background"` | Same as HTTP |

vLLM Agentic API also rejects the vLLM extensions `previous_input_messages`
and `enable_response_messages` on these paths. It builds the item history from
`input` and conversation state, and assembles the response itself, so
forwarding them would send a second item history upstream or request messages
the response never returns. Absent, `null`, and `[]` (`previous_input_messages`)
or `false` (`enable_response_messages`) are accepted; any other value returns
`code: "unsupported_parameter"` with the member as `param`. Send earlier turns
as `input` items, or continue with `previous_response_id` or `conversation`.

OpenAI's WebSocket mode ignores `background`; the gateway rejects `true` on that
transport instead. This matrix contributes to
[#314](https://github.com/vllm-project/agentic-api/issues/314).

With the HTTP inference backend, members the gateway does not model, including `user`, `stream_options`, and vLLM sampling extensions such as
`top_k`, `min_p`, `seed`, and `stop`, are forwarded upstream unchanged. The
upstream decides whether it honors them, and the response does not report them.

#### Prompt-cache usage compatibility

Cache-read usage is reported in `usage.input_tokens_details.cached_tokens`;
cache-write usage, when supplied by the upstream, is reported in
`usage.input_tokens_details.cache_write_tokens`. The wire names follow the
[OpenAI Responses usage contract](https://github.com/openai/openai-python/blob/becc1d20eed83c1b8d85e15dc131a372d9dc7813/src/openai/types/responses/response_usage.py),
checked on October 2, 2026. That SDK declares `cache_write_tokens` as a required
`int`. Accepting an absent or `null` counter is this gateway's compatibility
policy for other upstreams, rather than an allowance in that OpenAI contract.
Availability of these counters depends on the upstream.

HTTP Responses requests use typed response assembly and accounting for both `store` values.

| Path | Cache reads | Cache writes |
| --- | --- | --- |
| Typed HTTP JSON/SSE | Preserved for a single inference; accumulated across inference rounds | Accumulated when reported; explicit `0` is retained |
| WebSocket | Same typed accounting, scoped to the current response | Same typed accounting; a continuation does not carry over its parent's usage |
| Stored response retrieval | Returns the terminal response snapshot without inference | Preserves the terminal value or omission |

Typed execution treats an absent or `null` cache-write counter as unreported and
omits it when every round leaves it unreported. A round that reports the counter
contributes its value even when another round does not report it. The gateway
never derives cache writes from cache reads. Typed SSE accounting uses the
terminal response usage snapshot and counts each inference once; separate tool
inference rounds contribute separately. Reported `total_tokens` is preserved
independently rather than recomputed from the other counters. These counts do not establish a cache hit
rate or billing amount.

This matrix covers usage preservation under
[#330](https://github.com/vllm-project/agentic-api/issues/330) and
[#314](https://github.com/vllm-project/agentic-api/issues/314).
The mode/TTL forwarding matrix above covers request preservation with an operator
capability assertion. The breakpoint matrix above covers content preservation and compaction.
See [Model capability policies](#model-capability-policies) for the limits the gateway enforces for each configured model.

### `GET /v1/responses/{response_id}`

Returns the stored snapshot of a response created with `store: true`, including
status, usage, and that turn's output, without calling the upstream model. A
[background response](#background-mode) reports its current status, including
`queued` and `in_progress`.
Unknown IDs return `404`. Records created before snapshot storage, or through
history-only APIs, return `409`. Request-scoped MCP credentials are stripped
before storage. When OIDC is disabled and `OPENAI_API_KEY` is nonempty, callers
must send that key as a bearer token.

Retrieval selects its own optional file-search results. Add
`?include=file_search_call.results` (or `include[]`) to return the retained
passages; otherwise each `file_search_call.results` is `null`, regardless of the
creation request's `include`. The passages remain stored for continuation.

`stream=true` returns `400` with `param: "stream"` instead of a JSON body the
client did not ask for. For a response created without `background: true`, the
error is OpenAI's from the `background-stream` recording: `code:
"invalid_request_error"`, message `This response cannot be streamed because it was
not created with background=true.` For a background response, it is `code:
"unsupported_value"`: streaming one is tracked in
[the background follow-up issue](https://github.com/vllm-project/agentic-api/issues/608).
`starting_after` without `stream=true` is ignored, as OpenAI ignores it, and
`stream=false` is accepted.

### `POST /v1/responses/{response_id}/cancel`

Cancels a [background response](#background-mode) and returns it with
`status: "cancelled"`. A queued response never reaches the model; a running one
stops its in-flight model request and gateway tool calls, and its partial output
is discarded. Cancelling a cancelled response returns the same response again.
Authentication matches response retrieval.

| Response | Result |
| --- | --- |
| Unknown ID | `404`, as on retrieval |
| Created without `background: true` | `400`, `type: "invalid_request_error"`, `code: null`, `param: null`, message `Cannot cancel a synchronous response.` |
| `completed`, `incomplete`, or `failed` | `400`, `type: "invalid_request_error"`, `code: null`, `param: null`, message `Cannot cancel a <status> response.` |

These match OpenAI's responses in the `background` recording.

### `DELETE /v1/responses/{response_id}`

Deletes a stored response and returns
`{"id": "<response_id>", "object": "response.deleted", "deleted": true}`.
Unknown or already deleted IDs return `404`. The deleted response can no
longer be retrieved or used as a durable `previous_response_id`. Deleting a
running background response also stops its job, which stores nothing afterwards.

History item rows are retained: descendant responses and conversations may
still reference them. Descendants remain retrievable and continuable, but
response-chain descendants exclude the deleted response's inherited context
from their input listings and subsequent inference. Conversation snapshots
retain their recorded context. These behaviors are covered by OpenAI and
gateway lifecycle recordings, including continuation after parent deletion.
Existing foreign keys clear pointers to the deleted response, including a
conversation's `latest_response_id`; deletion does not choose an older turn
as replacement state. Authentication matches response retrieval.

Deletion does not invalidate a live WebSocket session's cached checkpoint.
Such a session may still continue without storage; persisting a child of the
deleted response fails. New connections resolve durable IDs through storage.

### `GET /v1/responses/{response_id}/input_items`

Lists the stored context for a response: inherited history, including earlier
outputs, followed by this turn's inputs. This response's appended outputs are
excluded. The endpoint uses the existing history IDs, item records, and saved
response snapshot; it does not add metadata or change persistence.

Pagination uses the Conversation API query parameters: `limit` (1–100,
default 20), `order` (`asc` or `desc`, default `desc`), and `after` (a public
item ID; unknown cursors return `404`). A repeated public ID resumes after
its last occurrence in the requested order. Use `include=file_search_call.results`
or `include[]=file_search_call.results` to return retained passages on historical
file-search items; without it their `results` is `null`. `message.output_text.logprobs`
is also accepted and is already present in stored message items. Unknown include
values and `reasoning.encrypted_content` return `400`. Malformed or repeated
query parameters, including repeated `include` values, return `400`.

Unknown or unstored responses return `404`. Legacy responses without a saved
payload return `409`, as on response retrieval. A background response lists its
input from the moment it is queued. Authentication matches retrieval.

### `POST /v1/responses/compact`

Compacts direct input or a stored previous-response chain into a canonical
window of retained user messages plus one `compaction` item. See
[Responses compaction](../guides/responses-compaction.md) for request examples,
automatic threshold management, and the local plaintext limitation.

Multi-agent trees are unsupported on this endpoint, including those restored from
client-carried checkpoints or `previous_response_id`; these requests return HTTP 400
before inference. Multi-agent execution uses automatic per-agent compaction through
`/v1/responses`, matching OpenAI's
[multi-agent limitations](https://developers.openai.com/api/docs/guides/responses-multi-agent#limitations).

### `WS /v1/responses`

The same path accepts WebSocket upgrades for Codex-style Responses
continuations. Send one JSON text frame per turn:

```json
{
  "type": "response.create",
  "stream_id": "turn-1",
  "model": "test-model",
  "input": [{"type": "message", "role": "user", "content": "hi"}],
  "previous_response_id": "resp_optional",
  "store": true,
  "stream": true
}
```

The server normalizes the frame into the internal Responses request model and
uses the same core executor as HTTP, with connection-local continuation state. WebSocket replies are
JSON Responses stream events, including `response.created`,
`response.output_item.added`, `response.output_text.delta`, and
`response.completed`.

`store: false` keeps response state only in memory on the active connection. Each
lane retains its latest response, including `generate: false` prewarm responses,
so you can continue with `previous_response_id` without a database. After reconnecting,
replay the full item history or a compacted window; an unstored response ID returns
`400 previous_response_not_found`. With `store: true`, an uncached response can be
loaded from durable storage. Explicit `conversation` requests retain the durable
Conversations API behavior: `store:false` reads existing history without appending the new turn.

A failed ordinary same-lane continuation evicts its referenced cached parent. Failed forks
preserve the source lane's parent. Admission rejections (429) preserve existing
checkpoints and accepted queued work. Model-policy rejections also preserve the
parent for retry; malformed typed parameters follow the existing parse-error
cleanup instead (see [capability policies](#model-capability-policies)). Parent
lookup happens when execution begins.

For a single-agent response on the current connection, send a steering update
while generation or tool execution is in progress:

```json
{
  "type": "response.steer",
  "previous_response_id": "resp_parent",
  "input": "Keep the work so far, but use Fahrenheit and summarize briefly."
}
```

Steering accepts text (including empty text) or a nonempty array of user messages
using the usual input text and image content types. Images require a vision-capable backend; file input
is not supported by the gateway. The target determines
the lane; do not add `stream_id` or response settings to the steering message.
`response.steer.accepted` returns a distinct steering ID. It acknowledges retained
input; the successor's `response.created` commits that input to a new response.
Multiple accepted updates are applied in acceptance order. Earlier output is
preserved, active output items and started tool work finish, and an interrupted
parent ends with `response.incomplete` and reason `steered`. Natural completion
may win that race. An eligible completed parent can also accept steering.

If the parent needs client-executed function or custom-tool output,
`response.steer.pending` lists the required call IDs. Submit a normal
`response.create` in the same lane with the parent's `previous_response_id` and
all required outputs. The server prepends the accepted steering; do not resend it.
An invalid output submission preserves pending steering so a corrected submission
can succeed. The explicit create uses its own settings and defaults. When no
client output is needed, the server creates a successor automatically using the
parent's effective settings and fresh response budgets.

`response.steer.failed` returns the original submitted input and a failure code;
accepted input that fails before successor creation also returns its steering ID.
After successor creation, later execution failure does not make that input
replayable. Control events can follow a parent's terminal event. Disconnect
discards unapplied steering, even for a stored parent; storage remains available
for ordinary continuation. Completed targets expire after 60 seconds and may be
evicted sooner under capacity pressure. Each target permits 32 queued updates;
the connection bounds accepted steering echoes at 12 MiB separately from ordinary
request and checkpoint budgets. Input-budget overflow returns `response.steer.failed`
with `too_many_pending_steers` and the submitted input. A separate 12 MiB budget bounds
retained settings, including targets without accepted steering. Settings are released
when the connection observes a newer `response.created` on the same lane, unless an
accepted batch still needs them. Targets whose settings exceed the remaining budget
continue normally but reject steering with `response_not_active`; ordinary continuation
is unaffected.
A separate 12 MiB allowance bounds failure echoes awaiting delivery; exhausting
failure-delivery capacity closes the connection.

Steering is local to generating, single-agent WebSocket responses. Multi-agent
responses, conversation-bound requests, compaction/context-management requests,
and unsupported client call kinds are rejected. Function, custom-tool, shell, and
client-executed tool-search calls report their required output stubs in
`response.steer.pending`; normal output validation still applies. It uses complete upstream item
lifecycle events as safe boundaries; a truncated or ambiguous stream cannot
establish that started work has settled. Backend model capability is not inferred
from its name. Non-generating prewarm responses and HTTP/SSE steering are outside
this interface; HTTP continues to support ordinary response continuation.

Set `stream_id` to a string containing 1 to 256 characters to multiplex
responses over one connection. Requests with different `stream_id` values can
run concurrently, while requests with the same value run first in, first out.
Every event for an accepted request, including an execution error event, echoes
its `stream_id`.
Requests that omit `stream_id` share a default first-in, first-out lane for
backward compatibility. A connection accepts at most 64 outstanding requests and
12 MiB of aggregate request data; additional requests receive a `429` error event
until capacity is available. A connection retains at most 128 lanes, including the
default lane; reconnect to start new lanes after that limit. Each retained checkpoint
is limited to 32,768 items and 16 MiB of serialized state, with a 32 MiB connection
budget covering cached, active-parent and prepared replacement checkpoints. Exceeding
a checkpoint budget returns 413 before writing response state. These limits do not
measure total process memory. Upstream SSE lines, the per-request retained response
budget, and outbound events follow the `[responses]` limits in `config.toml`
(`max_upstream_sse_line_bytes`, `max_retained_bytes`, and `max_stream_event_bytes`;
defaults 16 MiB, 8 MiB, and 16 MiB). Every outbound WebSocket event, including
`stream_id`, counts toward `max_stream_event_bytes`. Local `generate: false` requests validate both lifecycle events
before storing the response or emitting either event. OIDC identity expiry is
checked again when queued work starts, including work in the default lane;
expired work receives a tagged `invalid_token` event without reaching inference.

Invalid requests are returned as JSON WebSocket error events:

```json
{
  "type": "error",
  "stream_id": "turn-1",
  "status": 400,
  "error": {
    "message": "Previous response with id 'resp_missing' not found.",
    "type": "invalid_request_error",
    "code": "previous_response_not_found",
    "param": "previous_response_id"
  }
}
```

## Conversations

| Route | Operations |
| --- | --- |
| `/v1/conversations` | `POST` create, optionally with initial `items` |
| `/v1/conversations/{conversation_id}` | `GET` retrieve, `POST` update metadata, `DELETE` delete |
| `/v1/conversations/{conversation_id}/items` | `POST` add items, `GET` list items with cursor pagination and `order` |
| `/v1/conversations/{conversation_id}/items/{item_id}` | `GET` retrieve, `DELETE` delete |

Create the conversation first, then pass its ID as `conversation` to
`POST /v1/responses`; an unknown ID returns `404`. Responses persistence appends
each stored turn's items. Deleting an item detaches it from the
conversation without removing stored response history. Conversation creation and
its initial items commit atomically. Like response retrieval and file routes,
these local-storage routes require the configured `OPENAI_API_KEY` as a bearer
token when OIDC is disabled and a key is set. They currently use the default
tenant rather than deriving ownership from the authenticated principal
([#107](https://github.com/vllm-project/agentic-api/issues/107)).

Item listing and individual item retrieval accept `include=file_search_call.results`
or `include[]=file_search_call.results` to return retained file-search passages;
otherwise `results` is `null`. Conversation item listing also accepts
`message.output_text.logprobs`; other expansions return `400` on that listing route.

## Messages

### `POST /v1/messages` · `POST /v1/messages/count_tokens`

Anthropic Messages requests are forwarded to `{LLM_API_BASE}` with Anthropic
headers and body fields preserved. When a request declares a tool the gateway
owns, such as Claude's native web search and web fetch server tools (the
basic `web_search_20250305` and `web_fetch_20250910`, and their later versions
when `allowed_callers` includes `"direct"`), the gateway runs
the tool loop itself: it executes each gateway call, appends the result, and
returns the content of every round. Every upstream round must be a
complete, well-formed Messages stream; a truncated or malformed round ends the
response with an Anthropic `api_error` event before any gateway tool runs.
One turn may retain at most 32 MiB of upstream SSE bytes across all of its
rounds, and one round may contain at most 128 `tool_use` blocks; a larger turn
or round also ends with an `api_error` event instead of growing memory or
pending work without bound. These limits apply to stateless requests and to
thread turns.
Messages requests are stateless unless [message threads](#message-threads) are
explicitly enabled. See
[Claude Code integration](../design/claude-code-integration.md).

For an upstream that executes native web search or web fetch itself, configure
`MESSAGES_UPSTREAM_SERVER_TOOLS` with the exact tool versions to pass through.
Those declarations, calls, and result blocks remain upstream-hosted; other
supported native versions still run on the gateway. See
[upstream-hosted server tools](../guides/messages-server-tools.md#upstream-hosted-server-tools).

The `mcp-client-2025-11-20` connector is supported through explicit `mcp_toolset`
declarations on both Messages routes. The gateway discovers and executes enabled
remote tools and returns `mcp_tool_use` / `mcp_tool_result` blocks over JSON and SSE.
See the [MCP connector example](../guides/messages-server-tools.md#mcp-connectors)
for transport, credentials, and continuation requirements.

If a JSON gateway tool loop ends with an upstream error or exhausts its round
budget, the error body's `usage` contains the token counters observed so far,
including available usage from the failing round. Treat them as partial totals;
counters absent from every round remain absent. A streamed round ending without
`message_stop` returns an error and is recorded as failed in execution telemetry.

`x-claude-code-session-id` and the provider-neutral `X-Session-ID` name the
same session. One non-empty value, or equal values, give one session id.
Different values, non-ASCII values, values longer than 256 bytes, and a
`Connection` header that lists either header return HTTP 400
`invalid_request_error` before any upstream call. With neither header, a
non-empty `vllm_xargs.session_id` string in the body names the session. The
gateway forwards the session as `X-Session-ID`, set to the lowercase hex
SHA-256 of the owning tenant and the client's id. The tenant is the verified
OIDC principal (issuer and subject) when OIDC is enabled, otherwise the default
tenant. A client's own `X-Session-ID` value is never forwarded;
`x-claude-code-session-id` and the body are, unchanged. vLLM reads
`X-Session-ID` as the request's `session_id` and prefers it to
`vllm_xargs.session_id`. It is a routing hint, not KV-cache identity.

Each native web search or web fetch call the gateway runs reaches the client as
Anthropic returns it: a `server_tool_use` block, whose id is `srvtoolu_gw_`
followed by the upstream `tool_use` id, then the matching
`web_search_tool_result` or `web_fetch_tool_result` after the round's other
blocks. The `server_tool_use` input is the call as the model made it, in the
gateway's search schema (`query`, or `queries` for a batch). `usage.server_tool_use`
counts the searches (one per query) and fetches that ran. A call through an
operator alias, a plain function named `web_search`, or a call in a round the
gateway does not run, such as one beside a client tool call, stays hidden.

Send these blocks back unchanged. The gateway turns them into the
`tool_use` / `tool_result` rounds the upstream saw, with the same ids and the
same result text, on `/v1/messages` (with or without a gateway tool) and on
`/v1/messages/count_tokens`. A search result's page text is sealed in its
`encrypted_content`; search content that was altered or not sealed by the
gateway, and a gateway block that is unpaired or repeated, are refused with
HTTP 400 `invalid_request_error`. A fetched page is not sealed and replays as
sent. A round that also ran a hidden call replays without it, since the client
never saw that call. Search results sealed under
another key, such as by a process without `AGENTIC_MESSAGES_RESULT_KEY` before
a restart, reach the model as a note that they are no longer available. A
`web_fetch_tool_result` also carries the page's `content_type` and `truncated`
flag, and a refusal its `message`, so the model reads the same text again.

### Messages capability matrix

This matrix is the Messages half of the per-path contract tracked by
[#314](https://github.com/vllm-project/agentic-api/issues/314). "Forwarded"
means the typed request reaches the upstream with the field unchanged;
"transformed" names the only change the gateway makes; "rejected" means the
request fails before inference. Fields not listed are preserved in `extra` and
forwarded verbatim.

| Capability | Pass-through | Gateway tool loop | Message threads |
| --- | --- | --- | --- |
| `model`, `max_tokens` | Forwarded | Forwarded | Required; the model must be non-empty and `max_tokens` positive |
| `messages` text, image, `thinking`/`signature`, client `tool_use`/`tool_result` | Forwarded | Preserved and replayed across rounds; hidden gateway calls are not shown | Persisted in the checkpoint |
| `system` | Forwarded | Forwarded unchanged on every round | Create only; continuation must omit `system` and `tools` unless the Claude Code beta is present |
| Client function tools | Forwarded | Forwarded; a client-owned call ends the round for the client | Persisted |
| Gateway `web_search`/`web_fetch` declarations | Forwarded when the upstream owns the declared version | Declaration lowered to a function tool; the gateway executes the call and appends the result | Same as the gateway loop |
| `mcp_toolset` declarations | Gateway discovers and executes enabled tools; the client sees `mcp_tool_use`/`mcp_tool_result` | Same | Same, with the declaration persisted |
| `tool_choice` | Forwarded | Forwarded; a fulfilled forced choice becomes `auto` in later rounds | Persisted and checked for change |
| `stream` | Forwarded | Pinned to the selected loop's mode (streaming or non-streaming) | Pinned to the selected loop's mode |
| `temperature`, `top_p`, `top_k`, `metadata`, `stop_sequences`, other unmodeled fields | Forwarded, including `extra` | Forwarded, including `extra` | Persisted where the fingerprint covers the field; otherwise forwarded |
| `thinking`, `output_config` | Forwarded | Forwarded | Persisted and checked for change |
| `cache_control` | Forwarded | Forwarded | At most 4 breakpoints; more is rejected with `400 unsupported` |
| `container` | Forwarded | Forwarded | Skills are part of the thread fingerprint; `id` may change on continuation |
| `context_management` | Forwarded | Forwarded | Only `clear_thinking` with `keep: all`; other edits are rejected with `400 unsupported` |
| `compaction` | Forwarded | Forwarded | Rejected with `400 unsupported` |
| `fallbacks` | Forwarded | Forwarded | Presence is part of the thread fingerprint |
| `thread` | — | — | Consumed locally and never forwarded |
| `anthropic-beta` | Forwarded except the thread beta, which is consumed locally | Same | Required; the Claude Code beta relaxes the continuation field rules |

### Message threads


Requests without `thread` retain the existing transparent proxy or gateway tool
loop behavior. To keep conversation history locally, use Anthropic's
[message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads)
contract and send `anthropic-beta: message-threads-2026-08-12` on every turn:

```bash
curl http://localhost:8080/v1/messages \
  -H 'content-type: application/json' \
  -H 'anthropic-beta: message-threads-2026-08-12' \
  -d '{"model":"local-model","max_tokens":128,"system":"Keep replies short.",
       "messages":[{"role":"user","content":"Remember the number 42."}],
       "thread":{"type":"create"}}'
```

Continue using the returned message `id`, with only the new messages:

```bash
curl http://localhost:8080/v1/messages \
  -H 'content-type: application/json' \
  -H 'anthropic-beta: message-threads-2026-08-12' \
  -d '{"model":"local-model","max_tokens":128,
       "messages":[{"role":"user","content":"Which number?"}],
       "thread":{"type":"continue","previous_message_id":"msg_REPLACE_ME"}}'
```

The contract is implemented from the public Anthropic documentation. The checked-in
recordings capture vLLM inference and this gateway's public responses; they are not
reference captures from Anthropic's message-threads beta. Exact error-envelope parity,
null-versus-omitted fixed-field equivalence, paused-turn rejection, and continued
stream `message_start` IDs have local regression coverage but no Anthropic reference
capture. Treating omitted and null optional fixed fields as equal is the gateway's
current policy pending that reference verification.

The gateway stores thread state in the configured SQLite or PostgreSQL database,
restores the full conversation for the stateless upstream, and consumes this beta locally. It preserves Messages content, including images, thinking
signatures, client `tool_use`/`tool_result`, and hidden gateway tool rounds. The
Messages thread request, checkpoint, and error types are independent of Responses
items and response sessions. Thread checkpoints use their own `message_threads`
table and preserve the Anthropic object model.

Omit `system` and `tools` entirely on continuation, including `null`. Keep `model`,
`tool_choice`, `thinking`, `mcp_servers` (except authorization tokens),
`context_management`, `output_config`, container skills, top-level `cache_control`,
and the beta set fixed. Send MCP and container parameters on each applicable
request; only the presence of `fallbacks` is fixed. Generation settings such as
`max_tokens`, `stop_sequences`, and `stream` can change.

The gateway provides a Claude Code compatibility extension when the beta set
includes `claude-code-20250219` from thread creation onward. These continuations
may repeat `system` and `tools` only when their JSON values equal the stored
values. Changed prompts or tool definitions return `thread_fingerprint_mismatch`;
explicit `null` remains invalid. The CLI's reserved, single-line
`x-anthropic-billing-header:` text block is removed from `system` before storage,
comparison, and inference. A continuation containing only that attribution block
inherits the stored prompt. Blocks with extra fields, control characters, or
malformed attribution syntax remain ordinary prompt content. This is a gateway
extension for Claude Code's wire behavior; ordinary thread requests retain the
create-only rules above.

Each message can be continued once. Simultaneous continuations return
`400 thread_continue_in_flight`; an already consumed ID returns
`400 thread_already_continued`. Fixed-field changes return
`400 thread_fingerprint_mismatch`. These codes appear in `error.details.error_code`.
Use the same credentials and workspace throughout a thread; with OIDC, ownership
also includes the verified issuer and subject.

Set `stream: true` for SSE. Continue from the ID in `message_start` only after
`message_stop`. Failed or incomplete streams publish no checkpoint and release the
parent reservation. A `pause_turn` continuation requires `messages: []`.
Refusals, fallback-model responses, and token-truncated tool calls produce no
continuable checkpoint.

Thread checkpoints survive gateway restarts and can be continued by another gateway
instance sharing the same database and credentials. Parent consumption and child
checkpoint insertion commit in one transaction before the JSON response or SSE
`message_stop` reaches the client. A failed write returns an error and leaves the
parent retryable. Threaded requests require configured persistence; there is no
silent memory-only fallback.

Threads retain the five-minute lifetime after each completed response. The server
polls database expiry and renews active continuation leases every ten seconds.
Leases expire after sixty seconds without renewal, so an interrupted gateway cannot
lock a thread indefinitely. A replacement lease fences stale completions from the
previous process. Graceful shutdown joins cancellation cleanup operations.

Each serialized checkpoint and each threaded SSE request has a 32 MiB budget.
An oversized checkpoint fails before committing the new message. Thread history is
stored in the database, so database retention and access controls apply. There is
no list, read, or delete thread API.

Keep a client copy of the conversation. On `404 thread_not_found`, replay that
copy with `thread: {"type":"create"}`, `system`, and `tools`. Remove older cache
breakpoints to stay within the four-breakpoint limit. Token counting rejects
`thread`; send the full conversation without it. Thread requests also reject
compaction and context editing other than `clear_thinking_20251015` with
`keep: "all"`.
