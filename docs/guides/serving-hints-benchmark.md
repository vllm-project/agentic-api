# vLLM lifecycle-retention benchmark

On a controlled multi-agent tool workload, lifecycle hints increased resumed-request
cache reuse from **29.59% to 67.83%** and reduced median gateway TTFT from
**1,743.5 ms to 1,317.2 ms (24.45%)**. All eight workflows completed.

The tested engine is [vLLM PR #38514](https://github.com/vllm-project/vllm/pull/38514)
at `1d73d5fae37d0b126365d1712760407f6f23d809`, with a small Responses ingress extension.
The extension reuses Chat Completions envelope validation and forwards `kv_hints`
through each Responses generation round. The PR's retention allocator is unchanged.
These results therefore require that Responses extension; they do not establish
Responses support on the unmodified PR or a released vLLM version.

## Workload and comparison

`scripts/benchmark-agent-lifecycle.py` executes a complete gateway workflow: a root
agent starts two child agents, each performs six sequential client function calls,
and the root produces a final synthesis. Each workflow has eight client Responses
turns. Stored continuations preserve real tool-dispatch/result observations.
Client tool waits grow from 0.5 to 3 seconds across the six stages.

Four repetitions alternate baseline/hinted order. The cache is cleared before
each arm. Both arms use the same instructions, 200-word reference prefix, per-user
cache salt and session-identity rules. During each tool wait, eight unrelated
900-word requests compete for cache at concurrency two. These pressure requests
have priority zero and distinct prefixes.

- **Baseline:** explicit scheduling priority zero; no generated retention envelope.
- **Lifecycle:** the gateway derives priority 1–100 and TTL from observed waits,
  sends `vllm.set_priority`, and maps the score to negative scheduling priority.

The comparison measures the combined gateway policy. TTFT changes include
scheduling effects; they are not an isolated measurement of cache eviction alone.
This is a **controlled synthetic agent workflow, not AgentX trace replay**.

## Results

Metrics cover the 28 resumed client responses per arm, including final synthesis.
Cache hit rate is `sum(cached_tokens) / sum(input_tokens)` from actual upstream usage,
which can aggregate multiple internal inference rounds. TTFT measures the first
nonempty generated SSE delta at the gateway client, ignoring lifecycle events.

| Metric | Without hints | Lifecycle hints |
| --- | ---: | ---: |
| Resumed responses | 28 | 28 |
| Input tokens | 197,408 | 197,408 |
| Cached input tokens | 58,416 | 133,904 |
| Token cache hit rate | 29.59% | 67.83% |
| TTFT p50 | 1,743.5 ms | 1,317.2 ms |
| TTFT p95 | 2,610.7 ms | 2,334.6 ms |
| Output tokens | 2,132 | 2,132 |
| Whole-workflow duration p50 | 35,322.6 ms | 33,957.8 ms |
| Competing requests | 192 | 192 |
| Competing-request TTFT p50 | 858.3 ms | 857.3 ms |
| Competing-request cache hit rate | 0% | 0% |

Cache reuse improved by **38.24 percentage points**. All eight workflows completed
the twelve required child calls, and input/output token totals matched across arms.
Observed retention priorities were 50, 80, 81, 82, 86, 88, 90, 93, 94 and 95;
zero was reserved for baseline or tool-free rounds. The competing workload verifies
continued service under pressure but does not establish fairness between multiple
sessions that all need reusable prefixes. Results depend on workload, concurrency,
cache capacity and retention expiry; they are not a general performance guarantee.
The host also ran CPU builds/tests during part of the measurement; this was not a
CPU-isolated latency experiment.

## Reproduction

Recorded on 2026-12-10:

- GPU: one NVIDIA A800 80 GB, tensor parallelism 1.
- Model: `Qwen/Qwen3-8B`, revision `b968826d9c46dd6066d109eabc6255188de91218`.
- Engine: PR #38514 head above, plus Responses ingress; Python 3.13.13,
  Torch 2.14.0+cu132, matching precompiled base `d1a4c11024fe8b8e31ded5d406810cf6436745e8`.
- Context: 8,192 tokens; 1,025 blocks of 16 tokens, including the reserved null
  block (16,384 usable KV slots); at most eight running requests.
- Eager execution, FlashAttention, Hermes tool parser, Qwen3 reasoning parser,
  thinking disabled. Prefix caching and priority scheduling enabled.
- Gateway build SHA-256: `ec64e82044774a05916c3582f54d5cfcf751e4f02998f0db78e56e1e9391213c`.
- Gateway/benchmark base: [Agentic API PR #669](https://github.com/vllm-project/agentic-api/pull/669),
  `ada491d5060ac3c3cc2383faf9ce1a27b30b71ed`, with lifecycle and KV-hints support.

Configure the gateway as described in [serving hints](serving-hints.md). Run the
engine with `VLLM_SERVER_DEV_MODE=1` to enable the dedicated test cache-reset endpoint:

```bash
vllm serve Qwen/Qwen3-8B \
  --revision b968826d9c46dd6066d109eabc6255188de91218 \
  --host 127.0.0.1 --port 30008 --dtype bfloat16 \
  --max-model-len 8192 --max-num-seqs 8 --max-num-batched-tokens 8192 \
  --block-size 16 --num-gpu-blocks-override 1025 --gpu-memory-utilization 0.5 \
  --enable-prefix-caching --scheduling-policy priority \
  --enable-auto-tool-choice --tool-call-parser hermes --reasoning-parser qwen3 \
  --default-chat-template-kwargs '{"enable_thinking":false}' --enforce-eager

python scripts/benchmark-agent-lifecycle.py \
  --gateway-url http://127.0.0.1:9011 --gateway-config /path/to/config.toml \
  --gateway-log /path/to/gateway.log --backend vllm --model Qwen/Qwen3-8B \
  --provider-version 'PR38514 1d73d5fae + Responses ingress' \
  --priority-forwarding verified --repetitions 4 \
  --prefix-words 200 --pressure-prefix-words 900 \
  --pressure-requests 8 --pressure-concurrency 2 --tool-delay 0.5 \
  --reset-url http://127.0.0.1:30008/reset_prefix_cache --allow-cache-flush \
  --output /tmp/vllm-lifecycle-results
```

The script requires PyYAML for the shared scenario module. Each run writes its
manifest, per-request usage/timings, completed workflows and summary into a new
artifact directory. This run's artifacts are `/tmp/agentic-lifecycle-vllm-pr38514-pressure`
on the benchmark host. Raw artifacts are not checked into the repository.

## AgentX replay

The separate `scripts/benchmark-inference-backends.py --cache-hints` mode reuses
AgentX 1.0.14's loader, scheduling and metrics through HTTP `/v1/responses`, with
`store:false` and full reconstructed history. The optional endpoint plugin is in
`scripts/agentx_cache_hints`; its README covers installation and tool-item mapping.

The pinned WEKA corpus preserves traffic shape through synthetic content. Its
legacy format lacks tool annotations; `--legacy-tool-overlay` explicitly maps
synthetic call/result pairs without claiming original tool semantics. This replay
does not execute the original tools. Full history preserves tool items but cannot
supply observed cross-request tool durations to a stateless gateway.

### Recorded AgentX replay

The 2026-12-10 rerun used AgentX 1.0.14 and the pinned
[`semianalysisai/cc-traces-weka-062126-256k`](https://huggingface.co/datasets/semianalysisai/cc-traces-weka-062126-256k/tree/8fecd2fc56694469f758f0afbbb6335ad3043740)
corpus. The `traces.jsonl` SHA-256 is
`e39cd2ff3eba21d4a3664be51da743ac3d2149a1933898cafc7bfeac8147eeef`.
Seven complete traces, containing 157 source requests, met the 61,440-token filter
out of 393 source traces. Two concurrent replay lanes ran for 900 profiling seconds
per arm, baseline first, with snapshot warmup and first-turn prefix cache busting.
This local-corpus replay is a custom comparison, not an official AgentX submission.

The same patched PR #38514 engine used context 65,536 and 8,193 blocks of 16 tokens
(131,072 usable KV slots), with YaRN factor 2, original context 32,768 and rope theta
1,000,000. Other parser/model settings match the workflow benchmark. The cache was
cleared before each arm. The gateway included commit `9e5a1f49`; no local builds or
tests overlapped either profiling window. Neither arm logged event-loop stalls.
The shared host was not CPU-isolated.

**Both arms completed with full cache accounting and partial TTFT coverage.** Each
had one nine-token request that stopped inside an automatic tool-call header,
producing no content delta. Raw HTTP/SSE records verified `response.incomplete`,
reason `max_output_tokens`, valid cache usage and nine decoded tokens. These
responses count toward cache totals and have no TTFT sample. The report labels
both arms `partial_ttft` and preserves AgentX's original empty-response errors.
No other profiling requests failed or were excluded from cache accounting.

| Metric | Without hints | Lifecycle hints |
| --- | ---: | ---: |
| Verified profiling requests | 86 | 89 |
| TTFT samples | 85 | 88 |
| Verified empty length-limited responses | 1 | 1 |
| Other profiling failures | 0 | 0 |
| Cached / input tokens | 2,943,968 / 3,298,221 | 3,090,384 / 3,446,151 |
| Token cache hit rate | 89.26% | 89.68% |
| TTFT p50 | 484.6 ms | 426.9 ms |
| TTFT p95 | 3,672.9 ms | 3,570.7 ms |
| Server-decoded output tokens | 27,558 | 28,512 |
| Client-tokenized output-length mismatches | 26 | 27 |

All 175 profiling responses decoded exactly their requested output-token budgets.
Client-tokenized lengths can differ because tool framing and hidden tokens are not
visible content; these warnings do not establish reduced engine decode work.
The corpus, sampling settings and requested token budgets were unchanged.

#### Matched source requests

Time-bounded replay completed different request mixes. Intersecting the exported
records by `(source_trace_id, conversation_id, source_outer_idx, source_inner_idx,
source_kind)` yields 86 unique source requests in each arm, with no repeated keys.
The hinted run's other three requests had 146,464 cached tokens out of 147,987
input tokens, accounting for the apparent aggregate cache-rate increase.

| Matched-request metric | Without hints | Lifecycle hints |
| --- | ---: | ---: |
| Requests / TTFT samples | 86 / 85 | 86 / 85 |
| Cached / input tokens | 2,943,968 / 3,298,221 | 2,943,920 / 3,298,164 |
| Token cache hit rate | 89.25927% | 89.25936% |
| TTFT p50 | 484.6 ms | 454.0 ms |
| Server-decoded output tokens | 27,558 | 27,558 |

**This replay shows no material cache-hit improvement on matched requests.** The
single pair does not establish a repeatable TTFT improvement. The full-workflow
gain reported earlier must not be presented as an AgentX result.

With `store:false`, the gateway observed no cross-request tool-wait samples in this
replay: treatment used priority 50 and a 20-second TTL, derived from the initial
wait estimate. Reconstructed tool items exercise protocol mapping, while the stored
workflow benchmark exercises changing priorities from actual tool waits.

#### Earlier exploratory run

An earlier run completed 81/78 content-bearing requests, with one empty-response
error per arm. Its successful-request cache rates were 88.61%/87.85%, and TTFT p50
was 469.2/477.7 ms. Builds and tests overlapped that replay and event-loop stalls
were logged. Those artifacts retain their failed qualification status; they are
not a clean performance comparison.

#### Reproduction

Start the engine with the context/cache settings above and the gateway's lifecycle
configuration, then run:

```bash
.venv-agentx/bin/python scripts/benchmark-inference-backends.py \
  --agentx .venv-agentx/bin/agentx --http-url http://127.0.0.1:9011 \
  --http-description 'PR38514 1d73d5fae + Responses ingress; Qwen3-8B; 64K context; 131072 KV slots; YaRN 2' \
  --model Qwen/Qwen3-8B --tokenizer /path/to/pinned/Qwen3-8B \
  --traces-jsonl /path/to/traces.jsonl --dataset-entries 393 \
  --max-context-length 61440 --concurrency 2 --duration 900 \
  --warmup-per-lane 1 --seed 42 --repetitions 1 --first baseline \
  --cache-hints --legacy-tool-overlay --allow-cache-flush \
  --reset-url http://127.0.0.1:30008/reset_prefix_cache \
  --output /tmp/agentx-vllm-results
```

Cache comparisons export raw request/response records. The runner accepts an empty
length-limited response into cache accounting only with verified raw terminal
usage and an output-token count equal to the requested budget. It never invents a
TTFT. Missing evidence, other request errors, cancellation and context overflow
remain failures. Original AgentX metrics and errors stay in the report.

The rerun's raw records, reset acknowledgements, payload audits and per-request
cache records are under `/tmp/agentic-agentx-vllm-pr38514-rerun` on the benchmark
host. `audit-summary.md` contains the matched-request and decode-budget audit;
the audit script is `/tmp/agentic-cache-retention-upstream/audit-agentx-rerun.py`.
The earlier artifacts remain under `/tmp/agentic-agentx-vllm-pr38514`.
