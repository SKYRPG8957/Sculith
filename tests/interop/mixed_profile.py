"""Inspect a dedicated instrumented run independently of the candidate scores."""

import csv
from pathlib import Path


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
    return {"world": wave["world"], "ticks": count, "command_tick": wave["command_block_tick"],
            "columns_ms": ["mean", "p95", "command_tick"], "details": result}
