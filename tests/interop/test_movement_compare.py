"""A burst must deliver the actual requested workload to both servers."""

from contextlib import redirect_stderr, redirect_stdout
from dataclasses import replace
import io
import json
import os
from pathlib import Path
from subprocess import TimeoutExpired
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock, patch

import movement_compare
from host_metrics import process_counters
from movement_compare import (DURATION, EDGE, WorldTick, client_metrics, compare_pair, host_window,
                              main, run, run_client, sample_process, series_result, tick_metrics)
from world_ticks import TICK, measure


def run_data(players=100, protocol=2259):
    return {
        "bedrock_protocol": protocol, "bedrock_game_version": {2259: "1.26.71", 2225: "1.26.63"}[protocol],
        "movement_only": True, "client_errors": {},
        "players": players, "spawned": players, "survived": players, "clients_granted_radius_16": players,
        "viewers_with_matched_peer": players, "known_peer_before_actor_spawn": players,
        "duration_s": DURATION + 2 * EDGE, "join_interval_ms": 100, "server_corrections": 0,
        "minimum_input_rate_percent": 99, "minimum_matched_peer_inputs_percent": 98,
        "minimum_peer_motion_changes": 1200, "per_viewer_max_motion_gap": {"max_ms": 140},
        "initial_terrain_coverage": {
            "viewers_receiving_every_position": players, "maximum_missing_positions": 0,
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

            def run(kind, _binary, _client, _output, name, players, host_metrics, protocol):
                self.assertEqual(protocol, 2259)
                self.assertEqual((players, host_metrics), (100, False))
                return dict(name=name, completion_tps=20.0, tps_passed=True, p95_passed=True,
                            passed=True, worst_100_p95_ms=12 if kind == "sculith" else 4,
                            body_worst_100_p95_ms=3 if kind == "sculith" else 4,
                            **client_metrics(run_data()))

            with (patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)),
                  patch("sys.argv", args), redirect_stdout(io.StringIO()),
                  patch("movement_compare.dragonfly", return_value=binary),
                  patch("movement_compare.run", side_effect=run)):
                main()
            report = summary.read_text()
            self.assertIn("100 protocol 2259 clients (1.26.71)", report)
            self.assertEqual(report.count("| Pass |"), 6)
            self.assertIn("Repeatable Sculith lead **No**", report)
            self.assertIn("Body P95 (ms)", report)
            self.assertIn("CorrectPlayerMovePrediction", report)
            self.assertIn("03-dragonfly", report)

    def test_each_movement_profile_requires_its_actual_login(self):
        for protocol, wrong in [(2259, "1.26.70"), (2225, "1.26.60")]:
            with self.subTest(protocol=protocol):
                data = run_data(protocol=protocol)
                row = client_metrics(data, protocol=protocol)
                self.assertEqual(row["bedrock_game_version"], data["bedrock_game_version"])
                for version in (wrong, "", None):
                    with self.assertRaisesRegex(ValueError, "login"):
                        client_metrics(dict(data, bedrock_game_version=version), protocol=protocol)
                del data["bedrock_game_version"]
                with self.assertRaisesRegex(ValueError, "login"):
                    client_metrics(data, protocol=protocol)
                archived = client_metrics(data, protocol=protocol, archived=True)
                self.assertIsNone(archived["bedrock_game_version"])
                with self.assertRaisesRegex(ValueError, "incomplete survived"):
                    client_metrics(dict(data, survived=99), protocol=protocol, archived=True)
        with self.assertRaisesRegex(ValueError, "protocol"):
            client_metrics(run_data(protocol=2225))
        with self.assertRaisesRegex(ValueError, "protocol"):
            client_metrics(run_data(), protocol=2225)

    def test_legacy_cli_selects_legacy_server_and_checks_legacy_clients(self):
        with TemporaryDirectory() as folder:
            root = Path(folder)
            binary = root / "binary"
            binary.write_bytes(b"test")
            args = ["movement_compare", "--server", str(binary), "--client", str(binary),
                    "--output", str(root / "out"), "--bedrock-protocol", "2225", "--rounds", "1"]
            with (patch("sys.argv", args), redirect_stdout(io.StringIO()), patch("movement_compare.append_summary"),
                  patch("movement_compare.dragonfly", return_value=binary) as reference,
                  patch("movement_compare.run", side_effect=ValueError("mock")) as trials,
                  self.assertRaisesRegex(SystemExit, "incomplete comparisons")):
                main()
            reference.assert_called_once_with(root / "out", 2225)
            self.assertEqual([call.args[-1] for call in trials.call_args_list], [2225, 2225])

    def test_dragonfly_module_is_pinned_per_protocol(self):
        for protocol, revision in [(2259, "0c07324ab0b8"), (2225, "0f9a3a573626")]:
            with self.subTest(protocol=protocol), TemporaryDirectory() as folder:
                root = Path(folder)
                ref = movement_compare.REFERENCES[protocol]
                self.assertTrue(ref.module.endswith("-" + revision))
                module = {"Path": "github.com/df-mc/dragonfly", "Version": ref.module,
                          "Sum": ref.checksum, "GoModSum": ref.mod_checksum, "Dir": folder}
                with patch("movement_compare.subprocess.check_output", return_value=json.dumps(module)) as go:
                    self.assertEqual(movement_compare.reference_module(root, protocol), root)
                    self.assertEqual(go.call_args.kwargs["env"]["GOWORK"], "off")
                    self.assertEqual(go.call_args.kwargs["cwd"], root)
                    self.assertIn(ref.module, (root / "go.mod").read_text())
                    self.assertIn(ref.checksum, (root / "go.sum").read_text())
                for field in ("Path", "Version", "Sum", "GoModSum"):
                    wrong = dict(module, **{field: "mismatch"})
                    with (patch("movement_compare.subprocess.check_output", return_value=json.dumps(wrong)),
                          self.assertRaisesRegex(ValueError, "Dragonfly")):
                        movement_compare.reference_module(root, protocol)

    def test_small_runs_require_every_viewer_and_full_radius(self):
        for players in (25, 50):
            with self.assertRaises(ValueError):
                client_metrics(run_data(players))
            for key in ("players", "spawned", "survived", "clients_granted_radius_16",
                        "viewers_with_matched_peer", "known_peer_before_actor_spawn"):
                with self.subTest(players=players, key=key), self.assertRaises(ValueError):
                    client_metrics(dict(run_data(players), **{key: players - 1}), players)
            for key, value in (("expected_positions_per_viewer", 796),
                               ("viewers_receiving_every_position", players - 1)):
                data = run_data(players)
                data["initial_terrain_coverage"][key] = value
                with self.subTest(players=players, key=key), self.assertRaises(ValueError):
                    client_metrics(data, players)

    def test_rejects_unsupported_sizes_and_smaller_lead_gate(self):
        for flags in (["--bedrock-protocol", "2258"], ["--players", "24"], ["--players", "101"], ["--players", "50", "--require-lead"]):
            args = ["movement_compare", "--server", ".", "--client", ".", "--output", ".", *flags]
            with (patch("sys.argv", args), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as err):
                main()
            self.assertEqual(err.exception.code, 2)

    def test_scaled_workload_preserves_the_middle_minute_and_separate_processes(self):
        def burst(cmd, _root, out, _server, samples):
            self.assertEqual(cmd[3:9], ["-movement-only", "-walk", "-players", "25", "-join-interval", "100ms"])
            self.assertEqual(cmd[cmd.index("-play") + 1], "66s")
            cmd[-1].write_text(json.dumps(run_data(25)))
            out.write("PLAY 0\n")
            for t in (0, 3, 63, 66):
                for role, cores in (("server", 2), ("client", 1)):
                    samples[role].append((t * 10**9, t * 10**9, t * cores, t * cores))
            return server

        ticks = [WorldTick(i, i * 50_000_000 - 1, i * 50_000_000, 25, 0, False) for i in range(1321)]
        with (TemporaryDirectory() as folder, redirect_stdout(io.StringIO()) as log,
              patch("movement_compare.free_port", return_value=1), patch("movement_compare.settings"),
              patch("movement_compare.wait"), patch("movement_compare.stop_server"),
              patch("movement_compare.subprocess.Popen") as popen, patch("movement_compare.run_client", burst),
              patch("movement_compare.profile", return_value=ticks)):
            server = popen.return_value.__enter__.return_value
            server.returncode = 0
            row = run("sculith", "fake", "burst", Path(folder), "trial", 25, True)
            self.assertEqual(json.loads(log.getvalue().split("MOVEMENT_RESULT ")[1]), row)
            self.assertEqual(row["body_worst_100_p95_ms"], row["worst_100_p95_ms"])
            self.assertEqual((row["players"], row["first_tick"], row["last_tick"]), (25, 60, 1259))
            self.assertEqual(row["host"]["server"]["mean_cpu_cores"], 2)
            self.assertEqual(row["host"]["client"]["peak_rss_mib_through_window"], 63)
            self.assertNotIn("MOVEMENT_DIAGNOSTIC", log.getvalue())
            ticks[500] = WorldTick(500, 0, 500 * 50_000_000, 24, 0, False)
            with self.assertRaisesRegex(ValueError, "player count changed"):
                run("sculith", "fake", "burst", Path(folder), "partial", 25, True)
            diagnostic = json.loads(log.getvalue().split("MOVEMENT_DIAGNOSTIC ")[1])
            self.assertEqual(diagnostic["host"], row["host"])
            self.assertEqual(diagnostic["client_failures"], [])
            with (patch("movement_compare.host_window", side_effect=OSError("counters unavailable")),
                  self.assertRaisesRegex(ValueError, "player count changed")):
                run("sculith", "fake", "burst", Path(folder), "no-counters", 25, True)

    def test_body_p95_scans_independent_windows_without_changing_the_score(self):
        ticks = [WorldTick(i, i * TICK - 1, i * TICK, 100, 0, False) for i in range(1202)]
        for t in ticks[1:7]:
            ticks[t.number] = replace(t, start_ns=t.end_ns - 41_000_000, movement_ns=10_000_000)
        for t in ticks[1195:1201]:
            ticks[t.number] = replace(t, start_ns=t.end_ns - 47_000_000)
        original = measure(ticks, TICK, DURATION, 100)
        result = tick_metrics(ticks, TICK, 100)
        self.assertEqual(result, dict(original, body_worst_100_p95_ms=47))
        self.assertEqual(result["worst_100_p95_ms"], 51)
        self.assertEqual(result["completion_tps"], 20)
        self.assertFalse(result["passed"])

    def test_invalid_clients_only_emit_diagnostics_when_requested(self):
        def burst(cmd, _root, out, _server, samples):
            if samples is not None:
                for t in (0, 3, 63, 66):
                    samples["server"].append((t * 10**9, t * 10**9, t * 2, t))
            out.write("PLAY 0\n")
            if "dragonfly" in cmd[-1].name:
                out.write("PLAY 1\n")
                raise TimeoutExpired(["burst"], 185)
            data = dict(run_data(), minimum_input_rate_percent=87)
            data["initial_terrain_coverage"]["viewers_receiving_every_position"] = 98
            cmd[-1].write_text(json.dumps(data))
            return Mock(returncode=0)

        for enabled in (False, True):
            with self.subTest(enabled=enabled), TemporaryDirectory() as folder:
                root = Path(folder)
                binary = root / "binary"
                binary.write_bytes(b"test")
                args = ["movement_compare", "--server", str(binary), "--client", str(binary),
                        "--output", str(root / "out")]
                if enabled:
                    args.append("--host-metrics")
                with (patch("sys.argv", args), redirect_stdout(io.StringIO()) as log,
                      patch("movement_compare.append_summary"), patch("movement_compare.dragonfly", return_value=binary),
                      patch("movement_compare.free_port", return_value=1), patch("movement_compare.settings"),
                      patch("movement_compare.wait"), patch("movement_compare.stop_server"),
                      patch("movement_compare.subprocess.Popen") as popen, patch("movement_compare.run_client", burst),
                      patch("movement_compare.profile") as profile, patch("movement_compare.compare_pair") as compare):
                    popen.return_value.__enter__.return_value.returncode = 0
                    with self.assertRaisesRegex(SystemExit, "incomplete comparisons"):
                        main()
                    profile.assert_not_called()
                    compare.assert_not_called()
                text = log.getvalue()
                self.assertNotIn("MOVEMENT_RESULT", text)
                self.assertIn("MOVEMENT_INVALID 01-sculith incomplete initial terrain at radius 16", text)
                self.assertIn("MOVEMENT_INVALID 01-dragonfly Command", text)
                self.assertEqual(json.loads(text.split("MOVEMENT_SERIES ")[1]), series_result([], 3))
                rows = [json.loads(s.split(" ", 1)[1]) for s in text.splitlines()
                        if s.startswith("MOVEMENT_DIAGNOSTIC ")]
                if not enabled:
                    self.assertEqual(rows, [])
                    continue
                invalid, timeout = rows
                self.assertEqual((invalid["name"], invalid["start_unix_ns"], invalid["duration_s"]),
                                 ("01-sculith", 3 * 10**9, 60))
                self.assertEqual(invalid["host"]["server"]["mean_cpu_cores"], 2)
                self.assertEqual(invalid["host"]["server"]["peak_rss_mib_through_window"], 63)
                self.assertIsNone(invalid["host"]["client"])
                self.assertEqual(invalid["client_failures"], ["incomplete initial terrain at radius 16",
                                 "insufficient or inconsistent minimum_input_rate_percent: 87"])
                self.assertIsNone(timeout["start_unix_ns"])
                self.assertEqual(timeout["host"], {"server": None, "client": None})
                self.assertIn("client metrics unavailable", timeout["client_failures"][0])

    def test_linux_counters_and_missing_or_misaligned_boundaries(self):
        points = []
        stat = "12 (a ) name) S " + "0 " * 10 + "150 50"
        with (patch.object(Path, "read_text", side_effect=[stat, "VmHWM: 1536 kB", PermissionError()]),
              patch("os.sysconf", return_value=100, create=True)):
            sample_process(12, points)
            sample_process(12, points)
        self.assertEqual([p[2:] for p in points], [(2, 1.5)])
        a = (0, 0, 1, 1)
        b = (60 * 10**9, 60 * 10**9, 121, 64)
        self.assertEqual(host_window([a, b], 0, 60)["mean_cpu_cores"], 2)
        for samples in ([], [a], [a, (60_500_000_001, *b[1:])], [a, (b[0], 0, *b[2:])]):
            self.assertIsNone(host_window(samples, 0, 60))

    def test_missing_rss_keeps_cpu_without_inventing_a_peak(self):
        stat = "12 (a) R " + "0 " * 10 + "125 25"
        with (patch.object(Path, "read_text", side_effect=[stat, FileNotFoundError(), ""]),
              patch("os.sysconf", return_value=100, create=True)):
            self.assertEqual(process_counters(12), {"cpu_s": 1.5})
            self.assertEqual(process_counters(12), {})

    def test_host_sampling_uses_distinct_pids_and_preserves_timeout(self):
        samples = {"server": [], "client": []}
        with (patch("movement_compare.subprocess.Popen") as popen,
              patch("movement_compare.time.monotonic", side_effect=[0, 185]),
              patch("movement_compare.sample_process", side_effect=lambda pid, points: points.append(pid))):
            client = popen.return_value.__enter__.return_value
            client.pid = 22
            client.poll.return_value = None
            with self.assertRaises(TimeoutExpired):
                run_client(["burst"], ".", None, Mock(pid=11), samples)
            client.kill.assert_called_once()
            self.assertEqual(samples, {"server": [11], "client": [22]})

    def test_delivery_and_latency_are_distinct(self):
        record = run_data()
        record["peer_skin_order"] = {"wire": 100, "decoded": 99, "wire_only": 1, "decoded_only": 0}
        metrics = client_metrics(record)
        self.assertEqual(metrics["peer_skin_order"], record["peer_skin_order"])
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

    def test_no_matching_peer_reports_all_failures(self):
        data = run_data(4)
        # The burst client omits coverage when no input could be matched.
        del data["minimum_matched_peer_inputs_percent"]
        for key in ("peer_input_to_visible_motion", "intervals_between_received_peer_changes_ms"):
            data[key] = {"samples": 0}
        data.update(viewers_with_matched_peer=0, minimum_peer_motion_changes=0)
        failures = list(movement_compare.client_failures(data, 4))
        self.assertIn("incomplete viewers_with_matched_peer: 0", failures)
        self.assertIn("missing minimum_matched_peer_inputs_percent", failures)
        self.assertIn("missing peer motion intervals", failures)
        self.assertEqual(failures.count("invalid peer motion sample"), 2)
        with self.assertRaisesRegex(ValueError, "incomplete viewers_with_matched_peer"):
            client_metrics(data, 4)
        for key in ("minimum_input_rate_percent", "minimum_matched_peer_inputs_percent"):
            data = run_data()
            del data[key]
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "missing " + key):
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
        with self.assertRaisesRegex(ValueError, "Bedrock"):
            compare_pair(current, dict(reference, bedrock_protocol=2225, bedrock_game_version="1.26.63"))
        win = compare_pair(current, reference)
        slower = dict(current, worst_100_p95_ms=8)
        self.assertEqual(compare_pair(slower, reference),
                         compare_pair(dict(slower, body_worst_100_p95_ms=1),
                                      dict(reference, body_worst_100_p95_ms=7)))
        self.assertEqual(set(win), {"sculith", "dragonfly", "dragonfly_minus_sculith_ms", "misses", "lead"})
        for n in (25, 50):
            small = compare_pair(dict(current, players=n), dict(reference, players=n))
            self.assertFalse(small["lead"])
            self.assertFalse(series_result([small], 1, n)["lead_at_players"])
            repeated = series_result([small] * 3, 3, n)
            self.assertTrue(repeated["lead_at_players"])
            self.assertFalse(repeated["lead"])
            with self.assertRaises(ValueError):
                series_result([win, small, win], 3)
            with self.assertRaises(ValueError):
                compare_pair(current, dict(reference, players=n))
        self.assertTrue(series_result([win] * 3, 3)["lead"])
        self.assertFalse(series_result([win] * 2, 2)["lead"])
        self.assertFalse(series_result([win] * 3, 4)["lead"])
        for key, value in (("peer_input_p95_ms", 42), ("worst_100_p95_ms", 8),
                           ("receipt_interval_p95_ms", 58), ("tps_passed", False),
                           ("p95_passed", False), ("corrections", 1)):
            with self.subTest(key=key):
                miss = compare_pair(dict(current, **{key: value}), reference)
                self.assertFalse(series_result([win, miss, win], 3)["lead"])
