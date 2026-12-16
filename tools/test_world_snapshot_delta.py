import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from world_snapshot import create_snapshot, _read_file
from world_snapshot_delta import create_delta, restore_delta, verify_delta


class DeltaTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.world, self.base, self.delta, self.restored = (root / x for x in ("world", "base", "delta", "restored"))
        self.world.mkdir()
        (self.world / "level.dat").write_bytes(b"same metadata")
        (self.world / "remove").write_bytes(b"deleted after baseline")
        (self.world / "region").mkdir()
        (self.world / "region" / "r.0.0.mca").write_bytes(b"old")
        create_snapshot(self.world, self.base)

    def change(self):
        (self.world / "remove").unlink()
        (self.world / "region" / "r.0.0.mca").write_bytes(b"new")
        (self.world / "empty").mkdir()
        (self.world / "added").write_bytes(b"new file")
        os.utime(self.world / "level.dat", ns=(1_700_000_000_000_000_123,) * 2)

    def test_delta_stores_only_changed_content_and_recreates_current_world(self):
        self.change()
        create_delta(self.world, self.base, self.delta)
        self.assertEqual(sorted(p.relative_to(self.delta / "data").as_posix()
                                for p in (self.delta / "data").rglob("*") if p.is_file()),
                         ["added", "region/r.0.0.mca"])
        (self.world / "added").write_bytes(b"next version")
        verify_delta(self.base, self.delta)
        restore_delta(self.base, self.delta, self.restored)
        self.assertEqual((self.restored / "region" / "r.0.0.mca").read_bytes(), b"new")
        self.assertEqual((self.restored / "added").read_bytes(), b"new file")
        self.assertEqual((self.restored / "level.dat").read_bytes(), b"same metadata")
        self.assertEqual((self.restored / "level.dat").stat().st_mtime_ns,
                         (self.world / "level.dat").stat().st_mtime_ns)
        self.assertTrue((self.restored / "empty").is_dir())
        self.assertFalse((self.restored / "remove").exists())

    def test_corrupt_delta_cannot_publish_world(self):
        self.change()
        create_delta(self.world, self.base, self.delta)
        (self.delta / "data" / "added").write_bytes(b"bad")
        with self.assertRaisesRegex(ValueError, "payload"):
            restore_delta(self.base, self.delta, self.restored)
        self.assertFalse(self.restored.exists())

    def test_changed_parent_manifest_and_base_payload_are_refused(self):
        create_delta(self.world, self.base, self.delta)
        manifest = self.base / "manifest.json"
        raw = manifest.read_bytes()
        manifest.write_bytes(raw + b"\n")
        with self.assertRaisesRegex(ValueError, "base manifest"):
            verify_delta(self.base, self.delta)
        manifest.write_bytes(raw)
        (self.base / "data" / "level.dat").write_bytes(b"bad")
        with self.assertRaisesRegex(ValueError, "checksum"):
            verify_delta(self.base, self.delta)

    def test_pending_checkpoint_requires_engine_recovery_first(self):
        (self.world / ".sculith-world-checkpoint").write_bytes(b"pending record")
        with self.assertRaisesRegex(ValueError, "awaiting recovery"):
            create_delta(self.world, self.base, self.delta)
        self.assertFalse(self.delta.exists())

    def test_changed_region_during_payload_copy_aborts_publication(self):
        region = self.world / "region" / "r.0.0.mca"
        region.write_bytes(b"first revision")

        def advancing_region(source, target):
            if source == region:
                source.write_bytes(b"second revision")
            return _read_file(source, target)

        with patch("world_snapshot_delta._read_file", side_effect=advancing_region):
            with self.assertRaisesRegex(ValueError, "changed during capture"):
                create_delta(self.world, self.base, self.delta)
        self.assertFalse(self.delta.exists())

    def test_source_cannot_change_after_inventory_even_if_file_is_not_copied(self):
        self.change()
        for change_after_inventory in (
            lambda: (self.world / "level.dat").write_bytes(b"later metadata"),
            lambda: (self.world / "region" / "new.mca").write_bytes(b"later chunk"),
        ):
            with self.subTest(change=change_after_inventory):
                def advance_after_inventory(source, target):
                    if source == self.world / "added":
                        change_after_inventory()
                    return _read_file(source, target)

                with patch("world_snapshot_delta._read_file", side_effect=advance_after_inventory):
                    with self.assertRaisesRegex(ValueError, "changed during capture"):
                        create_delta(self.world, self.base, self.delta)
                self.assertFalse(self.delta.exists())
                (self.world / "level.dat").write_bytes(b"same metadata")

    def test_changed_full_base_during_delta_capture_cannot_publish(self):
        self.change()
        for relative in ("manifest.json", "data/level.dat"):
            with self.subTest(relative=relative):
                target_delta = self.delta.with_name(relative.rsplit("/", 1)[-1] + "-delta")
                source_base = self.base / relative
                original = source_base.read_bytes()

                def change_base_during_payload(source, target):
                    if source == self.world / "added":
                        source_base.write_bytes(original + b"changed after validation")
                    return _read_file(source, target)

                try:
                    with patch("world_snapshot_delta._read_file", side_effect=change_base_during_payload):
                        with self.assertRaisesRegex(ValueError, "source changed during capture"):
                            create_delta(self.world, self.base, target_delta)
                    self.assertFalse(target_delta.exists())
                finally:
                    source_base.write_bytes(original)

    def test_refuses_full_base_nested_inside_current_save(self):
        nested = self.world / "basedir"
        self.base.rename(nested)
        with self.assertRaisesRegex(ValueError, "separate directory trees"):
            create_delta(self.world, nested, self.delta)
        self.assertFalse(self.delta.exists())

    @unittest.skipUnless(sys.platform == "linux", "Linux shared storage lease")
    def test_active_storage_lease_excludes_incremental_create(self):
        import fcntl

        lease = self.world / ".sculith-storage.lock"
        with lease.open("rb") as handle:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaisesRegex(ValueError, "storage is in use"):
                create_delta(self.world, self.base, self.delta)
        self.assertFalse(self.delta.exists())

    def test_path_traversal_rejected_before_publishing(self):
        create_delta(self.world, self.base, self.delta)
        manifest = self.delta / "manifest.json"
        value = json.loads(manifest.read_bytes())
        value["inventory"]["directories"].append("../outside")
        manifest.write_text(json.dumps(value))
        with self.assertRaisesRegex(ValueError, "path"):
            restore_delta(self.base, self.delta, self.restored)
        self.assertFalse(self.restored.exists())
