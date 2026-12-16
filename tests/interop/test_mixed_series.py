"""Regression tests for the release workload coordinator."""

import itertools
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from mixed_profile import COLUMNS, diagnostic_outputs, read_detail, summarize
from mixed_series import command, failure_detail, schedule, validate, world_hash


class MixedSeriesTests(unittest.TestCase):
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

    def test_opt_in_scale_trial_preserves_edition_ratio_and_cpu_args(self):
        args = SimpleNamespace(server="bin", client="probe", world="fixture", rpg="game.wasm",
                               java_protocol=[777, 778], players=200, server_cpus="2-5",
                               load_cpus="6,7")
        cmd = command(args, Path("scaled.json"), "base", True)
        for field, expected in (("--players", "150"), ("--java-players", "50"),
                                ("--server-cpus", "2-5"), ("--load-cpus", "6,7")):
            self.assertEqual(cmd[cmd.index(field) + 1], expected)
        asked = {"server_logical_cpus": [2, 3, 4, 5], "load_logical_cpus": [6, 7]}
        with patch("mixed_series.load_trial", return_value=({}, {})), self.assertRaisesRegex(
            ValueError, "recorded server/load CPU affinity"
        ):
            validate(Path("scaled.json"), "base", True, {}, (777, 778), 200, asked)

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
            "bedrock_protocol": 2259, "java": {"protocol": 777, "viewers": [{"protocol": 777}] * 25}, "players": 75,
            "shared_players": 100, "duration_s": 60, "hold_seconds": 0, "pigs_requested": 0,
            "view_chunks": 16, "simulation_chunks": 4, "arrow_wave": {
                "seed_count": 1024, "child_count": 1024, "live_arrow_count": 2048,
                "command_executions": 1, "players": 100, "coordinated": False,
            },
        }
        hashes = {"server": "a", "client": "b"}
        with patch("mixed_series.load_trial", return_value=(record, {})):
            self.assertIs(validate(None, "base", False, hashes)[0], record)
            for versions in [(778,), (777, 778), (778, 777)]:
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

    def test_invalid_workload_preserves_client_and_server_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "wave.json"
            self.assertEqual(failure_detail(path), {})
            path.write_bytes(b"{")
            self.assertEqual(failure_detail(path), {})
            path.write_text(json.dumps({
                "checks": {"movement": True, "ids": False, "timing": None},
                "shared_world_error": "missing tick", "arrow_wave": {"error": "missing response"},
                "client_errors": {"4": "timeout"}, "arrow_receipts": {"complete_viewers": 74},
                "java": {"viewers": [{"sent": 1200, "count": 1024}, {"error": "EOF"}]},
            }))
            detail = failure_detail(path)
            self.assertEqual(detail["failed_checks"], ["ids", "timing"])
            self.assertEqual(detail["world_error"], "missing tick")
            self.assertEqual(detail["wave_error"], "missing response")
            self.assertEqual(detail["bedrock_errors"], ["timeout"])
            self.assertEqual(detail["bedrock_complete"], 74)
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
