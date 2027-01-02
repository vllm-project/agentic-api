"""Record what vLLM sends the gateway when `max_output_tokens` cuts off a call to a tool the gateway runs.

Each case is a streamed turn that forces the tool, then a text-only turn through `previous_response_id`. The existing
recorder proxy sits between the gateway and vLLM, so the gateway must run with
`--llm-api-base http://127.0.0.1:<proxy-port> --skip-llm-ready-check`. See README.md for the full commands.
"""

import os
from pathlib import Path

import click
import httpx

from record_cassette import MCP_APPROVAL_SEARCH, MCP_APPROVAL_SERVER, _record_cut_off, _start_proxy, _stop_proxy

QUERY = ("the lighthouse keeper climbed the spiral stairs every evening at dusk to light the lamp and watched the "
         "fishing boats come home past the long grey rocks while the wind carried the smell of salt and rain over the "
         "harbour")
CASES = {
    "web_search": ({"type": "web_search"}, f"Call web_search with exactly this query: {QUERY} /no_think"),
    "mcp": ({**MCP_APPROVAL_SERVER, "require_approval": "never", "allowed_tools": [MCP_APPROVAL_SEARCH]},
            f"Call {MCP_APPROVAL_SEARCH} with exactly this query: {QUERY} /no_think"),
}


@click.command(help=__doc__)
@click.option("--gateway", default="http://127.0.0.1:9000", show_default=True)
@click.option("--vllm", required=True)
@click.option("--model", required=True)
@click.option("--proxy-port", default=7070, show_default=True)
@click.option("--output", type=click.Path(path_type=Path), show_default=True,
              default=Path(__file__).parent / "responses/response-cut-off-gateway-tools-stream-vllm.yaml")
def main(gateway: str, vllm: str, model: str, proxy_port: int, output: Path) -> None:
    key = os.environ.get("GATEWAY_API_KEY")
    headers = {"Authorization": f"Bearer {key}"} if key else {}
    temporary = output.with_name(f"{output.name}.tmp")
    proxy = _start_proxy(temporary, vllm, proxy_port)
    try:
        with httpx.Client(headers=headers) as client:
            _record_cut_off(client, gateway, model, stream=True, cases=CASES, max_output_tokens=40)
    finally:
        _stop_proxy(proxy)
    temporary.replace(output)


if __name__ == "__main__":
    main()
