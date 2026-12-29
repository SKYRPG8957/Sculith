"""Recompute results from the saved Sculith profiles for a repeated mixed load."""
import argparse
import csv
import hashlib
import json
import sys
from pathlib import Path

from burst_ticks import CADENCE_CHECK, within_tick_budget
from world_ticks import world_report


def load_trial(path):
    record = json.loads(path.read_bytes())
    profile = path.with_suffix(".ticks.tsv")
    if record["ticks_sha256"] != hashlib.sha256(profile.read_bytes()).hexdigest():
        raise ValueError(f"{path.name}: tick profile changed")
    wave = record["arrow_wave"]
    checks = record["checks"]
    count = record["shared_players"]
    hold = record["hold_seconds"]
    result = world_report(
        profile, wave, record["play_start_unix_ns"], record["duration_s"], count, hold,
    )
    if result != record["shared_world"]:
        raise ValueError(f"{path.name}: recorded metrics do not match the tick profile")
    viewers = record["java"]["viewers"]
    if len(viewers) + record["players"] != count:
        raise ValueError(f"{path.name}: inconsistent player count")
    common = record["arrow_receipts"]
    ids = common["common_runtime_ids"]
    digest = hashlib.sha256(",".join(map(str, sorted(ids))).encode("ascii")).hexdigest()
    if (len(ids) != len(set(ids)) or len(ids) != wave["child_count"] or not ids or min(ids) <= 0
            or common["complete_viewers"] != record["players"] or not common["identical_ids"]
            or any(common[k] for k in ("duplicates", "zero_ids", "overflow"))
            or not viewers or any(v["sha256"] != digest or v["count"] != len(ids)
                                  or v["duplicates"] or v["invalid"] for v in viewers)):
        raise ValueError(f"{path.name}: the two editions disagree on arrow IDs")
    if "order_matches_bedrock" in record["java"]:
        order = common.get("common_arrival_order", [])
        sequence = hashlib.sha256(",".join(map(str, order)).encode("ascii")).hexdigest()
        same_order = sorted(order) == sorted(ids) and all(
            v.get("order_sha256") == sequence for v in viewers
        )
        if record["java"]["order_matches_bedrock"] is not same_order:
            raise ValueError(f"{path.name}: inconsistent arrow arrival order report")
    if not all(checks.get(key) for key in (
        "everyone_spawned_and_alive", "everyone_java_connected_and_moving",
        "every_client_sent_at_least_95_percent_of_inputs",
        "arrow_wave_verified_during_play", "everyone_received_identical_child_arrows",
        "everyone_matched_cross_edition_arrows",
    )):
        raise ValueError(f"{path.name}: incomplete movement, login or arrow delivery")
    if hold and wave.get("hold_counts") != [wave["live_arrow_count"]] * 6:
        raise ValueError(f"{path.name}: arrow hold not confirmed six times")
    return record, result


def require_cadence(record):
    """Validate scored trials separately from smoke tests and diagnostic profiles."""
    phases = record.get("tick_phases")
    measured = within_tick_budget(phases)
    if measured is None:
        raise ValueError(f"incomplete server cadence {phases}")
    if record["checks"].get(CADENCE_CHECK) is not measured:
        raise ValueError("server cadence check disagrees with join and play")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", nargs="+", type=Path)
    args = parser.parse_args()
    samples = set()
    server = None
    output = csv.writer(sys.stdout, lineterminator="\n")
    output.writerow([
        "report", "server_sha256", "bedrock", "java", "content", "rpg", "phase", "seconds",
        "ticks", "completion_tps", "worst_100_p95_ms", "max_ms", "spawn_ms", "tps_ok", "p95_ok", "passed",
        "trial_passed", "failed_checks",
    ])
    passed = True
    for path in args.reports:
        try:
            record, result = load_trial(path)
            require_cadence(record)
        except (OSError, ValueError, KeyError, TypeError) as exc:
            print(f"Invalid report {path.name} ({exc})", file=sys.stderr)
            return 1
        server = server or record["server_sha256"]
        if server != record["server_sha256"]:
            raise ValueError("input reports are from different server binaries")
        if record["ticks_sha256"] in samples:
            raise ValueError(f"{path.name}: the same run was supplied twice")
        samples.add(record["ticks_sha256"])
        failures = [key for key, ok in record["checks"].items() if not ok]
        trial_passed = not failures and all(phase["passed"] for phase in result.values())
        passed &= trial_passed
        for label, phase in result.items():
            output.writerow([
                path.name, server, record["players"], len(record["java"]["viewers"]),
                record.get("server_content"), record["rpg_loaded"], label, phase["duration_seconds"],
                phase["completed_ticks"], phase["completion_tps"], phase["worst_100_p95_ms"],
                phase["maximum_ms"], record["arrow_wave"]["world_tick_ms"] if label == "play" else "",
                phase["tps_passed"], phase["p95_passed"], phase["passed"],
                trial_passed, " ".join(failures),
            ])
    return 0 if passed else 2


if __name__ == "__main__":
    sys.exit(main())
