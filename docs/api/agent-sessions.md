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
supports `connection_origin: "service"` with an unauthenticated transport.
`tool_search` uses the shared registry to discover deferred functions. Mixed requests
can use web search, MCP, and client functions through the same execution loop.
Asynchronous functions, inline MCP credentials, vault credentials, cached search,
saved agents, multi-agent configuration, budgets, and execution environments are not
enabled by this first implementation. Requests that enable these capabilities receive validation errors.

## Execution and deployment

Sessions reuse Responses rehydration, inference, tools, and canonical item storage.
The shared `items` table carries session, turn, and agent identifiers. Session and turn
tables hold typed lifecycle fields; checkpoints are reconstructed in memory from items
and typed execution metadata. Completed turn state and public-history visibility commit together.
OIDC principals own their sessions; API-key-only and unauthenticated deployments use
the gateway's existing default-tenant convention.

Use one gateway process for a session's live execution and event subscribers.
Execution survives client disconnects. A renewable owner lease protects active work
from another gateway instance. After the lease expires, startup and session retrieval
recover interrupted execution as a failed turn and leave the session idle for a new
turn; tools are not automatically replayed. Unanswered client-tool calls remain in
`requires_action` and resume the same turn when their results arrive. If a crash
interrupts processing already queued input, recovery fails that turn rather than
reapplying partially committed input. Live events are not distributed across gateway
processes. Normal shutdown cancels owned tasks and closes subscribers. Completed
history persists in the configured database. Slow subscribers are disconnected when the bounded delivery
buffer fills, after an `error` event identifies the interrupted delivery; clients can
retrieve saved items and turns afterward. Waiting for client tool results releases
the inference slot until execution resumes.

## Memory stores

A memory store belongs to a project and outlives its sessions. The gateway serves the store routes; the notes in a
store and the `memory` tool are not supported yet.

| Route | Result |
| --- | --- |
| `POST /v1/agents/memory_stores` | Creates a store. `name` and `metadata` are optional and start as `null`. |
| `GET /v1/agents/memory_stores` | Lists the stores, oldest first. |
| `GET /v1/agents/memory_stores/{id}` | Returns a store. |
| `POST /v1/agents/memory_stores/{id}` | Changes the fields it is sent; `metadata` replaces the stored map. |

The list takes `limit` (1 to 100, 20 by default) and `page`, the `next` value of the page before; it ignores other
parameters. No page is empty while `has_more` is true. A field cannot be set back to `null`, and a store cannot be
deleted: `DELETE` answers 405, as on OpenAI. Stores follow the tenant rules of sessions.

## Memory and history extension plan

Memory and history APIs are tracked in [#689](https://github.com/vllm-project/agentic-api/issues/689)
and [#690](https://github.com/vllm-project/agentic-api/issues/690), including their tool integration.
[Memory stores](#memory-stores) are in place; the rest of this section is still a plan.
The current session schema keeps
their future ownership independent of session history. The contracts below come from the
[OpenAI memory and history guide](https://developers.openai.com/api/docs/guides/agents-api/sessions/memory-and-history)
and API references; table names and indexes are implementation proposals, not OpenAI requirements.

| Resource | Proposed persistence | Existing data reused |
| --- | --- | --- |
| Memory store | `agent_memory_stores` (in place): tenant, ID, creation time, nullable name and typed metadata | Common store management types and pagination infrastructure |
| History store | `agent_history_stores`: the same management fields | Common store management types and pagination infrastructure |
| Memory note | `agent_memory_notes`: store, ID, path, content, revision, creation/update times | Existing storage transaction and typed codec conventions |
| History membership | `agent_history_store_sessions`: tenant, store and session identifiers | Session resources and the canonical `items` rows |

Store management will support creation, listing, retrieval, and name/metadata updates
for both resource types. History also has a documented store deletion operation.
The reference currently does not document memory-store deletion; do not infer that route
from symmetry. Store metadata updates replace the supplied map. Omitted fields remain
unchanged. Store lists and history-store session lists use `page`/`next` with `has_more`,
including possibly empty intermediate pages; they must not reuse the session list's
`after` cursor contract. Both resource types can share their typed management fields
while retaining distinct resource identities and endpoint contracts.

History membership groups existing sessions without copying their messages. Removing
a store removes membership and derived search data, never the source sessions. Session
deletion must prevent subsequent history retrieval of its removed items. Search references
use the stable public pair `{session_id, item_id}`, independently of database occurrence
IDs, output indexes, or inference response IDs. A future index must read canonical public
history and preserve those references; it must not become a second rehydration source.
Store membership and source reads must enforce the same tenant boundary. Membership
cardinality, attachment changes, indexing visibility, and deletion edge cases require
provider recordings before implementation.

Memory notes are separate from conversation and session items. Note listing
returns metadata, while retrieval includes content. Updates and deletion require
`expected_revision`; use a transactional compare-and-set so stale edits cannot overwrite
newer notes. Note pagination uses `after`/`last_id`, unlike store pagination. Path collision,
revision conflict, and retry behavior need paired provider/gateway recordings. In particular,
the guide warns that an edit can take effect before a `503` response; read the note before
retrying such an edit.

The future `memory` and `history` tool declarations resolve `store_id` within the same
tenant. Omitting the ID requests a new store; omitting the tool enables no store. Each
tool can be configured independently. Saved-agent inheritance and per-session replacement
of `agent.tools` must resolve the effective store attachments at session creation, using
the existing typed agent settings. Memory instructions belong to the tool configuration,
not to the store resource. Do not add guessed store fields to current session rows.

Execution will register the hosted memory/history functions through the existing tool
registry and engine. Their public calls and results use the same canonical function-call
items, persistence, streaming, and multi-agent attribution as other tools. The follow-up
PR must record store management, cross-session retrieval, note revision conflicts, tenant
isolation, empty-page continuation, deletion independence, and stable search references
against both OpenAI and the gateway before claiming parity.

Reference contracts: [memory stores](https://developers.openai.com/api/reference/resources/beta/subresources/agents/subresources/memory_stores/methods/retrieve),
[history stores](https://developers.openai.com/api/reference/resources/beta/subresources/agents/subresources/history_stores/methods/retrieve),
[note updates](https://developers.openai.com/api/reference/resources/beta/subresources/agents/subresources/memory_stores/subresources/notes/methods/update),
and [history-store deletion](https://developers.openai.com/api/reference/resources/beta/subresources/agents/subresources/history_stores/methods/delete).

## Parity evidence

The recorder in `crates/agentic-server-core/tests/cassettes/record_agent_sessions.py`
records the same scenarios against OpenAI and the gateway. Twelve YAML files group the
twenty-four scenarios into lifecycle, streaming, tools, validation, requires-action, and
memory-stores for each provider.
The tools group includes function calls and failures, optional result fields, tool search,
reconnection while awaiting a tool result, and mixed web search/MCP/function scenarios
reused from Responses fixtures. The memory-stores group calls no model. Fixtures cover lifecycle,
streaming, continuation, historical input, client-tool success/failure, web search,
MCP, cancellation, steering, idempotency, disconnects, and stream options. Inference
text, token usage, model-specific reasoning, identifiers, timestamps, and pricing
vary by provider; protocol behavior is checked independently of those values.

The compaction scenario covers accepted settings and continuation; it has not yet
triggered automatic context compaction. Cross-API history captures distinguish copying
a complete message from resolving an item reference. Sessions own their items independently
of Conversations and Responses. References to session items in Responses or Conversations
return the recorded 404; conversation references in Sessions return the recorded 400
missing-role error. Copy complete messages when transferring history between these APIs.

The reconnect cassette verifies OpenAI preserves an unanswered tool call after a client
disconnect and accepts its result in the same turn, consistent with the
[required-action guide](https://developers.openai.com/api/docs/guides/agents-api/sessions/manage#handle-required-actions).
Gateway process recovery is tested locally; these recordings do not simulate a crash
of OpenAI's backend.
