"""Regression checks for truncation, session cleanup, and scheduling recovery."""
import asyncio
import json
import os
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import AsyncMock, Mock, patch

from aiperf.common.enums import CreditPhase
from aiperf.common.models import ErrorDetails, RequestRecord, TextResponse
from aiperf.common.hooks import AIPerfHook
from aiperf.credit.callback_handler import CreditCallbackHandler
from aiperf.credit.messages import CreditReturn
from aiperf.credit.structs import Credit, CreditContext
from aiperf.workers.worker import Worker
from aiperf.timing.manager import TimingManager

from agentic_cache_hints.incomplete import ERROR_TYPE, ReplayCreditHandler, ReplayTimingManager, ReplayWorker, mark_incomplete

ENV = {"AGENTIC_CACHE_HINTS_TOOL_LIFECYCLE": "true"}


def credit(phase=CreditPhase.PROFILING, depth=0):
    return Credit(id=1, phase=phase, conversation_id="trace", x_correlation_id="session",
                  root_correlation_id="root", turn_index=2, num_turns=8, issued_at_ns=1, agent_depth=depth)


class IncompleteTests(unittest.IsolatedAsyncioTestCase):
    def test_command_dispatch_uses_replay_handler_instead_of_inherited_hook(self):
        manager = object.__new__(ReplayTimingManager)
        base_hook = SimpleNamespace(func=TimingManager._profile_configure_command.__get__(manager))
        replay_hook = SimpleNamespace(func=ReplayTimingManager._profile_configure_command.__get__(manager))
        manager._hooks = {AIPerfHook.ON_COMMAND: [base_hook, replay_hook]}
        with patch.object(TimingManager, "__init__", return_value=None):
            manager.__init__()
        self.assertEqual(manager._hooks[AIPerfHook.ON_COMMAND], [replay_hook])

    def test_partial_output_is_error_and_prior_errors_are_preserved(self):
        event = {"type": "response.incomplete", "response": {"status": "incomplete",
                 "output": [{"type": "function_call", "arguments": "{"}],
                 "incomplete_details": {"reason": "max_output_tokens"}}}
        record = RequestRecord(responses=[TextResponse(perf_ns=1, text=json.dumps(event))])
        with patch.dict(os.environ, ENV):
            self.assertEqual(mark_incomplete(record).error.type, ERROR_TYPE)
            record.error = ErrorDetails(type="TransportError", message="connection broke")
            self.assertEqual(mark_incomplete(record).error.type, "TransportError")
        record.error = None
        with patch.dict(os.environ, {"AGENTIC_CACHE_HINTS_TOOL_LIFECYCLE": "false"}):
            self.assertIsNone(mark_incomplete(record).error)

    def test_worker_does_not_store_partial_response_and_evicts_chain(self):
        worker = object.__new__(ReplayWorker)
        context = CreditContext(credit=credit(), drop_perf_ns=1,
                                error=ErrorDetails(type=ERROR_TYPE, message="incomplete"))
        record = RequestRecord(error=context.error)
        with patch.dict(os.environ, ENV), patch.object(Worker, "_finalize_session_response") as finalize, \
                patch.object(Worker, "_handle_terminal_disposition") as dispose:
            worker._finalize_session_response(Mock(), context, record)
            finalize.assert_not_called()
            worker._handle_terminal_disposition(context.credit, context, "session")
            terminal = dispose.call_args.args[0]
            self.assertTrue(terminal.is_final_turn)
            self.assertFalse(terminal.has_forks)
            self.assertEqual(context.credit.num_turns, 8)  # Raw record/return retains source turn count.

    async def test_skip_warmup_root_and_profiling_child_preserves_accounting(self):
        for phase, depth in [(CreditPhase.WARMUP, 0), (CreditPhase.PROFILING, 1)]:
            with self.subTest(phase=phase, depth=depth), tempfile.TemporaryDirectory() as directory:
                handler = ReplayCreditHandler(Mock())
                completed = set()
                coordinator = Mock()
                coordinator._root_state.return_value = SimpleNamespace(completed=completed)
                strategy = Mock(_accelerated_warmup_started=True, wants_returns_after_sending_complete=True)
                strategy.credit_issuer.replay_gate._coordinator = coordinator
                strategy.handle_credit_return = AsyncMock()
                progress = Mock(all_credits_returned_event=asyncio.Event(), in_flight=0)
                progress.increment_returned.return_value = True
                context = SimpleNamespace(strategy=strategy, progress=progress, lifecycle=SimpleNamespace(is_complete=False),
                    stop_checker=Mock(), handle_credit_result=AsyncMock())
                handler._phase_handlers[phase] = context
                handler._release_slots_for_return = Mock()
                handler._finish_return_processing = Mock()
                handler._dag_work_pending = Mock(return_value=False)
                handler.router = Mock(_sticky_sessions={"session": SimpleNamespace(parent_final_seen=False, ref_count=1)})
                branches = Mock(_active_joins={}, _future_joins={"session": {7: Mock()}})
                branches.on_child_stopped = AsyncMock()
                handler._branch_orchestrator = branches
                handler._session_tree_registry = Mock()
                original = credit(phase, depth)
                returned = CreditReturn(credit=original, error=str(ErrorDetails(type=ERROR_TYPE, message="incomplete")))
                with patch.dict(os.environ, {**ENV, "AGENTIC_CACHE_HINTS_AUDIT_DIR": directory}):
                    await handler.on_credit_return("worker", returned)
                progress.increment_returned.assert_called_once_with(True, False, errored=True, is_child=depth > 0)
                branches.intercept.assert_not_called()  # A failed turn must not spawn children.
                self.assertNotIn("session", branches._future_joins)
                self.assertEqual({key.turn_index for key in completed}, set(range(3, 8)))
                terminal = strategy.handle_credit_return.call_args.args[0]
                self.assertTrue(terminal.is_final_turn)
                self.assertEqual(terminal.turn_index, 2)
                if depth:
                    branches.on_child_stopped.assert_awaited_once_with("session")
                else:
                    handler._session_tree_registry.on_root_terminal.assert_called_once_with("root")
                self.assertEqual(json.loads((Path(directory) / "incomplete-audit.jsonl").read_text())[
                    "dropped_continuation_turns"], 5)
                self.assertTrue(progress.all_credits_returned_event.is_set())

    async def test_unrelated_error_uses_original_failure_policy(self):
        handler = ReplayCreditHandler(Mock())
        returned = CreditReturn(credit=credit(CreditPhase.WARMUP), error="HTTP 500")
        with patch.dict(os.environ, ENV), patch.object(CreditCallbackHandler, "on_credit_return", new_callable=AsyncMock) as base:
            await handler.on_credit_return("worker", returned)
            base.assert_awaited_once_with("worker", returned)
