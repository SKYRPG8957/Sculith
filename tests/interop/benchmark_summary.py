"""Append human-readable rows as trials finish, including runs stopped early."""

import os
import sys


def append_summary(*lines):
    destination = os.environ.get("GITHUB_STEP_SUMMARY")
    if not destination:
        return
    # Reporting is optional. Never turn a valid trial into a rejected workload
    # because the runner couldn't write the presentation layer.
    try:
        with open(destination, "a", encoding="utf-8") as stream:
            stream.write("\n".join(lines) + "\n")
    except OSError as error:
        print(f"Could not write benchmark summary ({error.strerror})", file=sys.stderr)


def mixed_row(row):
    spawn = f"{row['spawn_ms']:.3f}" if row["phase"] == "play" else "—"
    status = "Pass" if row["passed"] else "Fail"
    return (f"| {row['name']} | {row['phase']} | {status} | {row['tps']:.6f} | "
            f"{row['schedule_slip_ns'] / 1e6:+.3f} | {row['p95_ms']:.6f} | {spawn} | {row['whole_ticks_over_budget']} |")
