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

The `scripts/benchmark-inference-backends.py --cache-hints` mode uses AgentX
1.0.14's loader and dependency scheduler with **stored Responses continuations**
by default. Install the plugin in `scripts/agentx_cache_hints`.

The first request supplies the reconstructed initial context with `store:true`.
Each subsequent request uses the live `previous_response_id` and submits a
`function_call_output` for the actual pending call. AgentX retains each agent
stream's response ID and output independently, including subagents. The gateway
rehydrates its history and pending tool wait before computing the next hints.

The model produces a completed `recorded_tool` function call before AgentX's
existing end-to-start delay begins. No original tool executes. Other sessions
continue while that session waits; the next scheduled input supplies its simulated
output. The gateway measures the elapsed wait, without receiving the future delay
in advance. Dependencies and recorded delays remain owned by AgentX; this mode
adds no second sleep. Subagents remain externally orchestrated AgentX streams,
not gateway-spawned agents.

This is a **trace-derived lifecycle workload**. The legacy corpus omits original
tool annotations, so `--legacy-tool-overlay` explicitly authorizes treating its
continuations as simulated tool outputs. The mode starts at the beginning of each
trajectory, retains live assistant outputs, allows EOS, and raises decode limits
to at least `--min-output-tokens` (default 64), including warmup, so a complete call can be produced.
Calls use a strict empty-argument schema; final turns emit a constrained
`{"done":true}` marker instead of an unbounded answer to the synthetic text.
Prompt lengths and prefix structure can therefore differ from strict trace replay;
server usage is authoritative. Failed or truncated continuations fail the run.

Cache-hints profiling preserves idle gaps by default. AgentX's usual
10-second system-idle and 300-second per-trace idle shortcuts could shorten the
tool waits being measured, so the runner sets both caps to the subprocess wall
limit, beyond any usable idle interval. Use `--idle-gap-cap SECONDS` to explicitly
shorten globally idle gaps
for integration checks. The selected timing policy is recorded in the manifest.

To study controlled tool delays on trace-derived contexts, add
`--simulated-tool-waits 2 5 10 20`. The plugin deterministically assigns synthetic
tool categories and minimum waits to continuations, using the same assignments
in both arms. Longer trace gaps and dependency waits are preserved. Categories
label simulated `recorded_tool` calls; no original tool executes. Future wait
durations are kept in benchmark artifacts and are not supplied to the gateway.
Actual call IDs and timestamps are recorded in `tool-timing-*.jsonl` for validating
the observed waits. AgentX's accelerated warmup and first profiling handoff must
be examined separately; ordinary profiling continuations use the scheduled minima.
This option cannot be combined with stateless replay or idle-gap shortening.
The report validates matching live call IDs and observed minimum waits; missing
timing evidence or shortened profiling waits fail the comparison.

Use `--stateless-replay` for the previous `store:false` full-history mode. That
mode preserves reconstructed histories and trace decode budgets but does not
restore observed tool waits across requests.

`--compact-threshold 24000` enables the gateway's existing automatic compaction
on every stored replay request. Keep the threshold and model settings identical
between arms. `--max-context-length` filters the source trace's recorded peak;
it does not configure the engine. For compaction experiments, increase that source
filter to admit growing histories and select whole traces whose initial contexts,
context resets, and individual input additions fit the engine with headroom.
Compaction's summary call must itself fit the model window. Server usage includes
summary inference, and client latency includes any compaction before the answer.

`--transport http websocket` runs both HTTP/SSE and persistent Responses
WebSockets against the same gateway, with baseline/hints arms for each. WebSockets
reuse a connection per agent stream and submit `response.create` messages. Both
transports use the same Responses parsing and first-token callback. The exported
event records normalize WebSocket JSON frames into AgentX's event container;
the manifest identifies the actual transport.

For a direct vLLM gateway, use `--native-url` instead of `--http-url` and a
`--reset-command` that restarts the dedicated native gateway and waits for readiness.
Do not configure an HTTP inference proxy for this comparison. The direct adapter
forwards generated KV-retention envelopes through the typed EngineCore request.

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
  --chat-template-kwargs '{"enable_thinking":false}' \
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

### Remote models

The model, tokenizer, gateway origin, concurrency, run duration, compaction
threshold, output budget, and timeouts are configurable. For a DeepSeek deployment,
use its served model ID and matching tokenizer. The URL is the **agentic-api gateway**,
which connects to your inference engine. Use `--http-url` for an HTTP-backed gateway
or `--native-url` for a gateway that owns a native vLLM engine.

For example, after setting `BENCHMARK_TOKEN` in your environment:

```bash
.venv-agentx/bin/python scripts/benchmark-inference-backends.py \
  --agentx .venv-agentx/bin/agentx \
  --http-url https://gateway.example \
  --http-description 'Record engine revision, model revision, template, context window, and KV capacity' \
  --model YOUR_SERVED_MODEL --tokenizer /path/to/matching/tokenizer \
  --api-key-env BENCHMARK_TOKEN \
  --traces-jsonl /path/to/traces.jsonl --max-context-length 262144 \
  --compact-threshold 24000 --min-output-tokens 2048 \
  --concurrency 2 4 --duration 900 --repetitions 2 \
  --transport http websocket --request-timeout 600 --wall-timeout 7200 \
  --cache-hints --legacy-tool-overlay --allow-cache-flush \
  --reset-command /path/to/reset-dedicated-engine \
  --reset-timeout 1800 --output /tmp/agentx-deepseek-results
```

These context and output budgets are examples; choose them for the deployed model.
Sampling is configurable with `--temperature` and `--top-p` (defaults: 0, 1).
HTTP-backed gateways also accept the optional `--presence-penalty` extension;
native gateways configure that penalty in the model's `generation_config.json`.
Use the model's appropriate settings and keep them identical
between arms. Configure suitable generation defaults in the engine for compaction
summaries, whose sampling and output limits are separate from replay requests.
The output setting is a minimum, not a cap on larger recorded budgets. Select suitable
whole traces with repeated `--trace-id` options when their initial prompts or input
bursts would exceed the engine window. Compaction cannot make an oversized initial
summary request fit. A reasoning model may require more output tokens to complete
the forced call or final marker. No template-specific thinking setting is assumed;
HTTP-backed gateways accept explicit `--chat-template-kwargs`, while native gateways
configure the template in `model.config`. The engine needs compatible tool parsing,
strict function calling, and JSON-schema generation. DeepSeek is not yet qualified
by this benchmark's local validation.

Omit `--api-key-env` for an unauthenticated gateway. The named variable supplies
Bearer authentication to readiness/model probes and both replay transports; its
value is not written to the manifest or command line. The reset command runs locally
without a shell, must finish resetting the remote engine and waiting for readiness
before exiting, and owns any reset-service authentication. Use an executable wrapper
for commands requiring their own options. Both arms must use the same dedicated
engine and cache capacity, with lifecycle policy and upstream retention support enabled.

Start with `--dry-run` to inspect the manifest without contacting the server or
clearing its cache, then use `--smoke --duration 120` in a new output directory to
validate the integration. Request errors, missing cache usage, and incomplete live
continuations fail the run. Smoke results are for validation; use longer repeated
runs and inspect completed trace mixes before drawing performance conclusions.

## Dynamo lifecycle comparison

The same controlled workflow was also measured on **Dynamo 1.4.1 with its SGLang
0.5.16 worker**, using its native priority mapping. This measurement predates the
branch split; the split preserves that Dynamo policy and adapter. It is a synthetic
workflow result, not an AgentX result, and does not exercise a Dynamo TTL API.

| Metric | Without hints | Lifecycle priority |
| --- | ---: | ---: |
| Resumed responses | 28 | 28 |
| Input tokens | 174,412 | 174,412 |
| Cached input tokens | 63,029 | 96,216 |
| Token cache hit rate | 36.14% | 55.17% |
| TTFT p50 | 1,657.9 ms | 1,474.4 ms |
| TTFT p95 | 3,096.5 ms | 2,915.6 ms |
| Output tokens | 2,048 | 2,264 |
| Whole-workflow duration p50 | 30,383.7 ms | 30,389.3 ms |
| Competing requests | 192 | 192 |
| Competing-request TTFT p50 | 861.4 ms | 859.6 ms |

Cache reuse increased **19.03 percentage points**, and median gateway TTFT fell
**11.1%**. All eight workflows completed the twelve required child probes and final
synthesis. Input counts match, but generated output counts differ; decode work was
not identical. The competing requests reused about 0.12% of input tokens in both
arms. This does not establish fairness for other cache-dependent sessions.

The engine used Qwen/Qwen3-8B revision `b968826d9c46dd6066d109eabc6255188de91218`
on an A800 80 GB, context 8,192, 16,384 KV slots, at most eight requests, priority
scheduling, priority radix eviction, CUDA graphs and cache reporting. Thinking was
disabled. Compare policies within each engine; the vLLM runtime uses eager execution.

- Runtime image: `nvcr.io/nvidia/ai-dynamo/sglang-runtime@sha256:63823227a8a9852fccfc450a05368c5f603629cb231c7d57106548c1c3c07e5a`.
- Gateway binary SHA-256: `7d3873a6be4ca6014ca4fd11cfe745d2f3a2c1f14b7e35b39b8ac3c069f99527`.
- Raw results: `/tmp/agentic-lifecycle-dynamo-pressure` on the benchmark host.
- Priorities observed: 0, 50, 85–93 and 95. No TTL update was sent.

The cache was cleared before each arm through native worker administration. The
benchmark accepts `--backend dynamo` and `--reset-command` with an argument vector
for `scripts/dynamo-clear-cache.py` running in the worker's runtime and discovery
namespace. It verifies successful replies from every discovered worker. Keep the
same workload flags as the vLLM command above and use a dedicated benchmark engine.

A lighter-pressure pilot with 200-word competing prefixes had **69.30% cache reuse
in both arms**. Four repetitions of one pressure scenario do not establish a
universally useful priority policy.
