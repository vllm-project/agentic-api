"""Terminate incomplete live replay chains using AgentX 1.0.14's lifecycle hooks.

Raw request records remain errors. Only the scheduler treats a truncated chain
as terminal, freeing its lane without fabricating an assistant/tool response.
"""
import json
import os
from pathlib import Path

from msgspec.structs import replace

from aiperf.common.enums import CommandType, CreditPhase
from aiperf.common.hooks import AIPerfHook, on_command
from aiperf.common.models import ErrorDetails
from aiperf.credit.callback_handler import CreditCallbackHandler
from aiperf.timing.manager import TimingManager
from aiperf.timing.replay_dependencies import ReplayTurnKey
from aiperf.workers.worker import Worker

from .lifecycle import enabled

ERROR_TYPE = "IncompleteReplayResponse"


def is_incomplete(error):
    if isinstance(error, ErrorDetails):
        return error.type == ERROR_TYPE
    return isinstance(error, str) and f"type='{ERROR_TYPE}'" in error


def mark_incomplete(record):
    if not enabled() or record.error is not None:
        return record
    for response in record.responses:
        event = response.get_json()
        if isinstance(event, dict) and (event.get("type") == "response.incomplete"
                                       or event.get("status") == "incomplete"):
            details = event.get("response", event).get("incomplete_details") or {}
            record.error = ErrorDetails(type=ERROR_TYPE,
                                       message=f"Incomplete response: {details.get('reason', 'unspecified')}")
            break
    return record


class ReplayWorker(Worker):
    def _finalize_session_response(self, session, credit_context, record, request_info=None):
        if is_incomplete(record.error):
            # The transport already emitted the original error record. Do not
            # capture a partial call or overwrite the last good response ID.
            return
        return super()._finalize_session_response(session, credit_context, record, request_info)

    def _handle_terminal_disposition(self, credit, credit_context, x_correlation_id):
        if enabled() and is_incomplete(credit_context.error):
            credit = replace(credit, num_turns=credit.turn_index + 1, has_forks=False)
        super()._handle_terminal_disposition(credit, credit_context, x_correlation_id)


class ReplayCreditHandler(CreditCallbackHandler):
    """Keep error accounting while ending only the incomplete conversation.

    Successful/error/cancellation returns other than this explicitly classified
    outcome use the unmodified AgentX handler. The skip path never intercepts a
    failed turn to spawn children or sends its next tool result.
    """

    async def on_credit_return(self, worker_id, credit_return):
        if not enabled() or not is_incomplete(credit_return.error) or credit_return.cancelled:
            return await super().on_credit_return(worker_id, credit_return)
        credit = credit_return.credit
        key = self._phase_key(credit.phase, credit.phase_index)
        handler = self._phase_handlers.get(key)
        if handler is None or handler.lifecycle.is_complete:
            return
        strategy = handler.strategy
        if credit.phase == CreditPhase.WARMUP and not strategy._accelerated_warmup_started:
            raise RuntimeError("Skipping incomplete warmup requires live replay starting at turn zero")
        if directory := os.environ.get("AGENTIC_CACHE_HINTS_AUDIT_DIR"):
            entry = {"phase": str(credit.phase), "conversation_id": credit.conversation_id,
                     "correlation_id": credit.x_correlation_id, "turn_index": credit.turn_index,
                     "agent_depth": credit.agent_depth,
                     "dropped_continuation_turns": credit.num_turns - credit.turn_index - 1}
            with (Path(directory) / "incomplete-audit.jsonl").open("a") as stream:
                stream.write(json.dumps(entry) + "\n")

        terminal = replace(credit, num_turns=credit.turn_index + 1, has_forks=False)
        returned = replace(credit_return, credit=terminal)
        final_returned = handler.progress.increment_returned(
            True, False, errored=True, is_child=credit.agent_depth > 0)
        if not credit_return.first_token_sent:
            handler.progress.increment_prefill_released()
        self._release_slots_for_return(key, terminal, returned, final_returned, handler)
        if handler.handle_credit_result is not None:
            await handler.handle_credit_result(returned)

        # The dependency ledger tracks terminal outcomes, not successful
        # inferences. Retire omitted turns so other live streams do not wait
        # forever on a conversation that will never issue them. No request or
        # successful metric is emitted for these omitted turns.
        coordinator = strategy.credit_issuer.replay_gate._coordinator
        if coordinator is not None:
            state = coordinator._root_state(credit.effective_root_correlation_id)
            state.completed.update(ReplayTurnKey(credit.conversation_id, index)
                                   for index in range(credit.turn_index + 1, credit.num_turns))
        strategy.observe_credit_return(terminal)
        branches = self._branch_orchestrator
        if branches is not None:
            # Earlier children may still finish; their joins must not revive
            # the failed parent's continuation. Existing children drain normally.
            branches._active_joins.pop(credit.x_correlation_id, None)
            branches._future_joins.pop(credit.x_correlation_id, None)
            branches._release_parent_slot_if_drained(credit.x_correlation_id)
            if credit.agent_depth > 0:
                await branches.on_child_stopped(credit.x_correlation_id)

        router = self.router
        entry = router._sticky_sessions.get(credit.x_correlation_id)
        if entry is not None and not entry.parent_final_seen:
            entry.parent_final_seen = True
            entry.ref_count -= 1
        router.evict_unclaimed_sticky(credit.x_correlation_id)
        if credit.agent_depth == 0 and self._tree_registry_engaged(terminal):
            self._session_tree_registry.on_root_terminal(credit.effective_root_correlation_id)
        if (handler.stop_checker.can_send_any_turn()
                or strategy.wants_returns_after_sending_complete or credit.agent_depth > 0):
            await strategy.handle_credit_return(terminal, error=credit_return.error)
        if final_returned and not self._dag_work_pending(terminal):
            handler.progress.all_credits_returned_event.set()
        self._finish_return_processing(handler)


class ReplayTimingManager(TimingManager):
    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        # AgentX collects base-class hooks first and invokes only the first
        # matching command hook. Replace that registration explicitly; merely
        # overriding the decorated method leaves the base handler active.
        self._hooks[AIPerfHook.ON_COMMAND] = [
            hook for hook in self._hooks[AIPerfHook.ON_COMMAND]
            if hook.func.__func__ is not TimingManager._profile_configure_command]

    @on_command(CommandType.PROFILE_CONFIGURE)
    async def _profile_configure_command(self, message):
        await super()._profile_configure_command(message)
        if not enabled():
            return
        orchestrator = self._phase_orchestrator
        handler = ReplayCreditHandler(
            orchestrator._concurrency_manager,
            session_tree_registry=orchestrator._session_tree_registry,
            on_warmup_abort=orchestrator._phase_publisher.publish_profile_cancel)
        handler.router = self.sticky_router
        orchestrator._callback_handler = handler
        self.sticky_router.set_return_callback(handler.on_credit_return)
        self.sticky_router.set_first_token_callback(handler.on_first_token)
