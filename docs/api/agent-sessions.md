# Agents sessions

The gateway implements the conversation-only portion of the
[OpenAI Agents Sessions API](https://developers.openai.com/api/docs/guides/agents-api/sessions),
tracked in [#679](https://github.com/vllm-project/agentic-api/issues/679).
Use an inline agent and `environment: {"type": "none"}`. Execution environments and
Eryx integration are a separate step tracked in
[#680](https://github.com/vllm-project/agentic-api/issues/680).

## Create and continue

```bash
curl http://localhost:8000/v1/agents/sessions \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $GATEWAY_API_KEY" \
  -d '{
    "agent": {"model": "YOUR_SERVED_MODEL", "instructions": "Answer briefly."},
    "environment": {"type": "none"},
    "input": "Remember the word violet.",
    "stream": true,
    "stream_options": {"include_obfuscation": false}
  }'
```

Creation returns HTTP 201, with either a session object or an SSE stream. Save the
`sess_…` identifier from the object or `agent.session.created` event. A creation
stream ends at `agent.session.idle`. Closing the connection does not cancel work.
Subscribe to `GET /v1/agents/sessions/{id}/events` before submitting more work;
that connection delivers live events across turns without replaying old events.
The `include_obfuscation` query parameter controls padding on that connection.
Padding is enabled by default on both streaming endpoints.

```bash
curl http://localhost:8000/v1/agents/sessions/SESSION_ID/events \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $GATEWAY_API_KEY" \
  -H 'Idempotency-Key: followup-1' \
  -d '{"events": [{
    "type": "agent.session.input.message",
    "input": [{"role": "user", "content": [
      {"type": "input_text", "text": "What word did I ask you to remember?"}
    ]}]
  }]}'
```

Event submission returns HTTP 202 with an empty body. Sending a message while a
turn is running steers that root turn; sending one while idle starts another turn.
Retries with the same idempotency key are acknowledged without applying the input
again, including retries after the turn finishes. Send
`{"events":[{"type":"agent.session.input.cancel"}]}` to cancel the active turn.

## Routes and history

| Method | Path | Result |
| --- | --- | --- |
| POST / GET | `/v1/agents/sessions` | Create / list sessions |
| GET / POST / DELETE | `/v1/agents/sessions/{id}` | Retrieve / update / delete |
| GET / POST | `/v1/agents/sessions/{id}/events` | Subscribe / submit input |
| GET | `/v1/agents/sessions/{id}/turns` | List turns |
| GET | `/v1/agents/sessions/{id}/turns/{turn_id}` | Retrieve a turn |
| GET | `/v1/agents/sessions/{id}/items` | List saved items |
| GET | `/v1/agents/sessions/{id}/turns/{turn_id}/items` | List a turn's items |

Lists accept `limit` (1–100, default 20), `order` (`asc` or `desc`, default `desc`),
and `after`. Session listing also supports `metadata[key]=value`. Updates replace
metadata, with `null` clearing it, and support the mutable model, reasoning effort,
service tier, and tool fields. Instructions are immutable. Deletion is idempotent.

Initial input may include prior messages and function calls/results using the
Responses input shapes. Earlier context remains available to inference without
appearing as newly created session items. Consecutive trailing user messages are
combined into the initial public user item. During client-tool waits, incomplete
assistant output is withheld from saved history until the root turn completes.

## Tools

Function tools use the Responses declaration shape and require `description`. A client-owned
call pauses the turn at `requires_action`, with a structured `arguments` object in
`required_actions`. Submit its result using the returned `turn_id` and `call_id`:

```json
{
  "events": [{
    "type": "agent.session.input.tool_result",
    "turn_id": "turn_…",
    "call_id": "exec_…",
    "success": true,
    "output": "Sunny, 20 C"
  }]
}
```

For failure, send `success: false` and `error`. Both the call and its result have
status `failed`; the result has `output: null`. Execution resumes in the same turn.
Cancelling a turn that is waiting for a function result publishes the call with
status `failed`, without a public result item. A subsequent message starts a new turn.

MCP hosts must be authorized with the existing `AGENTIC_MCP_ALLOWED_HOSTS` setting.
For the documentation-server recorder scenario, use `AGENTIC_MCP_ALLOWED_HOSTS=developers.openai.com`.

Gateway web search supports the Agents `web_search` declaration with `mode: "live"`
and uses the configured [search provider](../guides/web-search.md). HTTP MCP uses
the shared MCP discovery/execution path, preserves the structured MCP result, and
currently requires `required: true`, `connection_origin: "service"`, and an
unauthenticated transport. Deferred/asynchronous functions, optional MCP discovery,
inline MCP credentials, vault credentials, cached search, saved agents, multi-agent
configuration, budgets, and execution environments are not enabled by this first
implementation. Requests that enable these capabilities receive validation errors.

## Execution and deployment

Sessions reuse Responses rehydration, inference, tools, and conversation item
storage. The session tables hold lifecycle snapshots, input admission, and references
to those items. Completed turn state and public-history visibility commit together.
OIDC principals own their sessions; API-key-only and unauthenticated deployments use
the gateway's existing default-tenant convention.

Use one gateway process for a session's live execution and event subscribers.
Execution survives client disconnects, but active turns are not recovered after a
process crash and live events are not distributed across gateway processes. Normal
shutdown cancels owned tasks and closes subscribers. Completed history persists in
the configured database. Slow subscribers are disconnected when the bounded delivery
buffer fills; clients can retrieve saved items and turns afterward.

## Parity evidence

The recorder in `crates/agentic-server-core/tests/cassettes/record_agent_sessions.py`
records the same scenarios against OpenAI and the gateway. Eight YAML files group the
fifteen scenarios into lifecycle, streaming, tools, and validation for each provider.
The tools group includes function calls and failures, web search, and MCP. Fixtures cover lifecycle,
streaming, continuation, historical input, client-tool success/failure, web search,
MCP, cancellation, steering, idempotency, disconnects, and stream options. Inference
text, token usage, model-specific reasoning, identifiers, timestamps, and pricing
vary by provider; protocol behavior is checked independently of those values.
