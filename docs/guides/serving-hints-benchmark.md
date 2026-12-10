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

### Running a comparison

Use the pinned
[`semianalysisai/cc-traces-weka-062126-256k`](https://huggingface.co/datasets/semianalysisai/cc-traces-weka-062126-256k/tree/8fecd2fc56694469f758f0afbbb6335ad3043740)
corpus. The `traces.jsonl` SHA-256 is
`e39cd2ff3eba21d4a3664be51da743ac3d2149a1933898cafc7bfeac8147eeef`.
The runner filters whole traces by the context limit and records the selected
corpus and settings in its manifest. Local-corpus runs are custom comparisons,
not official AgentX submissions.

For this example, configure the compatible vLLM engine described above with
context 65,536 and 8,193 blocks of 16 tokens (131,072 usable KV slots), with YaRN
factor 2, original context 32,768 and rope theta 1,000,000. Enable the gateway's
lifecycle policy. Use a dedicated engine: `--allow-cache-flush` authorizes clearing
its prefix cache before each arm.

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

The report includes server-reported cache usage, TTFT, request/error counts and
output-length diagnostics. Inspect completed request mixes and timing coverage
before comparing arms. Artifacts are written to the selected output directory.
