# Live vLLM serving-hint captures

Recorded on 2026-12-10 against [vLLM PR #38514](https://github.com/vllm-project/vllm/pull/38514),
head `1d73d5fae37d0b126365d1712760407f6f23d809`, with the Responses ingress extension.
The engine's retention allocator is unchanged. The gateway uses `vllm_kv_hints`
and the lifecycle policy.

| Client mode | Client turns | Inference rounds | Child agents | Completed child function calls |
| --- | ---: | ---: | ---: | ---: |
| JSON | 13 | 27 | 2 | 12 |
| SSE | 13 | 26 | 2 | 12 |

Each workflow executes web search (Keenable), keyword file search over an uploaded
fixture, sandboxed Eryx Python, client-owned shell commands with exit codes 0 and 7,
and two child agents making six sequential function calls each. The JSON root also
attempted one child-only call; its denial is preserved and excluded from completed
child calls. Both workflows finish with a final synthesis.

The recorder validates nonempty web sources, the retrieved document's codeword,
Python stdout `140`, actual shell results, sequential call/result pairs, the stored
response chain, unchanged salt/session metadata, changing retention priorities
within 1–100, and TTLs within 1–60 seconds. Client waits are 0.5–3 seconds.

Four YAML files contain **79 HTTP exchanges**: two capture boundaries for each
workflow, not 79 client turns. `*-gateway.yaml` captures client Responses calls;
`*-upstream.yaml` captures inference. Each hinted inference includes the actual
`vllm.set_priority` envelope. Observed retention priorities span 50–96; scheduling
priorities use the opposite sign. Tool-free inference uses zero and no retention
hint. Raw provenance and logs stay in the recorder's temporary directory.

The Rust replay exercises the captured inference rounds and verifies metadata and
history projection. It does not reproduce wall-clock timing or rerun external
tools; the live recorder performs those checks. Captures prove forwarding and
acceptance, while the [benchmark report](../../../../../docs/guides/serving-hints-benchmark.md)
measures cache behavior under pressure.

Runtime: Qwen/Qwen3-8B revision `b968826d9c46dd6066d109eabc6255188de91218`, A800 80 GB,
Python 3.13.13, Torch 2.14.0+cu132, context 8,192, 1,025 16-token blocks including the
reserved null block, prefix caching, priority scheduling, eager execution, Hermes
tools and Qwen3 reasoning parsers, thinking disabled.

```bash
.venv-recorder/bin/python scripts/validate-cassettes.py \
  crates/agentic-server-core/tests/cassettes/serving_hints
cargo test -p agentic-server-core --test serving_hints_cassette_test
```

See [serving hints](../../../../../docs/guides/serving-hints.md#live-cassette-recording)
for the recording command. The recorder verifies the binary hash before and after
capture and only installs fully validated workflows.

## Dynamo captures

The four `dynamo-mixed-tools-*` files were recorded against Dynamo 1.4.1 with its
SGLang 0.5.16 worker and the same Qwen3-8B model. Both JSON and SSE workflows have
13 client turns, 25 inference rounds, two child agents and twelve completed child
function calls: 76 captured HTTP exchanges across both recording boundaries.
They execute web search, file search, Python, client shell commands and child-agent
function calls. Live validation checks actual tool outputs and changing lifecycle
priorities (50–96), while Rust replay checks native `nvext` metadata, session headers
and full input history. Dynamo captures do not contain a KV retention TTL lease.

Use `--backend dynamo --scenario mixed-tools` with the shared recorder. These
captures were made before splitting the provider branches and are retained without
hand-editing. The Dynamo adapter and lifecycle policy are unchanged by the split.
