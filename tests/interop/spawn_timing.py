"""Join opt-in Bedrock spawn traces to a same-host arrow wave. No timing gates."""

import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import re

# outgoing_timing.rs samples every eighth actor on every sixteenth connection.
QUEUED = "Bedrock spawn queued"
SENT = "Bedrock spawn batch sent"
FIELD = re.compile(r"\b([a-z_]+)=(\d+)\b")


def summarize(record, lines):
    origin = record["play_start_unix_ns"]
    arrivals = record["arrow_receipts"]
    ids = set(arrivals["common_runtime_ids"])
    viewers = {row["viewer_runtime_id"]: row for row in arrivals["arrivals"]}
    if (not arrivals["identical_ids"] or not ids or len(ids) != arrivals["expected_per_viewer"]
            or not 0 < len(viewers) == len(arrivals["arrivals"]) == record["players"]
            or any(row["count"] != len(ids) for row in viewers.values())):
        raise ValueError("incomplete arrow delivery or duplicate viewer ID")

    queued = {}
    batches = defaultdict(list)
    for line in lines:
        if QUEUED not in line and SENT not in line:
            continue
        fields = {k: int(v) for k, v in FIELD.findall(line)}
        conn = fields["connection"]
        if QUEUED in line:
            actor = fields["runtime_id"]
            if actor not in ids:
                continue
            if (conn, actor) in queued:
                raise ValueError("duplicate spawn trace")
            queued[conn, actor] = fields["queued_ns"]
        elif fields["first_runtime_id"] in ids and fields["last_runtime_id"] in ids:
            batches[conn].append(fields)

    out = []
    sampled = set()
    for conn, group in sorted(batches.items()):
        group.sort(key=lambda x: x["batch_ns"])
        viewer = group[0]["viewer_runtime_id"]
        if viewer not in viewers or viewer in sampled or any(x["viewer_runtime_id"] != viewer for x in group):
            raise ValueError("ambiguous connection to viewer mapping")
        sampled.add(viewer)
        receipt = viewers[viewer]
        for b in group:
            actor = b["first_runtime_id"]
            start = queued.get((conn, actor))
            if start is None:
                raise ValueError("missing enqueue timestamp for sampled arrow")
            batch, ready, sent = b["batch_ns"], b["prepared_ns"], b["accepted_ns"]
            if not start <= batch <= ready <= sent:
                raise ValueError("out-of-order server clock")
            out.append({
                "viewer": receipt["viewer"],
                "first_sampled_actor": actor,
                "last_sampled_actor": b["last_runtime_id"],
                "packet_count": b["packet_count"],
                "bytes": b["bytes"],
                "queue_ms": (batch - start) / 1e6,
                "prepare_ms": (ready - batch) / 1e6,
                "send_ms": (sent - ready) / 1e6,
                "queued_ms": (start - origin) / 1e6,
                "accepted_ms": (sent - origin) / 1e6,
                "pending_including_batch_bytes": b["pending_including_batch_bytes"],
                "outstanding_bytes": b.get("outstanding_bytes"),
            })

    if not out:
        raise ValueError("no matching samples, use --trace-spawn-queue with at least 16 Bedrock players")
    windows = []
    for key in sorted(sampled):
        row = viewers[key]
        samples = [b for b in out if b["viewer"] == row["viewer"]]
        times = row["first_ms"], row["last_ms"]
        if not all(map(math.isfinite, times)) or not 0 <= times[0] <= times[1]:
            raise ValueError("invalid receipt times")
        # The first/last sampled packets need not contain the first/last arrow.
        # Report the two windows independently. Their difference is not an RTT.
        windows.append({
            "viewer": row["viewer"],
            "batches": len(samples),
            "first_queued_ms": min(b["queued_ms"] for b in samples),
            "last_accepted_ms": max(b["accepted_ms"] for b in samples),
            "first_receipt_ms": times[0],
            "last_receipt_ms": times[1],
        })
    return {"viewers": windows, "batches": out, "players": len(viewers)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trial", type=Path, help="JSON written by bedrock_burst.py")
    trial = parser.parse_args().trial
    with trial.with_suffix(".server.log").open(encoding="utf-8") as log:
        print(json.dumps(summarize(json.loads(trial.read_bytes()), log), indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
