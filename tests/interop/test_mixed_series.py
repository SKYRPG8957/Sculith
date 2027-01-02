"""Regression tests for the release workload coordinator."""

from contextlib import redirect_stderr, redirect_stdout
import csv
import io
import itertools
import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from benchmark_summary import mixed_row
from burst_ticks import CADENCE_CHECK, within_tick_budget
from mixed_report import main as report_main
from mixed_profile import COLUMNS, diagnostic_outputs, read_arrow_groups, read_cleanup, read_detail, summarize
from mixed_series import (
    cleanup_transition, command, endpoint_costs, failure_detail, main, motion_timeline, schedule, validate, world_hash,
)
from spawn_timing import summarize as spawn_summary
from world_ticks import WorldTick, measure


class SpawnTimingTests(unittest.TestCase):
    def setUp(self):
        self.record = {
            "play_start_unix_ns": 9_000_000, "players": 2,
            "arrow_receipts": {
                "identical_ids": True, "expected_per_viewer": 2, "common_runtime_ids": [8, 16],
                "arrivals": [
                    {"viewer": 0, "viewer_runtime_id": 55, "count": 2, "first_ms": 25, "last_ms": 45},
                    {"viewer": 1, "viewer_runtime_id": 99, "count": 2, "first_ms": 30, "last_ms": 70},
                ],
            },
        }
        self.log = [
            "Bedrock spawn queued connection=32 runtime_id=8 queued_ns=14000000",
            "Bedrock spawn queued connection=16 runtime_id=8 queued_ns=10000000",
            "Bedrock spawn batch sent connection=16 viewer_runtime_id=99 first_runtime_id=8 "
            "last_runtime_id=16 packet_count=10 bytes=1200 batch_ns=12000000 prepared_ns=13000000 "
            "accepted_ns=15000000 pending_including_batch_bytes=1620 outstanding_bytes=310",
        ]

    def test_join_uses_connection_and_actor_then_viewer_runtime_id(self):
        # An unrelated seed batch is not a child delivery.
        rows = spawn_summary(self.record, self.log + [
            self.log[2].replace("first_runtime_id=8", "first_runtime_id=48")
        ])
        self.assertEqual(len(rows["batches"]), 1)
        self.assertEqual(rows["viewers"], [{
            "viewer": 1, "batches": 1, "first_queued_ms": 1.0, "last_accepted_ms": 6.0,
            "first_receipt_ms": 30, "last_receipt_ms": 70,
        }])
        batch = rows["batches"][0]
        self.assertEqual((batch["queue_ms"], batch["prepare_ms"], batch["send_ms"]), (2, 1, 2))
        self.assertEqual(batch["outstanding_bytes"], 310)

    def test_rejects_incomplete_reordered_and_ambiguous_samples(self):
        for lines in ([], self.log[:1] + self.log[2:], self.log + [self.log[1]],
                      [*self.log[:2], self.log[2].replace("15000000", "10000000")],
                      [*self.log, self.log[2].replace("connection=16", "connection=32")]):
            with self.subTest(lines=lines), self.assertRaises(ValueError):
                spawn_summary(self.record, lines)
        self.record["arrow_receipts"]["arrivals"][1]["viewer_runtime_id"] = 55
        with self.assertRaises(ValueError):
            spawn_summary(self.record, self.log)



class MixedSeriesTests(unittest.TestCase):
    def test_endpoint_phase_costs_use_the_same_clock_and_exclude_early_movement(self):
        ticks = [WorldTick(n, n * 100, n * 100 + 35 + n, 100, 1024, False, (1, 2, 3, 4), 5)
                 for n in range(10, 14)]
        phases = {"play": {"first_tick": 10, "last_tick": 13},
                  "hold": {"first_tick": 11, "last_tick": 12}}
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "server.log"
            lines = [f"SCULITH_BENCH_WORLD_TICK world={world} command_block_tick={tick.number} "
                     f"elapsed_ns={tick.work_ns} chunk_ns=10 player_ns={tick.number} entity_ns=6 "
                     "block_entity_ns=4 players=100 entities=1024 coordinated=false\n"
                     for tick in ticks for world in ("w", "other")]
            log.write_text("".join(lines))
            costs = endpoint_costs(log, "w", ticks, phases)
            for tick in ticks:
                self.assertEqual(sum(costs[tick.number].values()), tick.body_ns)
                self.assertEqual(costs[tick.number]["other"], 5)
                self.assertEqual(costs[tick.number]["player"], tick.number)
            for altered in (lines[1:], lines + [lines[0]],
                            [lines[0].replace("elapsed_ns=50", "elapsed_ns=51"), *lines[1:]],
                            [lines[0].replace("chunk_ns=10", "chunk_ns=16"), *lines[1:]]):
                with self.subTest(first=altered[0], count=len(altered)), self.assertRaises(ValueError):
                    log.write_text("".join(altered))
                    endpoint_costs(log, "w", ticks, phases)

    def test_endpoint_gaps_partition_only_the_unattributed_body_time(self):
        ticks = [WorldTick(n, n * 100, n * 100 + 45, 100, 1024, False, (1, 2, 3, 4), 9)
                 for n in (10, 11)]
        phases = {"play": {"first_tick": 10, "last_tick": 11}}
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "server.log"
            raw = ("SCULITH_BENCH_WORLD_TICK world=w command_block_tick={} elapsed_ns=54 "
                   "chunk_ns=1 player_ns=2 entity_ns=3 block_entity_ns=4 players=100 "
                   "entities=1024 coordinated=false")
            detail = " player_setup_ns=2 entity_setup_ns=3 velocity_ns=5 finish_ns=7"
            lines = [raw.format(tick.number) + detail for tick in ticks]
            log.write_text("\n".join([lines[1].replace("world=w", "world=q"), *lines]))
            gaps = {}
            costs = endpoint_costs(log, "w", ticks, phases, gaps=gaps)
            for tick in ticks:
                self.assertEqual(gaps[tick.number], dict(
                    player_setup=2, entity_setup=3, velocity=5, finish=7, tracker_handoff=8))
                self.assertEqual(sum(gaps[tick.number].values()), costs[tick.number]["other"])
                self.assertEqual(sum(costs[tick.number].values()), tick.body_ns)
            # A partial suffix on both endpoints must not pass as an older server.
            log.write_text("\n".join(line.replace("player_setup_ns=2 ", "") for line in lines))
            with self.assertRaises(ValueError):
                endpoint_costs(log, "w", ticks, phases, gaps={})
            for broken in (raw.format(11), lines[1].replace("velocity_ns=5", "velocity_ns=14"),
                           lines[1].replace("finish_ns=7", "finish_ns=-1")):
                log.write_text(lines[0] + "\n" + broken)
                with self.subTest(last=broken), self.assertRaises(ValueError):
                    endpoint_costs(log, "w", ticks, phases, gaps={})

    def test_command_costs_require_one_matching_tick_and_keep_movement_separate(self):
        ticks = [WorldTick(n, n * 100, n * 100 + 45, 100, 1024, False, (1, 2, 3, 4), 9)
                 for n in (10, 11, 12)]
        phases = {"play": {"first_tick": 10, "last_tick": 12}}
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "server.log"
            lines = [f"SCULITH_BENCH_WORLD_TICK world=w command_block_tick={tick.number} elapsed_ns=54 "
                     "chunk_ns=1 player_ns=2 entity_ns=3 block_entity_ns=4 players=100 "
                     "entities=1024 coordinated=false player_setup_ns=2 entity_setup_ns=3 "
                     "velocity_ns=5 finish_ns=7" for tick in ticks]
            log.write_text("\n".join(lines))
            gaps = {}
            parts = endpoint_costs(log, "w", ticks, phases, gaps=gaps, command_tick=11)
            self.assertEqual(sum(parts[11].values()), 45)
            self.assertEqual(sum(gaps[11].values()), parts[11]["other"])
            self.assertEqual(gaps[11]["tracker_handoff"], 8)
            self.assertEqual(set(endpoint_costs(log, "w", ticks, phases, command_tick=10)), {10, 12})
            for invalid in (lines[::2], [*lines, lines[1]], [lines[0], lines[1].replace("=54 ", "=53 "), lines[2]]):
                with self.subTest(records=invalid), self.assertRaises(ValueError):
                    log.write_text("\n".join(invalid))
                    endpoint_costs(log, "w", ticks, phases, gaps={}, command_tick=11)

    def test_motion_timeline_keeps_boundaries_and_uses_the_command_world_clock(self):
        origin = 1_800_000_000_000_000_000
        ticks = [WorldTick(i, origin + i * 1_000_000, origin + i * 1_000_000 + 501, 100, 2048, False)
                 for i in (10, 11)]
        gap = {"boundary": "play_start", "duration_ms": 281.3, "end_after_play_start_ms": 281.3}
        record = {"arrow_wave": {"command_block_tick": 11}, "play_start_unix_ns": origin}
        self.assertIsNone(motion_timeline(ticks, record))
        record["worst_motion_gap"] = gap
        self.assertIsNone(motion_timeline(ticks[:1], record))
        self.assertEqual(motion_timeline(ticks, record), {
            **gap, "command_start_ms": 11.0, "command_end_ms": 11.000501,
        })
        self.assertNotIn("command_start_ms", gap)
        gap.update(boundary="between_updates", matched_input_spacing_ms=49.9)
        self.assertEqual(motion_timeline(ticks, record)["matched_input_spacing_ms"], 49.9)
        gap.update(unmatched_changes=2, new_arrows=224, viewer=6, peer=5)
        raw = {"viewer": 3, "peer": 2, "duration_ms": 199.1, "new_arrows": 7}
        record["worst_received_change_gap"] = raw
        timeline = motion_timeline(ticks, record)
        self.assertEqual(timeline["received_change_gap"], raw)
        self.assertEqual(timeline["viewer"], 6)
        self.assertEqual(timeline["new_arrows"], 224)
        self.assertEqual(timeline["unmatched_changes"], 2)
        self.assertNotIn("received_change_gap", gap)
        record["arrow_receipts"] = {"arrivals": [
            {"viewer": 3, "viewer_runtime_id": 707, "first_ms": 19, "last_ms": 202},
            {"viewer": 6, "viewer_runtime_id": 711, "first_ms": 20, "last_ms": 257},
        ]}
        timeline = motion_timeline(ticks, record)
        self.assertEqual(timeline["arrow_delivery"]["viewer_runtime_id"], 711)
        self.assertEqual(timeline["received_change_gap"]["arrow_delivery"]["viewer_runtime_id"], 707)
        self.assertNotIn("arrow_delivery", gap)
        self.assertNotIn("arrow_delivery", raw)
        self.assertNotIn("interleaving", timeline)
        a, b = record["arrow_receipts"]["arrivals"]
        a.update(peer_changes=4, longest_uninterrupted_run=128)
        b.update(peer_changes=0, longest_uninterrupted_run=1024)
        self.assertEqual(motion_timeline(ticks, record)["interleaving"],
                         {"viewers": 2, "with_peer_changes": 1, "longest_run": 1024})

    def test_cleanup_includes_the_first_tick_after_the_reply(self):
        wave = {"live_arrow_count": 2048,
                "cleanup": {"start_unix_ns": 45_000_000, "wait_ms": 80.0}}
        before = WorldTick(18, 0, 10_000_000, 100, 2051, False)
        after = WorldTick(19, 130_000_000, 137_000_000, 100, 3, False)
        self.assertEqual(cleanup_transition([before, after], wave), {
            "command_round_trip_ms": 80.0, "before_tick": 18, "after_tick": 19,
            "entities_before": 2051, "entities_after": 3,
            "between_ticks_ms": 120.0, "completion_gap_ms": 127.0,
        })
        unrelated = WorldTick(18, 111_000_000, 126_000_000, 100, 2051, False)
        self.assertEqual(cleanup_transition([unrelated, after], wave), {"command_round_trip_ms": 80.0})
        self.assertIsNone(cleanup_transition([before, after], {}))

    def test_summary_shows_how_far_the_schedule_slipped(self):
        row = dict(name="hold-01-base", phase="play", passed=False, tps=19.999,
                   schedule_slip_ns=5_000_000, whole_ticks_over_budget=0, p95_ms=40, spawn_ms=89.5)
        self.assertIn("| Fail | 19.999000 | +5.000 | 40.000000 | 89.500 | 0 |", mixed_row(row))
        row.update(phase="hold", passed=True, tps=19.999999999, schedule_slip_ns=-4_200)
        self.assertIn("| Pass | 20.000000 | -0.004 | 40.000000 | — | 0 |", mixed_row(row))
        row.update(passed=False, tps=19.98, schedule_slip_ns=60_010_010, whole_ticks_over_budget=1)
        self.assertIn("| Fail | 19.980000 | +60.010 | 40.000000 | — | 1 |", mixed_row(row))

    def scored_hold(self, spawn_ns=50_000_000, *, motion_ok=True, status=0, late_tick=1399, late_ns=0, cadence="pass"):
        # One slow command can miss its own deadline without moving any P95
        # or either completion-rate endpoint. Keep the subsequent tick ordered.
        ticks = []
        end = -50_000_000
        for number in range(-1, 2241):
            start = max(end, number * 50_000_000)
            end = start + (spawn_ns if number == 150 else 1_000_000)
            if number == late_tick:
                end += late_ns
            ticks.append(WorldTick(number, start, end, 100, 2048, False))
        phases = {"play": measure(ticks, 0, 112, 100, wave_tick=150),
                  "hold": measure(ticks, 10_000_000_000, 60, 100, entities=2048)}
        checks = {"arrow_wave_world_tick_within_50_ms": spawn_ns <= 50_000_000,
                  "no_viewer_motion_gap_above_250_ms": motion_ok,
                  "shared_world_tps_and_p95": all(p["passed"] for p in phases.values())}
        cadence_phases = {"join": {"status": "pass"}, "play": {"status": cadence}}
        checks[CADENCE_CHECK] = within_tick_budget(cadence_phases)
        record = {
            "tick_phases": cadence_phases,
            "checks": checks, "ticks_sha256": "trial", "duration_s": 112, "host_intervals": {},
            "peer_skin_order": {"wire": 75, "decoded": 74, "wire_only": 1, "decoded_only": 0},
            "initial_terrain_coverage": {"viewers_receiving_every_position": 75,
                                         "expected_positions_per_viewer": 797, "maximum_missing_positions": 0},
            "bedrock_protocol": 2259, "server_content": "12 entities, 40 items, 0 modules",
            "java": {"protocol": 779, "viewers": [{"cpu_ns": 1, "sent": 2239}] * 25},
            "arrow_wave": {"world": "arena", "command_block_tick": 150, "world_tick_ms": spawn_ns / 1e6,
                           "dispatch_ns": 1, "entity_ns": 1, "player_ns": 1, "chunk_ns": 1, "block_entity_ns": 1},
            "arrow_receipts": {"common_runtime_ids": list(range(1, 1025)), "complete_viewers": 75},
            "minimum_input_rate_percent": 99.95, "per_viewer_motion_p95": {}, "per_viewer_max_motion_gap": {},
        }
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            world = root / "world"
            world.mkdir()
            binary = world / "level.dat"
            binary.write_bytes(b"fixture")
            summary = root / "summary.md"
            args = ["mixed_series", "--world", str(world), "--output", str(root / "out"),
                    "--server", str(binary), "--client", str(binary), "--rpg", str(binary)]
            output = io.StringIO()
            with (patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)), patch("sys.argv", args),
                  redirect_stdout(output), patch("mixed_series.subprocess.check_output", return_value="build"),
                  patch("mixed_series.schedule", return_value=[("hold-01-base", "base", True)]),
                  patch("mixed_series.run_once", return_value=status),
                  patch("mixed_series.validate", return_value=(record, phases)),
                  patch("mixed_series.read_world", return_value=ticks),
                  patch("mixed_series.log_times", side_effect=lambda path, world, ids, *, gaps: dict.fromkeys(ids, (0,) * 4))):
                code = main()
            lines = output.getvalue().splitlines()
            rows = [json.loads(s.removeprefix("MIXED_RESULT ")) for s in lines if s.startswith("MIXED_RESULT ")]
            return code, json.loads(lines[-1].removeprefix("MIXED_SUMMARY ")), rows, summary.read_text()

    def test_spawn_budget_failure_preserves_both_passing_tick_intervals(self):
        code, result, rows, report = self.scored_hold(75_512_705)
        self.assertEqual(code, 2)
        self.assertEqual([(r["phase"], r["passed"]) for r in rows], [("play", True), ("hold", True)])
        self.assertEqual([r["peer_skin_order"]["wire_only"] for r in rows], [1, 1])
        self.assertEqual([(r["terrain_complete"], r["bedrock_complete"]) for r in rows], [(75, 75)] * 2)
        self.assertEqual([r["terrain_max_missing"] for r in rows], [0, 0])
        self.assertEqual(result["valid"], 1)
        self.assertTrue(result["intervals_passed"])
        self.assertFalse(result["passed"])
        self.assertFalse(result["all_checks_passed"])
        self.assertEqual(result["failed_checks"], {"hold-01-base": ["arrow_wave_world_tick_within_50_ms"]})
        self.assertEqual(sum(rows[0]["timing"]["command_body_ns"].values()), 75_512_705)
        self.assertEqual(rows[0]["timing"]["command_movement_ns"], 0)
        self.assertNotIn("command_other_ns", rows[0]["timing"])
        self.assertNotIn("command_body_ns", rows[1]["timing"])
        self.assertEqual(report.count("arrow_wave_world_tick_within_50_ms"), 1)
        self.assertIn("Series passed **No**", report)

    def test_all_checks_count_and_interval_failures_are_still_strict(self):
        code, result, _, _ = self.scored_hold()
        self.assertEqual(code, 0)
        self.assertTrue(result["passed"])
        code, result, _, _ = self.scored_hold(motion_ok=False)
        self.assertEqual(code, 2)
        self.assertEqual(result["failed_checks"], {"hold-01-base": ["no_viewer_motion_gap_above_250_ms"]})
        # A longer last tick is not a delay. The next one still starts on time.
        code, result, rows, _ = self.scored_hold(late_ns=4_600_000)
        self.assertEqual((code, result["passed"]), (0, True))
        self.assertEqual([(r["passed"], r["tick_delta_ns"], r["schedule_slip_ns"]) for r in rows],
                         [(True, 0, 0), (True, 4_600_000, 0)])
        # The tick before it runs over, so the last one starts 5 ms behind schedule.
        for late_ns, passed in ((53_999_999, True), (54_000_000, False)):
            code, result, rows, _ = self.scored_hold(late_tick=1398, late_ns=late_ns)
            self.assertEqual((code, result["passed"]), (0 if passed else 2, passed))
            self.assertEqual([(r["passed"], r["schedule_slip_ns"], r["whole_ticks_over_budget"]) for r in rows],
                             [(True, 0, 0), (passed, late_ns - 49_000_000, 0)])
        # Here the hold ends one tick short. The world catches up during the rest of the play interval.
        code, result, rows, _ = self.scored_hold(late_tick=1398, late_ns=98_000_000)
        self.assertEqual(code, 2)
        self.assertFalse(result["intervals_passed"])
        self.assertEqual([(r["passed"], r["ticks"], r["tick_delta_ns"]) for r in rows],
                         [(True, 2240, 0), (False, 1199, 98_000_000)])
        self.assertEqual([r["whole_ticks_over_budget"] for r in rows], [0, 1])

    def test_missing_cadence_is_invalid_but_a_measured_miss_is_scored(self):
        code, result, rows, _ = self.scored_hold(cadence="missing_ticks")
        self.assertEqual((code, result["valid"], rows), (1, 0, []))
        self.assertEqual(result["invalid"], ["hold-01-base"])
        self.assertEqual(result["failed_checks"], {})
        code, result, rows, _ = self.scored_hold(cadence="over_budget")
        self.assertEqual((code, result["valid"], len(rows)), (2, 1, 2))
        self.assertTrue(result["intervals_passed"])
        self.assertEqual(result["failed_checks"], {"hold-01-base": [CADENCE_CHECK]})

    def test_offline_csv_reports_trial_checks_separately_from_tick_targets(self):
        phase = dict(duration_seconds=60, completed_ticks=1200, completion_tps=20,
                     worst_100_p95_ms=14, maximum_ms=75.512705, tps_passed=True, p95_passed=True, passed=True)
        spawn = "arrow_wave_world_tick_within_50_ms"
        record = {"server_sha256": "binary", "ticks_sha256": "trial", "players": 75,
                  "java": {"viewers": [{}] * 25}, "rpg_loaded": False,
                  "arrow_wave": {"world_tick_ms": 75.512705},
                  "tick_phases": {"join": {"status": "pass"}, "play": {"status": "pass"}},
                  "checks": {CADENCE_CHECK: True, spawn: False}}

        def run_report():
            out, err = io.StringIO(), io.StringIO()
            with (redirect_stdout(out), redirect_stderr(err), patch("sys.argv", ["mixed_report", "wave.json"]),
                  patch("mixed_report.load_trial", return_value=(record, {"play": phase}))):
                code = report_main()
            return code, list(csv.DictReader(io.StringIO(out.getvalue()))), err.getvalue()

        code, rows, _ = run_report()
        self.assertEqual(code, 2)
        self.assertEqual((rows[0]["passed"], rows[0]["trial_passed"], rows[0]["failed_checks"]),
                         ("True", "False", spawn))
        record["checks"][CADENCE_CHECK] = False
        self.assertEqual(run_report()[0], 1)
        record["checks"][CADENCE_CHECK] = True
        record["tick_phases"]["play"]["status"] = "no_samples"
        code, rows, err = run_report()
        self.assertEqual((code, rows), (1, []))
        self.assertIn("no_samples", err)
        del record["tick_phases"]
        self.assertEqual(run_report()[0], 1)

    def test_nonzero_child_exit_is_invalid_even_with_a_budget_failure(self):
        for status in (1, 2):
            with self.subTest(status=status):
                code, result, rows, _ = self.scored_hold(75_512_705, status=status)
                self.assertEqual(code, 1)
                self.assertEqual(rows, [])
                self.assertEqual(result["invalid"], ["hold-01-base"])
                self.assertFalse(result["passed"])

    def test_step_summary_keeps_invalid_trials_after_an_early_stop(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            world = root / "world"
            world.mkdir()
            (world / "level.dat").write_bytes(b"test")
            binary = root / "binary"
            binary.write_bytes(b"test")
            summary = root / "summary.md"
            summary.write_text("Earlier step\n")
            args = ["mixed_series", "--world", str(world), "--output", str(root / "out"),
                    "--server", str(binary), "--client", str(binary), "--rpg", str(binary)]
            with (patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)),
                  patch("sys.argv", args), redirect_stdout(io.StringIO()),
                  patch("mixed_series.subprocess.check_output", return_value="build"),
                  patch("mixed_series.run_once", return_value=1),
                  self.assertRaisesRegex(RuntimeError, "three invalid")):
                main()
            report = summary.read_text()
            self.assertTrue(report.startswith("Earlier step\n"))
            self.assertEqual(report.count("| Invalid |"), 3)
            self.assertNotIn("| Pass |", report)

    def test_diagnostic_phases_match_the_same_world_and_clock(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "diagnostic.json"
            path.with_suffix(".ticks.tsv").write_text("meta\t1\t4000\t0\t16\n")
            outputs = diagnostic_outputs(path)
            for kind, (width, _) in COLUMNS.items():
                trace = Path(outputs[f"SCULITH_BENCH_{kind.upper()}_PHASES_OUTPUT"])
                with trace.open("w") as stream:
                    print("meta", 1, 4000, 0, sep="\t", file=stream)
                    for tick in range(2, 22):
                        values = [tick * 1_000_000] * (width - 3)
                        for world in ("arena", "other"):
                            print(kind, world, tick, *values, sep="\t", file=stream)
            metrics = {"first_tick": 2, "last_tick": 21, "completed_ticks": 20}
            wave = {"world": "arena", "command_block_tick": 7}
            result = summarize(path, wave, metrics)
            self.assertIsNone(result["arrow_groups"])
            for key in ("java_input", "touch", "execution", "moved_players", "block_updates"):
                self.assertEqual(result["details"][key], [11.5, 20.0, 7.0])
            player = path.with_suffix(".player.tsv")
            with self.assertRaisesRegex(ValueError, "wrong clock"):
                read_detail(player, "player", "0", "arena", 2, 21)
            with self.assertRaisesRegex(ValueError, "missing ticks"):
                read_detail(player, "player", "4000", "arena", 1, 21)
            with player.open("a") as stream:
                print("player", "arena", 2, *([0] * 13), sep="\t", file=stream)
            with self.assertRaisesRegex(ValueError, "repeated tick"):
                summarize(path, wave, metrics)

    def test_group_trace_keeps_only_spawn_world_and_tick(self):
        wave = dict(world="arena", command_block_tick=7, child_count=32, dispatch_ns=21_000_000)
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "diagnostic.server.log"
            self.assertIsNone(read_arrow_groups(log, wave))
            line = ("TRACE SCULITH_BENCH_ARROW_GROUP world=arena command_block_tick=7 "
                    "actors=16 viewers=100 fallback_viewers=1 reserve_ns=1000000 track_ns=2000000 "
                    "encode_ns=500000 deliver_ns=6000000 publish_ns=500000\n")
            unrelated = line.replace("arena", "other") + line.replace("tick=7", "tick=70")
            log.write_text(unrelated)
            self.assertIsNone(read_arrow_groups(log, wave))
            log.write_text(line + unrelated + line.replace("fallback_viewers=1", "fallback_viewers=0"))
            result = read_arrow_groups(log, wave)
            self.assertEqual((result["groups"], result["actors"], result["fallback_viewer_groups"]), (2, 32, 1))
            self.assertEqual(result["phases_ms"], dict(reserve=2, track=4, encode=1, deliver=12, publish=1))
            self.assertEqual(result["remaining_dispatch_ms"], 1)
            log.write_text(line)
            self.assertEqual(read_arrow_groups(log, wave)["actors"], 16)
            for bad in (line * 3, line.replace("actors=16", "actors=x"),
                        line.replace("fallback_viewers=1", "fallback_viewers=101"),
                        line.replace("encode_ns=500000", "encode_ns=500000000")):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    log.write_text(bad)
                    read_arrow_groups(log, wave)

    def test_cleanup_does_not_charge_world_wait_to_entity_removal(self):
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "diagnostic.server.log"
            earlier = b"TRACE SCULITH_BENCH_CONSOLE_KILL wait_ns=0 execute_ns=1\n"
            kill = b"TRACE SCULITH_BENCH_KILL_TARGETS actors=2048 select_ns=2000000 remove_ns=71000000\n"
            done = b"TRACE SCULITH_BENCH_CONSOLE_KILL wait_ns=5000000 execute_ns=74000000\n"
            wave = dict(cleanup={"log_offset": len(earlier)}, live_arrow_count=2048)
            log.write_bytes(earlier)
            self.assertIsNone(read_cleanup(log, wave))
            log.write_bytes(earlier + kill + b"Killed 2048 entities\n" + done)
            self.assertEqual(read_cleanup(log, wave), dict(wait=5, select=2, remove=71, other_dispatch=1))
            for bad in (kill, done, kill + kill + done, kill.replace(b"2048", b"1") + done, kill + earlier):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    log.write_bytes(earlier + bad)
                    read_cleanup(log, wave)

    def test_nested_send_costs_are_not_counted_twice(self):
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "server.log"
            wave = dict(cleanup={"log_offset": 0}, live_arrow_count=2048)
            prefix = b"TRACE SCULITH_BENCH_KILL_TARGETS actors=2048 select_ns=2000000 remove_ns=71000000"
            parts = b" removed=2048 tracker_ns=48000000 registry_ns=15000000 java_ns=8000000 bedrock_ns=35000000"
            done = b"\nTRACE SCULITH_BENCH_CONSOLE_KILL wait_ns=5000000 execute_ns=74000000\n"
            log.write_bytes(prefix + parts + done)
            removal = {}
            total = read_cleanup(log, wave, removal=removal)
            self.assertEqual(total, dict(wait=5, select=2, remove=71, other_dispatch=1))
            self.assertEqual(removal, dict(java=8, bedrock=35, tracker_other=5, registry=15, other=8))
            self.assertEqual(sum(removal.values()), total["remove"])
            for bad in (parts[:17], parts.replace(b"2048", b"2047"), parts + parts,
                        parts.replace(b"35000000", b"42000000"), parts.replace(b"15000000", b"24000000")):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    log.write_bytes(prefix + bad + done)
                    read_cleanup(log, wave)
            log.write_bytes(prefix + done)
            legacy = {}
            self.assertEqual(read_cleanup(log, wave, removal=legacy), total)
            self.assertFalse(legacy)

    def test_cleanup_separates_actor_lookup_claim_and_links_before_notification(self):
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "server.log"
            wave = dict(cleanup={"log_offset": 0}, live_arrow_count=2048)
            prefix = (b"TRACE SCULITH_BENCH_KILL_TARGETS actors=2048 select_ns=1 remove_ns=71000000"
                      b" removed=2048 tracker_ns=48000000 registry_ns=15000000 java_ns=8000000 bedrock_ns=35000000")
            detail = b" lookup_ns=1000000 claim_ns=2000000 links_ns=3000000"
            done = b"\nTRACE SCULITH_BENCH_CONSOLE_KILL wait_ns=0 execute_ns=71000001\n"
            log.write_bytes(prefix + detail + done)
            removal = {}
            read_cleanup(log, wave, removal=removal)
            self.assertEqual(removal, dict(java=8, bedrock=35, tracker_other=5, registry=15,
                                           lookup=1, claim=2, links=3, other=2))
            self.assertEqual(sum(removal.values()), 71)
            for bad in (detail + detail, detail.split(b" links")[0], detail.replace(b"3000000", b"5000001")):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    log.write_bytes(prefix + bad + done)
                    read_cleanup(log, wave)

    def test_order_is_balanced_between_profiles(self):
        trials = list(schedule(6, 3))
        self.assertEqual(len(trials), 27)
        self.assertEqual(len({name for name, _, _ in trials}), 27)
        orders = [tuple(x[1] for x in trials[i:i + 3]) for i in range(0, 27, 3)]
        self.assertEqual(set(orders[:6]), set(itertools.permutations(("base", "full", "rpg"))))
        self.assertEqual(orders[6:], orders[:3])
        self.assertEqual([hold for _, _, hold in trials], [False] * 18 + [True] * 9)

    def test_same_arena_and_distinct_plugin_selection(self):
        args = SimpleNamespace(server="bin", client="probe", world="fixture", rpg="game.wasm", java_protocol=[777, 778])
        for _, kind, hold in schedule(1, 1):
            cmd = command(args, Path("run.json"), kind, hold)
            self.assertEqual(cmd[cmd.index("--world") + 1], "fixture")
            self.assertIn("--flat-copy", cmd)
            self.assertEqual(cmd[cmd.index("--players") + 1], "75")
            self.assertEqual(cmd[cmd.index("--java-players") + 1], "25")
            index = cmd.index("--java-protocol")
            self.assertEqual(cmd[index + 1:index + 3], ["777", "778"])
            self.assertEqual(cmd[cmd.index("--arrow-wave") + 1], "1024")
            self.assertEqual(cmd[cmd.index("--play") + 1], "112" if hold else "60")
            self.assertEqual(cmd[cmd.index("--hold-seconds") + 1], "60" if hold else "0")
            self.assertEqual("--rpg" in cmd, kind == "rpg")
            self.assertEqual("--full-pack" in cmd, kind == "full")

    def test_reject_mislabeled_series(self):
        record = {
            "checks": {}, "server_content": "12 entities, 40 items, 0 modules", "rpg_loaded": False,
            "server_sha256": "a", "client_sha256": "b", "world_preparation": "flat copy",
            "bedrock_protocol": 2259, "bedrock_game_version": "1.26.71",
            "java": {"protocol": 779, "viewers": [{"protocol": 779}] * 25}, "players": 75,
            "shared_players": 100, "duration_s": 60, "hold_seconds": 0, "pigs_requested": 0,
            "view_chunks": 16, "simulation_chunks": 4, "arrow_wave": {
                "seed_count": 1024, "child_count": 1024, "live_arrow_count": 2048,
                "command_executions": 1, "players": 100, "coordinated": False,
            },
        }
        hashes = {"server": "a", "client": "b"}
        with patch("mixed_series.load_trial", return_value=(record, {})):
            self.assertIs(validate(None, "base", False, hashes)[0], record)
            for version in ("1.26.70", "1.26.63", None):
                with patch.dict(record, bedrock_game_version=version), self.assertRaisesRegex(ValueError, "Bedrock"):
                    validate(None, "base", False, hashes)
            with patch.dict(record):
                del record["bedrock_game_version"]
                with self.assertRaisesRegex(ValueError, "Bedrock"):
                    validate(None, "base", False, hashes)
            for versions in [(777,), (778,), (779,), (777, 778), (778, 777), (777, 778, 779)]:
                viewers = [{"protocol": versions[i % len(versions)]} for i in range(25)]
                declared = versions[0] if len(versions) == 1 else list(versions)
                with patch.dict(record["java"], protocol=declared, viewers=viewers):
                    self.assertIs(validate(None, "base", False, hashes, versions)[0], record)
                    viewers[-1]["protocol"] = 778 if versions[0] == 777 else 777
                    with self.assertRaisesRegex(ValueError, "Java client versions"):
                        validate(None, "base", False, hashes, versions)
            for mode in ("full", "rpg"):
                with self.assertRaises(ValueError):
                    validate(None, mode, False, hashes)
            with self.assertRaises(ValueError):
                validate(None, "base", True, hashes)
            for field, value in [("players", 74), ("bedrock_protocol", 2225), ("server_sha256", "c")]:
                with patch.dict(record, {field: value}), self.assertRaises(ValueError):
                    validate(None, "base", False, hashes)

    def test_cleanup_diagnostics_keep_late_replies_separate_from_in_play_verification(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "hold.json"
            earlier = b"Killed 2048 entities\n"
            path.write_text(json.dumps({"arrow_wave": {
                "world": "arena", "error": "missing response", "hold_counts": [2048] * 6,
                "cleanup": {"start_unix_ns": 2000, "log_offset": len(earlier),
                            "wait_ms": 8000, "play_ended": False},
            }}))
            path.with_suffix(".server.log").write_bytes(earlier + b"Killed 1024 entities\n")
            path.with_suffix(".ticks.tsv").write_text(
                "meta\t1\t1000\t0\t16\n"
                "world\tarena\t1\t800\t900\t0\t0\t0\t0\t100\t1024\t0\n"
                "world\tother\t2\t950\t995\t0\t0\t0\t0\t100\t2048\t0\n"
                "world\tarena\t2\t980\t1050\t0\t0\t0\t0\t100\t900\t0\n"
                "world\tarena\t3\t1100\t1200\t0\t0\t0\t0\t100\t0\t0\n"
            )
            detail = failure_detail(path)
            self.assertEqual(detail["wave_error"], "missing response")
            self.assertEqual(detail["cleanup"]["hold_counts"], [2048] * 6)
            self.assertEqual(detail["cleanup"]["logged_kills"], [1024])
            self.assertEqual(detail["cleanup"]["entities_before"], 1024)
            self.assertEqual(detail["cleanup"]["entities_after"], 0)
            path.with_suffix(".ticks.tsv").write_text("meta\t1\t1000\t1\t16\n")
            path.with_suffix(".server.log").unlink()
            partial = failure_detail(path)["cleanup"]
            self.assertNotIn("entities_before", partial)
            self.assertNotIn("logged_kills", partial)
            self.assertEqual(partial["wait_ms"], 8000)

    def test_terrain_and_arrow_delivery_are_independent_even_on_invalid_trials(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "wave.json"
            for terrain, arrows in ((2, 75), (75, 0)):
                missing = 12 if terrain < 75 else 0
                path.write_text(json.dumps({
                    "initial_terrain_coverage": {"viewers_receiving_every_position": terrain,
                                                 "expected_positions_per_viewer": 797,
                                                 "maximum_missing_positions": missing},
                    "arrow_receipts": {"complete_viewers": arrows},
                }))
                detail = failure_detail(path)
                self.assertEqual(detail["terrain_complete"], terrain)
                self.assertEqual(detail["terrain_positions"], 797)
                self.assertEqual(detail["terrain_max_missing"], missing)
                self.assertEqual(detail["bedrock_complete"], arrows)

    def test_invalid_workload_preserves_client_and_server_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "wave.json"
            self.assertEqual(failure_detail(path), {})
            path.write_bytes(b"{")
            self.assertEqual(failure_detail(path), {})
            path.write_text(json.dumps({
                "checks": {"movement": True, "ids": False, "timing": None},
                "peer_skin_order": {"wire": 74, "decoded": 75, "wire_only": 0, "decoded_only": 1},
                "shared_world_error": "missing tick", "arrow_wave": {"error": "missing response"},
                "client_errors": {"4": "timeout"}, "arrow_receipts": {"complete_viewers": 74},
                "java": {"viewers": [{"sent": 1200, "count": 1024}, {"error": "EOF"}]},
            }))
            detail = failure_detail(path)
            self.assertEqual(detail["failed_checks"], ["ids"])
            self.assertEqual(detail["unverified_checks"], ["timing"])
            self.assertEqual(detail["world_error"], "missing tick")
            self.assertEqual(detail["wave_error"], "missing response")
            self.assertEqual(detail["bedrock_errors"], ["timeout"])
            self.assertEqual(detail["bedrock_complete"], 74)
            self.assertIsNone(detail["terrain_complete"])
            self.assertEqual(detail["peer_skin_order"]["decoded_only"], 1)
            self.assertEqual(detail["java_errors"], ["EOF"])
            self.assertEqual(detail["java_min_receipts"], 0)

    def test_original_world_changes_are_detectable(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            data = root / "level.dat"
            data.write_bytes(b"a")
            original = world_hash(root)
            self.assertEqual(original, world_hash(root))
            data.write_bytes(b"b")
            self.assertNotEqual(original, world_hash(root))
            data.write_bytes(b"a")
            data.rename(root / "level.dat_old")
            self.assertNotEqual(original, world_hash(root))


if __name__ == "__main__":
    unittest.main()
