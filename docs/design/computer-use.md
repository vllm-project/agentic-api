# Computer use

`{"type":"computer"}` declares a client-executed tool. The gateway returns a typed `computer_call` whose ordered
`actions` the client performs on its own screen, then the client submits `computer_call_output` with a
`computer_screenshot` and the same `call_id`. The gateway never operates a screen: declaring the tool does not let it
run UI actions. `tool_choice: {"type":"computer"}` and an `allowed_tools` entry `{"type":"computer"}` are supported.

## Wire shape

The shapes follow the `OpenAI` reference recordings in `tests/cassettes/computer` (`gpt-6.2-sol`).

- A `computer_call` carries `id` (`cu_` prefix), `call_id`, `status`, and `actions`. The first call often holds a
  single `screenshot` action. Pointer actions may carry `keys`, which the provider sends as an explicit `null` on
  clicks; it is kept as sent. A call cut off by `max_output_tokens` has `status: incomplete` and no `actions`. Such a
  call stays in the stored response, but a continuation leaves it out: it asks for nothing, so the next turn needs no
  output for it. When the upstream cuts a response off inside its last item, a `computer` function call, the call is
  restored this way. vLLM reports its arguments as partial text in a stream and as `{}` in a blocking response.
- The gateway never adds `pending_safety_checks`. A provider that reports them has them preserved, and a client's
  `acknowledged_safety_checks` on the output is preserved.
- The nine actions are `click`, `double_click`, `drag`, `keypress`, `move`, `screenshot`, `scroll`, `type`, and
  `wait`. Any other action type is rejected on input, as the provider rejects it.
- A `computer_call_output` carries `id` (`cuo_` prefix) and `output`, a `computer_screenshot` with exactly one of
  `image_url` and `file_id` and an optional `detail`. The provider also accepts an `input_image` part there; its tag
  is kept as sent.

## Inference

The declaration is normalized to one strict function, `computer`, whose arguments are `{"actions": [...]}` with a
schema for each action. Strict mode requires every property, so a pointer action's `keys` is a required nullable array,
described as null for an ordinary action: with a bare "modifier keys" description, Qwen3.6 sent `["shift"]` on plain
clicks, which a browser client would perform as shift-clicks.
The function is strict because vLLM constrains a forced `computer` choice only for a strict function: without it, Qwen3.6
answered a forced choice with invented argument shapes. Under `tool_choice: auto` vLLM does not constrain the arguments,
and Qwen3.6 usually writes a point as `"x": [x, y]` with no `y`; restoration splits that one form into `x` and `y`. Any
other argument shape that is not a valid action batch fails the response, except in a call cut off as described
above.

The model's call is restored to a typed `computer_call` at the one public output point, for blocking
responses, the final streamed response, and stored history; a finished model call whose arguments are not a valid
action batch fails the response instead of reaching the client as a `function_call`.

Stored `computer_call` and `computer_call_output` items stay in history in their public shape. At the model-facing
lowering point a call becomes a `computer` function call, and an output becomes a `function_call_output` whose one
content part is the screenshot as `input_image`. A screenshot given by `file_id` is resolved from the gateway file
store before inference, as message images are; history keeps the reference.

## Streaming

The provider streams a computer call as `response.output_item.added` with the call's `id`, `call_id`, and
`status: in_progress` but no `actions`, followed by `response.output_item.done` with the complete batch; there are no
delta events. The gateway buffers the model's argument deltas and emits the same two events over SSE and WebSocket; the
second has no `actions` when the call was cut off. A native upstream `computer_call` is assembled through the same
ingestion path and passed through.

## Listings

`input_items` and conversation items list a `computer_call_output` without its `image_url` unless the request
includes `computer_call_output.output.image_url`, as the provider does. The selection is presentation only: stored
history keeps the screenshot, and continuation sends it to the model.

## Validation

| Input | Result |
|---|---|
| A replayed `computer_call` without `actions`, or with the legacy single `action` | 400, `param: input`: ``Computer call input must include exactly one of `action` or `actions`.`` |
| A screenshot with neither or both of `image_url` and `file_id` | 400, `param: input[i].output`, `code: missing_mutually_exclusive_parameters` |
| An action type outside the nine | 400 (request parsing) |
| `computer` or computer items in a `multi_agent` request | 400: no multi-agent reference recording covers computer use |
| Computer items on the split-execution (llm-d) path | rejected: their lowering needs the in-process executor |
| A `computer_call_output` submitted while the request declares no computer tool | 400, `param: input`: `You provided computer_output, but the "computer" tool is not enabled.` |
| `tool_choice: {"type":"computer"}` (or an `allowed_tools` computer entry) without a declared computer tool | 400 |
| A computer call without `actions` or a screenshot without one source added through the Conversations API | 400, `param: items` / `items[i].output`, so a stored conversation always replays |

The legacy `computer_use_preview` tool remains unsupported.

## Recordings

`record_computer_cassettes.sh` records the same scripted scenarios against `OpenAI` and the gateway: the task loop to
a final answer (JSON, SSE and WebSocket), `tool_choice` and `allowed_tools`, a `store: false` replay, a call sent
back by `item_reference`, a screenshot submitted by `file_id`, and the rejections above. The `allowed_tools` and
`item_reference` legs are `OpenAI`-only evidence (see the gaps below). No browser runs while recording: the client's
screenshots are fixed
renders of `computer/inputs/catalog.html` (rebuilt with `computer/inputs/render.sh`), chosen from the model's actual
actions by a simulated three-state screen. Requests and responses are captured live.

## Model capability

The wire path is the same for every upstream; how far a task gets depends on the model. In unrecorded live runs, a
Playwright client operated real Wikipedia pages through the gateway:

- With `OpenAI` `gpt-6.2-sol` upstream, a multi-step task (search, open "List of tallest buildings", scroll, read
  rank 3) finished correctly in 5 responses, against 6 when the same client called `OpenAI` directly.
- With `Qwen/Qwen3.6-35B-A3B-FP8` on vLLM, a single search task finished, but the multi-step task failed in 7
  attempts: rounds of passive `wait` actions, a reasoning loop that reached the output-token limit, and arguments
  outside the schema under `tool_choice: auto`. Forcing `computer` on the first turn kept it from answering from
  memory without looking at the screen.

## Known gaps and not included

- A finished model call whose arguments are not a valid action batch fails a blocking response with 422 and a stream
  with an `error` event, as an invalid shell call does; the turn is lost rather than retried. When the arguments stop
  early in a call that is not the last item of an incomplete response, the stream shows the call as cut off before
  that `error`. So does a stream whose call is cut off while a steering request is pending: the gateway stops reading
  before the upstream reports the cut.
- A `computer_use_preview` declaration is ignored like any unknown tool type, where the provider rejects it with 400.
- On a `previous_response_id` continuation, an output whose `call_id` matches no call is rejected with the gateway's
  existing wording (`No tool call found for function call output with call_id ...`); the provider instead reports the
  unanswered call. With `store: false` and replayed history, an orphan output is forwarded, as function and shell
  outputs are.
- With `parallel_tool_calls: false`, a model that still returns two computer calls in one response (Qwen3.6 sometimes
  does) has both forwarded, as two function calls are; the provider returns one call per turn, so a client that
  answers only the first is refused on its next request. Enforcing `parallel_tool_calls: false` for every client tool
  call, in blocking and streamed responses alike, is tracked in #673.
- An action type outside the nine, or an action missing a required field, fails request parsing with a generic message
  and no `param`; the provider names the field.
- When the upstream ends a turn with `response.failed`, the terminal event's `response.output` carries the
  model-facing `function_call` named `computer`, as it does for shell.
- When an upstream marks a cut-off function call itself `incomplete`, a blocking response returns `incomplete` without
  the call, as for every function tool; a stream returns the `computer_call`.
- The gateway accepts no `item_reference` input for any item type, and the vLLM upstream does not honour an
  `allowed_tools` selector even when it names the lowered `computer` function (Qwen3.6 answers with raw tool-call
  text); `tool_choice: required` and a forced `computer` choice are honoured. Those two legs are `OpenAI`-only
  evidence; the gateway's `allowed_tools` lowering is covered by an executor test.

Gateway execution of computer actions (an operator-configured remote browser, approval through safety checks, and
domain policy) is designed separately and is not part of this tool.
