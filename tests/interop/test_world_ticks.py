import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock

from mixed_viewers import JavaViewer, id_hash, match_order, match_receipts, order_hash
from world_ticks import MAX_SLIP, TICK, WorldTick, measure, read_world, timing_breakdown, world_report


def fixture():
    return [WorldTick(i, i * TICK - 100, i * TICK, 100, 2048, False) for i in range(123)]


def change_work(ticks, index, ns):
    ticks[index] = replace(ticks[index], start_ns=ticks[index].end_ns - ns)


class BetweenTickWorkTests(unittest.TestCase):
    def test_movement_counts_towards_budget_but_never_changes_the_clock(self):
        ticks = fixture()
        for i in range(1, 7):
            ticks[i] = replace(ticks[i], movement_ns=10_000_000)
            change_work(ticks, i, 41_000_000)
        metrics = measure(ticks, 0, 6, 100)
        self.assertEqual(metrics["worst_100_p95_ms"], 51)
        self.assertEqual(metrics["completion_tps"], 20)
        self.assertFalse(metrics["passed"])
        self.assertEqual(timing_breakdown(ticks, metrics)["between_tick_movement_total_ms"], 60)

    def test_charge_must_match_the_world_and_tick(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "steps.tsv"
            meta = "meta 1 0 0 1\n".replace(" ", "\t")
            world = "world w 1 10 20 1 1 1 1 10 2 0\n".replace(" ", "\t")
            movement = "movement\tw\t1\t5\n"
            path.write_text(meta + movement + world + world.replace("w\t1", "w\t2"))
            rows = read_world(path, "w")
            self.assertEqual([t.work_ns for t in rows], [15, 10])
            for broken in (movement, movement * 2 + world, movement.replace("1", "3") + world,
                           movement.replace("5", "-5") + world):
                path.write_text(meta + broken)
                with self.assertRaises(ValueError):
                    read_world(path, "w")


class JavaReadTests(unittest.TestCase):
    def test_multiple_frames_and_split_prefix(self):
        for compression in (None, 32):
            viewer = JavaViewer.__new__(JavaViewer)
            viewer._inbox = bytearray()
            viewer.socket = Mock()
            viewer.compression = compression
            data = bytes(range(256))
            frame = viewer.frame(9, data)
            self.assertTrue(frame[0] & 128)
            # The next small packet must be consumed even if the socket is now idle.
            viewer.socket.recv.side_effect = [frame[:1], frame[1:] + viewer.frame(2, b"next"), b""]
            kind, body = viewer.receive()
            self.assertEqual((kind, body.rest()), (9, data))
            self.assertTrue(viewer.readable(0))
            kind, body = viewer.receive()
            self.assertEqual((kind, body.rest()), (2, b"next"))
            self.assertEqual(viewer.socket.recv.call_count, 2)
            with self.assertRaises(EOFError):
                viewer.receive()

    def test_eof_in_frame(self):
        viewer = JavaViewer.__new__(JavaViewer)
        viewer._inbox = bytearray()
        viewer.socket = Mock()
        viewer.socket.recv.side_effect = [b"\x06\x04abc", b""]
        viewer.compression = None
        with self.assertRaises(EOFError):
            viewer.receive()


class WorldTimingTests(unittest.TestCase):
    def test_arrival_order_is_separate_from_id_equality(self):
        row = {"order_sha256": order_hash([9, 4])}
        self.assertTrue(match_order([row, row], [9, 4], 2))
        self.assertFalse(match_order([row], [4, 9], 2))
        self.assertFalse(match_order([row], None, 2))
        self.assertFalse(match_order([row, {}], [9, 4], 2))
        self.assertFalse(match_order([row], [9, 4], 3))

    def test_arrow_ids_have_to_match_across_protocols(self):
        row = dict(count=2, duplicates=0, invalid=0, sha256=id_hash([9, 4]))
        self.assertTrue(match_receipts([row, row], [4, 9], 2))
        self.assertFalse(match_receipts([row], [4, 10], 2))
        self.assertFalse(match_receipts([row], [4, 4, 9], 2))
        for key in ("duplicates", "invalid"):
            self.assertFalse(match_receipts([row, {**row, key: 1}], [4, 9], 2))

    def test_report_which_edge_of_the_profile_is_missing(self):
        ticks = fixture()
        with self.assertRaisesRegex(ValueError, f"start_margin_ns={-TICK}"):
            measure(ticks[2:], TICK, 6, 100)
        with self.assertRaisesRegex(ValueError, f"end_margin_ns={-TICK}"):
            measure(ticks[:121], TICK, 6, 100)
        self.assertEqual(measure(ticks, TICK, 6, 100), measure(ticks[:122], TICK, 6, 100))

    def test_timing_separates_late_starts_from_endpoint_work(self):
        ticks = [replace(t, phases_ns=(10, 20, 15, 5)) for t in fixture()]
        ticks[120] = replace(ticks[120], start_ns=ticks[120].start_ns + 1000, end_ns=ticks[120].end_ns + 1020)
        result = measure(ticks, TICK, 6, 100)
        info = timing_breakdown(ticks, result, 120)
        self.assertEqual(result["schedule_slip_ns"], 1000)
        self.assertEqual(info["start_delta_ns"], 1000)
        self.assertEqual(info["work_delta_ns"], 20)
        self.assertEqual(info["max_completion_gap_ms"], 50.00102)
        self.assertEqual(info["command_tick_ms"]["remaining"], 70 / 1e6)
        self.assertEqual(info["first_tick_ms"]["remaining"], 50 / 1e6)
        self.assertEqual(info["last_tick_ms"], info["command_tick_ms"])
        self.assertAlmostEqual(
            (sum(info["last_tick_ms"].values()) - sum(info["first_tick_ms"].values())) * 1e6,
            info["work_delta_ns"],
        )
        self.assertEqual(info["mean_ms"]["visibility"], 15 / 1e6)
        self.assertNotIn("command_tick_ms", timing_breakdown(ticks, result, 121))
        with self.assertRaises(ValueError):
            timing_breakdown(ticks[2:], result)
        with self.assertRaises(ValueError):
            timing_breakdown(ticks, dict(result, completion_delta_ns=0))

    def test_work_of_the_last_tick_is_not_a_lower_rate(self):
        for extra in (0, 1, 4_600_000, 30_000_000):
            with self.subTest(extra=extra):
                ticks = fixture()
                ticks[120] = replace(ticks[120], end_ns=ticks[120].end_ns + extra)
                result = measure(ticks, TICK, 6, 100)
                self.assertEqual((result["tps_passed"], result["passed"]), (True, True))
                self.assertEqual((result["completed_ticks"], result["completed_per_second"]), (120, 20))
                self.assertEqual((result["completion_delta_ns"], result["schedule_slip_ns"]), (extra, 0))
                self.assertEqual(result["completion_tps"] < 20, extra > 0)

    def test_tick_that_ends_a_whole_period_late_is_a_miss(self):
        ticks = fixture()
        ticks[119] = replace(ticks[119], end_ns=ticks[119].end_ns + 2 * TICK - 1)
        for n in (120, 121):
            start = ticks[n - 1].end_ns
            ticks[n] = replace(ticks[n], start_ns=start, end_ns=start + 100)
        result = measure(ticks, TICK, 6, 100)
        self.assertEqual((result["last_tick"], result["schedule_slip_ns"]), (119, 0))
        self.assertEqual(result["whole_ticks_over_budget"], 1)
        self.assertFalse(result["tps_passed"])

    def test_overrun_counts_whole_ticks_without_rounding_the_rate(self):
        for late, count, periods in ((0, 120, 0), (1, 120, 0), (MAX_SLIP - 1, 120, 0), (MAX_SLIP, 120, 0),
                                     (TICK - 1, 120, 0), (TICK, 119, 1), (2 * TICK, 118, 2)):
            with self.subTest(late=late):
                ticks = [replace(t, start_ns=t.start_ns + late, end_ns=t.end_ns + late)
                         if t.number >= 60 else t for t in fixture()]
                result = measure(ticks, TICK, 6, 100)
                self.assertEqual(result["completed_ticks"], count)
                self.assertEqual((result["completion_delta_ns"], result["schedule_slip_ns"]), (late, late))
                self.assertEqual(result["whole_ticks_over_budget"], periods)
                self.assertEqual(result["completion_tps"] < 20, late > 0)
                self.assertEqual(result["tps_passed"], late < MAX_SLIP)
                self.assertEqual(result["passed"], late < MAX_SLIP)
                self.assertTrue(result["p95_passed"])

    def test_rate_detects_steady_drift_within_one_tick(self):
        # Over one minute, 0.01% is already too slow.
        for seconds, period, periods, passed in (
                (6, TICK, 0, True), (6, TICK + TICK // 200, 0, False), (6, TICK + TICK // 100, 1, False),
                (60, TICK + TICK // 50_000, 0, True), (60, TICK + TICK // 10_000, 0, False)):
            with self.subTest(seconds=seconds, period=period):
                ticks = [WorldTick(i, i * period - 100, i * period, 100, 2048, False)
                         for i in range(seconds * 20 + 3)]
                result = measure(ticks, period, seconds, 100)
                self.assertEqual(result["tps_passed"], passed)
                self.assertEqual(result["whole_ticks_over_budget"], periods)

    def test_last_sliding_window_and_threshold(self):
        ticks = fixture()
        for n in range(115, 121):
            change_work(ticks, n, TICK)
        self.assertTrue(measure(ticks, TICK, 6, 100)["passed"])
        for n in range(115, 121):
            change_work(ticks, n, TICK + 1)
        result = measure(ticks, TICK, 6, 100)
        self.assertFalse(result["p95_passed"])
        self.assertEqual(result["worst_window_first"], 21)
        self.assertEqual(result["worst_window_last"], 120)

    def test_missing_or_invalid_ticks_cannot_pass(self):
        for n in (1, 30, 120, 121):
            with self.subTest(n=n), self.assertRaises(ValueError):
                measure([t for t in fixture() if t.number != n], TICK, 6, 100)
        for overrides in ({"players": 99}, {"entities": 2047}, {"end_ns": 1}):
            ticks = fixture()
            ticks[70] = replace(ticks[70], **overrides)
            with self.assertRaises(ValueError):
                measure(ticks, TICK, 6, 100, entities=2048)
        with self.assertRaises(ValueError):
            measure(fixture(), TICK, 6, 100, wave_tick=121)

    def test_read_only_command_world_and_reject_partial_trace(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "ticks.tsv"
            records = "".join(
                f"world\tarena\t{t.number}\t{t.start_ns}\t{t.end_ns}\t0\t0\t0\t0\t100\t2048\t0\n"
                for t in fixture()
            )
            path.write_text("meta\t1\t700\t0\t5\nworld\tother\t0\n" + records, encoding="utf-8")
            wave = {"world": "arena", "command_block_tick": 4, "hold_start_unix_ns": 700 + 10 * TICK,
                    "live_arrow_count": 2048}
            result = world_report(path, wave, 700 + TICK, 6, 100, 5)
            self.assertEqual(result["play"]["first_tick"], 1)
            self.assertEqual(result["hold"]["completed_ticks"], 100)
            self.assertTrue(result["hold"]["passed"])
            path.write_text("meta\t1\t700\t1\t5\n" + records, encoding="utf-8")
            with self.assertRaises(ValueError):
                read_world(path, "arena")


if __name__ == "__main__":
    unittest.main()
