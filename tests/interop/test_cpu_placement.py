"""Dedicated benchmark CPUs are checked rather than assumed."""
from pathlib import Path
import os
import subprocess
import sys
import unittest

from cpu_placement import CpuPlacement, parse_cpu_list


class CpuPlacementTests(unittest.TestCase):
    def test_requires_non_overlapping_allowed_masks(self):
        self.assertEqual(parse_cpu_list("2,4-5"), {2, 4, 5})
        for text in ("", "1,1", "3-1", "0-999999999", "2,ｘ", "1,,2"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                parse_cpu_list(text)
        with self.assertRaisesRegex(ValueError, "overlap"):
            CpuPlacement.build("2,3", "3,4", {2, 3, 4})
        with self.assertRaisesRegex(ValueError, "not available"):
            CpuPlacement.build("2,3", "4", {2, 4})
        with self.assertRaisesRegex(ValueError, "both"):
            CpuPlacement.build("2", None, {2, 4})

    @unittest.skipUnless(hasattr(os, "sched_getaffinity"), "Linux affinity only")
    def test_real_subprocesses_use_different_masks_including_inherited_child(self):
        cpus = sorted(os.sched_getaffinity(0))
        if len(cpus) < 2:
            self.skipTest("requires at least two available logical CPUs")
        placement = CpuPlacement.build(str(cpus[0]), str(cpus[1]), set(cpus))
        check = [sys.executable, "-c", "import os; print(*sorted(os.sched_getaffinity(0)))"]
        script = Path(__file__).with_name("cpu_placement.py")
        for mask in (placement.server, placement.load):
            result = subprocess.check_output(placement.launch(script, mask, check), text=True)
            self.assertEqual(result.strip(), str(next(iter(mask))))
        self.assertEqual(sorted(os.sched_getaffinity(0)), cpus)


if __name__ == "__main__":
    unittest.main()
