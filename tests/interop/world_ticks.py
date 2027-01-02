"""Read the measured world's completion timestamps from Sculith's tick profile."""

import csv
from dataclasses import dataclass
from pathlib import Path

SECOND = 1_000_000_000
TICK = SECOND // 20
WINDOW = 100
# A steady world drifts by at most 2.5 ms between two starts on the release runners.
MAX_SLIP = TICK // 10


@dataclass(frozen=True)
class WorldTick:
    number: int
    start_ns: int
    end_ns: int
    players: int
    entities: int
    coordinated: bool
    phases_ns: tuple[int, int, int, int] | None = None
    movement_ns: int = 0

    @property
    def body_ns(self):
        return self.end_ns - self.start_ns

    @property
    def work_ns(self):
        # Charge between-tick walks to the next world step. Leave the start
        # and end clocks intact for TPS and attribution of scheduling jitter.
        return self.body_ns + self.movement_ns


def read_world(path, world):
    """Align monotonic tick times to the profile's single Unix time anchor."""
    ticks = []
    with Path(path).open(encoding="utf-8", newline="") as stream:
        rows = csv.reader(stream, delimiter="\t")
        meta = next(rows, [])
        if len(meta) != 5 or meta[:2] != ["meta", "1"]:
            raise ValueError("missing v1 tick profile header")
        if int(meta[3]) != 0:
            raise ValueError(f"tick profiler dropped {meta[3]} records")
        anchor = int(meta[2])
        movement = None
        for row in rows:
            if row[:2] == ["movement", world]:
                if movement or len(row) != 4 or int(row[3]) < 0:
                    raise ValueError("invalid between-tick movement record")
                movement = (int(row[2]), int(row[3]))
                continue
            if row[:2] != ["world", world]:
                continue
            if len(row) != 12 or row[11] not in ("0", "1"):
                raise ValueError("unsupported world tick record")
            if movement and movement[0] != int(row[2]):
                raise ValueError("movement belongs to a different tick")
            ticks.append(WorldTick(
                int(row[2]), anchor + int(row[3]), anchor + int(row[4]),
                int(row[9]), int(row[10]), row[11] == "1",
                (int(row[5]), int(row[6]), int(row[7]), int(row[8])),
                movement[1] if movement else 0,
            ))
            movement = None
        if movement:
            raise ValueError("incomplete movement record")
    if not ticks:
        raise ValueError("the command's world is absent from the tick profile")
    return ticks


def measure(ticks, start_ns, seconds, players, *, entities=None, wave_tick=None):
    """Check every complete 100-tick window during the specified wall-clock interval."""
    end_ns = start_ns + seconds * SECOND
    if not ticks:
        raise ValueError("empty world profile")
    if ticks[0].end_ns > start_ns or ticks[-1].end_ns < end_ns:
        raise ValueError(
            "the profile does not span the whole measurement: "
            f"start_margin_ns={start_ns - ticks[0].end_ns} end_margin_ns={ticks[-1].end_ns - end_ns}"
        )
    # Check both adjacent records too. Losing an edge tick must not shorten the test.
    start = next(i for i, tick in enumerate(ticks) if tick.end_ns >= start_ns)
    stop = next(i for i, tick in enumerate(ticks) if tick.end_ns >= end_ns)
    selected = ticks[start:stop]
    if len(selected) < WINDOW:
        raise ValueError("fewer than 100 measured ticks")
    for i in range(max(1, start), stop + 1):
        prev, tick = ticks[i - 1], ticks[i]
        if tick.number != prev.number + 1 or tick.end_ns <= prev.end_ns:
            raise ValueError(f"missing or unordered tick before {tick.number}")
    if any(t.players != players or t.body_ns < 0 or t.movement_ns < 0 for t in selected):
        raise ValueError("player count changed or a tick has negative duration")
    if entities is not None and any(t.entities != entities for t in selected):
        raise ValueError("entity population changed during the hold")
    if wave_tick is not None and not any(t.number == wave_tick for t in selected):
        raise ValueError("the command block ran outside the measured interval")

    durations = [t.work_ns for t in selected]
    worst_ns, index = max(
        (sorted(durations[i:i + WINDOW])[94], i)
        for i in range(len(durations) - WINDOW + 1)
    )
    span = selected[-1].end_ns - selected[0].end_ns
    budget = (len(selected) - 1) * TICK
    delta = span - budget
    # Ticks start on a fixed schedule and never early, so no server completes them
    # above 20 TPS. A positive delta below one tick only says that the last tick took
    # longer than the first. A sustained slowdown moves the starts. Losing 0.01% of a
    # minute already exceeds the limit.
    slip = selected[-1].start_ns - selected[0].start_ns - budget
    rate_ok = slip < MAX_SLIP and delta < TICK
    return {
        "start_unix_ns": start_ns,
        "duration_seconds": seconds,
        "players": players,
        "first_tick": selected[0].number,
        "last_tick": selected[-1].number,
        "completed_ticks": len(selected),
        "completed_per_second": len(selected) / seconds,
        "completion_span_ns": span,
        "completion_tps": (len(selected) - 1) * SECOND / span,
        "completion_delta_ns": delta,
        "schedule_slip_ns": slip,
        "whole_ticks_over_budget": max(delta, 0) // TICK,
        "worst_100_p95_ms": worst_ns / 1e6,
        "worst_window_first": selected[index].number,
        "worst_window_last": selected[index + WINDOW - 1].number,
        "maximum_ms": max(durations) / 1e6,
        "ticks_above_50_ms": sum(x > TICK for x in durations),
        "coordinated_ticks": sum(t.coordinated for t in selected),
        "min_entities": min(t.entities for t in selected),
        "max_entities": max(t.entities for t in selected),
        "tps_passed": rate_ok,
        "p95_passed": worst_ns <= TICK,
        "passed": rate_ok and worst_ns <= TICK,
    }


def timing_breakdown(ticks, metrics, command_tick=None):
    """Explain the measured interval without changing its endpoints or pass criteria."""
    selected = [t for t in ticks if metrics["first_tick"] <= t.number <= metrics["last_tick"]]
    if len(selected) != metrics["completed_ticks"] or len(selected) < 2:
        raise ValueError("world timing details are incomplete")
    first, last = selected[0], selected[-1]
    start_delta = last.start_ns - first.start_ns - (len(selected) - 1) * TICK
    work_delta = last.body_ns - first.body_ns
    if start_delta + work_delta != metrics["completion_delta_ns"]:
        raise ValueError("world timing details do not match the measured interval")

    detail = {
        "start_delta_ns": start_delta,
        "work_delta_ns": work_delta,
        "max_completion_gap_ms": max(b.end_ns - a.end_ns for a, b in zip(selected, selected[1:])) / 1e6,
    }
    if any(t.movement_ns for t in selected):
        detail["between_tick_movement_total_ms"] = sum(t.movement_ns for t in selected) / 1e6
        detail["between_tick_movement_max_ms"] = max(t.movement_ns for t in selected) / 1e6
    if all(t.phases_ns is not None for t in selected):
        names = ("prelude", "snapshot", "visibility", "packets", "remaining")
        totals = [0] * len(names)
        for tick in selected:
            phases = (*tick.phases_ns, tick.body_ns - sum(tick.phases_ns))
            if min(phases) < 0:
                raise ValueError(f"invalid phase duration in tick {tick.number}")
            for index, ns in enumerate(phases):
                totals[index] += ns
            if tick is first or tick is last or tick.number == command_tick:
                durations = {key: ns / 1e6 for key, ns in zip(names, phases, strict=True)}
                if tick is first:
                    detail["first_tick_ms"] = durations
                if tick is last:
                    detail["last_tick_ms"] = durations
                if tick.number == command_tick:
                    detail["command_tick_ms"] = durations
        detail["mean_ms"] = {name: ns / len(selected) / 1e6 for name, ns in zip(names, totals, strict=True)}
    return detail


def world_report(path, wave, start_ns, seconds, players, hold_seconds=0):
    ticks = read_world(path, wave["world"])
    result = {"play": measure(
        ticks, start_ns, seconds, players, wave_tick=wave["command_block_tick"],
    )}
    if hold_seconds:
        hold_start = wave["hold_start_unix_ns"]
        if hold_start < start_ns or hold_start + hold_seconds * SECOND > start_ns + seconds * SECOND:
            raise ValueError("hold interval fell outside play")
        result["hold"] = measure(
            ticks, hold_start, hold_seconds, players, entities=wave["live_arrow_count"],
        )
    return result
