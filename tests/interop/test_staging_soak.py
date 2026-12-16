"""Fixture tests do not constitute a running staging soak."""

import unittest

from staging_soak import assess, profile_identity
import os


def rows(hours=24):
    for t in range(0, hours * 3600 + 1, 60):
        yield dict(elapsed_s=str(t), identity="300", rss_kib="102400",
                   tps="20", mspt="10")


class SoakTests(unittest.TestCase):
    def test_complete_24_and_72_hour_fixtures(self):
        for hours in (24, 72):
            self.assertEqual(assess(rows(hours), hours * 3600, 60, 19, 50, 32)["status"], "pass")

    def test_truncated_duration_and_missing_tps_are_insufficient(self):
        self.assertEqual(assess(rows(24), 72 * 3600, 60, 19, 50, 32)["status"], "insufficient_evidence")
        evidence = list(rows())
        for row in evidence[600:650]:
            row["tps"] = ""
        self.assertEqual(assess(evidence, 86400, 60, 19, 50, 32)["status"], "insufficient_evidence")

    def test_over_budget_and_staging_restart_fail(self):
        evidence = list(rows())
        for row in evidence[-61:]:
            row["rss_kib"] = "200000"
        self.assertEqual(assess(evidence, 86400, 60, 19, 50, 32)["status"], "fail")
        evidence[-30]["identity"] = "321"
        self.assertEqual(assess(evidence, 86400, 60, 19, 50, 500)["status"], "fail")

    def test_linux_current_process_has_rss(self):
        identity, rss = profile_identity(os.getpid())
        self.assertTrue(identity.isdecimal())
        self.assertGreater(rss, 0)


if __name__ == "__main__":
    unittest.main()
