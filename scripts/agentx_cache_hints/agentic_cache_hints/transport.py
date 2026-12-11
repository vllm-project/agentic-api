"""Responses WebSocket delivery using AgentX's existing event/metric pipeline."""
import asyncio
import json
import os
import time

import aiohttp

from aiperf.common.hooks import on_stop
from aiperf.common.models import ErrorDetails, RequestRecord, SSEMessage
from aiperf.common.redact import redact_headers
from aiperf.transports.aiohttp_transport import AioHttpTransport

from .lifecycle import audit_tool_timing


class ResponsesTransport(AioHttpTransport):
    """HTTP by default; opt-in persistent WebSocket per replayed conversation."""

    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        self._ws_client = None
        self._sockets = {}
        self._active = set()

    def build_headers(self, request_info):
        headers = super().build_headers(request_info)
        if api_key := os.environ.get("AGENTIC_CACHE_HINTS_API_KEY"):
            headers["Authorization"] = f"Bearer {api_key}"
        return headers

    @on_stop
    async def _close_websockets(self):
        for connection in self._sockets.values():
            await connection.close()
        self._sockets.clear()
        if self._ws_client is not None:
            await self._ws_client.close()
            self._ws_client = None

    async def send_request(self, request_info, payload, *, first_token_callback=None):
        record = await self._send_request(request_info, payload, first_token_callback=first_token_callback)
        audit_tool_timing(request_info, payload, record)
        return record

    async def _send_request(self, request_info, payload, *, first_token_callback=None):
        if os.environ.get("AGENTIC_CACHE_HINTS_TRANSPORT") != "websocket":
            return await super().send_request(request_info, payload, first_token_callback=first_token_callback)
        key = request_info.x_correlation_id
        if key in self._active:
            raise ValueError("Concurrent requests on one Responses WebSocket conversation")
        self._active.add(key)
        headers = self.build_headers(request_info)
        record = RequestRecord(request_headers=redact_headers(headers))
        failed = True
        cancel_deadline = None
        try:
            timeout = self.model_endpoint.endpoint.timeout
            async with asyncio.timeout(timeout) as deadline:
                if self._ws_client is None:
                    self._ws_client = aiohttp.ClientSession()
                connection = self._sockets.get(key)
                if connection is None:
                    url = self.build_url(request_info).replace("https://", "wss://", 1).replace("http://", "ws://", 1)
                    connection = await self._ws_client.ws_connect(url, headers=headers, max_msg_size=64 * 1024 * 1024)
                    self._sockets[key] = connection
                body = json.loads(payload) if isinstance(payload, bytes) else dict(payload)
                body.pop("stream", None)
                await connection.send_json({**body, "type": "response.create"})
                if request_info.cancel_after_ns is not None:
                    cancel_deadline = asyncio.get_running_loop().time() + request_info.cancel_after_ns / 1e9
                    deadline.reschedule(min(deadline.when(), cancel_deadline))
                # AgentX's record status denotes a successful application
                # request. The WebSocket upgrade itself returned HTTP 101.
                record.status = 200
                first_token = False
                async for frame in connection:
                    if frame.type != aiohttp.WSMsgType.TEXT:
                        raise RuntimeError(f"Unexpected Responses WebSocket frame: {frame.type}")
                    now = time.perf_counter_ns()
                    event = json.loads(frame.data)
                    # Preserve the JSON event and receive time in the event
                    # container consumed by AgentX's Responses endpoint.
                    message = SSEMessage.parse(f"data: {frame.data}\n\n", now)
                    record.responses.append(message)
                    if record.recv_start_perf_ns is None:
                        record.recv_start_perf_ns = now
                    if first_token_callback and not first_token:
                        first_token = await first_token_callback(now - record.start_perf_ns, message)
                    kind = event.get("type")
                    if kind in {"error", "response.failed"}:
                        raise RuntimeError(f"Responses WebSocket failed: {event}")
                    if kind in {"response.completed", "response.incomplete"}:
                        failed = kind != "response.completed"
                        break
                else:
                    raise RuntimeError("Responses WebSocket closed before a terminal event")
        except asyncio.CancelledError:
            record.cancellation_perf_ns = time.perf_counter_ns()
            raise
        except Exception as error:
            if cancel_deadline is not None and asyncio.get_running_loop().time() >= cancel_deadline:
                record.cancellation_perf_ns = time.perf_counter_ns()
            record.error = ErrorDetails.from_exception(error)
        finally:
            record.end_perf_ns = time.perf_counter_ns()
            self._active.discard(key)
            if failed or request_info.is_final_turn:
                if connection := self._sockets.pop(key, None):
                    await connection.close()
        return record
