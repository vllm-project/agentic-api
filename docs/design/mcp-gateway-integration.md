# MCP Gateway Integration

Target: `crates/agentic-server-core/`

References:

- [OpenAI Responses MCP guide](https://developers.openai.com/api/docs/guides/tools-connectors-mcp)
- [MCP tools specification](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)
- [Codex MCP client](https://github.com/openai/codex/tree/main/codex-rs/codex-mcp)
- [Codex MCP tool handler](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/mcp.rs)

## Goal

Agentic API implements the OpenAI Responses `type: "mcp"` contract for tools exposed by a remote MCP server. The
gateway connects to each declared server, discovers tools with `tools/list`, presents those tools to the upstream
model as function tools, executes model-selected tools with `tools/call`, and restores the public Responses MCP
identity in output items and streaming events.

The request declaration has server identity and connection information, not a tool name:

```json
{
  "type": "mcp",
  "server_label": "counter",
  "server_url": "http://localhost:8000/mcp",
  "allowed_tools": ["increment", "get_value"],
  "require_approval": "never"
}
```

The server owns the tool names returned by `tools/list`. A client cannot put `name` on the MCP declaration to select
an operation.

## Supported MCP surface

The gateway supports the model-controlled MCP tool lifecycle:

```text
Responses type:mcp declaration
  -> connect and initialize MCP client
  -> tools/list
  -> filter allowed_tools
  -> normalize discovered tools for the upstream model
  -> model emits an internal function call
  -> tools/call
  -> restore public mcp_call identity and events
```

The OpenAI public contract uses:

- `mcp_list_tools` for discovery output
- `response.mcp_list_tools.in_progress`
- `response.mcp_list_tools.completed` or `response.mcp_list_tools.failed`
- `mcp_call` for a selected tool call
- `response.mcp_call.in_progress`
- `response.mcp_call_arguments.delta`
- `response.mcp_call_arguments.done`
- `response.mcp_call.completed` or `response.mcp_call.failed`

The internal function-tool representation is an implementation detail and must not leak as a public function call.
A `tool_choice` of type `mcp`, and an `allowed_tools` entry of type `mcp`, reach the upstream the same way: as the
function selectors of the server's offered tools. `McpHandler::validate_tool_choice` checks the server label before
discovery and the tool after it, and `McpHandler::lower_tool_choice` lowers the selector once in
`RequestPayload::to_upstream_request`; the response keeps the selector as sent.
The gateway exposes discovery through the `mcp_list_tools` lifecycle before any selected tool is exposed through the
`mcp_call` lifecycle. Blocking responses include the completed discovery item in `output`. Streaming responses emit
the corresponding output-item and `response.mcp_list_tools.*` events. A discovery failure fails a Responses request,
as recorded from the Responses API (`tests/cassettes/hosted_tool_search/*mcp-failures*`): HTTP 424
(`external_connector_error`, `http_error`, `param: "tools"`) for JSON, and for a stream the list-tools item's added,
in-progress, and failed events, an `error` event, and `response.failed` whose output holds the empty listing. The
registry still records the failure as a failed `mcp_list_tools` item; the Responses executor turns it into that error
when it first builds a response's registry, unless the request history already holds a successful listing for that
label (the Responses API does not list such a server again). A mid-response rebuild keeps the failed item instead.

Successful list-tools history, including an empty listing, is reused while it remains in context. A continuation
can rebuild executable handlers without reconnecting or listing tools; a lazy connection opens only if the model
calls one. Current allowlists still restrict execution. Compaction invalidates listings before its latest checkpoint,
so subsequent continuation discovers again. Equivalent successful listings suppress repeated public lifecycle output;
failed or changed discovery remains visible.

## Components

### `McpClient`

`McpClient` is a thin asynchronous wrapper around an `rmcp` client service. Its gateway execution surface is limited
to MCP tools:

```rust
impl McpClient {
    pub async fn connect(
        server_url: &str,
        headers: Option<HashMap<String, String>>,
    ) -> Result<Self, McpError>;

    pub async fn connect_stdio(
        command: &str,
        args: &[String],
        env: Option<&HashMap<String, String>>,
        cwd: Option<&str>,
    ) -> Result<Self, McpError>;

    pub async fn list_tools(&self) -> Result<Vec<rmcp::model::Tool>, McpError>;

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Option<serde_json::Map<String, Value>>,
    ) -> Result<rmcp::model::CallToolResult, McpError>;
}
```

### `McpServerEntry`

`McpServerEntry` describes how to connect to one server. A request's `McpToolParam` yields an HTTP entry. Gateway
configuration under `~/.agentic-api/config.toml` can hold HTTP or stdio entries; a request selects one by declaring the
configured `server_label` without a `server_url`.
Connection details from gateway configuration take precedence and cannot be overridden by a request. Configured
`allowed_tools` form a policy ceiling that a request may narrow but cannot expand, and configured
`require_approval = "never"` lets a request omit its approval setting. A request's own `require_approval` is a typed
`McpApprovalPolicy`. A tool the policy gates gets a `GatewayBinding` with `needs_approval`: the round turns its calls
into `mcp_approval_request` items, which end it like client-owned calls. Callers without an approval step (streams,
`multi_agent`, Messages) leave `GatewayExecutors::mcp_approvals` unset, and a gated tool then fails discovery with a
configuration error. Configured `defer_loading` and
`description` are defaults for a request that leaves `defer_loading` or `server_description` unset; a deferred
server's tools stay behind hosted tool search until a search loads them, so such a request must declare hosted
`tool_search`.

Request-provided URLs allow loopback hosts by default. Additional trusted hostnames may be configured through
`AGENTIC_MCP_ALLOWED_HOSTS` from the process environment or the `config.toml` `[mcp].allowed_hosts` array. URL
validation, pinned DNS addresses, disabled automatic proxy discovery, and disabled redirects prevent later routing
changes from bypassing the configured trust boundary.

### `GatewayExecutors`

`GatewayExecutors` caches operator-configured MCP handlers by `server_label`; request-declared handlers remain
request-scoped. A server label may appear only once in a request. Without reusable history or configured cached
handlers, it:

1. Builds an MCP connection from the declaration.
2. Calls `tools/list`.
3. Applies `allowed_tools`.
4. Creates one `McpDiscoveredHandler` per remaining tool.
5. Retains configured handlers for reuse and request-declared handlers for this request only.

An empty final allowed set is not an error: as in the Responses API, the server lists no tools and the request
continues. An empty listing from an operator-configured server is not cached, so the next request lists it again.

### `McpHandler`

`McpHandler` has one responsibility: normalize and execute discovered MCP tools, and lower `mcp` `tool_choice`
selectors to the functions those tools are offered as.

`McpHandler` owns a `McpConnection`: spec-only, a ready `Arc<McpClient>`, or a deferred `McpServerConnection` shared by
the server's tools. A spec-only handler exists for `ToolDeclaration::to_function_tools()` normalization.
Deferred handlers restore schemas from successful listing history and connect only on execution. Configured
connections propagate trace context; request-declared connections do not. Each executable handler invokes the
discovered tool through `tools/call`.

`McpServerConnection` replaces a lost connection, and each new one resolves the host again and pins the addresses it
finds. Concurrent callers share one connection attempt and its outcome, and a failed attempt is followed by a new one on
the next call.

| Loss | Effect |
| --- | --- |
| The stdio process exited, closing its stdout | Calls fail until the client has closed the old process, then the next one starts a new process |
| The pinned addresses accept no connection within 10 seconds | The call is sent on a new connection |
| The connection fails after the call was sent | The call fails, because it may have run; later calls run normally |

A server that moved while something else still answers at its old address is not detected.

Reconnecting does not list the tools again: a configured server's discovered tools stay cached until the gateway
restarts.

During execution, the registry entry supplies `McpDiscoveredToolParam`, which contains:

- public `server_label`
- public MCP `tool_name`
- internal model-visible name
- the tool schema returned by `tools/list`

`McpHandler::execute()` reads that identity, validates the model arguments as a JSON object, calls `tools/call`, and
serializes the MCP result for the next inference round.

### `ToolRegistry`

`ToolRegistry::build_with_handlers()` owns the complete routing table, including discovered MCP tools. Discovery
happens before `RequestPayload::to_upstream_request()` normalizes the request:

```text
ResponsesTool::Mcp -> responses_declarations -> ToolDeclaration::Mcp
  -> GatewayExecutors::mcp_server_tools()
  -> mcp_list_tools discovery output is retained
  -> discovered metadata is retained on the declaration
  -> each discovered handler is inserted into ToolRegistry
  -> record_discovered_mcp_tools updates the request's internal tool metadata
  -> ToolDeclaration::to_function_tools()
  -> McpHandler normalization
```

The `_agentic_discovered_tools` field is internal state and is not part of the public request contract.

Each upstream function name includes both server and tool identity, for example
`mcp__counter__increment`. Names are sanitized and bounded to the upstream function-name limit. The registry retains
the original identity so public output uses:

```json
{
  "type": "mcp_call",
  "server_label": "counter",
  "name": "increment"
}
```

The registry also owns list-tools lifecycle state. Current and historical records
are grouped as `IndexMap<String, Vec<McpListTools>>`, keyed by `server_label` in declaration order.
Registry construction inserts the current discovery record first, rehydrated
`InputItem::McpListTools` records are appended only to labels present in the current
registry, and an equivalent successful historical listing suppresses the current successful listing.
`mcp_list_tool_items()` exposes unsuppressed entries directly to blocking
output assembly and `emit_mcp_discovery_lifecycle()`. Streaming clears the map after
round zero, so the lifecycle cannot repeat in later inference rounds.

This metadata follows the normal history pipeline rather than a side channel:

```text
stored OutputItem::McpListTools
  -> InOutItem::into_input_items
  -> InputItem::McpListTools in enriched continuation history
  -> ToolRegistry lifecycle cache
  -> ResponsesInput::model_input removes it before vLLM
```

Stored public `mcp_call` items are the canonical continuation source. At the inference boundary,
`ResponsesInput::normalized_model_input` rebuilds a function call and output from the public call,
resolving its name through current discovered bindings with retained listing names as a fallback.
The public item ID identifies that reconstructed pair; model-facing pairs are never persisted separately.

## Turn execution

The gateway's existing tool loop handles MCP tools together with other gateway-executed built-in tools:

```text
build request-scoped registry
  -> discover MCP tools
  -> suppress an already-recorded list-tools lifecycle by server label
  -> normalize request for upstream inference
  -> receive internal function call
  -> GatewayScheduler resolves the registry binding
  -> McpClient tools/call
  -> append canonical public call history; lower it for the next upstream round
  -> expose public mcp_call item/events to the Responses client
```

Tool execution failures become failed tool call output and are returned to the model for the next round; they do not
automatically fail the whole Responses request.

## Messages MCP connector

`POST /v1/messages` accepts the Anthropic `mcp-client-2025-11-20` connector shape:

```json
{
  "model": "your-model",
  "max_tokens": 1024,
  "messages": [{"role": "user", "content": "Call echo"}],
  "mcp_servers": [{"type": "url", "name": "example", "url": "https://example.com/mcp"}],
  "tools": [{"type": "mcp_toolset", "mcp_server_name": "example"}]
}
```

An explicit `mcp_toolset` selects gateway execution. Each server needs a unique name and exactly one toolset.
An older request that uses only `mcp_servers` is forwarded to the provider. A request that mixes an explicit
toolset with the older server-level `tool_configuration` is rejected before discovery.

Connector declarations become protocol-neutral `ToolDeclaration::Mcp` values. Messages uses the
same MCP discovery, request-scoped registry, typed execution bindings, outbound host allowlist, and credential handling
as Responses. Discovery runs under the shared materialization scheduler and a byte limit.
`authorization_token` supplies the MCP Bearer token; it is removed before inference and redacted in debug output.
Failed discovery returns an error before inference begins, without exposing remote error details.

Tool-specific `configs` override `default_config` field by field. The defaults are `enabled: true` and
`defer_loading: false`. Disabled tools are excluded from both the executable registry and upstream declarations.
Toolsets expand in place, preserving their order relative to client tools and other toolsets. A toolset's
`cache_control` is retained on its last enabled tool, so one toolset still contributes one cache breakpoint.
A cache-bearing toolset with no enabled tools is rejected before inference because no equivalent tool boundary
exists; remove that breakpoint when disabling the whole toolset.

Enabled tools with `defer_loading: true` retain that flag in their normalized Messages function declaration;
the request must also declare an upstream-hosted Anthropic tool search tool, which cannot itself be deferred.
The gateway sends the full enabled catalog; an upstream with Anthropic tool search support controls model-context
loading and emits `server_tool_use` / `tool_search_tool_result` blocks, which remain available for replay.
The connector does not supply a tool search executor of its own.

Both JSON and streaming responses expose completed MCP execution as `mcp_tool_use` and `mcp_tool_result` blocks,
with the original MCP tool name, server name, matching call ID, textual output, and `is_error` marker.
Client-executed function tools retain their existing behavior. When a completed tool-call round
(`tool_use` or the compatible `end_turn`) contains both kinds, the gateway returns
`stop_reason: "tool_use"` with pending MCP calls and client function calls, without executing MCP.
A tool-call round with non-object or malformed MCP arguments fails as an upstream protocol error before any
calls from that round are dispatched. Truncated rounds preserve their original stop reason and skip tool
execution. If a truncated round contains client
calls, the gateway omits its MCP calls so a later request cannot resume them.
The next request must preserve the mixed assistant content and immediately supply a user message
containing only matching `tool_result` blocks for every client call. Pending MCP tools must remain
enabled. The gateway then executes them before inference and starts the new response with their
`mcp_tool_result` blocks with the prior call IDs. Later requests carrying those results replay the completed
history. If a stateless continuation is retried with the same unresolved history, the call can run again.
Replayed MCP blocks are lowered to upstream `tool_use` / `tool_result` history, with MCP outputs moved into user
messages. Historical calls remain replayable after their tool or server
is disabled or removed; replay does not grant execution permission. With no toolset, an empty
`mcp_servers` array selects the same MCP replay behavior as omitting that field. Hosted search references
to removed definitions
are dropped during replay. `/v1/messages/count_tokens` shares request preparation, including declaration discovery
and replay normalization. A local connector request needs `model` and `messages` before discovery can start.
Token counting accepts a body without `max_tokens` and does not authorize or execute pending calls.

For a [Messages thread](../api/index.md#messages) with an MCP toolset, the checkpoint retains the
pending calls. Send the matching client `tool_result` blocks in the continuation without replaying
the assistant message. Keep the MCP server configuration on every request and supply its current
authorization token. The checkpoint excludes that token.

This implements the 2025 connector shape described in the
[Anthropic MCP connector documentation](https://platform.claude.com/docs/en/agents-and-tools/mcp-connector).
Pinned tool lists and `mcp_tool_listing` blocks from the newer `mcp-client-2026-09-15` beta are outside this surface.
Locally handled `mcp_toolset` declarations reject a non-null nested `tools` field before MCP discovery.
