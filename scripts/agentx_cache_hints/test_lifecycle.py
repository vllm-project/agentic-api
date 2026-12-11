"""Exercise AgentX's real session manager and transport with live continuations."""
import asyncio
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from aiohttp import web
from aiperf.common.enums import ConversationContextMode
from aiperf.common.models import Conversation, ModelEndpointInfo, RequestInfo, RequestRecord, TextResponse, Turn
from aiperf.dataset.loader.weka_trace import WekaTraceLoader
from aiperf.workers.session_manager import UserSession

from agentic_cache_hints import ServingHintsResponsesEndpoint
from agentic_cache_hints.lifecycle import LifecycleWekaLoader, audit_tool_timing, simulated_tool
from agentic_cache_hints.transport import ResponsesTransport

ENV = {"AGENTIC_CACHE_HINTS_ARM": "hints", "AGENTIC_CACHE_HINTS_TOOL_LIFECYCLE": "true"}


def model_endpoint(url="http://localhost:9000"):
    return ModelEndpointInfo.model_validate({
        "models": {"models": [{"name": "model"}], "model_selection_strategy": "round_robin"},
        "endpoint": {"type": "responses", "base_urls": [url], "custom_endpoint": "/v1/responses",
                     "streaming": True, "extra": [["store", True]], "timeout": 2},
    })


def info(model, session, index, *, final=False):
    return RequestInfo(model_endpoint=model, credit_num=index, credit_phase="profiling",
                       conversation_id=session.conversation.session_id, turn_index=index,
                       x_request_id=f"{session.x_correlation_id}-{index}", x_correlation_id=session.x_correlation_id,
                       root_correlation_id="root", turns=session.turn_list,
                       previous_response_id=session.previous_response_id, is_final_turn=final)


def completed(response_id, call_id):
    return {"object": "response", "id": response_id, "status": "completed", "output": [
        {"type": "function_call", "id": f"item-{call_id}", "call_id": call_id,
         "name": "recorded_tool", "arguments": "{}", "status": "completed"}]}


class LifecycleTests(unittest.TestCase):
    def test_simulated_annotations_match_arms_and_preserve_long_gaps_and_resets(self):
        annotations = []
        for arm in ("baseline", "hints"):
            with patch.dict(os.environ, {**ENV, "AGENTIC_CACHE_HINTS_ARM": arm,
                                        "AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS": "[2, 5, 10, 20]"}):
                annotations.append([simulated_tool("trace", i) for i in range(1, 31)])
        self.assertEqual(*annotations)
        self.assertEqual({item["tool_category"] for item in annotations[0]},
                         {"shell", "web_search", "code_interpreter", "file_search"})
        original = Conversation(session_id="trace", turns=[
            Turn(delay=0), Turn(delay=100), Turn(delay=60000), Turn(reset_context=True, delay=50)])
        with (patch.dict(os.environ, {**ENV, "AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS": "[10]"}),
              patch.object(WekaTraceLoader, "convert_to_conversations", return_value=[original])):
            conversation, = object.__new__(LifecycleWekaLoader).convert_to_conversations({})
            self.assertEqual([turn.delay for turn in conversation.turns], [0, 10000, 60000, 50])

    def test_simulation_audit_uses_live_ids_and_never_sends_waits_upstream(self):
        model = model_endpoint()
        session = UserSession(x_correlation_id="a", num_turns=2, conversation=Conversation(session_id="a"))
        session.turn_list = [Turn(raw_messages=[{"role": "user", "content": "input"}])]
        request = info(model, session, 0)
        terminal = {"type": "response.completed", "response": completed("resp-live", "call-live")}
        record = RequestRecord(start_perf_ns=100, end_perf_ns=200,
                               responses=[TextResponse(perf_ns=200, text=json.dumps(terminal))])
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, {
            **ENV, "AGENTIC_CACHE_HINTS_SIMULATED_TOOL_WAITS": "[5]", "AGENTIC_CACHE_HINTS_AUDIT_DIR": directory,
        }):
            payload = ServingHintsResponsesEndpoint(model).format_payload(request)
            self.assertNotIn("minimum_wait_ms", json.dumps(payload))
            self.assertNotIn("tool_category", json.dumps(payload))
            self.assertEqual(payload["tools"][0]["parameters"]["required"], ["ready"])
            audit_tool_timing(request, payload, record)
            row = json.loads(next(Path(directory).glob("tool-timing-*.jsonl")).read_text())
            self.assertEqual(row["response_id"], "resp-live")
            self.assertEqual(row["pending_call_ids"], ["call-live"])
            self.assertEqual(row["next_tool"]["minimum_wait_ms"], 5000)
            self.assertEqual((row["request_start_ns"], row["response_end_ns"]), (100, 200))

    def test_model_settings_are_explicit_and_reasoning_budget_is_configurable(self):
        model = model_endpoint()
        session = UserSession(x_correlation_id="a", num_turns=1, conversation=Conversation(session_id="a"))
        session.turn_list = [Turn(raw_messages=[{"role": "user", "content": "input"}], max_tokens=8)]
        with patch.dict(os.environ, {**ENV, "AGENTIC_CACHE_HINTS_MIN_OUTPUT_TOKENS": "2048"}):
            payload = ServingHintsResponsesEndpoint(model).format_payload(info(model, session, 0, final=True))
            self.assertNotIn("chat_template_kwargs", payload)
            self.assertEqual(payload["max_output_tokens"], 2048)
            model.endpoint.extra.append(("chat_template_kwargs", {"enable_thinking": True}))
            payload = ServingHintsResponsesEndpoint(model).format_payload(info(model, session, 0, final=True))
            self.assertEqual(payload["chat_template_kwargs"], {"enable_thinking": True})

    def test_loader_keeps_timing_and_resets_but_uses_live_assistant_outputs(self):
        original = Conversation(session_id="trace", turns=[
            Turn(raw_messages=[{"role": "user", "content": "initial"}]),
            Turn(delay=2500, raw_messages=[{"role": "assistant", "content": "synthetic old output"},
                                          {"role": "user", "content": "next input"}]),
            Turn(reset_context=True, raw_messages=[{"role": "assistant", "content": "compacted context"},
                                                   {"role": "user", "content": "new window"}]),
        ])
        loader = object.__new__(LifecycleWekaLoader)
        with patch.dict(os.environ, ENV), patch.object(WekaTraceLoader, "convert_to_conversations", return_value=[original]):
            conversation, = loader.convert_to_conversations({})
            self.assertEqual(conversation.context_mode, ConversationContextMode.DELTAS_WITHOUT_RESPONSES)
            self.assertEqual(conversation.turns[1].delay, 2500)
            self.assertEqual(conversation.turns[1].raw_messages, [{"role": "user", "content": "next input"}])
            self.assertEqual(len(conversation.turns[2].raw_messages), 2)

    def test_seven_turns_chain_live_ids_independently_for_two_children(self):
        model = model_endpoint()
        endpoint = ServingHintsResponsesEndpoint(model)
        sessions = [UserSession(x_correlation_id=f"child-{name}", num_turns=7,
                    conversation=Conversation(session_id=name, turns=[
                        Turn(raw_messages=[{"role": "user", "content": f"input-{name}-{i}"}], max_tokens=9)
                        for i in range(7)])) for name in ["alpha", "beta"]]
        with patch.dict(os.environ, ENV):
            for index in range(7):
                for session in sessions:
                    session.advance_turn(index)
                    request = info(model, session, index, final=index == 6)
                    payload = endpoint.format_payload(request)
                    self.assertTrue(payload["store"])
                    self.assertFalse(payload["ignore_eos"])
                    self.assertEqual(payload["max_output_tokens"], 64)
                    self.assertNotIn("stream_options", payload)
                    self.assertNotIn("chat_template_kwargs", payload)
                    if index:
                        self.assertEqual(payload["previous_response_id"], f"resp-{session.x_correlation_id}-{index-1}")
                        self.assertEqual(payload["input"], [{"type": "function_call_output",
                            "call_id": f"call-{session.x_correlation_id}-{index-1}",
                            "output": f"input-{session.conversation.session_id}-{index}"}])
                    else:
                        self.assertNotIn("previous_response_id", payload)
                        self.assertEqual(payload["input"][0]["content"], f"input-{session.conversation.session_id}-0")
                    self.assertEqual(payload["tool_choice"], "none" if index == 6 else
                                     {"type": "function", "name": "recorded_tool"})
                    self.assertTrue(payload["tools"][0]["strict"])
                    if index == 6:
                        self.assertEqual(payload["text"]["format"]["schema"]["properties"]["done"]["enum"], [True])
                    response = completed(f"resp-{session.x_correlation_id}-{index}", f"call-{session.x_correlation_id}-{index}")
                    record = RequestRecord(responses=[TextResponse(perf_ns=1, text=json.dumps(response))])
                    session.store_response(endpoint.build_assistant_turn(record))
                    session.store_response_id(endpoint.extract_response_id(record))

    def test_missing_call_and_failed_response_never_resume_an_old_checkpoint(self):
        model = model_endpoint()
        endpoint = ServingHintsResponsesEndpoint(model)
        session = UserSession(x_correlation_id="a", num_turns=2,
                              conversation=Conversation(session_id="a"))
        session.turn_list = [Turn(raw_messages=[{"role": "assistant", "content": "no call"}]),
                             Turn(raw_messages=[{"role": "user", "content": "new input"}])]
        with patch.dict(os.environ, ENV):
            with self.assertRaisesRegex(ValueError, "lost its previous_response_id"):
                endpoint.format_payload(info(model, session, 1))
            session.previous_response_id = "resp-old"
            with self.assertRaisesRegex(ValueError, "exactly one live"):
                endpoint.format_payload(info(model, session, 1))
            failed = {"object": "response", "id": "resp-aborted", "status": "incomplete", "output": []}
            self.assertIsNone(endpoint.extract_response_id(RequestRecord(responses=[
                TextResponse(perf_ns=1, text=json.dumps(failed))])))
            with self.assertRaisesRegex(ValueError, "requires a completed response"):
                endpoint.build_assistant_turn(RequestRecord(responses=[
                    TextResponse(perf_ns=1, text=json.dumps(failed))]))
            session.turn_list[-1].reset_context = True
            session.previous_response_id = None
            payload = endpoint.format_payload(info(model, session, 1))
            self.assertNotIn("previous_response_id", payload)
            self.assertEqual(payload["input"][0]["content"], "new input")


class WebSocketTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.connections = 0
        self.bodies = []
        self.headers = []

        async def handle(request):
            self.connections += 1
            self.headers.append(dict(request.headers))
            socket = web.WebSocketResponse()
            await socket.prepare(request)
            async for frame in socket:
                body = json.loads(frame.data)
                self.bodies.append(body)
                if body.get("input") == "close":
                    await socket.close()
                    break
                if body.get("input") == "wait":
                    await asyncio.sleep(.1)
                    continue
                await socket.send_json({"type": "response.output_text.delta", "delta": "OK"})
                await socket.send_json({"type": "response.completed", "response": {
                    "id": f"resp-{len(self.bodies)}", "status": "completed", "output": []}})
            return socket

        async def handle_http(request):
            self.headers.append(dict(request.headers))
            self.bodies.append(await request.json())
            return web.Response(content_type="text/event-stream", text='data: {"type":"response.completed",'
                                '"response":{"id":"resp-http","status":"completed","output":[]}}\n\n')

        app = web.Application()
        app.router.add_get('/v1/responses', handle)
        app.router.add_post('/v1/responses', handle_http)
        self.runner = web.AppRunner(app)
        await self.runner.setup()
        site = web.TCPSite(self.runner, "127.0.0.1", 0)
        await site.start()
        port = site._server.sockets[0].getsockname()[1]
        self.model = model_endpoint(f"http://127.0.0.1:{port}")
        self.transport = ResponsesTransport(model_endpoint=self.model)
        self.env = patch.dict(os.environ, {"AGENTIC_CACHE_HINTS_TRANSPORT": "websocket"})
        self.env.start()

    async def asyncTearDown(self):
        await self.transport._close_websockets()
        await self.transport._close_aiohttp_client()
        await self.runner.cleanup()
        self.env.stop()

    async def test_bearer_auth_on_both_transports_is_redacted_from_records(self):
        session = UserSession(x_correlation_id="auth", num_turns=1, conversation=Conversation(session_id="auth"))
        await self.transport._init_aiohttp_client()
        for transport in ("http", "websocket"):
            with patch.dict(os.environ, {"AGENTIC_CACHE_HINTS_TRANSPORT": transport,
                                         "AGENTIC_CACHE_HINTS_API_KEY": "test-secret"}):
                record = await self.transport.send_request(info(self.model, session, 0, final=True),
                                                            {"input": "next", "stream": True})
            self.assertIsNone(record.error)
            self.assertEqual(self.headers[-1]["Authorization"], "Bearer test-secret")
            self.assertNotIn("test-secret", record.model_dump_json())

    async def test_persistent_connection_first_token_and_final_cleanup(self):
        session = UserSession(x_correlation_id="a", num_turns=7, conversation=Conversation(session_id="a"))
        first_tokens = []

        async def first_token(elapsed, event):
            first_tokens.append((elapsed, event.get_json()["delta"]))
            return True

        for index in range(7):
            record = await self.transport.send_request(info(self.model, session, index, final=index == 6),
                {"input": "next", "stream": True, "previous_response_id": f"resp-{index}"},
                first_token_callback=first_token)
            self.assertIsNone(record.error)
            self.assertEqual(len(record.responses), 2)
        self.assertEqual(self.connections, 1)
        self.assertEqual(len(first_tokens), 7)
        self.assertTrue(all(value > 0 and text == "OK" for value, text in first_tokens))
        self.assertTrue(all(body["type"] == "response.create" and "stream" not in body for body in self.bodies))
        self.assertFalse(self.transport._sockets)

    async def test_disconnect_and_cancellation_fail_and_close_connection(self):
        session = UserSession(x_correlation_id="a", num_turns=2, conversation=Conversation(session_id="a"))
        record = await self.transport.send_request(info(self.model, session, 0), {"input": "close"})
        self.assertIsNotNone(record.error)
        self.assertFalse(self.transport._sockets)
        request = info(self.model, session, 1)
        request.cancel_after_ns = 10_000_000
        record = await self.transport.send_request(request, {"input": "wait"})
        self.assertIsNotNone(record.cancellation_perf_ns)
        self.assertEqual(self.bodies[-1]["input"], "wait")
        self.assertFalse(self.transport._sockets)
