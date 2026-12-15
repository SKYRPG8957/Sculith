import errno
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from world_clone import UnsupportedCloneError, clone_world


@unittest.skipUnless(sys.platform == "linux", "Linux file reflink")
class CloneTests(unittest.TestCase):
    def setUp(self):
        parent = os.getenv("SCULITH_REFLINK_TEST_PARENT")
        temporary = tempfile.TemporaryDirectory(dir=parent)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.world = self.root / "source"
        self.world.mkdir()
        self.clone = self.root / "branch"
        (self.world / "region").mkdir()
        (self.world / "region" / "r.0.0.mca").write_bytes(b"saved")
        (self.world / "level.dat").write_bytes(b"metadata")
        (self.world / "empty").mkdir()

    def test_strict_mode_refuses_unsupported_without_publishing(self):
        with patch("world_clone._kernel_clone", side_effect=OSError(errno.EOPNOTSUPP, "test filesystem")):
            with self.assertRaisesRegex(UnsupportedCloneError, "allow-full-copy"):
                clone_world(self.world, self.clone)
        self.assertFalse(self.clone.exists())
        self.assertEqual((self.world / "level.dat").read_bytes(), b"metadata")

    def test_explicit_fallback_reports_copies_and_isolates_changes(self):
        os.utime(self.world / "level.dat", ns=(1_700_000_000_000_000_123,) * 2)
        with patch("world_clone._kernel_clone", side_effect=OSError(errno.EXDEV, "test filesystem")):
            tally = clone_world(self.world, self.clone, allow_full_copy=True)
        self.assertEqual(tally["reflinked_files"], 0)
        self.assertEqual(tally["copied_files"], 2)
        self.assertTrue((self.clone / "empty").is_dir())
        self.assertFalse((self.clone / ".sculith-storage.lock").exists())
        self.assertEqual((self.clone / "level.dat").stat().st_mtime_ns,
                         (self.world / "level.dat").stat().st_mtime_ns)
        self.assertNotEqual((self.clone / "level.dat").stat().st_ino,
                            (self.world / "level.dat").stat().st_ino)
        (self.clone / "level.dat").write_bytes(b"changed clone")
        (self.world / "region" / "r.0.0.mca").write_bytes(b"changed source")
        self.assertEqual((self.world / "level.dat").read_bytes(), b"metadata")
        self.assertEqual((self.clone / "region" / "r.0.0.mca").read_bytes(), b"saved")

    def test_real_filesystem_reflinks_isolate_bidirectional_mutation(self):
        try:
            tally = clone_world(self.world, self.clone)
        except UnsupportedCloneError as error:
            self.skipTest(f"actual filesystem unsupported: {error}")
        self.assertEqual(tally["reflinked_files"], 2)
        self.assertEqual(tally["copied_files"], 0)
        self.assertNotEqual((self.clone / "level.dat").stat().st_ino,
                            (self.world / "level.dat").stat().st_ino)
        (self.clone / "level.dat").write_bytes(b"changed clone")
        (self.world / "region" / "r.0.0.mca").write_bytes(b"changed source")
        self.assertEqual((self.world / "level.dat").read_bytes(), b"metadata")
        self.assertEqual((self.clone / "region" / "r.0.0.mca").read_bytes(), b"saved")

    def test_io_failure_cannot_turn_into_fallback(self):
        with patch("world_clone._kernel_clone", side_effect=OSError(errno.EIO, "test disk error")):
            with self.assertRaises(OSError) as raised:
                clone_world(self.world, self.clone, allow_full_copy=True)
        self.assertEqual(raised.exception.errno, errno.EIO)
        self.assertFalse(self.clone.exists())

    def test_source_mutation_invalidates_staged_branch(self):
        def mutate(source_fd, destination_fd):
            (self.world / "level.dat").write_bytes(b"concurrent modification")
            raise OSError(errno.EXDEV, "test filesystem")

        with patch("world_clone._kernel_clone", side_effect=mutate):
            with self.assertRaisesRegex(ValueError, "source file changed"):
                clone_world(self.world, self.clone, allow_full_copy=True)
        self.assertFalse(self.clone.exists())

    def test_active_lease_and_pending_journal_refused(self):
        import fcntl

        with (self.world / ".sculith-storage.lock").open("wb") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaisesRegex(ValueError, "storage is in use"):
                clone_world(self.world, self.clone, allow_full_copy=True)
        (self.world / ".sculith-world-checkpoint").write_bytes(b"pending")
        with self.assertRaisesRegex(ValueError, "awaiting recovery"):
            clone_world(self.world, self.clone, allow_full_copy=True)
        self.assertFalse(self.clone.exists())

    def test_nested_destination_and_symlink_refused(self):
        with self.assertRaises(ValueError):
            clone_world(self.world, self.world / "branch", allow_full_copy=True)
        (self.world / "symlink").symlink_to(self.root)
        with patch("world_clone._kernel_clone", side_effect=OSError(errno.EXDEV, "test filesystem")):
            with self.assertRaisesRegex(ValueError, "link"):
                clone_world(self.world, self.clone, allow_full_copy=True)
        self.assertFalse(self.clone.exists())
