import json
from pathlib import Path
import tempfile
import unittest

from region_isolation import MARKER, analyze, read_rows

PERIOD = 50_000_000


def trace(*, loaded=False):
    rows = []
    for tick in range(130):
        for owner in (1, 2):
            due = tick * PERIOD
            start = due + (10_000_000 if loaded and owner == 2 else 0)
            rows.append((owner, 10, due, start, start + 1_000_000))
    return rows


class IsolationTests(unittest.TestCase):
    def test_distinguishes_peer_and_subject_and_reports_absolute_rates(self):
        report = analyze(trace(), trace(loaded=True), (PERIOD, PERIOD), 5, 1, 2)
        self.assertEqual(report["loaded"]["peer"]["completions_per_second"], 20)
        self.assertEqual(report["loaded"]["subject"]["queue_lateness"]["p99_ms"], 10)
        self.assertEqual(report["loaded"]["subject"]["work_duration"]["p95_ms"], 1)
        self.assertEqual(report["baseline"]["peer"]["scheduled_samples"], 100)

    def test_insufficient_coverage_and_duplicate_rejected(self):
        for rows in (trace()[:100], trace() + [trace()[4]]):
            with self.assertRaises(ValueError):
                analyze(trace(), rows, (PERIOD, PERIOD), 5, 1, 2)

    def test_counts_peer_progress_during_subject_work_not_between_jobs(self):
        loaded = [
            (owner, chunks, due, start, start + 30_000_000)
            if owner == 2 else (owner, chunks, due, start + 10_000_000, end + 10_000_000)
            for owner, chunks, due, start, end in trace()
        ]
        report = analyze(trace(), loaded, (PERIOD, PERIOD), 5, 1, 2)
        self.assertEqual(report["loaded"]["concurrency"]["subject_running_ms"], 3000)
        self.assertEqual(report["loaded"]["concurrency"]["peer_completions_while_subject_running"], 100)
        self.assertEqual(report["baseline"]["concurrency"]["peer_completions_while_subject_running"], 0)

    def test_rejects_same_owner_overlap_across_window_boundary(self):
        for index in (0, 200):
            rows = trace()
            owner, chunks, due, start, _ = rows[index]
            rows[index] = (owner, chunks, due, start, start + PERIOD + 1)
            with self.assertRaisesRegex(ValueError, "same-owner jobs overlap"):
                analyze(trace(), rows, (PERIOD, PERIOD), 5, 1, 2)

    def test_world_filter_and_console_prefix(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "console.log"
            fields = {"world": "other", "region": 3, "chunks": 9,
                      "due_ns": 1, "start_ns": 2, "end_ns": 3}
            ignored = f"prefix {MARKER} " + json.dumps(fields)
            fields["world"] = "wanted"
            good = f"[INFO] {MARKER} " + json.dumps(fields) + "\x1b[0m"
            path.write_text(f"ignored\n{ignored}\n{good}\n", encoding="utf-8")
            self.assertEqual(read_rows(path, "wanted"), [(3, 9, 1, 2, 3)])


if __name__ == "__main__":
    unittest.main()
