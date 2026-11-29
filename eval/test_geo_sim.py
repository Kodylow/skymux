#!/usr/bin/env python3
"""Unit tests for eval/geo_sim.py."""
import asyncio
import sys
import time
import unittest
from pathlib import Path

EVAL_DIR = str(Path(__file__).resolve().parent)
if EVAL_DIR not in sys.path:
    sys.path.insert(0, EVAL_DIR)

from geo_sim import GeoLinkSimulator, LinkProfile


class GeoLinkSimulatorShutdownTests(unittest.IsolatedAsyncioTestCase):
    async def _start_echo_upstream(self):
        async def handle_echo(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
            try:
                while True:
                    data = await reader.read(4096)
                    if not data:
                        break
                    writer.write(data)
                    await writer.drain()
            except Exception:
                pass
            finally:
                try:
                    writer.close()
                except Exception:
                    pass

        server = await asyncio.start_server(handle_echo, "127.0.0.1", 0)
        port = server.sockets[0].getsockname()[1]
        return server, port

    async def test_stop_returns_promptly_with_blackholed_connection(self):
        upstream, upstream_port = await self._start_echo_upstream()
        sim = GeoLinkSimulator(
            "127.0.0.1",
            0,
            "127.0.0.1",
            upstream_port,
            LinkProfile(one_way_ms=10.0, jitter_ms=0.0, bandwidth_mbps=10.0),
        )
        c_writer = None
        try:
            sim_port = await sim.start()
            c_reader, c_writer = await asyncio.open_connection("127.0.0.1", sim_port)

            # Confirm traffic flows before blackholing.
            c_writer.write(b"ping")
            await c_writer.drain()
            self.assertEqual(await asyncio.wait_for(c_reader.readexactly(4), timeout=2.0), b"ping")
            self.assertEqual(len(sim._active_conns), 1)

            # Freeze the active connection and push data so writer_loop enters the blackhole stall.
            conn = sim._active_conns[0]
            conn["blackholed"] = True
            c_writer.write(b"stalled-payload")
            await c_writer.drain()
            await asyncio.sleep(0.05)

            # stop() must clear blackholed state, cancel pipe tasks, and finish promptly
            # even while the client socket remains open.
            t0 = time.monotonic()
            await asyncio.wait_for(sim.stop(), timeout=1.0)
            elapsed = time.monotonic() - t0

            self.assertLess(elapsed, 0.5)
            self.assertFalse(conn["blackholed"])
            self.assertEqual(sim._active_conns, [])
            self.assertEqual(sim._conn_tasks, set())
            self.assertEqual(sim._tasks, [])
        finally:
            if c_writer is not None:
                c_writer.close()
                try:
                    await c_writer.wait_closed()
                except Exception:
                    pass
            upstream.close()
            if hasattr(upstream, "close_clients"):
                upstream.close_clients()
            await upstream.wait_closed()

    async def test_stop_returns_promptly_with_scheduled_blackhole(self):
        upstream, upstream_port = await self._start_echo_upstream()
        sim = GeoLinkSimulator(
            "127.0.0.1",
            0,
            "127.0.0.1",
            upstream_port,
            LinkProfile(
                one_way_ms=10.0,
                jitter_ms=0.0,
                bandwidth_mbps=10.0,
                blackhole_at_secs=[0.05, 60.0],
            ),
        )
        c_writer = None
        try:
            sim_port = await sim.start()
            c_reader, c_writer = await asyncio.open_connection("127.0.0.1", sim_port)
            c_writer.write(b"hello")
            await c_writer.drain()
            self.assertEqual(await asyncio.wait_for(c_reader.readexactly(5), timeout=2.0), b"hello")

            # Wait for the first scheduled blackhole to freeze the active connection.
            deadline = time.monotonic() + 2.0
            while sim.blackholed_count == 0 and time.monotonic() < deadline:
                await asyncio.sleep(0.01)
            self.assertEqual(sim.blackholed_count, 1)

            c_writer.write(b"after-blackhole")
            await c_writer.drain()
            await asyncio.sleep(0.05)

            t0 = time.monotonic()
            await asyncio.wait_for(sim.stop(), timeout=1.0)
            elapsed = time.monotonic() - t0

            self.assertLess(elapsed, 0.5)
            self.assertEqual(sim._active_conns, [])
            self.assertEqual(sim._tasks, [])
        finally:
            if c_writer is not None:
                c_writer.close()
                try:
                    await c_writer.wait_closed()
                except Exception:
                    pass
            upstream.close()
            if hasattr(upstream, "close_clients"):
                upstream.close_clients()
            await upstream.wait_closed()

    async def test_stop_returns_promptly_during_syn_delay(self):
        upstream, upstream_port = await self._start_echo_upstream()
        sim = GeoLinkSimulator(
            "127.0.0.1",
            0,
            "127.0.0.1",
            upstream_port,
            LinkProfile(one_way_ms=2000.0, jitter_ms=0.0, bandwidth_mbps=10.0),
        )
        c_writer = None
        try:
            sim_port = await sim.start()
            _c_reader, c_writer = await asyncio.open_connection("127.0.0.1", sim_port)
            # Let _handle_conn enter the 4s SYN delay.
            await asyncio.sleep(0.05)

            t0 = time.monotonic()
            await asyncio.wait_for(sim.stop(), timeout=1.0)
            elapsed = time.monotonic() - t0

            self.assertLess(elapsed, 0.5)
            self.assertEqual(sim._conn_tasks, set())
        finally:
            if c_writer is not None:
                c_writer.close()
                try:
                    await c_writer.wait_closed()
                except Exception:
                    pass
            upstream.close()
            if hasattr(upstream, "close_clients"):
                upstream.close_clients()
            await upstream.wait_closed()


if __name__ == "__main__":
    unittest.main()
