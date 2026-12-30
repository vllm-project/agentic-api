"""Run fresh gateway memory requests against real inference and compare them with OpenAI.

Set GATEWAY_BASE_URL and GATEWAY_MODEL. MEMORY_RECORD_DIR optionally retains the
fresh gateway captures in the fixture directory; otherwise pytest keeps them outside it.
"""

import os
from pathlib import Path

import httpx
import pytest

import record_cassette as recorder
from record_agent_sessions import SCENARIO_GROUP, note_delete_validation, run_memory_scenario, save_scenario
from validate_agent_memory import DIRECTORY, SCENARIOS, compare_memory, load


@pytest.fixture(scope="module")
def reference():
    return load(DIRECTORY, "openai")


@pytest.mark.parametrize("scenario", SCENARIOS)
def test_live_gateway_memory(scenario, reference, tmp_path):
    base, model = os.environ.get("GATEWAY_BASE_URL"), os.environ.get("GATEWAY_MODEL")
    if not base or not model:
        pytest.skip("Set GATEWAY_BASE_URL and GATEWAY_MODEL to execute live memory parity")
    expected = [turn for turn in reference if turn["scenario"] == scenario]
    assert expected, f"Missing OpenAI reference for {scenario}"
    headers = {"OpenAI-Beta": "agents=v1"}
    if key := os.environ.get("GATEWAY_API_KEY"):
        headers["Authorization"] = f"Bearer {key}"
    directory = Path(os.environ.get("MEMORY_RECORD_DIR", tmp_path))
    output = directory / f"sessions-{SCENARIO_GROUP[scenario]}-gateway.yaml"
    capture, failure = {"turns": []}, None
    port = int(os.environ.get("RECORDER_PROXY_PORT", "17085"))
    server = recorder._start_proxy(output, base.rstrip("/"), port, capture=capture)
    try:
        with httpx.Client(base_url=f"http://127.0.0.1:{port}", headers=headers, timeout=300) as client, \
                httpx.Client(base_url=base, headers=headers, timeout=300) as direct:
            client.provider = "gateway"
            if scenario == "note-delete-validation":
                note_delete_validation(client, direct, model, False)
            else:
                run_memory_scenario(scenario, client, direct, model)
        actual = [{**turn, "scenario": scenario} for turn in capture["turns"]]
        compare_memory(expected, actual)
    except BaseException as error:
        failure = f"{type(error).__name__}: {error}"
        raise
    finally:
        recorder._stop_proxy(server)
        if capture["turns"]:
            save_scenario(output, scenario, capture, failure=failure)
