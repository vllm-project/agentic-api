# Configuration

The default database is `~/.agentic-api/agentic_api.db`, so running an installed binary does not create state in the
current directory. Set `AGENTIC_API_HOME` to an absolute directory to move both the default database and user
configuration, or set `DATABASE_URL`/`--db-url` to select a different database.

## Direct inference in source builds

The direct backend calls vLLM EngineCore through the shared Rust frontend instead
of sending inference HTTP requests. It reuses the Responses executor's history,
tools, streaming, persistence, and compaction; clients still connect to the
gateway's HTTP/SSE or WebSocket endpoints. The HTTP backend remains available for
separately served vLLM or other compatible inference servers.

| Launcher | Inference path |
| --- | --- |
| `agentic serve --upstream URL` / `agentic run codex --upstream URL` | HTTP upstream |
| `agentic serve` / `agentic run codex` without `--upstream` | Direct vLLM via `agentic-server-native` and `model.config` |
| `agentic-api serve --model MODEL` | Python launcher's existing managed HTTP mode |

`agentic serve` and `agentic run codex` select HTTP when `--upstream URL` is supplied. Without it, they start
`agentic-server-native`, which loads `$AGENTIC_API_HOME/model.config` (default `~/.agentic-api/model.config`) and
owns a headless vLLM engine. An inherited `LLM_API_BASE` or a saved `config.toml` upstream URL does not change that
selection. `--model` overrides the recipe's model; other recipe settings remain in effect. With neither a model
argument nor a recipe model, startup reports a configuration error.

Build both gateway binaries together:

```bash
cargo build --locked -p agentic-server -p agentic-server-native --bins
```

Create `model.config` as TOML, using a model and engine settings suitable for the host:

```toml
model = "Qwen/Qwen3-4B"
# served_model_name = "assistant"
# revision = "a-model-revision"
# tokenizer = "a-tokenizer-repository-or-directory"
# tokenizer_revision = "a-tokenizer-revision"
# chat_template = "/absolute/path/to/template.jinja"
tool_call_parser = "auto"
reasoning_parser = "auto"
generation_config = "auto"
max_model_len = 32768
python = "python3"
engine_args = ["--tensor-parallel-size", "1", "--dtype", "bfloat16"]
```

The Python executable must have the vLLM engine matching the Rust dependency pinned in `Cargo.toml`, currently
`f2f9edcac30d128bc090a3c032e4ba125716a641`. The release wheel's `[local]` extra is for the existing managed HTTP
launcher and does not supply this native engine version. Use `HF_TOKEN` for private model downloads.

Model, tokenizer, template, parser, revision, and generation defaults are prepared once at startup. `engine_args`
forwards engine settings to `vllm serve`, such as tensor parallelism, dtype, GPU memory utilization, and
quantization. Frontend and transport options cannot be overridden there; use the supported recipe fields.
This launcher owns one engine replica and its handshake. Data-parallel deployment is not supported yet.
`max_model_len` is a positive integer; the catalog reports the length negotiated with the running engine.

```bash
target/debug/agentic serve                     # direct mode, using model.config
target/debug/agentic serve --model org/model   # direct mode with a model override
target/debug/agentic run codex                 # direct mode with the Codex harness
target/debug/agentic serve --upstream http://127.0.0.1:8000
```

The source Python CLI also exposes `agentic-api run` with the same gateway options, delegating to `agentic serve`.
It requires `agentic`, `agentic-server`, and `agentic-server-native` installed beside each other in the active
environment. The native binary is an unpublished source-build component; existing release wheels do not bundle it.
The older `agentic-api serve --model ...` command retains its managed HTTP behavior.

Direct mode currently supports the Responses API, its continuation and compaction paths, and the shared storage
and tool services. `/v1/models` uses local runtime metadata; `/ready` follows vLLM readiness and storage health.
A permanent engine/frontend health failure drains the gateway and stops the owned engine. HTTP-only inference endpoints, including
Messages, return 501; use `--upstream` for Claude Code. If `OPENAI_API_KEY` is configured without OIDC, direct
mode validates it locally on protected routes. A live GPU/model test remains required before serving qualification.

In direct mode, `[models."<served-model-id>"]` settings are restricted by the native adapter's supported profile.
The catalog advertises text input only; configuration cannot enable logprobs, prompt-cache options/retention or
service tiers other than `auto` and `default`. Sampling and reasoning restrictions still apply. Unsupported settings
are rejected by shared admission before history lookup or inference, including `prompt_cache_retention`.

For structured Responses output, set `text.format` to `{"type":"json_object"}` or supply a
`json_schema` format with a `name` and `schema`. The managed Rust frontend uses XGrammar.
Each request selects its own format, including turns continued with `previous_response_id`.

Native Responses requests can also use vLLM's `stop` (a nonempty string or a list of nonempty strings)
and `stop_token_ids` (IDs in the served model's vocabulary). The default limits are four stop strings and
128 distinct token IDs, configurable through `VLLM_MAX_STOP_STRINGS` and `VLLM_MAX_STOP_TOKEN_IDS`.
A match ends generation with status `completed`. Set `include_stop_str_in_output: true` to include the matched
text or the decoded stop token in the answer. Special tokens follow the model's decoding rules.
Each continuation selects its own stop conditions.
If native inference rejects a stop field before the first streaming event, the gateway returns HTTP 400
with the field name in `error.param`.

## Gateway settings

On startup, Agentic API creates `~/.agentic-api` and loads `~/.agentic-api/config.toml` when that file exists. On the
first invocation with a resolved LLM base URL, a missing config file is generated from the effective
`--llm-api-base`/`LLM_API_BASE` and non-secret tool settings. It records the name of the web-search API-key environment
variable, never its value. The generated file is group-readable but not group-writable on Unix (so a container restart
under a different arbitrary UID sharing the same group can still read it) and is never overwritten on later
runs. CLI arguments and process environment variables take precedence over file settings. A standalone server can
therefore be started with just `agentic-server` after creating a config like this:

```toml
llm_api_base = "http://127.0.0.1:5050"
# database_url = "postgresql://agentic-api@localhost/agentic_api"

[web_search]
# Search backend for the gateway-owned web_search tool: "you" (default), "brave", "tavily", "serply", "keenable", "sofya", "searchapi", or "searxng".
provider = "you"
base_url = "https://ydc-index.io"
api_key_env = "YOU_API_KEY"
# Concurrent provider requests inside one batched web-search call; unset uses
# the provider default (Brave: 1; You.com, Tavily, Serply, Keenable, Sofya, SearchApi and SearXNG: max_concurrent_gateway_calls).
# max_concurrent_queries = 1

[web_fetch]
# Gateway-executed page fetches for Claude's native web_fetch tool on /v1/messages.
# enabled = true
# Allow fetches of private, loopback, and other non-public addresses (off by default).
# allow_private_networks = false
# Download ceiling per fetch in bytes and time ceiling per fetch in seconds.
# max_response_bytes = 10485760
# timeout_secs = 20

[mcp]
allowed_hosts = ["mcp.example.com"]

[server]
# Maximum serialized request size in bytes for HTTP bodies and WebSocket
# messages and frames. Must be greater than zero.
max_request_body_size_bytes = 10485760
# Optional per-caller request rate limit; unset disables it.
# rate_limit_requests_per_minute = 600
# rate_limit_burst = 600

[tools]
# Upper bound for gateway-owned calls within one Responses or Messages round and for
# provider requests inside a batched web-search call.
# Must be greater than zero.
max_concurrent_gateway_calls = 5

[responses]
# Cumulative logical retained response data across all rounds of a turn.
# Defaults to 8 MiB (8388608).
max_retained_bytes = 8388608

# Maximum size for a single upstream JSON response body.
# Defaults to 16 MiB (16777216).
max_upstream_json_bytes = 16777216

# Maximum size for a single upstream SSE line.
# Defaults to 16 MiB (16777216).
max_upstream_sse_line_bytes = 16777216

# Maximum size for a single serialized outbound stream event.
# Defaults to 16 MiB (16777216).
max_stream_event_bytes = 16777216

# Time limit in seconds for one non-streaming upstream round: send, headers, and body.
# Defaults to 0, which leaves the round unbounded.
upstream_json_timeout_seconds = 0

# HTTP background responses: per-instance running and waiting job limits.
background_max_concurrent = 16
background_max_queued = 64
background_timeout_seconds = 1800

# Optional upstream circuit breaker; unset failure threshold disables it.
# upstream_breaker_failure_threshold = 5
# upstream_breaker_window_seconds = 60
# upstream_breaker_open_seconds = 30
# upstream_breaker_failure_statuses = [502, 503, 504]

[models."Qwen/Qwen3-VL-8B-Instruct"]
# Input modalities to advertise for this served model ID.
# Accepted values are "text" and "text" + "image"; text is always required.
input_modalities = ["text", "image"]

[models."zai-org/GLM-5.3-Flash"]
# Reasoning effort levels to advertise and accept for this exact served model ID.
# Accepted names are "none", "minimal", "low", "medium", "high", "xhigh", and "max".
supported_reasoning_levels = ["low", "high", "max"]

# Optional Responses limits for another exact served model ID.
[models."gpt-6-astra"]
sampling_supported = false
logprobs_supported = false
supported_reasoning_levels = ["low", "medium", "high", "xhigh", "max"]

[mcp_servers.counter]
url = "https://mcp.example.com/mcp"
allowed_tools = ["tool_1_name", "tool_2_name"]
require_approval = "never"
# Optional: defer this server's tools behind hosted tool search unless a request
# sets `defer_loading`, and describe it in the search catalog when a request
# omits `server_description`. Requests that use a deferred server must then
# declare `{"type": "tool_search"}` (hosted), or set `defer_loading = false`.
# defer_loading = true
# description = "Counter tools"
```

`[models."<served-model-id>"]` declares capabilities the gateway cannot infer. `input_modalities` resolves in this
order: an explicit override here, then `capabilities: ["image"]` from the upstream `/v1/models` entry, then a
conservative text-only fallback. Capabilities are never guessed from a model name, so a vision model served without
capability metadata needs this override. An explicit `["text"]` wins over upstream image metadata, which pins a model
to text. Unknown modality names, empty lists, duplicates, and image-only lists are rejected at startup with the
offending file and line.

An explicit text-only override also rejects submitted image content in Responses messages and client tool outputs
before history lookup or inference. Unconfigured models keep upstream-owned input admission; the catalog's text-only
fallback does not impose a request restriction. Native inference always supplies the explicit text-only override
and still rejects unsupported media when converting resolved history.

This matters because Codex reads its local model catalog and strips image content from a request before sending it
when the catalog says the model is text-only, so a missing override blocks image input even against a vision-capable
upstream.

`supported_reasoning_levels` lists the reasoning effort levels Codex offers and Responses requests may explicitly
select for that served model, in catalog order. These are the accepted configuration names from the shared vocabulary
(`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, and `max`); they are not a promise that every served model
supports every name. Select only the levels the served model and its chat template support. Unknown names, empty
lists, and repeated levels are rejected at startup. Each level's Codex-facing description comes from a fixed table.
Without this setting, the catalog displays `["low", "medium", "high"]`, but that fallback does not restrict requests.

Existing explicit `supported_reasoning_levels` lists now also govern request admission, rather than only catalog
display. Check that deployed lists include every effort clients should be allowed to request.

The same `[models."<served-model-id>"]` table accepts optional Responses capability settings:

| Setting | Request admission |
| --- | --- |
| `sampling_supported = false` | Reject non-null `temperature` and `top_p`. |
| `logprobs_supported = false` | Reject non-null `top_logprobs` (including zero) and `message.output_text.logprobs` in `include`. |
| `supported_reasoning_levels` | Allow explicitly requested `reasoning.effort` values from this list. |
| `service_tiers` | Allow explicitly requested tiers from this deployment's list: `auto`, `default`, `flex`, `scale`, `priority`, `fast`, or `ultrafast`. Empty lists, repeated tiers, and unknown tier names are rejected at startup. |
| `prompt_cache_options_supported` | Override `[responses] prompt_cache_options_supported` for this model; the deployment default is `false`. |
| `prompt_cache_retention_supported = false` | Reject non-null legacy `prompt_cache_retention`. |

Only explicit settings restrict their corresponding request fields; model names do not enable built-in profiles.
The typed request parser still applies to every model. Set service-tier limits only for known deployment restrictions;
the upstream determines actual account and regional availability. Enable cache options only after qualifying mode/TTL
support for that model, or for all models using the deployment fallback. Ordinary `/v1/models` responses remain
upstream-owned; local settings feed the Codex catalog without adding admission fields to its output.
See [Responses capability policies](../api/index.md#model-capability-policies) for errors and compatibility details.

`max_request_body_size_bytes` bounds the serialized request the gateway accepts on `/v1/responses`,
`/v1/responses/compact`, `/v1/conversations`, the Anthropic Messages endpoints, the Responses WebSocket, and the
pass-through routes (Chat Completions, Completions, Embeddings, and the audio uploads). It counts
encoded bytes (JSON overhead, replayed conversation history, and base64 image attachments included) and is unrelated
to the model's token context limit, so raising it does not raise what the upstream will accept. It defaults to
10 MiB (10485760); inline base64 attachments cost roughly a third more than the source image, so conversations that
replay several images may need a higher value, and an audio upload counts its whole multipart body, so larger audio
files need one too. Oversized HTTP requests are answered with `413 Payload Too Large`;
oversized WebSocket messages and frames are rejected by the transport, which closes the connection before any JSON is
parsed. Order of precedence is `--max-request-body-size-bytes`, then `AGENTIC_MAX_REQUEST_BODY_SIZE_BYTES`, then this
file setting.

`rate_limit_requests_per_minute` turns on a per-caller request rate limit on every API route and on each WebSocket
`response.create`; it is off when unset. `rate_limit_burst` sets how many requests a caller may send at once
and defaults to the per-minute rate. A caller over its limit receives `429` with `retry-after`. The limit is per
process, so N replicas allow N times the rate. Order of precedence is `--rate-limit-requests-per-minute` and
`--rate-limit-burst`, then `AGENTIC_RATE_LIMIT_REQUESTS_PER_MINUTE` and `AGENTIC_RATE_LIMIT_BURST`, then these file
settings. Callers are told apart by their OIDC identity, otherwise by peer address, never by a credential the
gateway does not verify. Behind a proxy every request shares the proxy's address, so enable OIDC for per-caller limits.
See [Rate limits](../api/index.md#rate-limits) for how callers are identified.

`api_key_env` names the process environment variable containing the web-search credential; it does not contain the
credential itself. When it is unset, the selected provider's conventional variable is read (`YOU_API_KEY`,
`BRAVE_API_KEY`, or `TAVILY_API_KEY`). Newly generated files leave `api_key_env` unset so changing providers also changes the default
credential variable. `AGENTIC_WEB_SEARCH_PROVIDER`, `AGENTIC_WEB_SEARCH_BASE_URL`, `AGENTIC_WEB_SEARCH_MAX_CONCURRENT_QUERIES`,
`AGENTIC_MCP_ALLOWED_HOSTS`, `AGENTIC_MAX_REQUEST_BODY_SIZE_BYTES`, `AGENTIC_RATE_LIMIT_REQUESTS_PER_MINUTE`,
`AGENTIC_RATE_LIMIT_BURST`, and `AGENTIC_MAX_CONCURRENT_GATEWAY_CALLS` can override their typed file settings; `YOU_API_BASE_URL` is still honored as the endpoint override when the provider is
`you`. The concurrency values are sliding-window upper bounds; handlers may further serialize calls to the same tool
name. The MCP allowlist is used only for request-declared remote MCP URLs; configured `[mcp_servers]` entries are trusted
operator configuration.

`[responses]` configures independent response resource limits across inference, transport, and client delivery:
- `max_retained_bytes` (`AGENTIC_MAX_RETAINED_RESPONSE_BYTES`, default 8 MiB): bounds cumulative logical retained
  response data across all rounds of a turn and gateway tool outputs. Unlike raw wire bytes, it is invariant to
  upstream SSE chunking (1-byte deltas, coarse chunks, and non-streaming JSON consume identical logical budget).
- `max_upstream_json_bytes` (`AGENTIC_MAX_UPSTREAM_JSON_BYTES`, default 16 MiB): bounds an individual upstream JSON body.
- `max_upstream_sse_line_bytes` (`AGENTIC_MAX_UPSTREAM_SSE_LINE_BYTES`, default 16 MiB): bounds an individual upstream
  SSE line buffer.
- `max_stream_event_bytes` (`AGENTIC_MAX_STREAM_EVENT_BYTES`, default 16 MiB): bounds a single serialized SSE/WebSocket
  event delivered to the client, including full `response.output_item.done` snapshots and terminal `response.completed`.
  The WebSocket transport applies the same limit to each routed event (its `stream_id` member counts toward it), and
  the executor validates the terminal event against that transport limit before persisting the response.
- `upstream_json_timeout_seconds` (`AGENTIC_UPSTREAM_JSON_TIMEOUT_SECONDS`, default 0 = off): bounds one non-streaming
  upstream round. See [Typed upstream timeouts](#typed-upstream-timeouts).

Validation enforces that `max_stream_event_bytes`, `max_upstream_sse_line_bytes`, and `max_upstream_json_bytes` each
exceed `max_retained_bytes` by proportional wire headroom (`max(64 KiB, max_retained_bytes / 4)`) to account for JSON
serialization overhead, escaping, and message envelopes. When sizing gateway memory for concurrent streams, note that
in-flight buffers multiply per active streaming request: a stream in flight may hold an upstream line buffer (up to
`max_upstream_sse_line_bytes`), its parsed AST, an outbound channel event (up to `max_stream_event_bytes`), and retained
turn state (`max_retained_bytes`).

With that file in place, inject only the secret when starting the server:

```bash
YOU_API_KEY="<your-you.com-api-key>" agentic-server
```

## Background responses

The `[responses]` background settings above bound HTTP `background: true` requests.
`AGENTIC_BACKGROUND_MAX_CONCURRENT`, `AGENTIC_BACKGROUND_MAX_QUEUED`, and
`AGENTIC_BACKGROUND_TIMEOUT_SECONDS` override the corresponding file values.
Concurrency and timeout must be at least one; a zero queue admits only running jobs.
A full instance returns `503 background_capacity_exceeded`. The timeout starts when
the job enters `in_progress`, and expired jobs become `failed`.
A non-zero `upstream_json_timeout_seconds` also bounds each upstream round inside a background job, so set it at
least as long as the slowest background generation you expect.

Jobs require storage and currently support non-streaming, single-agent HTTP requests.
Replicas sharing a database coordinate through renewable job leases; keep their
clocks synchronized. Shutdown fails pending jobs, and jobs are not resumed after
a restart. See [Background mode](../api/index.md#background-mode) for polling,
cancellation, and the complete limitations.

## Upstream circuit breaking

The gateway can stop sending inference requests to an upstream that keeps failing, so callers get an immediate error
instead of each waiting for a timeout. It is off unless `upstream_breaker_failure_threshold` is set in `[responses]`
or `AGENTIC_UPSTREAM_BREAKER_FAILURE_THRESHOLD` is given. `AGENTIC_UPSTREAM_BREAKER_WINDOW_SECONDS`,
`AGENTIC_UPSTREAM_BREAKER_OPEN_SECONDS`, and `AGENTIC_UPSTREAM_BREAKER_FAILURE_STATUSES` (a comma-separated list such
as `502,503,504`) override the other file values.

| Setting | Default | Meaning |
| --- | --- | --- |
| `upstream_breaker_failure_threshold` | unset (off) | Consecutive failures that open the circuit |
| `upstream_breaker_window_seconds` | `60` | Time the run of failures may take; an older run starts over (1 to 86400) |
| `upstream_breaker_open_seconds` | `30` | How long an open circuit rejects requests, and how long a probe holds its slot (1 to 86400) |
| `upstream_breaker_failure_statuses` | `[502, 503, 504]` | Upstream statuses that count as failures: `429` or `500`-`599` |

The breaker covers every inference call to `llm_api_base`: each Responses and Messages round on HTTP, WebSocket, and
background requests, compaction, and the forwarded `/v1/messages`, `/v1/messages/count_tokens`,
`/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, and audio routes. `GET /v1/models` and `/ready` are not
gated. Direct inference has no HTTP upstream and is never gated.

**What counts.** The outcome is taken when the upstream's response headers arrive. A failure is a failure to connect,
a timeout, or a status in `upstream_breaker_failure_statuses`. A `2xx` or `3xx` is a success and resets the count.
Any other status, including client errors and `500` unless listed, does not count either way. Neither does a request
the client cancelled before the headers arrived, an upload that failed, an upload that timed out while the gateway was
still waiting for the client to send more of it, or a connection that broke after the request was sent. `429` counts
only when listed: it is otherwise forwarded like any rate-limit error. A stream that fails after its headers is not
counted, because the client already has a response.

Timeouts come from the existing transport limits. Streaming Responses and Messages rounds time out when the response
headers do not arrive within `STREAMING_CHUNK_TIMEOUT_S` (default 600 seconds); forwarded requests time out after 300 seconds without data (JSON) or 15
minutes in total (streams). Non-streaming Responses and Messages rounds have no header timeout, so an upstream that
accepts connections and never answers them is only detected by other requests.

**Recovery.** After `upstream_breaker_open_seconds`, the next request is sent as a probe while every other request is
still rejected. A successful probe closes the circuit, and a failed probe opens it again. A probe whose answer does
not count, such as a `400` or an unlisted `5xx`, or one that is cancelled, does neither: the circuit stays half-open,
and if it was the latest probe the next request becomes the probe. While earlier probes are still waiting, such as
long non-streaming generations, one more probe is let through every `upstream_breaker_open_seconds`, up to three
waiting at once each time the circuit goes half-open, and the first success or failure from any of them decides.
While a probe holds the slot, `retry-after` is the time until the slot frees, so a client can wait up to twice
`upstream_breaker_open_seconds` even when the probe answers sooner. With three probes still waiting, no other request
is sent until one of them ends, and `retry-after` is `upstream_breaker_open_seconds` because the gateway cannot know
when that will be.

While the circuit is open, requests are rejected without contacting the upstream, with `503` and `retry-after` hints
when nothing has been streamed yet; see [Upstream circuit open](../api/index.md#upstream-circuit-open). The state is kept in each
process, so every replica opens and closes its own circuit. `/ready` does not reflect it, because readiness drives
load balancing and an unready pod would never see the request that closes its circuit.

## Messages server-tool execution

`[messages_gateway] upstream_server_tools` is a comma-separated string of exact
native web search/fetch versions for the upstream to execute. Its environment override
is `MESSAGES_UPSTREAM_SERVER_TOOLS`; the default is empty. For example,
`upstream_server_tools = "web_search_20250305"` passes that version through without
running the gateway's search provider. Unknown versions fail configuration validation.
See [Messages server tools](messages-server-tools.md#upstream-hosted-server-tools)
for mixed execution and MCP connector setup.

## MCP servers and secrets

Restrict the file to the service account (for example, `chmod 600 ~/.agentic-api/config.toml`), especially if you add
credentialed `database_url`, MCP headers, or stdio MCP environment values. Prefer `DATABASE_URL`, referenced API-key
environment variables, and a deployment secret manager for secrets.

To use an operator-configured MCP server, declare its label without sending its connection details or secrets:

```json
{
  "type": "mcp",
  "server_label": "server_label"
}
```

Configured `allowed_tools` form the maximum tool set; request-provided `allowed_tools` may narrow it. A configured
`require_approval = "never"` lets requests omit that field. If a label exists in `config.toml`, a request cannot
override it with `server_url`; otherwise the existing request-declared HTTP MCP flow remains available.

A request's `require_approval` is `"always"`, `"never"` or a filter object such as
`{"never": {"tool_names": ["read"]}}`. As in the Responses API, a tool needs approval unless `never.tool_names` lists it
and `always.tool_names` does not. A call to such a tool does not run: the response completes with an
[`mcp_approval_request`](../api/index.md#mcp-approval) for the client to answer. This works in non-streaming,
single-agent requests. A streaming or `multi_agent` request still fails with a 400 when it can call a tool that needs
approval; narrow `allowed_tools` to the ungated tools in that case. `read_only` filters are rejected. A filter is echoed
in the shape the Responses API uses: both `always` and `never`, `null` when absent.

Web search provider settings are described in [Web search providers](web-search.md), and the gateway-run web search
and web fetch tools for Claude Code in [Gateway server tools on `/v1/messages`](messages-server-tools.md).

### Typed upstream timeouts

The shared HTTP client constructed by `ExecutionContext::from_config` has a fixed
10-second connect timeout. This shared client is also used by configured gateway tools.
Transparent HTTP proxying has its own transport policy.

`STREAMING_CHUNK_TIMEOUT_S` (default 600 seconds; zero disables it) bounds the complete
request-send/response-header wait for typed streaming inference and each subsequent wait
for a body chunk, including HTTP error bodies. It measures **wire progress**, not semantic
token progress: partial lines, SSE comments, or other bytes reset the body wait. Waiting
on downstream delivery is outside a pending upstream chunk read.

Typed JSON inference has no header or body idle timeout by default because non-streaming
upstreams may generate the whole response before sending headers. Connection setup is still
bounded for the configured shared client, but JSON header and body waits can remain unbounded
after connection. JSON and SSE line byte ceilings still apply, as does the 1 MiB error-body
ceiling; unreadable error bodies retain the upstream status and headers.

`[responses] upstream_json_timeout_seconds` (`AGENTIC_UPSTREAM_JSON_TIMEOUT_SECONDS`, default 0)
opts into a limit on one non-streaming upstream round. The send, the response headers, and the
whole body, success or error, share one deadline. When it expires the gateway drops the upstream
connection. A round still waiting for headers or a successful body fails the same way an
upstream header timeout does (`504 LLM timeout`, an Anthropic `api_error` on `/v1/messages`). A
non-success upstream status keeps its status and headers, with an empty error body. Like any
failed round, it releases what the request holds, such as a message-thread continuation. The
limit applies to non-streaming Responses rounds, background job rounds, compaction summaries,
and non-streaming `/v1/messages` requests the gateway runs itself (gateway tools or message
threads). It does not apply to streaming inference, transparent proxy routes, or direct
inference. The limit is per round, so a turn with several gateway tool rounds can take up to
that many times the limit plus tool time. Set it above your longest expected non-streaming
generation; zero, including from the environment, turns it off.

Apart from that opt-in limit there is no total inference-round deadline, and there is no
deadline across rounds. This avoids aborting legitimate long generations and agent sessions
while upstream data continues arriving. It is deliberately narrower than
the original finite connect/header/total deadline proposal in PR #540 and is **not security-equivalent**:
a continuous byte trickle may keep a stream alive indefinitely without producing tokens
(for example, bounded SSE comment lines evade a cumulative semantic-output budget). A single
unterminated line still hits the line-size limit. Zero also disables streaming header/progress
bounds. Operators requiring a hard lifetime bound for streaming or for a whole multi-round
request must enforce a separate request policy; these progress and size limits do not provide one.
