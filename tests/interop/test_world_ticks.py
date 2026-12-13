import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock

from mixed_viewers import JavaViewer, id_hash, match_receipts
from world_ticks import TICK, WorldTick, measure, read_world, world_report


def fixture():
    return [WorldTick(i, i * TICK - 100, i * TICK, 100, 2048, False) for i in range(123)]


def change_work(ticks, index, ns):
    ticks[index] = replace(ticks[index], start_ns=ticks[index].end_ns - ns)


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

    def test_exact_rate_is_not_rounded(self):
        ticks = fixture()
        result = measure(ticks, TICK, 6, 100)
        self.assertTrue(result["passed"])
        self.assertEqual(result["completed_ticks"], 120)
        ticks[120] = replace(ticks[120], end_ns=ticks[120].end_ns + 1)
        result = measure(ticks, TICK, 6, 100)
        self.assertFalse(result["passed"])
        self.assertEqual(result["completed_per_second"], 20)
        self.assertEqual(result["completion_delta_ns"], 1)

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
