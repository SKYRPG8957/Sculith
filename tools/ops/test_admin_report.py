import contextlib
import csv
import io
import json
import os
from pathlib import Path
import tempfile
import unittest

import admin_report as panel
from soak_identity import write_proof


class AdminReportTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.output = self.root / "report.html"

    def make_soak(self, path, *, gap=False, restarted=False):
        with path.open("w", newline="", encoding="utf-8") as stream:
            writer = csv.writer(stream)
            writer.writerow(("elapsed_s", "identity", "rss_kib", "tps", "mspt"))
            for t in range(0, 86401, 120):
                missing = gap and 10000 < t < 11500
                writer.writerow((t, "runner-2" if restarted and t >= 40000 else "runner-1",
                                 120000, "" if missing else 20, "" if missing else 15))

    def run_panel(self, args):
        with contextlib.redirect_stderr(io.StringIO()) as error:
            code = panel.main([*args, "--output", str(self.output)])
        return code, error.getvalue()

    def soak_args(self, path):
        return ["--csv", str(path), "--profile", "24h", "--interval", "120",
                "--min-tps", "19", "--max-mspt", "50", "--max-rss-growth-mib", "128"]

    def test_complete_report_preserves_units_and_escapes_source_label(self):
        source = self.root / "terrain<&>.csv"
        self.make_soak(source)
        self.assertEqual(self.run_panel(self.soak_args(source)), (0, ""))
        page = self.output.read_text(encoding="utf-8")
        self.assertIn("Sampled thresholds passed", page)
        self.assertIn("terrain&lt;&amp;&gt;.csv", page)
        self.assertNotIn("terrain<&>.csv", page)
        self.assertIn("TPS", page)
        self.assertIn("MSPT", page)
        self.assertIn("RSS", page)
        self.assertIn("Content-Security-Policy", page)
        self.assertNotIn("<script", page)
        self.assertNotIn("runner-1", page)
        self.assertGreater(page.count('class="range"'), 0)
        self.assertLessEqual(page.count('class="range"'), panel.CHART_BUCKETS * 3)

    def test_pinned_report_uses_same_bytes_and_rejects_changed_evidence(self):
        source = self.root / "proof.csv"
        proof = self.root / "proof.json"
        expected = "a" * 64
        self.make_soak(source)
        write_proof(proof, source, expected, "24h", 120, 0)
        args = [*self.soak_args(source), "--proof", str(proof),
                "--expected-sha256", expected]
        self.assertEqual(self.run_panel(args), (0, ""))
        self.assertIn("Candidate SHA-256 matched", self.output.read_text())
        self.output.unlink()
        source.write_bytes(source.read_bytes() + b"\n")
        code, error = self.run_panel(args)
        self.assertEqual(code, 2)
        self.assertIn("CSV has changed", error)
        self.assertFalse(self.output.exists())

    def test_lost_pinned_process_cannot_pass_despite_healthy_samples(self):
        source = self.root / "lost.csv"
        proof = self.root / "lost.json"
        expected = "a" * 64
        self.make_soak(source)
        write_proof(proof, source, expected, "24h", 120, 1)
        args = [*self.soak_args(source), "--proof", str(proof),
                "--expected-sha256", expected]
        self.assertEqual(self.run_panel(args), (1, ""))
        self.assertIn("lost the original staging executable", self.output.read_text())

    def test_missing_inputs_produce_insufficient_not_falsely_healthy(self):
        source = self.root / "gap.csv"
        self.make_soak(source, gap=True)
        self.assertEqual(self.run_panel(self.soak_args(source)), (2, ""))
        self.assertIn("Insufficient evidence", self.output.read_text(encoding="utf-8"))

    def test_restart_is_failed_evidence(self):
        source = self.root / "restart.csv"
        self.make_soak(source, restarted=True)
        self.assertEqual(self.run_panel(self.soak_args(source)), (1, ""))
        value = self.output.read_text(encoding="utf-8")
        self.assertIn("staging process exited or was replaced", value)
        self.assertNotIn('runner-2', value)

    def test_accepts_static_rpc_response_without_repeating_unrelated_fields(self):
        source = self.root / "health.json"
        source.write_text(json.dumps({"jsonrpc": "2.0", "id": "not-a-panel-field", "result": {
            "state": "stalled", "completedTicks": 300, "withoutProgressMs": 5300,
            "stallThresholdMs": 5000, "unrelated": "never copy raw responses",
        }}), encoding="utf-8")
        self.assertEqual(self.run_panel(["--health-json", str(source)]), (0, ""))
        page = self.output.read_text(encoding="utf-8")
        self.assertIn("stalled", page)
        self.assertIn("5,300", page)
        self.assertNotIn("not-a-panel-field", page)
        self.assertNotIn("never copy raw responses", page)
        self.assertIn("not live", page)

    def test_malformed_or_oversized_input_does_not_create_a_page(self):
        source = self.root / "health.json"
        source.write_text('{"state":"healthy","completedTicks":true}', encoding="utf-8")
        code, error = self.run_panel(["--health-json", str(source)])
        self.assertEqual(code, 2)
        self.assertIn("completedTicks", error)
        source.write_bytes(b" " * (panel.MAX_HEALTH_BYTES + 1))
        code, error = self.run_panel(["--health-json", str(source)])
        self.assertEqual(code, 2)
        self.assertIn("too large", error)
        self.assertFalse(self.output.exists())

    def test_never_overwrites_an_existing_output(self):
        source = self.root / "health.json"
        source.write_text('{"state":"healthy"}', encoding="utf-8")
        self.output.write_text("existing", encoding="utf-8")
        self.assertEqual(self.run_panel(["--health-json", str(source)])[0], 2)
        self.assertEqual(self.output.read_text(encoding="utf-8"), "existing")

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires POSIX named pipes")
    def test_rejects_nonregular_evidence(self):
        source = self.root / "not-a-file.csv"
        os.mkfifo(source)
        self.assertEqual(self.run_panel(self.soak_args(source))[0], 2)
        self.assertFalse(self.output.exists())

    def test_rejects_excess_row_count(self):
        source = self.root / "over.csv"
        with source.open("w", newline="", encoding="utf-8") as stream:
            writer = csv.writer(stream)
            writer.writerow(panel.FIELDS)
            for t in range(panel.MAX_ROWS + 1):
                writer.writerow((t, "x", 100, 20, 20))
        self.assertEqual(self.run_panel(self.soak_args(source))[0], 2)
        self.assertFalse(self.output.exists())

    def test_bad_csv_fields_never_match_health_thresholds(self):
        source = self.root / "bad.csv"
        source.write_text("elapsed_s,identity,rss_kib,tps,mspt\n1,x,120000,NaN,15\n",
                          encoding="utf-8")
        self.assertEqual(self.run_panel(self.soak_args(source))[0], 2)
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
