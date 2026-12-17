import csv
import tempfile
from pathlib import Path
from unittest import TestCase

from tick_costs import analyze


class TickCosts(TestCase):
    def setUp(self):
        where = tempfile.TemporaryDirectory()
        self.addCleanup(where.cleanup)
        root = Path(where.name)
        for key in ("ticks", "log", "player", "prelude"):
            setattr(self, key, root / key)
        meta = "meta\t1\t1000\t0"
        with (self.ticks.open("w") as ticks, self.log.open("w") as log,
              self.player.open("w") as player, self.prelude.open("w") as prelude):
            ticks.write(meta + "\t32\n")
            prelude.write(meta + "\n")
            player.write(meta + "\n")
            for n in range(122):
                end = n * 50_000_000 + 10_000_000
                movement = 47_000_000 if 1 <= n <= 6 else 0
                if movement:
                    ticks.write(f"movement\tw\t{n}\t{movement}\n")
                ticks.write(f"world\tw\t{n}\t{end - 4_000_000}\t{end}\t7\t2\t2\t2\t2\t0\t0\n")
                log.write(f"TRACE SCULITH_BENCH_WORLD_TICK world=w command_block_tick={n} "
                          f"elapsed_ns={4_000_000 + movement} chunk_ns=100 player_ns=3000000 "
                          "entity_ns=20 block_entity_ns=3 players=2 entities=0 coordinated=false\n")
                prelude.write(f"prelude\tw\t{n}\t1\t1\t1\t1\t1\t1\t1\n")
                fields = (2000000, 999997, 1, 1, 1, 1500000, 1500000, 1500000, 1, 300, 300, 0, 0)
                csv.writer(player, delimiter="\t").writerow(("player", "w", n, *fields))
                player.write(f"player\tother\t{n}\t3\n")

    def result(self):
        return analyze(self.ticks, "w", 60_001_000, 6, 2, self.log, self.player, self.prelude)

    def change(self, path, old, new):
        text = path.read_text()
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, 1))

    def test_charges_movement_once_and_keeps_input_details_separate(self):
        report, costs = self.result()
        self.assertEqual(len(costs), 120)
        self.assertEqual(sum(costs[1].values()), 51_000_000)
        self.assertEqual(sum(costs[7].values()), 4_000_000)
        self.assertEqual(report["metrics"]["worst_100_p95_ms"], 51)
        self.assertEqual(report["worst_window"]["early_movement"]["p95"], 47)
        self.assertEqual(report["above_50_ms"]["packet_input"]["mean"], 2)
        self.assertEqual(report["nested_packet_input"]["bedrock_crossing"]["mean"], 1.5)
        self.assertEqual(report["nested_packet_input"]["bedrock_crossing_count"]["mean"], 1)

    def test_rejects_clock_from_another_run_and_dropped_rows(self):
        for bad in ("1001\t0", "1000\t1"):
            original = self.player.read_text()
            self.change(self.player, "1000\t0", bad)
            with self.assertRaisesRegex(ValueError, "clock"):
                self.result()
            self.player.write_text(original)

    def test_rejects_duplicate_and_missing_records(self):
        with self.log.open("a") as stream:
            stream.write(self.log.read_text().splitlines()[2] + "\n")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.result()
        self.log.write_text("")
        with self.assertRaisesRegex(ValueError, "missing"):
            self.result()

    def test_rejects_wrong_phase_totals(self):
        self.change(self.prelude, "prelude\tw\t1\t1", "prelude\tw\t1\t2")
        with self.assertRaisesRegex(ValueError, "phase durations"):
            self.result()

    def test_rejects_nested_or_overlapping_counters(self):
        original = self.player.read_text()
        self.change(self.player, "player\tw\t1\t2000000\t999997\t1\t1\t1\t1500000",
                    "player\tw\t1\t2000000\t999997\t1\t1\t1\t1")
        with self.assertRaisesRegex(ValueError, "nested"):
            self.result()
        self.player.write_text(original)
        self.change(self.log, "command_block_tick=1 elapsed_ns=51000000 chunk_ns=100",
                    "command_block_tick=1 elapsed_ns=51000000 chunk_ns=4000000")
        with self.assertRaisesRegex(ValueError, "overlapping"):
            self.result()
