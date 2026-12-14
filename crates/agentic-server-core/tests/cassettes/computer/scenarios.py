"""Computer-use recording fixtures: a simulated screen, its client callback, and scripted scenarios.

No browser runs while recording. `inputs/catalog-{closed,open,typed}.png` are fixed screenshots of
`inputs/catalog.html` (rendered by `inputs/render.sh`); the callback below advances a three-state screen from the
model's actual actions and returns the matching screenshot. API requests and responses are captured live by
`record_cassette.py`. Wire format: https://developers.openai.com/api/docs/guides/tools-computer-use
"""

import base64
from pathlib import Path
from typing import Any, Callable, NamedTuple

INPUTS = Path(__file__).resolve().parent / "inputs"
SCREEN_WIDTH, SCREEN_HEIGHT = 1024, 768
# Element boxes in `inputs/catalog.html`, in screenshot pixels: (left, top, right, bottom).
SHOW_FILTERS = (40, 100, 200, 144)
SEARCH_BOX = (60, 250, 420, 290)
# Leeway for clicks a few pixels outside a box; the model's coordinates are estimates.
HIT_MARGIN = 12
SEARCH_TEXT = "penguin"
TASK_PROMPT = (
    "Check whether the Filters panel is open. If it is not open, click Show filters. Then type penguin in the "
    "search box. Use the computer tool for UI interaction. When the search box shows penguin, stop and reply with "
    "the result count shown on the page."
)
MAX_COMPUTER_ROUNDS = 8


class Screen:
    """The fixture page's state: filters closed, open, or open with the search typed."""

    def __init__(self) -> None:
        self.filters_open = False
        self.search_focused = False
        self.search_text = ""

    def apply(self, action: dict) -> None:
        kind = action.get("type")
        if kind in ("click", "double_click"):
            x, y = action.get("x"), action.get("y")
            if not isinstance(x, (int, float)) or not isinstance(y, (int, float)):
                raise ValueError(f"click without numeric coordinates: {action}")
            if _hit(SHOW_FILTERS, x, y):
                self.filters_open = True
            self.search_focused = self.filters_open and _hit(SEARCH_BOX, x, y)
        elif kind == "type":
            if self.search_focused:
                self.search_text += str(action.get("text", ""))
        elif kind == "keypress":
            keys = [str(key).upper() for key in action.get("keys", [])]
            if self.search_focused and ("CTRL" in keys or "CONTROL" in keys) and "A" in keys:
                self.search_text = ""
            elif self.search_focused and keys == ["BACKSPACE"]:
                self.search_text = self.search_text[:-1]
        elif kind not in ("screenshot", "wait", "move", "scroll", "drag"):
            raise ValueError(f"unexpected computer action: {action}")

    def image(self) -> str:
        if not self.filters_open:
            name = "closed"
        elif self.search_text.strip().lower() == SEARCH_TEXT:
            name = "typed"
        else:
            name = "open"
        return png_data_url(f"catalog-{name}.png")


def _hit(box: tuple[int, int, int, int], x: float, y: float) -> bool:
    left, top, right, bottom = box
    return left - HIT_MARGIN <= x <= right + HIT_MARGIN and top - HIT_MARGIN <= y <= bottom + HIT_MARGIN


def png_data_url(name: str) -> str:
    return "data:image/png;base64," + base64.b64encode((INPUTS / name).read_bytes()).decode()


def screenshot(image_url: str) -> dict:
    return {"type": "computer_screenshot", "image_url": image_url, "detail": "original"}


_SCREEN = Screen()


def computer(actions: list[dict]) -> dict:
    """--tool-outputs callback: apply the call's actions in order and return the screenshot output."""
    if not isinstance(actions, list) or not actions:
        raise ValueError("Expected a nonempty computer actions array")
    for action in actions:
        _SCREEN.apply(action)
    return screenshot(_SCREEN.image())


def call_output(call: dict, output: dict) -> dict:
    """The computer_call_output for one call, acknowledging any safety checks the call reported."""
    item: dict[str, Any] = {"type": "computer_call_output", "call_id": call["call_id"], "output": output}
    if call.get("pending_safety_checks"):
        item["acknowledged_safety_checks"] = call["pending_safety_checks"]
    return item


def computer_calls(response: dict) -> list[dict]:
    return [item for item in response.get("output", []) if item.get("type") == "computer_call"]


class Session(NamedTuple):
    """What a scripted scenario needs from the recorder; every call goes through the recording proxy."""

    turn: Callable[[dict], dict]  # POST /v1/responses; returns the terminal response or the error body
    request: Callable[..., dict]  # any other request: (method, path, params=...)
    upload: Callable[[str], str]  # uploads a file from `inputs/` with purpose `vision`; returns its file_id
    model: str
    stream: bool

    def body(self, **fields: Any) -> dict:
        return {"model": self.model, "stream": self.stream, "tools": [{"type": "computer"}], **fields}


def run_task(turn: Callable[[dict], dict], body: dict, screen: Screen) -> list[dict]:
    """Drive the filters task to a final answer; returns every response in order.

    The last allowed round sends `tool_choice: none`, so a model that has not finished (one that clicks in another
    coordinate space never focuses the search box) still ends the loop with a message.
    """
    responses = [turn(dict(body, input=TASK_PROMPT))]
    for round_index in range(MAX_COMPUTER_ROUNDS):
        calls = computer_calls(responses[-1])
        if not calls:
            return responses
        outputs = []
        for call in calls:
            for action in call.get("actions", []):
                screen.apply(action)
            outputs.append(call_output(call, screenshot(screen.image())))
        last = {"tool_choice": "none"} if round_index == MAX_COMPUTER_ROUNDS - 1 else {}
        responses.append(turn(dict(body, input=outputs, previous_response_id=responses[-1]["id"], **last)))
    if computer_calls(responses[-1]):
        raise RuntimeError(f"the task did not finish within {MAX_COMPUTER_ROUNDS} computer rounds")
    return responses


def record_loop(s: Session) -> None:
    """The stored loop to a final answer, then its listings with and without the screenshot include."""
    responses = run_task(s.turn, s.body(store=True), Screen())
    if not computer_calls(responses[0]):
        raise RuntimeError("the task's first turn made no computer call")
    last = responses[-1]
    if last.get("status") != "completed":
        raise RuntimeError(f"final turn did not complete: {last.get('status')}")
    items = f"/v1/responses/{last['id']}/input_items"
    s.request("GET", items, params={"order": "asc"})
    s.request("GET", items, params=[("order", "asc"), ("include[]", "computer_call_output.output.image_url")])
    s.request("GET", f"/v1/responses/{responses[0]['id']}")


def record_tool_choice(s: Session) -> None:
    """Forced computer selection."""
    s.turn(s.body(store=True, input=TASK_PROMPT, tool_choice={"type": "computer"}))


def record_allowed_tools(s: Session) -> None:
    """The computer selector as an `allowed_tools` entry with mode `required`."""
    s.turn(s.body(store=True, input=TASK_PROMPT,
                  tool_choice={"type": "allowed_tools", "mode": "required", "tools": [{"type": "computer"}]}))


def record_replay(s: Session) -> None:
    """Stateless (`store: false`) continuation that replays a forced call and its output."""
    turn, body = s.turn, s.body(store=False)
    first = turn(dict(body, input=TASK_PROMPT, tool_choice={"type": "computer"}))
    calls = computer_calls(first)
    if not calls:
        raise RuntimeError("the first turn made no computer call")
    screen = Screen()
    for action in calls[0].get("actions", []):
        screen.apply(action)
    history = [{"type": "message", "role": "user", "content": TASK_PROMPT}, *calls,
               call_output(calls[0], screenshot(screen.image()))]
    turn(dict(body, input=history))


def record_item_reference(s: Session) -> None:
    """A stored forced call sent back by `item_reference`, followed by its output, without storage."""
    stored = s.turn(s.body(store=True, input=TASK_PROMPT, tool_choice={"type": "computer"}))
    calls = computer_calls(stored)
    if not calls:
        raise RuntimeError("the stored turn made no computer call")
    s.turn(s.body(store=False, input=[{"type": "message", "role": "user", "content": TASK_PROMPT},
                                      {"type": "item_reference", "id": calls[0]["id"]},
                                      call_output(calls[0], screenshot(png_data_url("catalog-closed.png")))]))


def record_file_id(s: Session) -> None:
    """A screenshot submitted by `file_id` (uploaded through the Files API) instead of a data URL."""
    file_id = s.upload("catalog-closed.png")
    turn, body = s.turn, s.body(store=True)
    first = turn(dict(body, input=TASK_PROMPT))
    calls = computer_calls(first)
    if not calls:
        raise RuntimeError("the first turn made no computer call")
    output = {"type": "computer_screenshot", "file_id": file_id, "detail": "original"}
    answered = turn(dict(body, previous_response_id=first["id"], input=[call_output(calls[0], output)]))
    s.request("GET", f"/v1/responses/{answered['id']}/input_items", params={"order": "asc"})


def record_errors(s: Session) -> None:
    """Rejections and edge shapes; every response, accepted or not, is the evidence."""
    turn, body = s.turn, s.body(store=True)
    first = turn(dict(body, input=TASK_PROMPT))
    calls = computer_calls(first)
    if not calls:
        raise RuntimeError("the first turn made no computer call")
    call, closed = calls[0], screenshot(png_data_url("catalog-closed.png"))
    previous = {"previous_response_id": first["id"]}
    # An output whose call_id matches no call.
    turn(dict(body, **previous, input=[dict(call_output(call, closed), call_id="call_unknown")]))
    # An output that is not a computer_screenshot.
    turn(dict(body, **previous, input=[call_output(call, {"type": "input_image", "image_url": closed["image_url"]})]))
    # An output with neither image_url nor file_id.
    turn(dict(body, **previous, input=[call_output(call, {"type": "computer_screenshot"})]))
    # A computer_call_output when the request declares no computer tool.
    turn(dict(body, **previous, tools=[], input=[call_output(call, closed)]))
    # Replayed calls: an unknown action type, the legacy single `action`, an empty `actions` list, and no `actions`.
    user = {"type": "message", "role": "user", "content": TASK_PROMPT}
    for replayed in (
        {"type": "computer_call", "call_id": "call_replay_1", "status": "completed",
         "actions": [{"type": "screenshot"}, {"type": "zoom", "factor": 2}]},
        {"type": "computer_call", "call_id": "call_replay_2", "status": "completed",
         "action": {"type": "click", "button": "left", "x": 120, "y": 122}},
        {"type": "computer_call", "call_id": "call_replay_3", "status": "completed", "actions": []},
        {"type": "computer_call", "call_id": "call_replay_4", "status": "incomplete"},
    ):
        turn(dict(body, store=False, input=[user, replayed, call_output(replayed, closed)]))
    # The legacy preview tool.
    turn(dict(body, tools=[{"type": "computer_use_preview", "display_width": SCREEN_WIDTH,
                            "display_height": SCREEN_HEIGHT, "environment": "browser"}], input=TASK_PROMPT))


# Scripted `--mode items` scenarios. The loop's length depends on the model, so none declares a step count.
COMPUTER_SCENARIOS: dict[str, Callable[[Session], None]] = {
    "computer-loop": record_loop,
    "computer-tool-choice": record_tool_choice,
    "computer-allowed-tools": record_allowed_tools,
    "computer-replay": record_replay,
    "computer-item-reference": record_item_reference,
    "computer-file-id": record_file_id,
    "computer-errors": record_errors,
}


if __name__ == "__main__":
    # The WebSocket leg reads its one prompt from stdin.
    print(TASK_PROMPT)
