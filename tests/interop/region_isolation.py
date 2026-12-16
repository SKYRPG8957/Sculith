"""Summarize two same-topology staging runs from Sculith region timing JSON logs."""

import argparse
import json
import math
from pathlib import Path

MARKER = "sculith_region_timing_v1"


def read_rows(path, world):
    rows = []
    with Path(path).open(encoding="utf-8") as stream:
        for line in stream:
            if MARKER not in line:
                continue
            fields, _ = json.JSONDecoder().raw_decode(line.split(MARKER, 1)[1].lstrip())
            if fields.get("world") != world:
                continue
            values = tuple(fields[k] for k in ("region", "chunks", "due_ns", "start_ns", "end_ns"))
            if any(type(x) is not int or x < 0 for x in values):
                raise ValueError("invalid timing fields")
            owner, chunks, due, start, end = values
            if not chunks or not due <= start <= end:
                raise ValueError("invalid chunk count or timing")
            rows.append(values)
    return rows


def summarize(rows, start, end, *, minimum=100):
    rows = sorted(rows, key=lambda r: r[2])
    if len(rows) < 2 or rows[0][2] >= start or rows[-1][2] < end:
        raise ValueError("trace does not bracket requested interval")
    selected = [r for r in rows if start <= r[2] < end]
    if len(selected) < minimum or len({r[2] for r in selected}) != len(selected):
        raise ValueError("too few samples or duplicate deadline")
    if len({r[1] for r in selected}) != 1:
        raise ValueError("region chunk count changed")
    # Include both boundary neighbors: a job can still be running after its
    # deadline falls outside the requested window.
    coverage = [r for r in rows if r[2] < end and (r[2] >= start or r[4] > start)]
    successor = next((r for r in rows if r[2] >= end), None)
    if successor is not None:
        coverage.append(successor)
    if any(b[3] < a[4] for a, b in zip(coverage, coverage[1:])):
        raise ValueError("same-owner jobs overlap")

    def tail(values):
        values = sorted(values)
        return {key: values[math.ceil(p * len(values)) - 1] / 1e6
                for key, p in (("p50_ms", .5), ("p95_ms", .95), ("p99_ms", .99), ("max_ms", 1))}

    completions = sum(start <= r[4] < end for r in rows)
    return {"scheduled_samples": len(selected), "completed_in_window": completions,
            "chunks": selected[0][1], "completions_per_second": completions * 1e9 / (end - start),
            "queue_lateness": tail(r[3] - r[2] for r in selected),
            "work_duration": tail(r[4] - r[3] for r in selected),
            "completion_lateness": tail(r[4] - r[2] for r in selected)}


def concurrency(peer_rows, subject_rows, start, end):
    """Count that peer's completions strictly inside observed subject work."""
    intervals = sorted((row[3], min(end, row[4]))
                       for row in subject_rows if row[3] < end and row[4] > start
                       and row[3] < row[4])
    completions = sorted(row[4] for row in peer_rows if start <= row[4] < end)
    inside, index = 0, 0
    for when in completions:
        while index < len(intervals) and intervals[index][1] <= when:
            index += 1
        # Use original start at the window edge: a peer completing at the window
        # boundary is already inside a job that started before the window.
        if index < len(intervals) and intervals[index][0] < when < intervals[index][1]:
            inside += 1
    return {
        "subject_running_ms": sum(b - max(start, a) for a, b in intervals) / 1e6,
        "peer_completions_while_subject_running": inside,
    }


def analyze(baseline, loaded, starts, seconds, peer, subject):
    if peer == subject or not 5 <= seconds <= 600 or any(s < 0 for s in starts):
        raise ValueError("use distinct owners and a 5–600 second window")
    result = {}
    for name, rows, start in zip(("baseline", "loaded"), (baseline, loaded), starts):
        end = start + seconds * 10**9
        selected = {role: [r for r in rows if r[0] == owner]
                    for role, owner in (("peer", peer), ("subject", subject))}
        result[name] = {role: summarize(entries, start, end)
                        for role, entries in selected.items()}
        result[name]["concurrency"] = concurrency(
            selected["peer"], selected["subject"], start, end
        )
    for role in ("peer", "subject"):
        if result["baseline"][role]["chunks"] != result["loaded"][role]["chunks"]:
            raise ValueError("A/B topology differs by chunk count")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("loaded", type=Path)
    parser.add_argument("--world", required=True)
    for name in ("peer", "subject", "baseline-start-ns", "loaded-start-ns", "seconds"):
        parser.add_argument(f"--{name}", type=int, required=True)
    args = parser.parse_args()
    try:
        result = analyze(read_rows(args.baseline, args.world), read_rows(args.loaded, args.world),
                         (args.baseline_start_ns, args.loaded_start_ns),
                         args.seconds, args.peer, args.subject)
    except (ValueError, KeyError, OSError, TypeError) as exc:
        parser.error(str(exc))
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
