"""Run with the pinned vLLM interpreter. The allocator uses no device tensors."""
import json
import socket
import tempfile
import time
import unittest
from pathlib import Path

from agentic_tool_retention import BlockPool, RetainDirective, _Group, _Updates, _expiry


class UpdateTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name) / "update.sock"
        self.listener = _Updates(path)
        self.addCleanup(self.listener.close)
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        self.addCleanup(self.sock.close)
        self.sock.connect(str(path))
        self.pool = BlockPool(8, True, 16)
        self.blocks = self.pool.get_new_blocks(3)
        for scope in ["s", "other"]:
            self.pool.apply_priority_directives(self.blocks, [RetainDirective(50, duration=20)], scope, 16)
        self.pool.free_blocks(self.blocks)
        self.listener.remember("a", "s", [_Group(self.pool, 16, self.blocks)])

    def send(self, ticket="a", priority=71, ttl_ms=8000):
        self.sock.send(json.dumps(dict(ticket=ticket, priority=priority, ttl_ms=ttl_ms)).encode())
        self.listener.drain()

    def priorities(self, scope="s"):
        return [self.pool.priority_eviction_queue._meta[b.block_id].holds[scope].priority for b in self.blocks]

    def test_real_queued_blocks_and_scope_isolation(self):
        free = self.pool.get_num_free_blocks()
        self.send()
        self.assertEqual(self.priorities(), [71] * 3)
        self.assertEqual(self.priorities("other"), [50] * 3)
        self.assertAlmostEqual(_expiry(self.pool, self.blocks[0], "s") - time.monotonic(), 8, delta=0.3)
        self.send(priority=10)
        self.assertEqual(self.priorities(), [71] * 3)
        self.assertEqual(self.pool.get_num_free_blocks(), free)

    def test_malformed_or_stale_message_does_not_override_a_new_hold(self):
        self.sock.send(b"bad")
        self.send(priority=True)
        self.send(ttl_ms=60001)
        self.send(ticket="other")
        self.assertEqual(self.priorities(), [50] * 3)
        self.pool.apply_priority_directives(self.blocks, [RetainDirective(88, duration=10)], "s", 16)
        self.send()
        self.assertEqual(self.priorities(), [88] * 3)

    def test_expired_update_keeps_fallback(self):
        end, scope, groups = self.listener.pending["a"]
        self.listener.pending["a"] = (end - 10, scope, groups)
        self.send()
        self.assertEqual(self.priorities(), [50] * 3)

    def test_lowering_and_recycled_slot(self):
        self.pool.priority_eviction_queue.unprotect(self.blocks[1].block_id)
        self.send(priority=31)
        self.assertEqual(self.pool.priority_eviction_queue._meta[self.blocks[0].block_id].holds["s"].priority, 31)
        self.assertIsNone(_expiry(self.pool, self.blocks[1], "s"))
        self.assertEqual(self.pool.priority_eviction_queue._meta[self.blocks[2].block_id].holds["s"].priority, 50)
