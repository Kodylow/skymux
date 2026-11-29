#!/usr/bin/env python3
"""
Deterministic GEO satellite link simulator for the outside judge.

Models:
  - One-way propagation delay (half_rtt_ms) in each direction + seeded jitter
  - Shared per-seat token-bucket bandwidth cap across all connections
  - Optional cabin :443 PEP middlebox resets under concurrent connection bursts
  - Optional silent carrier blackhole injection (freezes a connection without FIN/RST)
"""
import asyncio
import random
import time
from dataclasses import dataclass, field
from typing import List, Optional, Tuple


@dataclass
class LinkProfile:
    one_way_ms: float = 300.0        # 600ms RTT
    jitter_ms: float = 15.0
    bandwidth_mbps: float = 4.5      # shared per-seat cap
    pep_reset_threshold: int = 0     # if >0, concurrent opens > threshold risk PEP reset
    pep_reset_prob: float = 0.0
    blackhole_at_secs: List[float] = field(default_factory=list)
    seed: int = 42


class TokenBucket:
    def __init__(self, rate_bytes_per_sec: float, burst_bytes: float):
        self.rate = rate_bytes_per_sec
        self.capacity = burst_bytes
        self.tokens = burst_bytes
        self.last = time.monotonic()
        self._lock = asyncio.Lock()

    async def consume(self, nbytes: int):
        if self.rate <= 0:
            return
        async with self._lock:
            now = time.monotonic()
            elapsed = max(0.0, now - self.last)
            self.last = now
            self.tokens = min(self.capacity, self.tokens + elapsed * self.rate)
            if self.tokens >= nbytes:
                self.tokens -= nbytes
                return
            deficit = nbytes - self.tokens
            self.tokens = 0.0
            wait_s = deficit / self.rate
        await asyncio.sleep(wait_s)


class GeoLinkSimulator:
    """
    Forwards TCP connections from `listen_port` to `(upstream_host, upstream_port)`
    through a simulated GEO satellite link.
    """

    def __init__(self, listen_host: str, listen_port: int, upstream_host: str, upstream_port: int, profile: LinkProfile):
        self.listen_host = listen_host
        self.listen_port = listen_port
        self.upstream_host = upstream_host
        self.upstream_port = upstream_port
        self.profile = profile
        self.rng = random.Random(profile.seed)
        bps = (profile.bandwidth_mbps * 1_000_000.0) / 8.0
        self.up_bucket = TokenBucket(bps, max(32768.0, bps * 0.15))
        self.down_bucket = TokenBucket(bps, max(32768.0, bps * 0.15))
        self._server: Optional[asyncio.AbstractServer] = None
        self._active_conns: List[dict] = []
        self._recent_opens: List[float] = []
        self._tasks: List[asyncio.Task] = []
        self.total_bytes_up = 0
        self.total_bytes_down = 0
        self.blackholed_count = 0
        self.pep_resets = 0
        self._conn_seq = 0

    async def start(self) -> int:
        self._server = await asyncio.start_server(self._handle_conn, self.listen_host, self.listen_port)
        port = self._server.sockets[0].getsockname()[1]
        self.listen_port = port
        if self.profile.blackhole_at_secs:
            self._tasks.append(asyncio.create_task(self._blackhole_scheduler()))
        return port

    async def stop(self):
        for t in self._tasks:
            t.cancel()
        for c in list(self._active_conns):
            for w in (c.get("c_writer"), c.get("u_writer")):
                if w:
                    try:
                        w.close()
                    except Exception:
                        pass
        if self._server:
            self._server.close()
            await self._server.wait_closed()

    async def _blackhole_scheduler(self):
        t0 = time.monotonic()
        for target_sec in sorted(self.profile.blackhole_at_secs):
            wait = target_sec - (time.monotonic() - t0)
            if wait > 0:
                await asyncio.sleep(wait)
            # Pick the most active non-blackholed connection and freeze it silently!
            candidates = [c for c in self._active_conns if not c["blackholed"] and c["alive"]]
            if candidates:
                candidates.sort(key=lambda c: c["bytes"], reverse=True)
                victim = candidates[0]
                victim["blackholed"] = True
                self.blackholed_count += 1

    async def _handle_conn(self, c_reader: asyncio.StreamReader, c_writer: asyncio.StreamWriter):
        now = time.monotonic()
        self._conn_seq += 1
        cid = self._conn_seq

        # Simulate cabin :443 PEP burst-reset middlebox (mutate shared list in place)
        self._recent_opens[:] = [t for t in self._recent_opens if now - t < 1.5]
        self._recent_opens.append(now)
        if (
            self.profile.pep_reset_threshold > 0
            and len(self._recent_opens) > self.profile.pep_reset_threshold
            and self.rng.random() < self.profile.pep_reset_prob
        ):
            self.pep_resets += 1
            # Cabin PEP often hangs for 1 RTT before resetting
            await asyncio.sleep(self.profile.one_way_ms / 1000.0)
            c_writer.close()
            return

        # Simulate TCP SYN+SYN/ACK 1-RTT delay on new connection
        syn_delay = max(0.001, (self.profile.one_way_ms * 2.0 + self.rng.uniform(-self.profile.jitter_ms, self.profile.jitter_ms)) / 1000.0)
        await asyncio.sleep(syn_delay)

        try:
            u_reader, u_writer = await asyncio.open_connection(self.upstream_host, self.upstream_port)
        except Exception:
            c_writer.close()
            return

        conn_state = {
            "id": cid,
            "alive": True,
            "blackholed": False,
            "bytes": 0,
            "c_writer": c_writer,
            "u_writer": u_writer,
        }
        self._active_conns.append(conn_state)

        async def pipe(reader: asyncio.StreamReader, writer: asyncio.StreamWriter, bucket: TokenBucket, is_up: bool):
            queue: asyncio.Queue = asyncio.Queue(maxsize=256)

            async def reader_loop():
                try:
                    while True:
                        chunk = await reader.read(16384)
                        if not chunk:
                            await queue.put((time.monotonic() + self.profile.one_way_ms / 1000.0, None))
                            return
                        conn_state["bytes"] += len(chunk)
                        if is_up:
                            self.total_bytes_up += len(chunk)
                        else:
                            self.total_bytes_down += len(chunk)
                        await bucket.consume(len(chunk))
                        jitter = self.rng.uniform(-self.profile.jitter_ms, self.profile.jitter_ms)
                        deliver_at = time.monotonic() + max(0.001, (self.profile.one_way_ms + jitter) / 1000.0)
                        await queue.put((deliver_at, chunk))
                except Exception:
                    try:
                        await queue.put((time.monotonic(), None))
                    except Exception:
                        pass

            async def writer_loop():
                try:
                    while True:
                        deliver_at, chunk = await queue.get()
                        wait = deliver_at - time.monotonic()
                        if wait > 0:
                            await asyncio.sleep(wait)
                        # If blackholed, silently stall forever until peer gives up!
                        while conn_state["blackholed"]:
                            await asyncio.sleep(0.5)
                        if chunk is None:
                            try:
                                if writer.can_write_eof():
                                    writer.write_eof()
                            except Exception:
                                pass
                            return
                        writer.write(chunk)
                        await writer.drain()
                except Exception:
                    pass

            r_task = asyncio.create_task(reader_loop())
            w_task = asyncio.create_task(writer_loop())
            await asyncio.gather(r_task, w_task, return_exceptions=True)

        t1 = asyncio.create_task(pipe(c_reader, u_writer, self.up_bucket, True))
        t2 = asyncio.create_task(pipe(u_reader, c_writer, self.down_bucket, False))
        await asyncio.gather(t1, t2, return_exceptions=True)
        conn_state["alive"] = False
        try:
            self._active_conns.remove(conn_state)
        except ValueError:
            pass
        for w in (c_writer, u_writer):
            try:
                w.close()
            except Exception:
                pass
