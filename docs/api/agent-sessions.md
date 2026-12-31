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
Cancelling a client-tool wait finishes each unanswered `function_call` as `failed` with
`agent.session.turn.item.done` before `agent.session.turn.cancelled`; no tool output is added.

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
| GET | `/v1/agents/sessions/{id}/subagents` | List subagent identities without requiring a live stream |
| GET | `/v1/agents/sessions/{id}/subagents/{subagent_id}/items` | List a child's saved items |
| GET | `/v1/agents/sessions/{id}/subagents/{subagent_id}/turns/{turn_id}/items` | List one child turn's items |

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
`required_actions`. In a multi-agent session, the root can receive and process a client result
while subagents continue running. Submit its result using the returned `turn_id` and `call_id`:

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
can use web search, MCP, client functions and history through the same execution loop.
The `history` and `memory` declarations are accepted only in `agent.tools` on Agents requests. They are rejected
by Responses and Conversations. Admitted, they become function definitions at the shared
inference boundary; their store IDs and access grants are never included in those definitions.
Asynchronous functions, inline MCP credentials, vault credentials, cached search,
saved agents, budgets, and execution environments are not enabled. Requests that enable these
capabilities receive validation errors.

## Multi-agent execution

Enable delegation when creating the session:

```json
{
  "agent": {
    "model": "YOUR_SERVED_MODEL",
    "multi_agent": {"enabled": true, "max_concurrent_subagents": 2}
  },
  "environment": {"type": "none"},
  "input": "Ask two subagents to independently review this proposal, then combine their findings."
}
```

The limit excludes the root agent and defaults to six when enabled. Configuration is immutable
after creation. The gateway uses the existing Responses coordinator, tool registry, execution
budgets, and scoped task owner. Child agents use the session model; per-child model selection
is not currently exposed by the gateway's coordination tools.

Root functions remain client-owned. Children inherit hosted history, memory, web search, and MCP tools but do
not receive client function declarations or their deferred discovery catalog. A child call to a client
function fails at once with the error `Dynamic tool call failed`, and the child continues. OpenAI
documents that subagents do not support function tools; in its recording, a subagent's call to one
ends with the same failure. Follow-up messages can reuse existing children, including
across a gateway restart after a completed turn or a client-tool wait.

`agent.session.subagent.created` announces a public child ID. Coordination uses
`create_subagent_call`, `send_subagent_input_call`, `wait_for_subagents_call`, and
`interrupt_subagent_call` items on the root SSE stream. These output items cannot be supplied
as client input. A create rejected by the concurrency limit returns its error to the model and,
as in the OpenAI recording, adds no public item. Only spawned subagents can be interrupted: a
subagent that targets `/root` receives `root is not a spawned agent`, again with no public item.
Input sent to a running subagent before it is interrupted still runs afterward, as OpenAI records.
The gateway offers interrupt followed by new input for stopping and reusing a subagent. The root item and
turn lists contain the root transcript; use the child item routes for each child's transcript. A child turn can also be
retrieved by its ID through `/turns/{turn_id}`, but its items require the matching subagent path.

Child history uses the shared `items` table. Migration `0017_agent_subagents.sql` extends turn
records with child ownership and a cursor for the items included in the coordinator checkpoint.
No additional tables or copies of public history are created. The coordinator checkpoint holds every
agent's inference context, so a multi-agent session stores only public items. Child output and terminal
turn state commit in the root's checkpoint transaction, under the session's execution lease, as children
finish, when the root execution ends, or when it waits for a client tool. A completed child's history is
available while the root is still generating, matching the OpenAI recording. Early checkpoints also retain completed output from
still-active children, without duplicating it on completion. A restart therefore never restores a tree
that disagrees with stored child turns.

`max_concurrent_subagents` accepts OpenAI's range. A session's own inference slot covers its root;
subagent inference across all sessions, including automatic compaction, shares 256 inference slots and waits for
one instead of failing.
Subagent token frames stay local to their rounds. The parent session relay presents completed hosted-function
calls and results with the child's turn ID; full child transcripts remain available through child history.

Automatic context compaction uses the shared per-agent compactor. Its checkpoints stay internal;
root and child history routes retain their public transcripts. A model transport failure in a child
fails that child's turn while the root can continue and later reuse the child.

## Execution and deployment

Sessions reuse Responses rehydration, inference, tools, and shared item storage.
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

A required MCP setup failure leaves the session itself `failed`. New input events then
return HTTP 409 with code `session_failed`, including after updating the session's tools.
Create a new session to resume work after correcting the tool configuration.

## History stores

A history store groups sessions in one project. The sessions own their messages and
turns. Use the same authenticated identity for each request. As with Sessions,
verified OIDC principals have separate scopes. Deployments using the default tenant
share a scope, so distinct bearer tokens alone do not create separate projects.

| Method | Path | Result |
| --- | --- | --- |
| POST | `/v1/agents/history_stores` | Create a store. Both `name` and the string map `metadata` are optional. |
| GET | `/v1/agents/history_stores` | List stores in this scope. |
| GET | `/v1/agents/history_stores/{store_id}` | Return the store, including its creation time. |
| POST | `/v1/agents/history_stores/{store_id}` | Rename the store or replace its entire metadata map. Omitted fields keep their values. An empty map clears metadata. |
| GET | `/v1/agents/history_stores/{store_id}/sessions` | Return a page of full session objects. |
| DELETE | `/v1/agents/history_stores/{store_id}` | Remove the store and its memberships. Source sessions, turns and items remain accessible. |

Both list routes take `limit` (1–100, default 20) and an opaque `page` cursor.
Follow `next` while `has_more` is true, even if `data` is empty. A page of deleted
sessions, for example, can precede another page of live sessions. Use each cursor
on the same collection that returned it. Session item lists still use `after`.

For example, this loop prints each enrolled session ID. It requires `jq`,
`GATEWAY_API_KEY` and the `STORE_ID` returned by the gateway.

```bash
url="http://localhost:8000/v1/agents/history_stores/$STORE_ID/sessions"
args=(--data-urlencode "limit=20")
while true; do
  batch=$(curl -fsSG "$url" -H "Authorization: Bearer $GATEWAY_API_KEY" \
    "${args[@]}") || break
  jq -r '.data[].id' <<< "$batch"
  jq -e '.has_more' <<< "$batch" >/dev/null || break
  cursor=$(jq -er '.next' <<< "$batch") || break
  args=(--data-urlencode "limit=20" --data-urlencode "page=$cursor")
done
```

### Share a fact between sessions

Create the first session with this body at `POST /v1/agents/sessions`.

```json
{
  "agent": {"model": "YOUR_SERVED_MODEL", "tools": [{"type": "history"}]},
  "input": "My suitcase tag is ZX721. Remember it and reply OK."
}
```

Save the new `agent.tools[0].store_id` and wait for the session to become idle.
Create another session with the same model and that store ID.

```json
{
  "agent": {
    "model": "YOUR_SERVED_MODEL",
    "tools": [{"type": "history", "store_id": "histstore_REPLACE_ME"}]
  },
  "input": "Search history for suitcase, read the original message and tell me my tag."
}
```

The gateway executes the following functions through the shared Responses tool
loop. Each call and its output have the same `call_id`. Only client-executed
functions require a reply from your application.

| Function | Arguments | Result |
| --- | --- | --- |
| `history.search` | `query`, optional `session_id`, `limit`, and `cursor` | `hits`, `partial`, `next_cursor`; each hit has `ref`, `snippet`, `created_at` |
| `history.list` | `session_id`, optional `limit` and `cursor` | `items` with references, roles and snippets, plus `next_cursor` |
| `history.read` | `ref: {session_id, turn_id, item_id}`, optional `offset` and `limit_chars` | `ref`, `text`, `created_at`, `next_offset` |

Pass references and cursors back exactly as returned; OpenAI history references need not equal
IDs listed by the source session's `/items` endpoint. Each read rechecks project ownership and
store access. Missing, deleted, or inaccessible sources produce a failed tool call and output
with `error: "History session is unavailable"`. Store management returns HTTP 404 for a missing
store; attaching one to a session returns HTTP 400. Only one history tool declaration is accepted.

### Storage, deletion and parity limits

The two Agents-specific tables are `agent_sessions` and `agent_session_turns`. Store metadata
and membership extend agent records; history content remains in the existing `items` table.
Standalone stores do not need a session. Removing a history tool retains membership, switching
stores retains both memberships, and an update that omits the active store ID reuses it.
Only turns admitted with history enabled are available through the history tool. Deleting a
store leaves its sessions, turns, and items intact. Deleting a session makes its source history
unavailable; text already delivered to another session remains in that session's own items.

Search currently scans published user and assistant text using case-insensitive substring
matching. This preserves storage ownership but does not reproduce OpenAI's search ranking.
There is no second transcript table or search index. Pagination uses opaque cursors and reads
support character offsets. History calls use the shared tool loop and require no client reply.

Migration 0016 also replaces the former request queue table: accepted messages and tool results
are stored once as pending item rows; turns retain cancellation state and retry keys. The old
request table is dropped without converting queued requests. Older gateway versions cannot use
the updated schema. Paired recordings cover attachment, validation, tool results, continuation,
store switching and deletion during pending client calls. Search ranking and indexing latency
are not equivalent to OpenAI. Saved-agent defaults and multi-agent Sessions depend on support
in the underlying Sessions API.

## Memory stores

A memory store belongs to a project, like a history store, and has the same fields, pages and errors.
It has no sessions of its own.

| Method | Path | Result |
| --- | --- | --- |
| POST | `/v1/agents/memory_stores` | Create a store. Both `name` and the string map `metadata` are optional. |
| GET | `/v1/agents/memory_stores` | List stores in this scope, oldest first. |
| GET | `/v1/agents/memory_stores/{store_id}` | Return the store, including its creation time. |
| POST | `/v1/agents/memory_stores/{store_id}` | Rename the store or replace its entire metadata map. Omitted fields keep their values. An empty map clears metadata. |

The [reference](https://developers.openai.com/api/reference/resources/beta/subresources/agents/subresources/memory_stores/methods/retrieve)
documents no way to delete a memory store. OpenAI answers `DELETE` with 405, and so does the gateway.

### Notes

A note is a short file with a path that is unique in its store.

| Method | Path | Result |
| --- | --- | --- |
| POST | `/v1/agents/memory_stores/{store_id}/notes` | Create a note from `path` and `content`. HTTP 409 if the path has one. |
| GET | `/v1/agents/memory_stores/{store_id}/notes` | List notes without their content. |
| GET | `/v1/agents/memory_stores/{store_id}/notes/{note_id}` | Return the note with its content. |
| POST | `/v1/agents/memory_stores/{store_id}/notes/{note_id}` | Replace `content`. Requires `expected_revision`. |
| DELETE | `/v1/agents/memory_stores/{store_id}/notes/{note_id}?expected_revision=…` | Delete the note. Repeating the request succeeds. |

`revision` starts at 1 and rises with every write. A write whose `expected_revision` is not the current one gets
HTTP 409 with code `conflict_error` and changes nothing. After a `503`, read the note before sending the edit again:
it may have taken effect. An `Idempotency-Key` is not replayed, as with OpenAI.
The DELETE query requires a nonnegative signed 64-bit integer. Invalid values return HTTP 400 before note lookup,
including for deleted or missing notes.

The list takes `limit` (1–100, default 20) and `after`, the `last_id` of the page before. It is in the order of the
note IDs. An ID derives from the store and the path, so a note created again at a path has the ID, the creation time
and the revisions of the deleted one.

Notes are rows of the shared `items` table. Their store owns them, like a session its items, and they have a path and
a revision instead of a turn. Deleting a note removes its path and content and keeps the row.

### The memory tool

A session reads and writes the notes of one store with the `memory` tool:

```json
{
  "agent": {
    "model": "YOUR_SERVED_MODEL",
    "tools": [{
      "type": "memory",
      "store_id": "memstore_REPLACE_ME",
      "instructions": "Save what the user asks you to remember."
    }]
  },
  "input": "Remember that I want temperatures in Celsius."
}
```

Without `store_id`, saving the session creates a store. An update of the tools that omits it keeps the store in use.
The model gets `instructions` after the agent's own. Without custom instructions, it receives guidance to consult
relevant notes and save useful information; custom instructions replace this default. Only one memory tool is accepted;
a missing store returns HTTP 400.

The gateway runs these functions in the shared tool loop, like those of `history`:

| Function | Arguments | Result |
| --- | --- | --- |
| `notes.search` | `query`, optional `path_prefix`, `max_files`, `max_matches_per_file`, `recent_file_first` | `results` with `path`, `matches` (line number and text) and `match_count`, plus `returned_files` |
| `notes.list` | optional `prefix`, `max_results`, `file_order_by` (`updated_at` or `name`), `file_order` | `files` with `path`, `n_lines` and `size_in_bytes`, plus `returned_files` |
| `notes.read_file` | `path`, optional `start_line` and `stop_line` | `text`, `returned_lines` |
| `notes.write_file` | `path`, `text` | `path`, `old_line_count`, `new_line_count`, `line_delta`, `size_in_bytes` |
| `notes.append_to_file` | `path`, `text` | The same write result, after appending the text |

A write replaces the whole note and raises its revision. If the API or another session changed the note since it was
read for this write, the gateway reads it again and repeats the write. Search looks for a substring in the lines of
the notes, in any case, and does not look at paths. It reads every note of the store.
Append creates a missing note and concatenates text without inserting a newline. Concurrent appends use the same
revision check and retry against the latest content.

Read ranges include both endpoints. Positive line numbers count from 1; negative numbers count back from the end.
A stop beyond the last line is clamped. Invalid starts, reversed ranges, and explicit ranges outside an empty note
return failed tool results. Reading an empty note without a range succeeds with empty text. Missing notes also produce
failed tool results, allowing the model to continue the turn.

## Parity evidence

The recorder in `crates/agentic-server-core/tests/cassettes/record_agent_sessions.py`
records the same scenarios against OpenAI and the gateway. Run the `history-stores` and the
`memory-*` groups separately in an isolated test project for each provider. The live test
`test_agent_history_live.py` executes fresh requests through a running gateway and compares
them with the OpenAI recording. Its refreshed multi-agent history probe remains an expected failure:
the gateway child completes `history.search`, but the OpenAI child did not finish within the recording deadline. The separate
`multi-agent` group contains completed delegation captures. The existing groups cover lifecycle, streaming, tools,
validation and pending client actions.
The tools group includes function calls and failures, optional result fields, tool search,
reconnection while awaiting a tool result, and mixed web search/MCP/function scenarios
reused from Responses fixtures. Fixtures cover lifecycle,
streaming, continuation, historical input, client-tool success/failure, web search,
MCP, cancellation, steering, idempotency, disconnects, and stream options. Inference
text, token usage, model-specific reasoning, identifiers, timestamps, and pricing
vary by provider; protocol behavior is checked independently of those values.

`record_agent_sessions.py` captures fresh memory requests through a real gateway and model. Rust Sessions tests
replay recorded calls through the gateway with scripted inference and compare errors, tool results and SSE lifecycles. The memory suite covers read/write/append, shared stores,
signed line ranges, missing notes, invalid paths and revisions, client-tool success/failure/cancellation, streaming,
deferred functions, and mixed memory/history/web-search/MCP/function turns. Multi-agent recordings also exercise shared memory in children, history at the root,
delegated tool failures, and reuse of the same children across a client-tool continuation. Child hosted-function calls
and results are presented at completed round boundaries with the child's turn ID; their complete transcript remains
in child history. Four OpenAI repeats streamed both children in two runs and one child in two runs. The gateway
presents every completed child hosted-function pair using the recorded lifecycle, without imitating the varying
omissions. Child text, MCP and web-search streams remain hidden. Rust replay tests require child SSE lifecycle parity as
well as matching saved items, errors and tool results. The cassette README contains the commands and repeat evidence.
The HTTP replay tests additionally execute the captured OpenAI tool arguments against gateway storage with scripted
inference. Hosted memory results are saved in session items; the root live SSE stream contains the root call's added/done events.

The recorded compaction scenario covers accepted settings and continuation; it has not yet
triggered automatic context compaction. Live gateway regressions separately exercise automatic
root and child compaction, restart continuation, and partial child stream disconnects with a
scripted inference server. Cross-API history captures distinguish copying
a complete message from resolving an item reference. Sessions own their items independently
of Conversations and Responses. References to session items in Responses or Conversations
return the recorded 404; conversation references in Sessions return the recorded 400
missing-role error. Copy complete messages when transferring history between these APIs.

The reconnect cassette verifies OpenAI preserves an unanswered tool call after a client
disconnect and accepts its result in the same turn, consistent with the
[required-action guide](https://developers.openai.com/api/docs/guides/agents-api/sessions/manage#handle-required-actions).
Gateway process recovery is tested locally; these recordings do not simulate a crash
of OpenAI's backend.
