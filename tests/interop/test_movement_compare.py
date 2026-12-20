"""A burst must deliver the actual requested workload to both servers."""

from contextlib import redirect_stdout
import io
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from movement_compare import DURATION, EDGE, client_metrics, compare_pair, main, series_result


def run_data():
    return {
        "bedrock_protocol": 2225, "movement_only": True, "client_errors": {},
        "players": 100, "spawned": 100, "survived": 100, "clients_granted_radius_16": 100,
        "viewers_with_matched_peer": 100, "known_peer_before_actor_spawn": 100,
        "duration_s": DURATION + 2 * EDGE, "join_interval_ms": 100, "server_corrections": 0,
        "minimum_input_rate_percent": 99, "minimum_matched_peer_inputs_percent": 98,
        "minimum_peer_motion_changes": 1200, "per_viewer_max_motion_gap": {"max_ms": 140},
        "initial_terrain_coverage": {
            "viewers_receiving_every_position": 100, "maximum_missing_positions": 0,
            "expected_positions_per_viewer": 797,
        },
        "peer_input_to_visible_motion": {"p95_ms": 40, "samples": 130000},
        "intervals_between_received_peer_changes_ms": {"p95_ms": 55, "samples": 129900},
    }


class MovementComparison(TestCase):
    def test_step_summary_separates_tick_pass_from_comparative_lead(self):
        with TemporaryDirectory() as folder:
            root = Path(folder)
            binary = root / "binary"
            binary.write_bytes(b"test")
            summary = root / "summary.md"
            args = ["movement_compare", "--server", str(binary), "--client", str(binary),
                    "--output", str(root / "out")]

            def run(kind, _binary, _client, _output, name):
                return dict(name=name, completion_tps=20.0, tps_passed=True, p95_passed=True,
                            passed=True, worst_100_p95_ms=12 if kind == "sculith" else 4,
                            **client_metrics(run_data()))

            with (patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)),
                  patch("sys.argv", args), redirect_stdout(io.StringIO()),
                  patch("movement_compare.dragonfly", return_value=binary),
                  patch("movement_compare.run", side_effect=run)):
                main()
            report = summary.read_text()
            self.assertEqual(report.count("| Pass |"), 6)
            self.assertIn("Repeatable Sculith lead **No**", report)
            self.assertIn("03-dragonfly", report)

    def test_delivery_and_latency_are_distinct(self):
        metrics = client_metrics(run_data())
        self.assertEqual(metrics["peer_input_p95_ms"], 40)
        self.assertEqual(metrics["receipt_interval_p95_ms"], 55)

    def test_rejects_missing_players_terrain_or_inputs(self):
        for key, value in (("survived", 99), ("clients_granted_radius_16", 98),
                           ("viewers_with_matched_peer", 99), ("minimum_input_rate_percent", 93),
                           ("minimum_matched_peer_inputs_percent", 40), ("client_errors", {"lost": 1})):
            with self.subTest(key=key), self.assertRaises(ValueError):
                client_metrics(dict(run_data(), **{key: value}))
        data = run_data()
        data["initial_terrain_coverage"]["maximum_missing_positions"] = 1
        with self.assertRaises(ValueError):
            client_metrics(data)

    def test_invalid_receipt_samples(self):
        for key, value in (("samples", 0), ("p95_ms", float("nan"))):
            data = run_data()
            data["intervals_between_received_peer_changes_ms"][key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                client_metrics(data)

    def test_ties_invalid_and_incomplete_rounds_do_not_win(self):
        current = dict(client_metrics(run_data()), name="sculith", tps_passed=True,
                       p95_passed=True, worst_100_p95_ms=6)
        reference = dict(current, name="dragonfly", worst_100_p95_ms=7,
                         peer_input_p95_ms=42, receipt_interval_p95_ms=56)
        win = compare_pair(current, reference)
        self.assertTrue(series_result([win] * 3, 3)["lead"])
        self.assertFalse(series_result([win] * 2, 2)["lead"])
        self.assertFalse(series_result([win] * 3, 4)["lead"])
        for key, value in (("peer_input_p95_ms", 42), ("worst_100_p95_ms", 8),
                           ("receipt_interval_p95_ms", 58), ("tps_passed", False),
                           ("p95_passed", False), ("corrections", 1)):
            with self.subTest(key=key):
                miss = compare_pair(dict(current, **{key: value}), reference)
                self.assertFalse(series_result([win, miss, win], 3)["lead"])
