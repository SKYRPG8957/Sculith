import unittest

from burst_ticks import BurstTicks, within_tick_budget


def sample(ticks, number, duration_ms=3, delay=0):
    elapsed = number * 50_000_000
    ticks.record(
        f"TRACE SCULITH_BENCH_SERVER_CADENCE tick={number} elapsed_ns={elapsed} work_ns={duration_ms * 1_000_000}",
        observed_ns=1_000_000_000 + elapsed + delay,
    )


def session(join=1, play=4, finish=105):
    ticks = BurstTicks()
    for mark, tick in zip(("JOIN", "PLAY", "FINISHED"), (join, play, finish)):
        ticks.mark(mark, 1_000_000_000 + tick * 50_000_000)
    return ticks


class TickTests(unittest.TestCase):
    def test_world_tail_requires_later_completions_in_the_measured_world(self):
        ticks = session()
        sample(ticks, 0)
        sample(ticks, 105)

        def complete(name, number):
            ticks.record(f"TRACE SCULITH_BENCH_WORLD_CADENCE world={name} "
                         f"command_block_tick={number} elapsed_ns={number * 50_000_000}")

        complete("arena", 104)
        complete("lobby", 106)
        complete("lobby", 107)
        self.assertTrue(ticks.wait_for_world_tail("lobby", timeout=0))
        self.assertFalse(ticks.wait_for_world_tail("arena", timeout=0))
        complete("arena", 105)
        complete("arena", 105)
        complete("arena", 102)
        self.assertFalse(ticks.wait_for_world_tail("arena", timeout=0))
        complete("arena", 106)
        self.assertTrue(ticks.wait_for_world_tail("arena", timeout=0))

    def test_short_join_excludes_setup_and_delayed_output(self):
        ticks = session()
        sample(ticks, 0, 600, 200_000_000)
        for n in range(1, 106):
            sample(ticks, n, 50 if n < 4 else 4)
        r = ticks.report(timeout=0)
        self.assertEqual(r["tick_summary"], {"join": 50, "play": 4})
        self.assertEqual(r["tick_phases"]["join"]["window"], 3)
        self.assertTrue(within_tick_budget(r["tick_phases"]))

    def test_worst_window_can_be_the_last(self):
        ticks = session()
        for n in range(106):
            sample(ticks, n, 51 if 99 <= n < 105 else 1)
        r = ticks.report(timeout=0)
        self.assertEqual([s["p95_ms"] for s in r["tick_windows"]], [1, 1, 51])
        self.assertFalse(within_tick_budget(r["tick_phases"]))

    def test_sub_tick_join_is_unmeasured(self):
        ticks = session()
        ticks.mark("JOIN", 1_190_000_000)
        for n in range(106):
            sample(ticks, n)
        phases = ticks.report(timeout=0)["tick_phases"]
        self.assertEqual(phases["join"]["status"], "no_samples")
        self.assertIsNone(within_tick_budget(phases))

    def test_missing_first_interior_and_last_ticks(self):
        for missing in (4, 8, 104):
            with self.subTest(missing=missing):
                ticks = session()
                for n in range(106):
                    if n != missing:
                        sample(ticks, n)
                phases = ticks.report(timeout=0)["tick_phases"]
                self.assertEqual(phases["play"]["status"], "missing_ticks")
                self.assertIsNone(within_tick_budget(phases))

    def test_incomplete_play_is_unverified_even_after_a_slow_join(self):
        ticks = session()
        for n in range(106):
            if n != 8:
                sample(ticks, n, 51 if n < 4 else 1)
        phases = ticks.report(timeout=0)["tick_phases"]
        self.assertEqual(phases["join"]["status"], "over_budget")
        self.assertEqual(phases["play"]["status"], "missing_ticks")
        self.assertIsNone(within_tick_budget(phases))
        self.assertIsNone(within_tick_budget({"join": phases["join"]}))

    def test_no_tail_or_markers_cannot_pass(self):
        for ticks in (session(), BurstTicks()):
            for n in range(105):
                sample(ticks, n)
            self.assertIsNone(within_tick_budget(ticks.report(timeout=0)["tick_phases"]))


if __name__ == "__main__":
    unittest.main()
