# Lifecycle-aware serving hints

Set `serving_hint_policy = "lifecycle"` to let the gateway rank requests using
observed tool waits and parent dependencies. The backend determines when the
gateway can use a function's history and which fields reach the worker.

| `serving_hints_backend` | Priority at admission | KV retention |
|---|---|---|
| `dynamo` | Positive score in `nvext.agent_hints.priority` for tool-enabled requests. A named function can use its own history. | The configured worker can use priority for eviction. The gateway sends no TTL. |
| `vllm` | Negative scheduling score for tool-enabled requests. | No generated retention action. |
| `vllm_kv_hints` | Same scheduling score as `vllm`. | A compatible engine applies a positive score and TTL at completion. Native inference can refine the hold after parsing the function call. |

## Configuration

For Dynamo, see the [Dynamo configuration and worker requirements](#dynamo).
For vLLM retention, use a build compatible with
[vLLM PR #38514](https://github.com/vllm-project/vllm/pull/38514). The tested
revision was `1d73d5fae37d0b126365d1712760407f6f23d809` with Responses ingress
support for `vllm.set_priority`.

```toml
[models."Qwen/Qwen3-8B"]
serving_hints_backend = "vllm_kv_hints"
serving_hint_policy = "lifecycle"
```

Run vLLM with prefix caching and `--scheduling-policy priority`. The tested PR
implements retention in the GPU block pool for full-attention models. Its Python
Chat Completions endpoint accepts hints; the local Responses extension shares
that validation and forwards the envelope on every inference round. No additional
allocator changes are required. See [benchmark findings](serving-hints-benchmark.md)
for the tested revision, setup and results.

`serving_hints_backend = "vllm"` forwards scheduling priority, salt and session
identity without generating retention actions. Use this mode with released engines
that lack the KV-hints retention executor. Neither mode is inferred from a URL.
Messages and raw proxy routes keep their existing forwarding behavior.
The direct EngineCore adapter forwards scheduling metadata and generated retention
envelopes through the shared frontend’s typed text request. Retention in either mode
requires an engine with a compatible KV-hints executor.

## Lifecycle policy

The gateway observes task activation, tool dispatch and accepted results, parent/child
mailbox waits, completion, failure, interruption and context replacement. It computes
a decision before each inference round, including internal tool rounds.

Let `w` be the observed tool wait in milliseconds, initially 10,000. The moving
average uses one quarter of each new observation and three quarters of the previous
estimate. The reuse horizon `h` is 10,000 ms, or 20,000 ms when a child's parent is
waiting for mailbox updates.

For a tool-enabled request, the priority is
`max(1, floor(100 * h / (h + w)))`. A shorter expected wait raises the score.
Without tools the score is zero. An explicit priority, including zero, overrides
the automatic score. Higher priority can improve reuse under eviction pressure,
but it can also increase queue time for lower-priority requests.

With `vllm_kv_hints`, the initial TTL is twice the expected wait, bounded to
1–60 seconds. It starts when vLLM applies the hint at successful completion,
before freeing the request's blocks, so it covers the subsequent tool wait.

The gateway sends the same score with a negative sign in vLLM's separate request
scheduling field, where lower values run earlier. With HTTP-backed vLLM, explicit
`kv_hints` envelopes are forwarded unchanged and take precedence over the generated
retention envelope. Native inference accepts the gateway-generated typed envelope;
opaque caller extension fields remain unsupported.
For the no-hints benchmark arm, send `"priority": 0` with the same gateway
configuration. The comparison measures scheduling and retention together.

Without an automatic policy, the optional `tool_request_priority`,
`tool_result_priority` and `default_request_priority` settings remain native
scheduling defaults. They do not generate retention actions.

## Per-tool history

The same `lifecycle` setting covers both admission and per-tool refinement.
To enable the second step on native vLLM, install the
[local scheduler extension](https://github.com/vllm-project/agentic-api/tree/main/crates/agentic-vllm#per-tool-retention-scheduler)
and share a private socket with the gateway. When `AGENTIC_RETENTION_SOCKET`
is unset, the initial hold stays in effect. If a configured socket cannot
be opened, the gateway reports an error.

The gateway starts with a lifecycle hold. When a successful generation emits a
function call, the adapter reads its name from the existing parser. The gateway
uses the observed waits for that function in the stored conversation to revise
the hold. It leaves the function definition, arguments and streaming events
unchanged. The scheduling priority of a running request stays the same.

- The retention priority uses the lifecycle formula with the median wait for
  this function, plus ten points capped at 100.
- TTL is twice the nearest-rank p90 wait, bounded to 1–60 seconds. An unseen
  function starts with a ten-second wait estimate for both calculations.
  With no waiting parent, the initial per-tool priority is 60 and TTL is 20 seconds.
- A single client function call and its matching output supply one observation.
  This interval includes orchestration and network delays. The gateway retains
  up to 32 samples for each of 16 recently observed function names. An ambiguous
  batch provides no per-tool sample. Parallel calls share the highest priority
  and longest TTL in that generation.

Use stored continuations to carry timing history between requests. The native
scheduler updates only blocks that still carry the same session's unexpired
hold. A late or lost update leaves the original lifecycle hold in effect.
HTTP-backed vLLM receives only the initial lifecycle hints. [Dynamo](#dynamo)
can use a named function at admission.

## Wire format

For a lifecycle score of 80 and expected wait of 2,500 ms, the generated metadata is:

```json
{
  "priority": -80,
  "session_id": "user-a/session-1",
  "cache_salt": "user-a",
  "kv_hints": {
    "protocol_version": "0.1",
    "message_id": "resp_example",
    "actions": [{
      "action_id": "retain-prefix",
      "action_type": "vllm.set_priority",
      "action_version": "1.0",
      "payload": {
        "apply_at": "completion",
        "blocks": {"type": "token_range", "start": 0, "end": null},
        "location": "GPU",
        "priority": 80,
        "ttl_unit": "ms",
        "ttl_value": 5000
      }
    }]
  }
}
```

The range covers the completed sequence, including generated tool calls. The
engine retains full cached blocks, with LRU ordering among equally protected blocks.
Unprotected blocks are evicted first; protected blocks remain evictable when needed.
Expired holds return to ordinary cache management. Each session owns its hold;
a later hint replaces that session's hold on the named blocks without clearing
other sessions' holds.

## Cache and session identities

Send stable identities on each client request, including continuations:

```json
{
  "model": "Qwen/Qwen3-8B",
  "input": "Continue the investigation",
  "cache_salt": "user-a",
  "session_id": "user-a/session-1"
}
```

The salt identifies a cache-reuse namespace. The same user's sessions can reuse
identical prefixes when their salts match. Different salts isolate reuse within
the same physical pool; matching salt does not make different prefixes equivalent.
A deployment's gateway `tenant_id` is not substituted for a salt or session ID.

The session ID owns retention hints and is independent of Responses history.
It does not reconstruct history or replace `previous_response_id`. Use distinct
IDs for independently managed sessions. Without a caller session ID, automatic
retention uses the current response ID, scoped to each agent in a multi-agent run.
Each agent reuses its fallback owner across internal rounds, so sibling agents
cannot overwrite one another's retention priority or TTL. Explicit caller session
IDs are forwarded unchanged. Later HTTP requests should provide a stable session
ID to renew the same ownership scope.

Request metadata is preserved through internal tool rounds. Clients resend it on
external continuations. Stored Responses and agent checkpoints retain compact
observed-wait state. `store:false` requests still execute the gateway tool loop and
receive hints, but full history alone cannot recover elapsed waits across separate
HTTP requests. Client timing includes queueing and delivery; it is not pure tool
execution time. Negative clock differences and waits over an hour do not train the
estimate.

The tested contract supplies completion-time hints, not out-of-band refresh,
release or prefetch. A task's final response cannot immediately withdraw a hint
already applied to an earlier request; the bounded TTL limits that hold. Existing
`prompt_cache_options` and `prompt_cache_retention` fields retain their separate,
capability-gated semantics.

## Live cassette recording

Build with the embedded code interpreter and install the existing recorder dependencies.
Against a dedicated local engine running the tested revision:

```bash
cargo build -p agentic-server --features embedded-code-interpreter
.venv-recorder/bin/python crates/agentic-server-core/tests/cassettes/record_serving_hints.py \
  --binary target/debug/agentic-server --backend vllm --scenario mixed-tools \
  --upstream http://127.0.0.1:30008 --model Qwen/Qwen3-8B \
  --provider-version 'PR38514 1d73d5fae + Responses ingress' --tool-delay 0.5
cargo test -p agentic-server-core --test serving_hints_cassette_test
```

Each JSON/SSE workflow executes web search, file search, Python, client shell
commands and two child agents with six sequential function calls each. The recorder
validates live tool results, changing priorities and TTLs before installing the
four YAML captures. Raw logs and provenance remain outside the repository.

## Dynamo

Select Dynamo's native request format with the same lifecycle policy:

```toml
[models."Qwen/Qwen3-8B"]
serving_hints_backend = "dynamo"
serving_hint_policy = "lifecycle"
```

When `tool_choice` names a function, the gateway uses its
[median wait](#per-tool-history) at admission. For example, with no waiting
parent and a 2,500 ms median, the lifecycle score is 80. The per-function
adjustment raises it to 90. A new function starts at 60. An automatic choice
uses the general lifecycle score because the model may choose a different
function or finish without a call. Explicit priority, including zero, still wins.
The worker receives a priority at admission. No TTL or post-generation renewal
is sent. Enable priority scheduling and priority radix eviction on the worker to
test the combined effect on scheduling and reuse.

The gateway maps the common fields on every Responses inference round:

| Gateway metadata | Dynamo wire field |
| --- | --- |
| `priority` | `nvext.agent_hints.priority` |
| `cache_salt` | `nvext.cache_salt` |
| `session_id` | `X-Dynamo-Session-ID` HTTP header |

Lifecycle scores remain positive (1–100); Dynamo normalizes priority for its
worker backend. Native `nvext.agent_hints.priority` overrides top-level priority,
including explicit zero. A nonempty native salt overrides the common salt. An
incoming canonical session header overrides the body session ID. The HTTP adapter
preserves authentication and other forwarded headers.

Typed native `osl`, `strict_priority` and `speculative_prefill` fields, plus unknown
`nvext` extensions, survive gateway tool rounds and compaction. The gateway does
not enable speculative prefill automatically. Caller fields are request-scoped;
send them again on external continuations.

The qualified Dynamo 1.4.1 runtime consumes priority at its router and supported
workers; worker configuration determines eviction behavior. The benchmark enables
priority radix eviction on Dynamo's SGLang worker. Session affinity is configured
separately in the router. Dynamo's documented SGLang integration does not forward
salt end to end, so `nvext.cache_salt` is not a backend isolation guarantee on that
stack. See [Dynamo upstream setup](dynamo-upstream.md).

This public Dynamo contract has no per-request KV retention TTL, renewal or release
operation. The lifecycle policy computes a wait estimate, but the Dynamo adapter
sends only supported metadata. It does not translate the vLLM retention envelope
into an invented Dynamo lease.

References: [NVIDIA request extensions](https://docs.nvidia.com/dynamo/v1.3.0/additional-resources/nvidia-request-extensions-nvext),
[session IDs](https://docs.nvidia.com/dynamo/v1.3.0/user-guides/agents/session-i-ds),
and [agentic inference](https://docs.nvidia.com/dynamo/v1.3.0/digest/agentic-inference#closing-the-gap).

The live recorder command above also accepts `--backend dynamo`. Dynamo captures
cover the same thirteen-turn mixed-tool workflow in JSON and SSE, with observed
lifecycle priorities and native hints preserved. See the [recording notes](../../crates/agentic-server-core/tests/cassettes/serving_hints/README.md).
