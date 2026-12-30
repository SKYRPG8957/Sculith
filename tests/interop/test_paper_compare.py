"""Validate the Paper clock and the Java observer independently of launch scripts."""

import copy
import tempfile
import unittest
from pathlib import Path

from world_ticks import SECOND, measure

from paper_compare import summarize, ticks, validate


class PaperComparisonTest(unittest.TestCase):
    def test_requires_both_servers_in_every_pair(self):
        rows = [
            {"round": number, "server": engine, "valid": True}
            for number in (1, 2, 3)
            for engine in (("paper", "sculith") if number == 2 else ("sculith", "paper"))
        ]
        self.assertTrue(summarize(rows)["repeated"])
        self.assertFalse(summarize(rows[:2])["repeated"])
        with self.assertRaises(ValueError):
            summarize(rows[:2] * 3)
        rows[2]["valid"] = False
        self.assertEqual(summarize(rows)["valid_pairs"], [1, 3])
        self.assertFalse(summarize(rows)["repeated"])
        rows[2]["server"] = "sculith"
        with self.assertRaises(ValueError):
            summarize(rows)

    def test_tick_clock_includes_both_boundaries_and_requires_no_drops(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            path = root / "paper-tick-trace.tsv"
            rows = []
            for number in range(122):
                end = number * 50_000_000
                duration = 52_000_000 if 20 <= number <= 25 else 9_000_000
                rows.append(f"{number}\t{end - 1_000_000}\t{end}\t2\t{duration}\n")
            path.write_text("recorded\t122\tdropped\t0\n" + "".join(rows))
            result = measure(ticks(root, "paper"), 50_000_000, 6, 2)
            self.assertEqual(result["completion_tps"], 20)
            self.assertEqual(result["worst_100_p95_ms"], 52)
            self.assertFalse(result["passed"])
            for header, retained in [
                ("recorded\t122\tdropped\t1", rows),
                ("recorded\t122\tdropped\t0", rows[:-1]),
                ("recorded\t121\tdropped\t0", rows[:-1]),
                ("recorded\t121\tdropped\t0", rows[:15] + rows[16:]),
            ]:
                path.write_text(header + "\n" + "".join(retained))
                with self.assertRaises(ValueError):
                    measure(ticks(root, "paper"), 50_000_000, 6, 2)

    def test_incomplete_or_late_input_and_missing_peers_are_not_scored(self):
        client = {
            "name": "Probe000",
            "entity": 3,
            "matched_peers": 1,
            "min_per_peer": 120,
            "valid": True,
            "matched": 120,
            "changed": 120,
            "initial_peers": 1,
            "final_peers": 1,
            "login_view": 4,
            "login_simulation": 4,
            "login_gamemode": 1,
            "corrections": 0,
            "out_of_order": 0,
            "unmatched": 0,
            "peer_replacements": 0,
        }
        valid = {
            "protocol": 779,
            "players": 2,
            "seconds": 6,
            "start_ns": 0,
            "end_ns": 6 * SECOND,
            "valid": True,
            "sent": 240,
            "expected": 240,
            "matched": 240,
            "coverage": 1.0,
            "latency_ms": {"n": 240},
            "send_late_ms": {"n": 240, "max": 49.0},
            "min_per_pair": 120,
            "gap_ms": {"n": 238},
            "matched_pairs": 2,
            "final_pairs": 2,
            "clients": [client, client | {"name": "Probe001", "entity": 7}],
        }
        validate(valid, 2, 6, 0, 6 * SECOND)
        for fields in [
            {"min_per_pair": 1},
            {"gap_ms": {"n": 239}},
            {"sent": 239},
            {"protocol": 778},
            {"expected": 241},
            {"final_pairs": 1},
            {"send_late_ms": {"n": 240, "max": 50}},
            {"coverage": 0.9},
            {"valid": False},
        ]:
            with self.assertRaises(ValueError):
                validate(valid | fields, 2, 6, 0, 6 * SECOND)
        for fields in [
            {"entity": 7},
            {"name": "Probe001"},
            {"min_per_peer": 0},
            {"corrections": 1},
            {"final_peers": 0},
            {"login_view": 5},
            {"unmatched": 1},
        ]:
            altered = copy.deepcopy(valid)
            altered["clients"][0].update(fields)
            with self.assertRaises(ValueError):
                validate(altered, 2, 6, 0, 6 * SECOND)
