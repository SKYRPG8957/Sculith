"""Attribute the same Sculith world ticks used for the 20 TPS / 50 ms check."""

import argparse
import csv
import json
import re
import sys
from pathlib import Path

from world_ticks import TICK, measure, read_world


PRELUDE = ("navigation", "block_updates", "synced_events", "active_chunks", "poi", "environment", "raids")
PLAYER = ("packet_input", "player_simulation", "cache_clear", "push", "touch")
TRACKER = ("tracker_snapshot", "tracker_visibility", "tracker_packets")
INPUT = tuple(f"{platform}_{part}" for platform in ("bedrock", "java")
              for part in ("input", "longest", "crossing", "crossing_count"))
LOG = re.compile(
    r"SCULITH_BENCH_WORLD_TICK world=(\S+) command_block_tick=(\d+) elapsed_ns=(\d+) "
    r"chunk_ns=(\d+) player_ns=(\d+) entity_ns=(\d+) block_entity_ns=(\d+) "
    r"players=(\d+) entities=(\d+) coordinated=(true|false)"
)


def records(path, kind, world, numbers, anchor, width):
    result = {}
    with Path(path).open(encoding="utf-8", newline="") as stream:
        rows = csv.reader(stream, delimiter="\t")
        if next(rows, []) != ["meta", "1", anchor, "0"]:
            raise ValueError(f"unmatched {kind} clock, version or dropped records")
        for row in rows:
            if row[:2] != [kind, world]:
                continue
            if len(row) != 3 + width:
                raise ValueError(f"unexpected {kind} record width")
            number = int(row[2])
            if number not in numbers:
                continue
            fields = tuple(map(int, row[3:]))
            if min(fields) < 0 or number in result:
                raise ValueError(f"invalid or duplicate {kind} tick {number}")
            result[number] = fields
    if result.keys() != numbers:
        raise ValueError(f"missing {kind} ticks")
    return result


GAPS = re.compile(r"player_setup_ns=(\d+) entity_setup_ns=(\d+) velocity_ns=(\d+) finish_ns=(\d+)")


def log_times(path, world, selected, *, gaps=None):
    result = {}
    with Path(path).open(encoding="utf-8", errors="replace") as stream:
        for line in stream:
            row = LOG.search(line)
            if not row or row[1] != world:
                continue
            number = int(row[2])
            if number not in selected:
                continue
            tick = selected[number]
            work, chunk, player, entity, block, users, count = map(int, row.groups()[2:9])
            if (number in result or (work, users, count, row[10] == "true")
                    != (tick.work_ns, tick.players, tick.entities, tick.coordinated)):
                raise ValueError(f"duplicate or unmatched server log tick {number}")
            result[number] = (chunk, player, entity, block)
            if gaps is not None:
                suffix = line[row.end():].strip()
                if suffix.startswith("player_setup_ns="):
                    detail = GAPS.fullmatch(suffix)
                    if not detail:
                        raise ValueError(f"invalid world phase gaps at tick {number}")
                    gaps[number] = dict(zip(("player_setup", "entity_setup", "velocity", "finish"),
                                            map(int, detail.groups()), strict=True))
    if result.keys() != selected.keys():
        raise ValueError("missing server log ticks")
    return result


def distribution(rows):
    if not rows:
        return {}
    report = {}
    for key in rows[0]:
        values = sorted(row[key] for row in rows)
        scale = 1 if key.endswith("_count") else 1e6
        report[key] = dict(mean=sum(values) / len(values) / scale,
                           p95=values[(95 * len(values) - 1) // 100] / scale,
                           peak=values[-1] / scale)
    return report


def analyze(ticks, world, start_ns, seconds, players, log, player_phases, prelude_phases):
    data = read_world(ticks, world)
    result = measure(data, start_ns, seconds, players)
    selected = {tick.number: tick for tick in data
                if result["first_tick"] <= tick.number <= result["last_tick"]}
    if len(selected) != result["completed_ticks"]:
        raise ValueError("duplicate or missing selected ticks")
    with Path(ticks).open(encoding="utf-8") as stream:
        anchor = next(csv.reader(stream, delimiter="\t"))[2]
    times = log_times(log, world, selected)
    pre = records(prelude_phases, "prelude", world, selected.keys(), anchor, len(PRELUDE))
    play = records(player_phases, "player", world, selected.keys(), anchor, len(PLAYER) + len(INPUT))
    costs, inputs = {}, {}
    for n, tick in selected.items():
        chunk, player, entity, block = times[n]
        prelude, *tracker = tick.phases_ns
        main, detail = play[n][:len(PLAYER)], play[n][len(PLAYER):]
        if sum(pre[n]) != prelude or sum(main) != player or min(tracker) < 0:
            raise ValueError(f"phase durations disagree at tick {n}")
        if (detail[0] + detail[4] > main[0]
                or any(max(detail[i+1:i+3]) > detail[i] for i in (0, 4))):
            raise ValueError(f"invalid nested input timing at tick {n}")
        # Input by platform and crossing passes are nested in packet_input.
        # Count time between ticks once, outside the world tick body.
        inputs[n] = dict(zip(INPUT, detail, strict=True))
        row = {
            "early_movement": tick.movement_ns, **dict(zip(PRELUDE, pre[n], strict=True)),
            "chunk": chunk, **dict(zip(PLAYER, main, strict=True)), "entity": entity,
            **dict(zip(TRACKER, tracker, strict=True)), "block_entity": block,
        }
        row["other"] = tick.work_ns - sum(row.values())
        if row["other"] < 0:
            raise ValueError(f"overlapping phases at tick {n}")
        costs[n] = row
    slow = [n for n in selected if selected[n].work_ns > TICK]
    worst = range(result["worst_window_first"], result["worst_window_last"] + 1)
    report = {
        "metrics": result, "unit": "ms except *_count",
        "all": distribution(list(costs.values())),
        "worst_window": distribution([costs[n] for n in worst]),
        "above_50_ms": distribution([costs[n] for n in slow]),
        "nested_packet_input": distribution(list(inputs.values())),
    }
    return report, costs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("ticks", "log", "player-phases", "prelude-phases", "world"):
        parser.add_argument("--" + name, required=True)
    for name in ("start-ns", "seconds", "players"):
        parser.add_argument("--" + name, type=int, required=True)
    parser.add_argument("--csv", type=Path, help="Optional per-tick durations in nanoseconds")
    args = vars(parser.parse_args())
    dest = args.pop("csv")
    try:
        result, costs = analyze(**args)
        if dest:
            with dest.open("x", encoding="utf-8", newline="") as stream:
                writer = csv.writer(stream)
                writer.writerow(["tick", "work_ns", *(key + "_ns" for key in next(iter(costs.values())))])
                for n, parts in costs.items():
                    writer.writerow([n, sum(parts.values()), *parts.values()])
        json.dump(result, sys.stdout, indent=2)
        sys.stdout.write("\n")
    except (OSError, ValueError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
