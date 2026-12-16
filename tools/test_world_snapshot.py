import json
import os
import stat
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from world_snapshot import _read_file, create_snapshot, restore_snapshot, verify_snapshot


class SnapshotTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.world = self.root / "world"
        self.world.mkdir()
        (self.world / "region").mkdir()
        (self.world / "region" / "r.0.0.mca").write_bytes(b"source blocks")
        (self.world / "level.dat").write_bytes(b"level")
        (self.world / "empty").mkdir()
        self.snapshot = self.root / "snapshot"
        self.restored = self.root / "restored"

    def test_round_trip_preserves_empty_dirs_and_historical_bytes(self):
        create_snapshot(self.world, self.snapshot)
        (self.world / "level.dat").write_bytes(b"modified")
        verify_snapshot(self.snapshot)
        restore_snapshot(self.snapshot, self.restored)
        self.assertEqual((self.restored / "level.dat").read_bytes(), b"level")
        self.assertEqual((self.restored / "region" / "r.0.0.mca").read_bytes(), b"source blocks")
        self.assertTrue((self.restored / "empty").is_dir())

    def test_preserves_region_mtime_used_to_validate_terrain_cache(self):
        region = self.world / "region" / "r.0.0.mca"
        os.utime(region, ns=(1_700_000_000_000_000_123, 1_700_000_000_000_000_123))
        create_snapshot(self.world, self.snapshot)
        restore_snapshot(self.snapshot, self.restored)
        self.assertEqual((self.restored / "region" / region.name).stat().st_mtime_ns,
                         region.stat().st_mtime_ns)

    @unittest.skipUnless(os.name == "posix", "POSIX permissions")
    def test_published_directories_are_private(self):
        create_snapshot(self.world, self.snapshot)
        restore_snapshot(self.snapshot, self.restored)
        for path in (self.snapshot, self.restored):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700)

    def test_corruption_cannot_publish_an_incomplete_world(self):
        create_snapshot(self.world, self.snapshot)
        (self.snapshot / "data" / "level.dat").write_bytes(b"not level")
        with self.assertRaisesRegex(ValueError, "checksum"):
            restore_snapshot(self.snapshot, self.restored)
        self.assertFalse(self.restored.exists())

    def test_full_snapshot_does_not_publish_if_an_earlier_file_changes(self):
        def advance_earlier_file(source, target):
            if source.suffix == ".mca":
                (self.world / "level.dat").write_bytes(b"later level")
            return _read_file(source, target)

        with patch("world_snapshot._read_file", side_effect=advance_earlier_file):
            with self.assertRaisesRegex(ValueError, "changed during capture"):
                create_snapshot(self.world, self.snapshot)
        self.assertFalse(self.snapshot.exists())

    def test_extra_file_is_rejected(self):
        create_snapshot(self.world, self.snapshot)
        (self.snapshot / "data" / "extra").touch()
        with self.assertRaisesRegex(ValueError, "manifest"):
            restore_snapshot(self.snapshot, self.restored)
        self.assertFalse(self.restored.exists())

    def test_nested_output_and_existing_world_are_rejected(self):
        with self.assertRaises(ValueError):
            create_snapshot(self.world, self.world / "nested")
        create_snapshot(self.world, self.snapshot)
        with self.assertRaises(FileExistsError):
            restore_snapshot(self.snapshot, self.world)
        self.assertEqual((self.world / "level.dat").read_bytes(), b"level")

    def test_symlink_is_not_followed(self):
        (self.world / "external").symlink_to(self.root / "private")
        with self.assertRaisesRegex(ValueError, "link"):
            create_snapshot(self.world, self.snapshot)
        self.assertFalse(self.snapshot.exists())

    @unittest.skipUnless(sys.platform == "linux", "Linux shared storage lease")
    def test_rejects_active_storage_lease_and_accepts_after_release(self):
        import fcntl

        lease = self.world / ".sculith-storage.lock"
        with lease.open("wb") as handle:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaisesRegex(ValueError, "storage is in use"):
                create_snapshot(self.world, self.snapshot)
            self.assertFalse(self.snapshot.exists())
        create_snapshot(self.world, self.snapshot)
        self.assertTrue(lease.is_file())
        self.assertFalse((self.snapshot / "data" / lease.name).exists())
        verify_snapshot(self.snapshot)

    @unittest.skipUnless(sys.platform == "linux", "Linux shared storage lease")
    def test_lease_path_cannot_be_a_symbolic_link(self):
        lease = self.world / ".sculith-storage.lock"
        target = self.root / "sentinel"
        target.write_bytes(b"untouched")
        lease.symlink_to(target)
        with self.assertRaisesRegex(ValueError, "storage lease"):
            create_snapshot(self.world, self.snapshot)
        self.assertEqual(target.read_bytes(), b"untouched")
        self.assertFalse(self.snapshot.exists())

    def test_manifest_traversal_rejected(self):
        create_snapshot(self.world, self.snapshot)
        path = self.snapshot / "manifest.json"
        manifest = json.loads(path.read_text())
        manifest["files"]["../escape"] = manifest["files"].pop("level.dat")
        path.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "manifest"):
            restore_snapshot(self.snapshot, self.restored)
        self.assertFalse(self.restored.exists())
