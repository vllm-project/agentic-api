"""Grouping must retain captured traffic when a focused scenario is refreshed."""

import copy

import pytest
import yaml

from record_agent_sessions import save_scenario


def capture(marker):
    return {"turns": [{
        "filename": "t1",
        "request": {"headers": {"x-run-id": "create"}, "body": {"input": marker}},
        "response": {"status_code": 201, "sse": [f"data: {marker}", ""]},
    }]}


def test_refresh_keeps_other_scenarios_and_wire_payloads(tmp_path):
    output = tmp_path / "sessions-tools-openai.yaml"
    mcp = capture("mcp")
    original = copy.deepcopy(mcp)
    save_scenario(output, "mcp", mcp)
    save_scenario(output, "tools", capture("old"))
    save_scenario(output, "tool-error", capture("failure"))
    save_scenario(output, "tools", capture("replacement"))
    turns = yaml.safe_load(output.read_text())["turns"]
    assert [turn["scenario"] for turn in turns] == ["tools", "tool-error", "mcp"]
    assert [turn["filename"] for turn in turns] == ["t1", "t2", "t3"]
    assert turns[0]["response"] == capture("replacement")["turns"][0]["response"]
    assert turns[1]["response"] == capture("failure")["turns"][0]["response"]
    for field in ["request", "response"]:
        assert turns[2][field] == mcp["turns"][0][field]
    assert mcp == original


@pytest.mark.parametrize("invalid", [None, {"turns": []}, {"turns": [{"response": {"transport_error": "offline"}}]}])
def test_incomplete_capture_leaves_existing_group_unchanged(tmp_path, invalid):
    output = tmp_path / "sessions-tools-openai.yaml"
    save_scenario(output, "mcp", capture("saved"))
    before = output.read_bytes()
    with pytest.raises(RuntimeError, match="Incomplete capture"):
        save_scenario(output, "mcp", invalid)
    assert output.read_bytes() == before


def test_group_mismatch_is_rejected_before_replacement(tmp_path):
    output = tmp_path / "sessions-tools-openai.yaml"
    save_scenario(output, "mcp", capture("saved"))
    before = output.read_bytes()
    with pytest.raises(ValueError, match="Unexpected or unnamed scenario"):
        save_scenario(output, "history", capture("wrong group"))
    assert output.read_bytes() == before
