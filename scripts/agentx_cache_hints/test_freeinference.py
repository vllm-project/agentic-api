"""Use AgentX's real session manager for sanitized tool continuations."""
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aiperf.common.models import Conversation, RequestRecord, TextResponse, Turn
from aiperf.workers.session_manager import UserSession

from agentic_cache_hints import ServingHintsResponsesEndpoint, snapshot_after_warmup
from agentic_cache_hints.lifecycle import audit_tool_timing
from test_lifecycle import completed, info, model_endpoint, ENV


class FreeInferenceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.output = Path(tmp.name)
        path = self.output / "plan.json"
        self.calls = [{"name": "bash", "arguments": {"command": "grep -n <path>"},
                       "minimum_wait_ms": 234567, "tool_category": "*Search", "provenance": "freeinference"},
                      {"name": "read", "arguments": {"file_path": "<future_path>"},
                       "minimum_wait_ms": 123456, "tool_category": "Read", "provenance": "freeinference"}]
        path.write_text(json.dumps({"trace": {"catalog": {"bash": ["command"], "read": ["file_path"]},
                                              "calls": self.calls}}))
        env = patch.dict(os.environ, {**ENV, "AGENTIC_CACHE_HINTS_FREEINFERENCE": str(path),
                                     "AGENTIC_CACHE_HINTS_AUDIT_DIR": str(self.output)})
        env.start()
        self.addCleanup(env.stop)
        self.model = model_endpoint()
        self.endpoint = ServingHintsResponsesEndpoint(self.model)
        self.session = UserSession(x_correlation_id="r", num_turns=3,
                                   conversation=Conversation(session_id="trace", turns=[
                                       Turn(raw_messages=[{"role": "user", "content": f"input-{i}"}], max_tokens=9)
                                       for i in range(3)]))

    def payload(self, index):
        self.session.advance_turn(index)
        req = info(self.model, self.session, index, final=index == 2)
        return req, self.endpoint.format_payload(req)

    def respond(self, index, req, payload, *, mismatch=False):
        terminal = completed(f"resp-{index}", f"live-{index}")
        if index == 2:
            terminal["output"] = []
        else:
            terminal["output"][0].update(name=self.calls[index]["name"],
                                         arguments=json.dumps({} if mismatch else self.calls[index]["arguments"]))
        event = {"type": "response.completed", "response": terminal}
        record = RequestRecord(start_perf_ns=1, end_perf_ns=2,
                               responses=[TextResponse(perf_ns=2, text=json.dumps(event))])
        audit_tool_timing(req, payload, record)
        self.session.store_response(self.endpoint.build_assistant_turn(record))
        self.session.store_response_id(self.endpoint.extract_response_id(record))

    def test_current_call_only_stable_prefix_and_real_ids(self):
        for index in range(3):
            req, payload = self.payload(index)
            wire = json.dumps(payload)
            for forbidden in ("*Search", "234567", "123456", "minimum_wait_ms", "recorded_tool", "ready"):
                self.assertNotIn(forbidden, wire)
            if index == 0:
                tools = payload["tools"]
                self.assertIn("grep -n <path>", wire)
                self.assertNotIn("<future_path>", wire)
            else:
                self.assertEqual(payload["tools"], tools)
                self.assertEqual(payload["previous_response_id"], f"resp-{index-1}")
                self.assertEqual(payload["input"][0], {"type": "function_call_output",
                                 "call_id": f"live-{index-1}", "output": f"input-{index}"})
            if index < 2:
                self.assertEqual(payload["tool_choice"]["name"], self.calls[index]["name"])
            else:
                self.assertEqual(payload["tool_choice"], "none")
                self.assertEqual(len(payload["input"]), 1)
            self.respond(index, req, payload)
        rows = [json.loads(line) for line in next(self.output.glob("tool-timing-*.jsonl")).read_text().splitlines()]
        self.assertTrue(all(row["source_call_matches"] for row in rows))
        self.assertEqual(rows[0]["next_tool"]["minimum_wait_ms"], 234567)
        self.assertEqual(rows[1]["returned_call_ids"], ["live-0"])

    def test_mismatch_blocks_next_input_and_is_audited(self):
        req, payload = self.payload(0)
        self.respond(0, req, payload, mismatch=True)
        row = json.loads(next(self.output.glob("tool-timing-*.jsonl")).read_text())
        self.assertFalse(row["source_call_matches"])
        with self.assertRaisesRegex(ValueError, "sanitized arguments"):
            self.payload(1)

    def test_metrics_boundary_only_once(self):
        with (patch.dict(os.environ, {"AGENTIC_CACHE_HINTS_METRICS_URL": "http://localhost/metrics"}),
              patch("urllib.request.urlopen") as opened):
            opened.return_value.__enter__.return_value.read.return_value = b"observed"
            snapshot_after_warmup(self.output)
            snapshot_after_warmup(self.output)
            opened.assert_called_once()
            self.assertEqual((self.output / "vllm-before.prom").read_bytes(), b"observed")
