# Computer use

`{"type":"computer"}` declares a client-executed tool. The gateway returns a typed `computer_call` whose ordered
`actions` the client performs on its own screen, then the client submits `computer_call_output` with a
`computer_screenshot` and the same `call_id`. Declaring the tool alone does not let the gateway run UI actions.
`tool_choice: {"type":"computer"}` and an `allowed_tools` entry `{"type":"computer"}` are supported.

`{"type":"computer","execution":"server"}`, this gateway's extension, asks the gateway to run the actions itself in a
browser its operator configured; see [Gateway execution](#gateway-execution).

## Wire shape

The shapes follow the `OpenAI` reference recordings in `tests/cassettes/computer` (`gpt-6.2-sol`).

- A `computer_call` carries `id` (`cu_` prefix), `call_id`, `status`, and `actions`. The first call often holds a
  single `screenshot` action. Pointer actions may carry `keys`, which the provider sends as an explicit `null` on
  clicks; it is kept as sent. A call cut off by `max_output_tokens` has `status: incomplete` and no `actions`.
- The gateway never adds `pending_safety_checks`. A provider that reports them has them preserved, and a client's
  `acknowledged_safety_checks` on the output is preserved.
- The nine actions are `click`, `double_click`, `drag`, `keypress`, `move`, `screenshot`, `scroll`, `type`, and
  `wait`. Any other action type is rejected on input, as the provider rejects it.
- A client's `computer_call_output` carries `id` (`cuo_` prefix) and `output`, a `computer_screenshot` with exactly
  one of `image_url` and `file_id` and an optional `detail`. The provider also accepts an `input_image` part there;
  its tag is kept as sent.

## Inference

The declaration is normalized to one strict function, `computer`, whose arguments are `{"actions": [...]}` with a
schema for each action. Strict mode requires every property, so a pointer action's `keys` is a required nullable array,
described as null for an ordinary action: with a bare "modifier keys" description, Qwen3.6 sent `["shift"]` on plain
clicks, which a browser client would perform as shift-clicks.
The function is strict because vLLM constrains a forced `computer` choice only for a strict function: without it, Qwen3.6
answered a forced choice with invented argument shapes. Under `tool_choice: auto` vLLM does not constrain the arguments,
and Qwen3.6 usually writes a point as `"x": [x, y]` with no `y`; restoration splits that one form into `x` and `y`. Any
other argument shape that is not a valid action batch fails the response.

The model's call is restored to a typed `computer_call` at the one public output point, for blocking
responses, the final streamed response, and stored history; a model call whose arguments are not a valid action batch
fails the response instead of reaching the client as a `function_call`.

Stored `computer_call` and `computer_call_output` items stay in history in their public shape. At the model-facing
lowering point a call becomes a `computer` function call, and an output becomes a `function_call_output` whose one
content part is the screenshot as `input_image`. A screenshot given by `file_id` is resolved from the gateway file
store before inference, as message images are; history keeps the reference. The model-facing output carries no `id`:
`OpenAI` accepts only `fc`-prefixed ids on a `function_call_output`. vLLM fails with an empty HTTP 500 on one that has
an `id`, a `status` and a content array together (probed December 2026), so a model-facing content output that has an
`id` drops its `status`; one without an `id` keeps it.

## Streaming

The provider streams a computer call as `response.output_item.added` with the call's `id`, `call_id`, and
`status: in_progress` but no `actions`, followed by `response.output_item.done` with the complete batch; there are no
delta events. The gateway buffers the model's argument deltas and emits the same two events over SSE and WebSocket.
A native upstream `computer_call` is assembled through the same ingestion path and passed through.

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

- A model call whose arguments are not a valid action batch fails a blocking response with 422 and a stream with a
  `server_error` event, as an invalid shell call does; the turn is lost rather than retried.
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
  model-facing `function_call` named `computer`, as it does for shell; a call cut off mid-arguments ends a stream with
  an `error` event, but a blocking response returns `incomplete` with no output, also as for shell.
- The gateway accepts no `item_reference` input for any item type, and the vLLM upstream does not honour an
  `allowed_tools` selector even when it names the lowered `computer` function (Qwen3.6 answers with raw tool-call
  text); `tool_choice: required` and a forced `computer` choice are honoured. Those two legs are `OpenAI`-only
  evidence; the gateway's `allowed_tools` lowering is covered by an executor test.

## Gateway execution

`"execution": "server"` on the declaration makes the gateway run each computer call in a remote browser and answer it
in the same response, as it answers its other built-in tools. `OpenAI` has no counterpart: its computer actions are
always run by the client, so the item shapes are `OpenAI`'s and the extension is the gateway's.

### Configuration

The operator names a browser's CDP endpoint (Chrome's debugging protocol) and the hosts it may load; without an
endpoint a gateway-executed declaration is rejected with 400 before inference. The gateway never launches a browser:
the endpoint is a remote, isolated browser, such as `chrome-headless-shell` in its own container or VPC.

| Setting | Environment variable | `[computer]` key | Default |
|---|---|---|---|
| CDP endpoint (`ws://`, `wss://`, or `http(s)://` resolved through `/json/version`) | `AGENTIC_COMPUTER_CDP_URL` | `cdp_url` | none: disabled |
| Bearer token sent on connect | `AGENTIC_COMPUTER_CDP_TOKEN` | environment only | none |
| Page a new session opens | `AGENTIC_COMPUTER_START_URL` | `start_url` | `about:blank` |
| Hosts the browser may load (required) | `AGENTIC_COMPUTER_ALLOWED_DOMAINS` | `allowed_domains` | none |
| Hosts it must not load | `AGENTIC_COMPUTER_BLOCKED_DOMAINS` | `blocked_domains` | none |
| Viewport, which is the screenshot size | `AGENTIC_COMPUTER_DISPLAY_WIDTH`, `_HEIGHT` | `display_width`, `display_height` | 1024 × 768 |
| Sessions open at once | `AGENTIC_COMPUTER_MAX_SESSIONS` | `max_sessions` | 16 |
| Idle timeout, maximum lifetime (seconds) | `AGENTIC_COMPUTER_IDLE_TIMEOUT_SECS`, `_MAX_SESSION_LIFETIME_SECS` | `idle_timeout_secs`, `max_session_lifetime_secs` | 300, 1800 |

An `http(s)` endpoint is resolved through `/json/version` only when the WebSocket URL it names keeps the endpoint's
host. Chrome names that URL `ws://` after the request's `Host` header, so behind a TLS proxy an `https` endpoint's
socket is taken as the same URL on `wss://` at the endpoint's port. Chrome answers `/json/version` only for an IP or
`localhost` `Host`, so behind a proxy with a DNS name configure the `wss://` socket URL itself. `wss://` trusts the
public web roots and the system's own certificates. The token goes in an `Authorization` header, never in a URL.

Give each gateway instance its own browser endpoint. Chrome lets the first client that holds a new page or worker
decide when it runs, so each gateway keeps one extra connection, the watcher, that holds every new page and shared or
service worker of the browser and releases each only once its interception is on; sessions do not hold them
themselves, so one session cannot release another's popup or worker early. Another gateway, or any other client, that
holds the browser's new targets could release them first. If the watcher's connection ends, every open session's
connection is closed at once, so the browser disposes its context and its page stops running; the next call opens a
new watcher and a new session. Gateway shutdown closes every session, leased or idle.

### Requests and output

- The declaration is echoed as sent. `"screenshot": "file"` (only with `"execution": "server"`) stores each screenshot through the
  Files API with purpose `vision` and names its `file_id` in the output; the default, `"none"`, keeps no image.
- Each executed call appears as its `computer_call` followed by a `computer_call_output` at the next output index.
  The output's screenshot has no `image_url` and, unless kept as a file, no `file_id`:
  `{"type":"computer_screenshot"}`. A stream emits `output_item.added` and `output_item.done` for each, with no
  function-call events.
- A call whose batch did not finish (an action failed, the batch ran out of time, or no screenshot could be taken), or
  whose screenshot the declaration keeps as a file but could not be stored, has `status: "incomplete"` on both items. A
  call whose arguments are not an action batch runs nothing and is returned, and stored, with an empty `actions` array.
  `OpenAI`'s `computer_call_output` has no error field, so the reason reaches the model only, with the audit log.
- The model reads a short report (actions run, the page's address, hosts the policy blocked, popups closed, dialogs
  answered), at most 8 KiB with the address cut at 2 KiB, and the screenshot as an image. The model is sent the last 3
  of the screenshots the gateway supplies: this response's own, and every screenshot kept as a file, which the gateway
  fetches from the Files API whoever ran its call; `OpenAI` sends a client's file screenshots in full, this gateway
  windows them too. Older ones become a note, are not read from the Files API, and stop counting against the response's
  retained-size budget. The window applies on every turn, with or without the computer tool, a conversation turn and a
  compaction's summary request and token estimate included. A screenshot a client sent inline is sent as the client sent
  it and is not counted, as in `OpenAI`, so a client can still grow a stored lineage with inline images. A client's
  own function named `computer`, on a request that declares no gateway-executed computer, is sent as given too.
- History stores the public items, `file_id`s included. On continuation a screenshot without an image reaches the
  model as the note "Screenshot not retained ...", so the model takes a new screenshot when it needs one.

### Browser session

A response's computer calls share one browser session, an isolated browser context with one page. When the response
is stored (or kept in a WebSocket session) its session is kept for the response that continues it
(`previous_response_id`, a conversation, or a WebSocket session parent). A stored continuation takes it over, whether
or not it uses the browser itself, so a turn without the computer tool keeps the lineage's browser. A continuation that
fails is never stored and cannot be continued, so a retry against the same parent gets the browser back. The request
holds its session until it ends, after its response was stored or not, so a fork arriving while a sibling is being
stored cannot take the sibling's browser. A
`store: false` request that continues a stored response uses the parent's browser and closes it when it ends. A
second continuation of the same parent (a fork), a continuation of a
session that expired, and a request that continues nothing each get a new session, and the model is told. A
`store: false` HTTP request's session is closed when the response ends. Sessions live in the gateway process: a
continuation served by another replica gets a new session, so multi-replica deployments need sticky routing to keep
one. Calls of one response run one at a time. A call cut short by cancellation, an action cut off by the call's time
limit, or a browser error during an action closes its session, since a mouse button or key may still be down; so does
a browser command that gets no answer within 10 seconds, since the page is hung (a busy script, for example), and a
page that crashed. A session past its maximum lifetime is replaced at its next call.

### Policy and limits

- Every HTTP request the page makes, in its frames and workers too, is paused and continued only for `http` and
  `https` URLs on an allowed host; others fail with `BlockedByClient` and are reported. A frame is held until the
  browser confirms its interception, and one whose interception fails never runs. A dedicated worker has no
  interception of its own (`'Fetch.enable' wasn't found`); its requests are paused through its page. A new page the
  session's page opens (`target="_blank"`, `window.open`) is held, intercepted, run, and closed, and every request it
  makes is refused, since Chrome ends its interception before its script while it closes. A service worker may not
  register: every request it makes, its own script included, is refused, since it could otherwise answer a page's or
  a worker's requests itself. A shared worker is closed the moment the browser reports it: Chrome does not hold it,
  so interception could only follow its first requests, and its paused requests would carry their bodies over the
  watcher's connection, which every session shares (a 20 MiB POST passes the 16 MiB message limit and would end the
  watcher, and with it every session). A request a shared worker sends before it is closed is not filtered.
  Prerendering is turned off on every page (`Page.setPrerenderingAllowed`), though the URL a prerender rule names is
  still fetched (see below). With two concurrent sessions on one
  Chrome 153, 24 runs of pages that reach a non-allowed host through `fetch`, an iframe, dedicated, shared and
  service workers, and popups opened on load and on click let no request through. A JavaScript
  dialog is answered at once, since it would block the page: an alert or a leave-page prompt is accepted, a
  confirmation or a text prompt cancelled, and the model is told. The browser
  resolves names itself, so private addresses and metadata endpoints are the network's to block; the allow-list is
  the gateway's control, and with no approval step it matters: page text can carry prompt injection.
- The allow-list does not cover WebSocket connections, WebRTC traffic, or speculation-rules prefetches a page's
  script starts: Chrome's request interception does not pause them (a prefetch is fetched by the browser process),
  its URL blocking does not stop a WebSocket handshake, and the protocol has no command to turn prefetching off; a
  browser-level `Fetch.enable` does not see these prefetches either (Chrome 153). Run
  the browser where its network egress is restricted to the allowed hosts; the gateway's allow-list is not enough
  on its own. The gateway logs a warning at startup saying so, and
  another when the CDP token would travel unencrypted (`ws` or `http` off the loopback interface).
- A call may batch at most 20 actions, and a `type` action types at most 64 KiB, so each browser command stays bounded;
  a larger, malformed or over-long batch fails without touching the browser. No action starts, and the one in progress
  is cut off, 40 seconds after the call started, opening the browser included. The page then has up to 5 seconds to
  settle, and the address, screenshot and any upload must be done 15 seconds after the action deadline, so the call
  reports within the gateway's 60-second call timeout. Each CDP command has 10 seconds. A screenshot is a JPEG that fits
  the gateway's 1 MiB tool-output limit, at a lower quality when needed.
- Every action is logged on the `agentic.computer.audit` target with the response and call ids, the action type and
  outcome, and the page's host after the batch. Typed text is logged by length only.

### Live check

Not recorded: a real `chrome-headless-shell` behind the CDP endpoint, an interactive copy of the fixture page served
locally, and the gateway running the task loop.

- With `OpenAI` `gpt-6.2-sol` upstream, the task took 3 calls (screenshot, click, click and type) and answered with
  the right count. A continuation that asked only for a screenshot reported the search box still holding `penguin`:
  the same browser, handed to the next response.
- With `Qwen/Qwen3.6-35B-A3B-FP8` on vLLM, one run finished correctly in 9 calls; others spent the output-token
  limit reasoning before the first call or used all 10 tool rounds. A call whose arguments were not an action batch
  came back `incomplete` with an empty batch, and the loop went on.
- The page's request to a host outside the allow-list was refused and reported to the model; the audit log had one
  line per action, with typed text by length only.

### Validation

| Input | Result |
|---|---|
| `"execution": "server"` with no browser configured | 400 before inference |
| `"screenshot"` without `"execution": "server"` | 400 |
| `"screenshot": "file"` on a gateway without the Files API | 400 |
| An `execution` or `screenshot` value outside the listed ones | 400 (request parsing) |
| A replayed `computer_call_output` with no image (`store: false`) | accepted when the request declares server execution; 400 otherwise |
| `display_width` or `display_height` above 4096 | startup error |

### Not included

- Approval through `pending_safety_checks` and `acknowledged_safety_checks`: the gateway runs every action it is
  given, within the domain policy. A later change can pause a call for the client's approval.
- No `OpenAI` recording exists for gateway execution, since `OpenAI` never runs computer actions itself.
- WebSocket and WebRTC traffic, speculation-rules prefetches, and a shared worker's first requests are not filtered
  (see Policy and limits); the browser's network must restrict them. Shared and service workers do not work in the
  gateway's browser.
- A background response recovered on another instance fails, as background responses do today.
- `/v1/responses/compact` takes no `tools`, so it refuses a `store: false` replay that holds computer items, client- or
  gateway-executed alike (`You provided computer_output, but the "computer" tool is not enabled.`, or the missing
  image source). Compacting by `previous_response_id` works.
