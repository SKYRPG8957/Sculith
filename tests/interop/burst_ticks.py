"""Measure server cadence only in the protocol client's observed join and play phases."""

import re
import threading
import time

_CADENCE = re.compile(r"SCULITH_BENCH_SERVER_CADENCE tick=(\d+) elapsed_ns=(\d+) work_ns=(\d+)")
_WORLD = re.compile(r"SCULITH_BENCH_WORLD_CADENCE world=(\S+) command_block_tick=\d+ elapsed_ns=(\d+)")
_LIMIT_NS = 50_000_000
CADENCE_CHECK = "tick_p95_within_50_ms_during_join_and_play"


def within_tick_budget(phases):
    """Both phases must be measured, even if one already exceeded its budget."""
    if not isinstance(phases, dict) or phases.keys() != {"join", "play"}:
        return None
    statuses = [phase.get("status") if isinstance(phase, dict) else None for phase in phases.values()]
    if any(status not in ("pass", "over_budget") for status in statuses):
        return None
    return "over_budget" not in statuses


class BurstTicks:
    def __init__(self):
        self._lock = threading.Condition()
        self._ticks = []
        self._markers = {}
        self._world_ends = {}
        self._offset = None

    def record(self, line, observed_ns=None):
        match = _CADENCE.search(line)
        if match is None:
            if world := _WORLD.search(line):
                name, elapsed = world[1], int(world[2])
                with self._lock:
                    _, last = self._world_ends.get(name, (None, None))
                    if last is None or elapsed > last:
                        self._world_ends[name] = last, elapsed
                        if "FINISHED" in self._markers:
                            self._lock.notify_all()
            return
        observed = time.monotonic_ns() if observed_ns is None else observed_ns
        number, elapsed, work = map(int, match.groups())
        # Map the server's monotonic elapsed time to the driver's monotonic clock.
        # A delayed stdout read must not move a whole group of ticks into play.
        with self._lock:
            delay = observed - elapsed
            if self._offset is None or delay < self._offset:
                self._offset = delay
            self._ticks.append((number, elapsed, work))
            if "FINISHED" in self._markers:
                self._lock.notify_all()

    def mark(self, name, observed_ns=None):
        with self._lock:
            self._markers[name] = time.monotonic_ns() if observed_ns is None else observed_ns

    def wait_for_world_tail(self, world, timeout=3):
        """Keep the server alive until the measured world has finished a follow-up tick."""
        def covered():
            # Both cadence events use the same monotonic origin. The scheduler
            # can finish before its world worker. Wait for one more completion
            # in case the first post-play trace was delayed after sampling.
            previous, _ = self._world_ends.get(world, (None, None))
            finish = self._markers.get("FINISHED")
            return (previous is not None and finish is not None and self._offset is not None
                    and previous + self._offset >= finish)

        with self._lock:
            return self._lock.wait_for(covered, timeout=timeout)

    def report(self, timeout=2):
        with self._lock:
            marks = self._markers.copy()
            if "FINISHED" in marks:
                self._lock.wait_for(
                    lambda: bool(self._ticks) and self._ticks[-1][1] + self._offset >= marks["FINISHED"],
                    timeout=timeout,
                )
            ticks = self._ticks.copy()
            offset = self._offset

        windows, phases = [], {}
        for label, first, last in (("join", "JOIN", "PLAY"), ("play", "PLAY", "FINISHED")):
            start, stop = marks.get(first), marks.get(last)
            if start is None or stop is None or start >= stop:
                phases[label] = {"status": "missing_markers"}
                continue
            if not ticks or ticks[0][1] + offset > start or ticks[-1][1] + offset < stop:
                phases[label] = {"status": "incomplete_trace"}
                continue
            rows = [(n, ns) for n, t, ns in ticks if start <= t + offset < stop]
            if not rows:
                phases[label] = {"status": "no_samples"}
                continue
            before = next((n for n, t, _ in reversed(ticks) if t + offset < start), None)
            after = next(n for n, t, _ in ticks if t + offset >= stop)
            if ((before is not None and rows[0][0] != before + 1)
                    or after != rows[-1][0] + 1
                    or any(b[0] != a[0] + 1 for a, b in zip(rows, rows[1:]))):
                phases[label] = {"status": "missing_ticks"}
                continue
            # Evaluate every consecutive window. A short join uses its own ticks.
            count = min(len(rows), 100)
            worst_ns = 0
            for i in range(len(rows) - count + 1):
                ordered = sorted(ns for _, ns in rows[i:i + count])
                p95_ns = ordered[(count * 95 - 1) // 100]
                worst_ns = max(worst_ns, p95_ns)
                windows.append({
                    "phase": label, "n": count, "first_tick": rows[i][0],
                    "p50_ms": ordered[(count - 1) // 2] / 1e6, "p95_ms": p95_ns / 1e6,
                    "p99_ms": ordered[(count * 99 - 1) // 100] / 1e6, "max_ms": ordered[-1] / 1e6,
                })
            phases[label] = {
                "status": "pass" if worst_ns <= _LIMIT_NS else "over_budget",
                "ticks": len(rows), "window": count, "worst_p95_ms": worst_ns / 1e6,
            }

        return {
            "tick_windows": windows,
            "tick_phases": phases,
            "tick_summary": {k: v.get("worst_p95_ms") for k, v in phases.items()},
        }
