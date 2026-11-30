# Swarm API (alpha): standalone mailbox slice

This opt-in prototype for [#564](https://github.com/vllm-project/agentic-api/issues/564) gives independent harnesses a
durable REST mailbox and operators a separate read-only view. The contract may change. Nothing is added to the
default gateway router, the stable `/v1` API, or the Open Responses protocol.

## HTTP contract

All routes below are relative to `/v1alpha1/swarms/{swarm}`. The sample broker serves one explicitly configured
swarm. Worker identity is inferred from its bearer token, never from the submitted body.

| Method and path | Principal | Meaning |
| --- | --- | --- |
| `POST /messages` | Worker | Enqueue `{"recipient":"worker-b","content":"..." }` and return the committed record. |
| `POST /deliveries/claim` | Worker | Lease the oldest pending message for the caller, or return 204. |
| `POST /messages/{id}/complete` | Recipient | Settle the message using `{"receipt":"...","reply":"..."}`; the reply is optional. |
| `GET /events?after=0` | Reviewer | Page an ordered, body-free timeline. Use the returned `next_cursor` for the next page. |
| `GET /messages/{id}` | Reviewer | Read an addressed message and its optional `reply_to_message_id`, without claiming or settling it. |

Send and complete require an `Idempotency-Key` header. Repeating an identical send returns the original message
ID (200 instead of 201); reusing its key with different content or a different recipient returns 409. Repeating a
settled completion with the same key, delivery receipt and reply returns the original reply ID. A live claim
returns the existing receipt to the same worker attempt; expiration or replacement makes the message available with
a fresh receipt. A valid optional reply, completion and review events commit in one SQLite transaction. GET never
changes delivery state. The single-writer transaction allocates cursor positions in committed order. No pruning is
implemented, so current cursors are valid for the lifetime of this database. This slice does not guarantee exactly
once worker execution or atomicity with effects outside the broker.

A harness adapter can expose `send_message({target, message})` as a normal Open Responses function tool. Its handler
would translate to REST, provide credentials and a stable retry key, and return the mailbox message ID in the
function call output linked by `call_id`. Sending only enqueues work; it does not start a turn. Neither this wrapper
nor `followup_task` is implemented by this example; there is no dependency on MCP, gRPC, Codex trace labels, or the
OpenAI Responses Multi-agent beta item schema.

## Running the example

The broker only accepts a loopback bind. Run from a private directory and use distinct random tokens (32 or more
characters) supplied through a private configuration file. For example, save the following shape with generated
tokens as `config.json` with mode 0600:

```json
{
  "swarm": "demo",
  "reviewer_token": "<random reviewer token>",
  "agents": [
    {"id": "worker-a", "attempt_id": "a1", "generation": 1, "token": "<random worker A token>"},
    {"id": "worker-b", "attempt_id": "b1", "generation": 1, "token": "<random worker B token>"}
  ]
}
```

Start the example explicitly from the repository, specifying the private config and SQLite database paths:

```sh
SWARM_ALPHA_CONFIG=/absolute/private/path/config.json \
SWARM_ALPHA_DATABASE=sqlite:///absolute/private/path/mailbox.sqlite \
cargo run -p agentic-server --example swarm_mailbox_alpha
```

Worker A sends with its bearer credential; the test harness or CLI can use the same HTTP calls:

```sh
curl -fsS -X POST http://127.0.0.1:8089/v1alpha1/swarms/demo/messages \
  -H "Authorization: Bearer ${WORKER_A_TOKEN}" \
  -H 'Idempotency-Key: send-1' -H 'Content-Type: application/json' \
  -d '{"recipient":"worker-b","content":"hello"}'
```

Worker B claims with `POST /deliveries/claim`, then completes using the returned message ID and receipt. A reviewer
queries `GET /events` with the separate reviewer credential. Run the executable example's integration tests with
`cargo test -p agentic-server --example swarm_mailbox_alpha`.

The same swarm and membership may reopen a database. To replace a worker, bootstrap the broker with that worker's
new token, attempt ID and greater generation. These changes take effect transactionally; an old server process
sharing this same SQLite database cannot mutate state for an old generation. This is local alpha authentication, not
dynamic registration or multi-tenant security. Use a new database to change membership. The example limits request
and message sizes, per-swarm message count and page size; the timeline has no retention policy. Database files may
contain plaintext message content: keep the directory private.

Not included: shared PostgreSQL and Kubernetes deployment, agent registration/controller lifecycle, tenant auth
and policy, retention, tool registration and the CLI adapter, cross-harness transport tests, or Conversations item
history integration. Treat these as follow-ups under #564, not as guarantees of this prototype.
