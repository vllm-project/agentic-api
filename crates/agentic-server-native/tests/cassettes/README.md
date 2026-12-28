# Native inference qualification

`record_native.py` owns the native/HTTP comparison scenarios. It imports the recording proxy, request helpers and
weather tool from core's `tests/cassettes/record_cassette.py`; it adds no proxy, cassette format or model mock.
Read the [shared recorder guide](../../../agentic-server-core/tests/cassettes/README.md) before changing captures.

Each JSON/SSE tools capture in `qwen3/` contains ten HTTP exchanges: reasoning generation and retrieval, stored continuation and
its input page, a client function call and its output continuation/input page, then a gateway-owned web-search
round, retrieval and input page. Search data comes from a local fixture. Both inference rounds, the Qwen parsers,
request preparation, tool dispatcher, response assembly and SQLite are real. These captures qualify the tested
vLLM profile; the existing OpenAI references remain the evidence for provider behavior.

The client tool result includes an explicit user follow-up asking for the reported temperature, with tool choice
cleared. `qwen3/client-result-only-native-json.yaml` preserves an earlier six-exchange probe ending in only the tool
result: this model produced a completed reasoning item without an assistant message. That observation does not
establish an adapter error or a successful final answer. The qualification does not promise a final text answer for
every prompt or erase that model-profile limitation.

## Reproduce on one GPU

Use the Python wheel matching the workspace's vLLM Rust pin. The runner rejects another engine revision.
It requires Linux for owned-process cleanup checks and `nvidia-smi` to resolve the selected GPU to its UUID.
The tested model is `Qwen/Qwen3-0.6B` revision `c1899de289a04d12100db370d81485cdf75e47ca`.

```bash
uv venv --python 3.12 /tmp/agentic-native-qualification
qualification_python=/tmp/agentic-native-qualification/bin/python
uv pip install --python "$qualification_python" \
  'https://wheels.vllm.ai/f2f9edcac30d128bc090a3c032e4ba125716a641/vllm-0.34.0rc1.dev1235%2Bgf2f9edcac-cp38-abi3-manylinux_2_28_x86_64.whl' \
  -r crates/agentic-server-core/tests/cassettes/recorder-requirements.txt
hf download Qwen/Qwen3-0.6B --revision c1899de289a04d12100db370d81485cdf75e47ca
cargo build --locked -p agentic-server-native -p agentic-server
"$qualification_python" scripts/tests/native-vllm-smoke.py \
  --python "$qualification_python" --gpu 6 --bin-dir target/debug \
  --model-path /path/from/hf/download/snapshots/c1899de289a04d12100db370d81485cdf75e47ca \
  --output /tmp/native-qualification-run
```

The output directory must be new. The runner starts native and HTTP modes sequentially on the selected GPU.
It uses a 4,096-token context, eager execution, two concurrent sequences, disabled prefix caching and
`gpu_memory_utilization=0.06` (about 4.8 GiB of the tested 80 GiB GPU). Check available memory first; the runner
does not stop other GPU jobs. The native recipe selects `qwen3_json` tools and `qwen3` reasoning. The Python HTTP
frontend uses its `hermes` tool parser for Qwen's JSON tool format and the `qwen3` reasoning parser.

The manifest records component versions and startup arguments. Logs and per-mode captures stay in the output
directory. Failed recordings remain `.yaml.tmp`; successful captures are promoted after scenario assertions.
The script does not copy captures into the repository automatically. Review the observed responses before replacing
`qwen3/{native,http}-{json,sse}.yaml`, and retain the corresponding manifest and lifecycle evidence.

The native lifecycle probe leaves a stream unread while a second request completes, closes it after real output,
observes engine-client abort dispatch, checks that no response was stored, and completes another request. The
engine-client debug log must show no late output for the cancelled attempt from its matching abort-dispatch line,
through the recovery request and a further one-second grace window. The lifecycle evidence names this full window.
This single-engine protocol does not acknowledge abort; dispatch and quiescence are observations, not an ack.
The probe then kills only its own recorded engine launcher during active generation,
requires a nonzero gateway exit, verifies that the owned process group stops, and checks SQLite for failed-response
persistence. A failure may terminate the HTTP connection during the gateway's bounded drain. This verifies cleanup
and absence of successful completion; it does not require a successful JSON/SSE envelope from a dead server.
The HTTP baseline also disconnects after output and observes Python engine abort dispatch, then kills its own
upstream process group during a second generation. The gateway must deliver an error event without a successful
completion or stored response. The HTTP gateway stays alive; native mode exits when its owned engine dies.
Use `--mode native --lifecycle-only` or `--mode http --lifecycle-only` to repeat these probes without regenerating
the captures. `qwen3/{native,http}-lifecycle.json` records the successful checks with the same model recipe.

This finite slow-consumer probe does **not** establish an end-to-end memory bound: the pinned upstream engine-client
output queue remains unbounded. See the [upstream dependency](../../../../docs/design/shared-responses-library.md#current-control-semantics).
The deterministic gateway lifecycle regression separately verifies exact cumulative usage over two inference rounds,
error events without retries, and capability rejection before engine submission.

To record against an already running gateway with an enabled search provider:

```bash
python crates/agentic-server-native/tests/cassettes/record_native.py \
  --gateway http://127.0.0.1:9000 --model Qwen/Qwen3-0.6B --stream --output /tmp/native-sse.yaml
```

Offline verification runs with the existing native gateway target:

```bash
cargo test --locked -p agentic-server-native --test structured_output
```

The qualification test validates typed Responses output, SSE sequence/item completion, reasoning, tool call/output
identity, retrieval, usage arithmetic and matching output kinds across native/HTTP and JSON/SSE. Both recording and
offline checks require the final answers to contain `21` from the client tool and `SAPPHIRE` from the search result.
Model wording and token counts may differ between the frontends. Existing structured-output replays and lifecycle tests continue to
exercise the real gateway with the shared token-level frontend fixture.

## Stop conditions

`stopping/http.yaml` and `stopping/native.yaml` record the same twenty JSON, SSE, and SQLite exchanges against
the Python vLLM HTTP frontend and the direct Rust frontend. Both used Qwen/Qwen2.5-0.5B-Instruct revision
`7ae557604adf67be50417f59c2c2f167def9a775`, Python vLLM 0.34.0+cpu with the Metal 0.34.0 plugin,
`generation_config = "vllm"`, the default stop limits, and greedy decoding. Run the recorder against each gateway
with its corresponding output path.

```bash
python crates/agentic-server-native/tests/cassettes/record_native.py \
  --scenario stopping --gateway http://127.0.0.1:9000 --model Qwen/Qwen2.5-0.5B-Instruct \
  --output crates/agentic-server-native/tests/cassettes/stopping/native.yaml
```

The control returns `alpha beta gamma`. The stops exercise matches crossing token boundaries and inside
tokens, the tokenizer's ID for ` beta`, delimiter inclusion, an immediate stop, and an out-of-vocabulary ID.
A streaming request with five stop strings records the HTTP 400 response before the first SSE event.
The native adapter enforces the pinned vLLM limit of 128 distinct stop IDs. The Python 0.34.0+cpu wheel
used for this comparison accepted 129 distinct IDs.
The immediate string stop and first-token ID stop each return one assistant message with empty content.
Python vLLM 0.34.0 omits the item from its own stream. Both gateway streams emit the added and done events.
Retrieval and continuation preserve the message ID and empty content for both parents. The last two
requests use `store: false` and replay the returned assistant item in the next request's `input`. The offline gateway
replay feeds the entire control text in two token batches so the real decoder has to recognize the split delimiter.

## Sampling values

`sampling/http.yaml` and `sampling/native.yaml` record the `temperature` and `top_p` each backend reports: omitted over
JSON, retrieved, omitted over SSE, with an explicit `temperature`, and with `temperature: 0`. The model, revision and
engine versions are those of the stop recordings, with `generation_config = "auto"`, so omitted values are the model's
0.7 and 0.8. The two backends differ only for `temperature: 0`, where the engine does not use `top_p`: vLLM's HTTP server
reports it as 1, and the native backend reports the resolved 0.8.

```bash
python crates/agentic-server-native/tests/cassettes/record_native.py \
  --scenario sampling --backend native --gateway http://127.0.0.1:9000 --model Qwen/Qwen2.5-0.5B-Instruct \
  --output crates/agentic-server-native/tests/cassettes/sampling/native.yaml
```

The offline replay sends the recorded requests of both files through the native gateway with the same defaults. It checks
what each backend reported and what the engine receives, which each response, stream event and stored snapshot must report.
