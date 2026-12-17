"""A burst must deliver the actual requested workload to both servers."""

from unittest import TestCase

from movement_compare import DURATION, EDGE, client_metrics, compare_pair, series_result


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
