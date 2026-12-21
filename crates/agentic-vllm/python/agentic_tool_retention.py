"""Native gateway extension for vLLM 1d73d5f. One async scheduler per private socket.

The gateway registers an ordinary lifecycle hold before generation. Only the
scheduler thread may revise that hold, before the next allocation under load.
No model calls, block references in the allocator, or background threads.
"""
from __future__ import annotations

import json
import os
import socket
import time
from collections import OrderedDict
from dataclasses import dataclass
from pathlib import Path

from vllm.logger import init_logger
from vllm.v1.core.block_pool import BlockPool
from vllm.v1.core.kv_cache_utils import KVCacheBlock
from vllm.v1.core.priority_eviction_queue import RetainDirective
from vllm.v1.core.sched.async_scheduler import AsyncScheduler
from vllm.v1.core.single_type_kv_cache_manager import get_kv_cache_kind
from vllm.v1.kv_cache_interface import KVCacheSpecKind
from vllm.v1.request import RequestStatus

logger = init_logger("vllm.agentic_tool_retention")
_MAX_PENDING = 64
_MAX_BLOCKS = 16384


def _expiry(pool, block, scope):
    # The pinned allocator mutates an existing ScopeHold in place on renewal.
    # Comparing the expiry distinguishes newer generations of the same session.
    meta = pool.priority_eviction_queue._meta.get(block.block_id)
    hold = meta.holds.get(scope) if meta else None
    return hold.expiry if hold else None


@dataclass
class _Group:
    pool: BlockPool
    block_size: int
    blocks: list[KVCacheBlock]
    expiry: float | None = None

    def revise(self, scope, priority, seconds, now):
        # Block objects are pool slots and can be recycled. Only update a
        # contiguous prefix whose original, unexpired scope hold still exists.
        if self.expiry is None or self.expiry <= now:
            return 0
        count = 0
        for block in self.blocks:
            if block.is_null or _expiry(self.pool, block, scope) != self.expiry:
                break
            count += 1
        if count:
            directive = RetainDirective(priority, duration=seconds)
            self.pool.apply_priority_directives(self.blocks[:count], [directive], scope, self.block_size)
        return count


class _Updates:
    def __init__(self, path: Path):
        parent = path.parent.stat()
        if parent.st_uid != os.geteuid() or parent.st_mode & 0o077:
            raise ValueError("AGENTIC_RETENTION_SOCKET requires a private directory owned by the engine user")
        self.path = path
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        self.sock.setblocking(False)
        self.sock.bind(str(path))
        self.pending = OrderedDict()

    def close(self):
        self.sock.close()
        self.path.unlink(missing_ok=True)

    def remember(self, ticket, scope, groups):
        for group in groups:
            group.expiry = _expiry(group.pool, group.blocks[0], scope)
        if len(self.pending) >= _MAX_PENDING:
            self.pending.popitem(last=False)
        self.pending[ticket] = (time.monotonic(), scope, groups)

    def drain(self):
        # Nonblocking and bounded even if a sender misbehaves. While idle there
        # is no eviction, and elapsed idle time must still count against the TTL.
        for _ in range(16):
            try:
                data = self.sock.recv(513)
            except BlockingIOError:
                return
            if len(data) > 512:
                continue
            try:
                msg = json.loads(data)
            except (ValueError, RecursionError):
                continue
            if not isinstance(msg, dict):
                continue
            ticket, priority, ttl = (msg.get(k) for k in ("ticket", "priority", "ttl_ms"))
            if not (isinstance(ticket, str) and type(priority) is int and 1 <= priority <= 100
                    and type(ttl) is int and 1000 <= ttl <= 60000):
                continue
            snapshot = self.pending.pop(ticket, None)
            if snapshot is None:
                continue
            finished, scope, groups = snapshot
            now = time.monotonic()
            remaining = ttl / 1000 - (now - finished)
            count = 0
            if remaining > 0:
                count = sum(group.revise(scope, priority, remaining, now) for group in groups)
            logger.info("tool retention result request_id=%s priority=%d ttl_ms=%d blocks=%d lag_ms=%.2f",
                        ticket, priority, ttl, count, (now - finished) * 1000)


class ToolRetentionScheduler(AsyncScheduler):
    """Use with --async-scheduling and a single local EngineCore."""

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        if not self.scheduler_config.async_scheduling or self.parallel_config.data_parallel_size != 1:
            raise ValueError("tool retention requires async scheduling and one data parallel replica")
        self._updates = _Updates(Path(os.environ["AGENTIC_RETENTION_SOCKET"]))

    def _groups(self, request_id):
        coordinator = self.kv_cache_manager.coordinator
        groups = []
        total = 0
        for group, manager in zip(coordinator.kv_cache_config.kv_cache_groups, coordinator.single_type_managers):
            if not manager.enable_caching or get_kv_cache_kind(group.manager_config, group.distinct_specs) not in (
                KVCacheSpecKind.FULL_ATTENTION, KVCacheSpecKind.MLA_ATTENTION
            ):
                continue
            n = manager.num_cached_block.get(request_id, 0)
            total += n
            if total > _MAX_BLOCKS:
                return []
            blocks = manager.req_to_blocks.get(request_id, [])[:n]
            if blocks:
                groups.append(_Group(manager.block_pool, manager.block_size, blocks))
        return groups

    def _free_request(self, request, delay_free_blocks=False):
        envelope = request.kv_hints
        track = (envelope is not None and envelope.message_id.startswith("tool/infer_")
                 and request.status == RequestStatus.FINISHED_STOPPED and request.session_id)
        groups = self._groups(request.request_id) if track else []
        result = super()._free_request(request, delay_free_blocks)
        if groups:
            # The normal completion hook just applied the fallback hold.
            self._updates.remember(envelope.message_id.removeprefix("tool/"), request.session_id, groups)
        return result

    def schedule(self, throttle_prefills=False):
        self._updates.drain()
        return super().schedule(throttle_prefills)

    def shutdown(self):
        try:
            self._updates.drain()
            self._updates.close()
        finally:
            super().shutdown()
