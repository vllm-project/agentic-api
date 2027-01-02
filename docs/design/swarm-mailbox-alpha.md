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
| `POST /broadcasts` | Worker | Push `{"content":"..."}` to every registered peer except the author; return the committed broadcast and its recipients. |
| `GET /broadcasts/{id}` | Reviewer | Read the immutable recipient snapshot and per-recipient message IDs, without message bodies or any delivery side effects. |
| `POST /deliveries/claim` | Worker | Lease the oldest pending message for the caller, or return 204 if the queue is empty. |
| `POST /messages/{id}/complete` | Recipient | Settle the message using `{"receipt":"...","reply":"..."}`; the reply is optional. |
| `GET /events?after=0` | Reviewer | Page an ordered, body-free timeline. Use the returned `next_cursor` for the next page. |
| `GET /messages/{id}` | Reviewer | Read an addressed message and its optional `reply_to_message_id`, without claiming or settling it. |

When recovering a broadcast, use `POST /deliveries/claim?expected_broadcast_id={id}`. The broker checks the
head of the queue in the claim transaction. A different broadcast or a directed message returns 409 without
leasing that message or skipping ahead. Omit the parameter to accept any message at the head.

Send, broadcast, and complete require an `Idempotency-Key` header. Repeating an identical send returns the original message
ID (200 instead of 201); reusing its key with different content or a different recipient returns 409. Repeating a
settled completion with the same key, delivery receipt and reply returns the original reply ID to the current
recipient, even after a worker replacement. Replay writes no new events.

Repeated claims by the current attempt return the same receipt for 30 seconds. After expiry, the current
attempt can still complete with that receipt until a new claim replaces it.
After reclaim or worker replacement, the old receipt returns 409 for pending work.
A valid optional reply, completion and review events commit in one SQLite transaction.
GET never changes delivery state. The single-writer transaction allocates cursor positions in committed order. No pruning is
implemented, so current cursors are valid for the lifetime of this database. This slice does not guarantee exactly
once worker execution or atomicity with effects outside the broker.

A broadcast snapshots registered peers by stable agent ID, excluding its author. Each peer gets its own addressed
message, lease receipt, and completion state. A broadcast's idempotency key is scoped to the author and broadcast
operation: an identical retry returns the original broadcast ID and recipients (200 instead of 201); a different
payload under the same key returns 409. Either every recipient is admitted in one transaction or none is. Review
events for these messages include the broadcast ID, which links to the read-only snapshot. The pending queue is bounded
across the swarm; settled messages do not consume slots. Completing one delivery with a linked reply is net-zero
and works even at the pending limit.

Here, push means submitting data to the broker. Workers pull via `POST /deliveries/claim`. A future receiver
notification (for example, SSE) could let a worker poll promptly, but would not count as delivery, replace catch-up
polling, or start an agent turn.

As an example, a future harness adapter could expose `send_message({target, message})` as a normal Open Responses function tool. Its handler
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

The example accepts 2 to 64 worker identities. The full-swarm test holds 63 recipient leases at once,
retries each completion concurrently and checks every reply and event page.

To reopen the same swarm, keep each worker's token, attempt ID and generation unchanged. To replace a worker,
use a fresh token, an attempt ID never used by that worker and a greater generation. The broker records token
digests and rejects reuse across attempts, workers or roles. Registration is transactional. A broker sharing
this SQLite database cannot mutate state for a replaced generation.

Earlier alpha databases lack token history. Before upgrading, drain pending work with the old broker, stop it
and keep its database for reference. Start the new broker with a fresh database. Do not mix broker versions.

Authentication is local to the alpha broker. Use a new database to change membership. The example limits request
and message sizes, the number of pending messages per swarm and the page size. Message and event history have
no retention policy. Keep the directory private because database files may contain plaintext messages.

Not included: shared PostgreSQL and Kubernetes deployment, agent registration/controller lifecycle, tenant auth
and policy, retention, tool registration and the CLI adapter, cross-harness transport tests, or Conversations item
history integration. Treat these as follow-ups under #564, not as guarantees of this prototype.
