"""Inspect a dedicated instrumented run independently of the candidate scores."""

import csv
from pathlib import Path
import re


# Input times by edition are nested in player input time. Entity work starts
# after the player phases. Counts and timestamps are not durations.
COLUMNS = {
    "player": (16, {
        3: "input", 4: "simulation", 5: "cache_clear", 6: "push", 7: "touch",
        8: "bedrock_input", 9: "bedrock_longest", 10: "bedrock_crossing",
        12: "java_input", 13: "java_longest", 14: "java_crossing",
    }),
    "entity": (13, {
        4: "selection", 5: "assignment", 6: "planning", 7: "execution",
        8: "riders", 9: "spawn_order",
    }),
    "tracker": (8, {3: "moved_entities", 4: "moved_players"}),
    "prelude": (10, {
        3: "navigation", 4: "block_updates", 5: "block_events", 6: "active_chunks",
        7: "poi_chunks", 8: "environment", 9: "raids",
    }),
}


def diagnostic_outputs(path):
    return {f"SCULITH_BENCH_{kind.upper()}_PHASES_OUTPUT": str(path.with_suffix(f".{kind}.tsv").resolve())
            for kind in COLUMNS}


def read_detail(path, kind, anchor, world, first, last):
    width, columns = COLUMNS[kind]
    by_tick = {}
    with Path(path).open(encoding="utf-8", newline="") as stream:
        rows = csv.reader(stream, delimiter="\t")
        if next(rows, []) != ["meta", "1", anchor, "0"]:
            raise ValueError(f"{kind}: wrong clock or incomplete recording")
        for row in rows:
            if row[:2] != [kind, world]:
                continue
            if len(row) != width:
                raise ValueError(f"{kind}: unknown layout")
            tick = int(row[2])
            if not first <= tick <= last:
                continue
            values = {label: int(row[index]) for index, label in columns.items()}
            if tick in by_tick or min(values.values()) < 0:
                raise ValueError(f"{kind}: repeated tick or invalid duration at {tick}")
            by_tick[tick] = values
    if len(by_tick) != last - first + 1 or not by_tick:
        raise ValueError(f"{kind}: missing ticks in {first}..{last}")
    return by_tick


def read_arrow_groups(log, wave):
    """Sum serial group timings within one spawn dispatch. Fallback can leave actors ungrouped."""
    if not log.is_file():
        return None
    prefix = f'SCULITH_BENCH_ARROW_GROUP world={wave["world"]} command_block_tick={wave["command_block_tick"]} '
    phases = dict.fromkeys(("reserve", "track", "encode", "deliver", "publish"), 0)
    fields = re.compile(r"actors=(\d+) viewers=(\d+) fallback_viewers=(\d+) "
                        + " ".join(rf"{name}_ns=(\d+)" for name in phases) + r"\b")
    groups = actors = fallback = 0
    with log.open(encoding="utf-8", errors="replace") as stream:
        for line in iter(lambda: stream.readline(65536), ""):
            if prefix not in line:
                continue
            match = fields.match(line.partition(prefix)[2])
            if not match:
                raise ValueError("malformed arrow group profile")
            size, viewers, suffix, *times = map(int, match.groups())
            actors += size
            if size < 2 or actors > wave["child_count"] or suffix > viewers:
                raise ValueError("inconsistent arrow group counts")
            groups += 1
            fallback += suffix
            for name, time in zip(phases, times, strict=True):
                phases[name] += time
    if not groups:
        return None
    remaining = wave["dispatch_ns"] - sum(phases.values())
    if remaining < 0:
        raise ValueError("arrow group times exceed the enclosing dispatch")
    return {"groups": groups, "actors": actors, "fallback_viewer_groups": fallback,
            "phases_ms": {name: round(value / 1e6, 4) for name, value in phases.items()},
            "remaining_dispatch_ms": round(remaining / 1e6, 4)}


def removal_phases(suffix, expected, duration):
    # Tracker time includes both client queues. Subtract in nanoseconds before rounding.
    row = re.fullmatch(
        rb"removed=(\d+) tracker_ns=(\d+) registry_ns=(\d+) java_ns=(\d+) bedrock_ns=(\d+)"
        rb"(?: lookup_ns=(\d+) claim_ns=(\d+) links_ns=(\d+))?", suffix)
    if not row:
        raise ValueError("malformed entity removal detail")
    actors, tracker, registry, java, bedrock = map(int, row.groups()[:5])
    if actors != expected or java + bedrock > tracker:
        raise ValueError("inconsistent entity removal detail")
    costs = dict(java=java, bedrock=bedrock, tracker_other=tracker - java - bedrock, registry=registry)
    if row[6] is not None:
        costs.update(lookup=int(row[6]), claim=int(row[7]), links=int(row[8]))
    rest = duration - sum(costs.values())
    if rest < 0:
        raise ValueError("inconsistent entity removal detail")
    costs["other"] = rest
    return {key: round(ns / 1e6, 4) for key, ns in costs.items()}


def read_cleanup(log, wave, *, removal=None):
    """Keep console coordination and the tagged cleanup command separate from tick durations."""
    cleanup = wave.get("cleanup")
    if not cleanup or not log.is_file():
        return None
    targets = detail = None
    with log.open("rb") as stream:
        stream.seek(cleanup["log_offset"])
        for line in iter(lambda: stream.readline(65536), b""):
            if b"SCULITH_BENCH_KILL_TARGETS " in line:
                row = re.search(rb"SCULITH_BENCH_KILL_TARGETS actors=(\d+) select_ns=(\d+) remove_ns=(\d+)\b", line)
                if targets or not row or int(row[1]) != wave["live_arrow_count"]:
                    raise ValueError("unexpected cleanup population or repeated target selection")
                targets = int(row[2]), int(row[3])
                suffix = line[row.end():].strip()
                if suffix:
                    detail = removal_phases(suffix, wave["live_arrow_count"], targets[1])
            elif b"SCULITH_BENCH_CONSOLE_KILL " in line:
                row = re.search(rb"SCULITH_BENCH_CONSOLE_KILL wait_ns=(\d+) execute_ns=(\d+)\b", line)
                if not row or not targets or int(row[2]) < sum(targets):
                    raise ValueError("inconsistent cleanup command profile")
                if removal is not None and detail is not None:
                    removal.update(detail)
                select, remove = targets
                durations = dict(wait=int(row[1]), select=select, remove=remove,
                                 other_dispatch=int(row[2]) - sum(targets))
                return {key: round(ns / 1e6, 4) for key, ns in durations.items()}
    if targets:
        raise ValueError("missing cleanup completion")
    return None


def summarize(path, wave, metrics):
    with path.with_suffix(".ticks.tsv").open(encoding="utf-8") as source:
        header = source.readline().split()
    if len(header) != 5 or header[:2] != ["meta", "1"] or header[3] != "0":
        raise ValueError("invalid world tick profile")
    first, last = metrics["first_tick"], metrics["last_tick"]
    count = last - first + 1
    if count != metrics["completed_ticks"]:
        raise ValueError("discontinuous diagnostic interval")
    result = {}
    for kind, (_, columns) in COLUMNS.items():
        samples = read_detail(path.with_suffix(f".{kind}.tsv"), kind, header[2], wave["world"], first, last)
        for label in columns.values():
            times = sorted(row[label] for row in samples.values())
            # Sorted nearest-rank P95 in this diagnostic interval, not a release score.
            result[label] = [round(x / 1e6, 4) for x in (
                sum(times) / count, times[(95 * count - 1) // 100],
                samples[wave["command_block_tick"]][label],
            )]
    log = path.with_suffix(".server.log")
    removal = {}
    cleanup = read_cleanup(log, wave, removal=removal)
    return {"world": wave["world"], "ticks": count, "command_tick": wave["command_block_tick"],
            "columns_ms": ["mean", "p95", "command_tick"], "details": result,
            "arrow_groups": read_arrow_groups(log, wave), "cleanup_ms": cleanup,
            "removal_ms": removal or None}
