"""Live gateway parity: run actual requests and tool rounds against the OpenAI recording.

GATEWAY_BASE_URL=http://127.0.0.1:9036 GATEWAY_MODEL=Qwen/Qwen3.8-27B-FP8 \
GATEWAY_API_KEY=... python -m pytest -q -s test_agent_history_live.py

Set HISTORY_RECORD_DIR to refresh the checked-in gateway cassette during the test.
Without it, each test keeps actual captured traffic in pytest's temporary directory.
"""

import os
from pathlib import Path

import httpx
import pytest
import yaml

import record_cassette as recorder
from record_agent_sessions import GROUPS, run_history_scenario, save_scenario
from validate_agent_history import (
    check_complex_history, check_continuation, check_history, check_tool_variants, compare_memberships, compare_outcomes,
    history_contracts, stream_profile,
)

DIRECTORY = Path(__file__).parent / "agent_sessions"
SCENARIOS = [pytest.param(name, marks=pytest.mark.xfail(strict=True, reason="Historical multi-agent probe has an incomplete OpenAI reference; use the multi-agent recording group"))
             if name == "history-multi-agent" else name for name in GROUPS["history-stores"]]


@pytest.fixture(scope="module")
def reference():
    return yaml.safe_load((DIRECTORY / "sessions-history-stores-openai.yaml").read_text())["turns"]


@pytest.mark.parametrize("scenario", SCENARIOS)
def test_live_gateway_history(scenario, reference, tmp_path):
    base = os.environ.get("GATEWAY_BASE_URL")
    model = os.environ.get("GATEWAY_MODEL")
    if not base or not model:
        pytest.skip("Set GATEWAY_BASE_URL and GATEWAY_MODEL to execute live gateway parity")
    expected = [turn for turn in reference if turn["scenario"] == scenario]
    assert expected, f"No OpenAI cassette for {scenario}"
    headers = {"OpenAI-Beta": "agents=v1"}
    if key := os.environ.get("GATEWAY_API_KEY"):
        headers["Authorization"] = "Bearer " + key
    output = Path(os.environ.get("HISTORY_RECORD_DIR", str(tmp_path))) / "sessions-history-stores-gateway.yaml"
    port = int(os.environ.get("HISTORY_PROXY_PORT", "17495"))
    capture = {"turns": []}
    server = recorder._start_proxy(output, base.rstrip("/"), port, capture=capture)
    failure = None
    try:
        try:
            with httpx.Client(base_url=f"http://127.0.0.1:{port}", headers=headers, timeout=300) as client, \
                    httpx.Client(base_url=base, headers=headers, timeout=300) as direct:
                # Every scenario sends fresh requests to the live server and waits for real inference/tool completion.
                run_history_scenario(scenario, client, direct, model)
        finally:
            recorder._stop_proxy(server)
        actual = [{**turn, "scenario": scenario} for turn in capture["turns"]]
        errors = compare_outcomes(expected, actual)
        check_history(actual)
        if scenario == "history-membership":
            errors.extend(compare_memberships(expected, actual))
        if scenario in ("history-function", "history-function-error", "history-function-cancel", "history-stream", "history-tool-search"):
            errors.extend(check_tool_variants(actual, [scenario]))
        if scenario == "history-stream":
            assert stream_profile(actual) == stream_profile(expected)
        if scenario == "history-continuation":
            check_continuation(actual)
        check_complex_history(actual)
        left, right = history_contracts(expected), history_contracts(actual)
        for name, contract in left.items():
            assert name in right, f"Model did not execute recorded tool {name}"
            assert contract["results"] == right[name]["results"], f"{name}: result fields differ"
        assert not errors, "\n".join(errors)
    except BaseException as error:
        failure = f"{type(error).__name__}: {error}"
        raise
    finally:
        if capture["turns"]:
            save_scenario(output, scenario, capture, failure=failure)
