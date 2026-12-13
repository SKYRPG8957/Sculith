"""Loopback Java 26.3 viewers for the Bedrock burst driver's shared-world checks."""

import hashlib
import json
import math
import select
import socket
import struct
import threading
import time
from pathlib import Path

from shared_resources import Java, PACKETS
from teleport_chunks import confirm_position

CB = PACKETS["clientbound"]["play"]
SB = PACKETS["serverbound"]["play"]
ROOT = Path(__file__).resolve().parents[2]
ARROW = json.loads((ROOT / "assets/entities.json").read_text(encoding="utf-8"))["arrow"]["id"]
STEP = 50_000_000


def id_hash(ids):
    return hashlib.sha256(",".join(map(str, sorted(ids))).encode("ascii")).hexdigest()


def match_receipts(results, expected_ids, expected_count):
    ids = set(expected_ids)
    digest = id_hash(ids)
    return (
        bool(results) and len(expected_ids) == len(ids) == expected_count
        and all(i > 0 for i in ids)
        and all(
            row["count"] == expected_count and row["duplicates"] == 0 and row["invalid"] == 0
            and row["sha256"] == digest for row in results
        )
    )


class JavaViewer(Java):
    def __init__(self, port, name, child, wave):
        self.position = None
        self.child = child
        self.wave = wave
        self.ids = set()
        self.duplicates = self.invalid = self.corrections = self.sent = 0
        self.first = self.complete = None
        self.moves = 0
        self._inbox = bytearray()
        super().__init__(port, name, view_distance=16)
        try:
            self.socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self.socket.settimeout(15)
            incoming = PACKETS["clientbound"]["config"]
            outgoing = PACKETS["serverbound"]["config"]
            for _ in range(256):
                packet, fields = self.receive()
                if packet == incoming["select_known_packs"]:
                    self.send(outgoing["select_known_packs"], fields.rest())
                elif packet == incoming["keep_alive"]:
                    self.send(outgoing["keep_alive"], fields.take(8))
                elif packet == incoming["finish_configuration"]:
                    self.send(outgoing["finish_configuration"])
                    break
                elif packet == incoming["disconnect"]:
                    raise RuntimeError("Java configuration disconnected")
            else:
                raise RuntimeError("Java configuration incomplete")
            self.send(SB["player_loaded"])
            deadline = time.monotonic() + 40
            while self.position is None:
                self.event()
                if time.monotonic() > deadline:
                    raise TimeoutError("missing Java spawn position")
        except BaseException:
            self.socket.close()
            raise

    def exact(self, length):
        # A single server write can contain every nearby player's movement.
        # Avoid a select and two socket reads per small frame in each of the 25 readers.
        while len(self._inbox) < length:
            block = self.socket.recv(65536)
            if not block:
                raise EOFError("Java connection closed")
            self._inbox.extend(block)
        data = bytes(self._inbox[:length])
        del self._inbox[:length]
        return data

    def readable(self, timeout):
        return bool(self._inbox or select.select([self.socket], [], [], timeout)[0])

    def event(self):
        packet, fields = self.receive()
        if packet == CB["keep_alive"]:
            self.send(SB["keep_alive"], fields.take(8))
        elif packet == CB["chunk_batch_finished"]:
            self.send(SB["chunk_batch_received"], struct.pack(">f", 8.0))
        elif packet == CB["disconnect"]:
            raise RuntimeError("Java client disconnected during play")
        elif packet == CB["player_position"]:
            if self.position is not None:
                self.corrections += 1
            self.position = confirm_position(self, fields)
        elif packet in (CB["move_entity_pos"], CB["move_entity_pos_rot"], CB["entity_position_sync"]):
            self.moves += 1
        elif packet == CB["add_entity"]:
            entity_id = fields.vi()
            fields.take(16)
            if fields.vi() != ARROW:
                return
            pos = tuple(map(math.floor, struct.unpack(">ddd", fields.take(24))))
            if pos != self.child:
                return
            if entity_id in self.ids:
                self.duplicates += 1
            elif len(self.ids) >= self.wave or entity_id == 0:
                self.invalid += 1
            else:
                self.ids.add(entity_id)
                if len(self.ids) == 1:
                    self.first = time.time_ns()
                if len(self.ids) == self.wave:
                    self.complete = time.time_ns()

    def move(self, index):
        x, y, z = self.position
        n = self.sent + 1
        x += 0.75 * math.sin(n / 10 + index / 4)
        z += 0.60 * math.sin(n / 12 + index / 8)
        self.socket.sendall(
            self.frame(SB["move_player_pos"], struct.pack(">dddB", x, y, z, 1))
            + self.frame(SB["client_tick_end"])
        )
        self.sent = n


class JavaCohort:
    """Join before the Bedrock login burst. Start movement at the common PLAY marker."""

    def __init__(self, port, count, arena, wave, seconds):
        x, y, z = arena
        self.child = (x + 11, y + 4, z + 8)
        self.port, self.wave, self.seconds = port, wave, seconds
        self.rows = [{} for _ in range(count)]
        self.ready = [threading.Event() for _ in self.rows]
        self.finish = threading.Event()
        self.start_ns = None
        self.threads = []

    def join(self):
        deadline = time.monotonic() + 80
        for i in range(len(self.rows)):
            worker = threading.Thread(target=self._run, args=(i,), daemon=True)
            self.threads.append(worker)
            worker.start()
        if not all(e.wait(max(0, deadline - time.monotonic())) for e in self.ready):
            raise TimeoutError("Java cohort did not finish joining")
        failures = [r["error"] for r in self.rows if "error" in r]
        if failures:
            raise RuntimeError(f"Java join failed: {failures[0]}")

    def start(self, play_unix_ns):
        self.start_ns = time.monotonic_ns() + play_unix_ns - time.time_ns()

    def _run(self, index):
        row = self.rows[index]
        viewer = None
        try:
            viewer = JavaViewer(self.port, f"BenchJ{index:03}", self.child, self.wave)
            self.ready[index].set()
            origin = viewer.moves
            cpu = time.thread_time_ns()
            while not self.finish.is_set():
                timeout = 0.02
                if self.start_ns is not None:
                    now = time.monotonic_ns()
                    remaining = self.start_ns + (viewer.sent + 1) * STEP - now
                    if remaining <= 0 and now < self.start_ns + self.seconds * 1_000_000_000:
                        viewer.move(index)
                        continue
                    if remaining > 0:
                        timeout = min(timeout, remaining / 1e9)
                else:
                    origin = viewer.moves
                    cpu = time.thread_time_ns()
                if viewer.readable(timeout):
                    viewer.event()
            row.update(
                index=index, sent=viewer.sent, corrections=viewer.corrections,
                observed_moves=viewer.moves - origin, cpu_ns=time.thread_time_ns() - cpu,
                count=len(viewer.ids), duplicates=viewer.duplicates, invalid=viewer.invalid,
                sha256=id_hash(viewer.ids), first_unix_ns=viewer.first, complete_unix_ns=viewer.complete,
            )
        except Exception as error:
            row["error"] = str(error)
        finally:
            if viewer is not None:
                viewer.socket.close()
            self.ready[index].set()

    def close(self):
        self.finish.set()
        deadline = time.monotonic() + 20
        for worker in self.threads:
            worker.join(max(0, deadline - time.monotonic()))

    def report(self, bedrock, play_unix_ns):
        end = (play_unix_ns or 0) + self.seconds * 1_000_000_000
        all_present = all(r and "error" not in r for r in self.rows)
        ids = bedrock.get("common_runtime_ids", [])
        verified = (
            all_present and play_unix_ns is not None and self.wave and bedrock.get("identical_ids") is True
            and match_receipts(self.rows, ids, self.wave)
            and all(play_unix_ns <= r["first_unix_ns"] <= r["complete_unix_ns"] <= end for r in self.rows)
        )
        return {
            "protocol": 777, "viewers": self.rows,
            "complete": all_present,
            "moving": all_present and all(
                r["sent"] >= 0.95 * 20 * self.seconds and r["observed_moves"] > 0 for r in self.rows
            ),
            "ids_match_bedrock": bool(verified),
        }
