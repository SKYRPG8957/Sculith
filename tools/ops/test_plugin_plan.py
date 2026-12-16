"""Offline plugin distribution and integrity checks; no code is loaded."""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from plugin_plan import stage, verify


class PluginPlanTests(unittest.TestCase):
    def setUp(self):
        self.space = tempfile.TemporaryDirectory()
        self.addCleanup(self.space.cleanup)
        self.root = Path(self.space.name)
        self.cache = self.root / "cache"
        self.cache.mkdir()
        self.lock = self.root / "plugins.json"
        self.dest = self.root / "candidate"
        self.data = b"\0asm\x01\0\0\0"
        (self.cache / "maps.wasm").write_bytes(self.data)
        self.row = dict(id="maps", file="maps.wasm", kind="wasm", size=len(self.data),
                        sha256=hashlib.sha256(self.data).hexdigest())
        self.write()

    def write(self, *rows):
        self.lock.write_text(json.dumps(dict(format=1, plugins=list(rows) or [self.row])))

    def test_trusted_bytes_stage_separately_and_cannot_overwrite(self):
        self.assertEqual(verify(self.lock, self.cache)["packages"], 1)
        report = stage(self.lock, self.cache, self.dest)
        self.assertEqual(bool(report["updatable_live"]), False)
        self.assertEqual((self.dest / "artifacts/maps.wasm").read_bytes(), self.data)
        self.assertTrue((self.dest / "receipt.json").is_file())
        (self.dest / "artifacts/maps.wasm").write_bytes(b"stage-only edit")
        self.assertEqual((self.cache / "maps.wasm").read_bytes(), self.data)
        with self.assertRaises(FileExistsError):
            stage(self.lock, self.cache, self.dest)

    def test_digest_failure_publishes_nothing(self):
        (self.cache / "maps.wasm").write_bytes(b"\0asmTEST")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            stage(self.lock, self.cache, self.dest)
        self.assertFalse(self.dest.exists())

    def test_rejects_case_collisions_paths_duplicate_json_and_cache_containment(self):
        self.write(self.row, dict(self.row, id="Maps", file="maps-copy.wasm"))
        with self.assertRaisesRegex(ValueError, "duplicate"):
            verify(self.lock, self.cache)
        self.write(dict(self.row, file="../maps.wasm"))
        with self.assertRaisesRegex(ValueError, "filename"):
            verify(self.lock, self.cache)
        self.lock.write_text('{"format":1,"format":1,"plugins":[]}')
        with self.assertRaisesRegex(ValueError, "duplicate"):
            verify(self.lock, self.cache)
        self.write()
        with self.assertRaisesRegex(ValueError, "separate"):
            stage(self.lock, self.cache, self.cache / "nested")

    def test_native_abi_needs_explicit_agreement(self):
        payload = b"native-fixture"
        (self.cache / "tools.so").write_bytes(payload)
        self.write(dict(id="tools", file="tools.so", kind="native", abi=65,
                        size=len(payload), sha256=hashlib.sha256(payload).hexdigest()))
        with self.assertRaisesRegex(ValueError, "native ABI"):
            verify(self.lock, self.cache)
        with self.assertRaisesRegex(ValueError, "native ABI"):
            verify(self.lock, self.cache, native_abi=64)
        self.assertEqual(verify(self.lock, self.cache, native_abi=65)["packages"], 1)

    def test_symbolic_artifact_does_not_read_through(self):
        original = self.cache / "maps.wasm"
        original.unlink()
        try:
            original.symlink_to(self.lock)
        except (OSError, NotImplementedError):
            self.skipTest("symlinks unavailable")
        with self.assertRaises(ValueError):
            verify(self.lock, self.cache)
