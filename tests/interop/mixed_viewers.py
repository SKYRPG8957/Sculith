"""Loopback Java 26.3 through 26.4.1 viewers for the Bedrock burst driver's shared-world checks."""

import hashlib
import json
import math
import select
import socket
import struct
import threading
import time

from java_profiles import PROFILES, wire_id
from shared_resources import Java, ROOT
from teleport_chunks import confirm_position

ARROW = json.loads((ROOT / "assets/entities.json").read_text(encoding="utf-8"))["arrow"]["id"]
ARROWS = {p: wire_id(p, "entity_type", ARROW) for p in PROFILES}
STEP = 50_000_000


def order_hash(ids):
    return hashlib.sha256(",".join(map(str, ids)).encode("ascii")).hexdigest()


def id_hash(ids):
    return order_hash(sorted(ids))


def match_order(results, ordered_ids, expected_count):
    if not results or not ordered_ids or len(ordered_ids) != expected_count:
        return False
    digest = order_hash(ordered_ids)
    return all(row.get("order_sha256") == digest for row in results)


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
    def __init__(self, port, name, child, wave, protocol):
        profile = PROFILES[protocol]
        self.cb = profile["clientbound"]["play"]
        self.sb = profile["serverbound"]["play"]
        self.arrow = ARROWS[protocol]
        self.position = None
        self.child = child
        self.wave = wave
        self.ids = {}  # Preserve delivery order while detecting duplicate IDs.
        self.duplicates = self.invalid = self.corrections = self.sent = 0
        self.first = self.complete = None
        self.moves = 0
        self._inbox = bytearray()
        super().__init__(port, name, view_distance=16, protocol=protocol)
        try:
            self.socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self.socket.settimeout(15)
            incoming = profile["clientbound"]["config"]
            outgoing = profile["serverbound"]["config"]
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
            self.send(self.sb["player_loaded"])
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
        if packet == self.cb["keep_alive"]:
            self.send(self.sb["keep_alive"], fields.take(8))
        elif packet == self.cb["chunk_batch_finished"]:
            self.send(self.sb["chunk_batch_received"], struct.pack(">f", 8.0))
        elif packet == self.cb["disconnect"]:
            raise RuntimeError("Java client disconnected during play")
        elif packet == self.cb["player_position"]:
            if self.position is not None:
                self.corrections += 1
            self.position = confirm_position(self, fields)
        elif packet in (self.cb["move_entity_pos"], self.cb["move_entity_pos_rot"], self.cb["entity_position_sync"]):
            self.moves += 1
        elif packet == self.cb["add_entity"]:
            entity_id = fields.vi()
            fields.take(16)
            if fields.vi() != self.arrow:
                return
            pos = tuple(map(math.floor, struct.unpack(">ddd", fields.take(24))))
            if pos != self.child:
                return
            if entity_id in self.ids:
                self.duplicates += 1
            elif len(self.ids) >= self.wave or entity_id == 0:
                self.invalid += 1
            else:
                self.ids[entity_id] = None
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
            self.frame(self.sb["move_player_pos"], struct.pack(">dddB", x, y, z, 1))
            + self.frame(self.sb["client_tick_end"])
        )
        self.sent = n


class JavaCohort:
    """Join before the Bedrock login burst. Start movement at the common PLAY marker."""

    def __init__(self, port, count, arena, wave, seconds, protocols=(779,)):
        if not protocols or len(protocols) > count or len(set(protocols)) != len(protocols):
            raise ValueError("each requested Java version must have a distinct viewer")
        self.protocols = protocols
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
            protocol = self.protocols[index % len(self.protocols)]
            row["protocol"] = protocol
            viewer = JavaViewer(self.port, f"BenchJ{index:03}", self.child, self.wave, protocol)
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
                sha256=id_hash(viewer.ids), order_sha256=order_hash(viewer.ids),
                first_unix_ns=viewer.first, complete_unix_ns=viewer.complete,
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
            "protocol": self.protocols[0] if len(self.protocols) == 1 else list(self.protocols),
            "viewers": self.rows,
            "complete": all_present,
            "moving": all_present and all(
                r["sent"] >= 0.95 * 20 * self.seconds and r["observed_moves"] > 0 for r in self.rows
            ),
            "ids_match_bedrock": bool(verified),
            "order_matches_bedrock": bool(verified) and match_order(
                self.rows, bedrock.get("common_arrival_order"), self.wave,
            ),
        }
