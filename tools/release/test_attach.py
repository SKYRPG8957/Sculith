"""Test draft recovery using synthetic release metadata and local files."""
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from attach import manifest, missing
from build_content import digest


class ReleaseFiles(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        self.revision = "d" * 40
        self.tag = "v1.0.0-alpha.3"
        self.draft = dict(id=21, tag_name=self.tag, draft=True, prerelease=True,
                          target_commitish=self.revision, assets=[])
        for name in (
            "sculith-windows-x64-dddddddddddd.zip", "sculith-vanilla.scpack",
            "sculith-companion-26.3.jar", "sculith-companion-26.4.jar",
        ):
            file = self.directory / name
            file.write_bytes(name.encode())
            (self.directory / (name + ".sha256")).write_bytes(f"{digest(file)}  {name}\r\n".encode())
        self.files = manifest(self.directory, self.directory, self.revision)
        self.assets = [dict(name=name, state="uploaded", size=size, digest=sha)
                       for name, (_, size, sha) in self.files.items()]

    def remaining(self, **changes):
        return missing(self.draft | changes, self.files, self.tag, self.revision, 21)

    def test_resume_after_windows_only_or_interrupted_upload(self):
        for count in range(9):
            self.assertEqual([p.name for p in self.remaining(assets=self.assets[:count])],
                             [a["name"] for a in self.assets[count:]])

    def test_refuse_other_or_published_releases(self):
        for change in (dict(draft=False), dict(id=22), dict(prerelease=False),
                       dict(target_commitish="main"), dict(tag_name="v1.0.0")):
            with self.assertRaises(ValueError):
                self.remaining(**change)

    def test_refuse_changed_extra_or_duplicate_assets(self):
        for change in (dict(digest="sha256:bad"), dict(size=42), dict(name="other"),
                       dict(state="starter")):
            with self.assertRaises(ValueError):
                self.remaining(assets=[self.assets[0] | change])
        with self.assertRaises(ValueError):
            self.remaining(assets=self.assets * 2)

    def test_refuse_changed_contents_and_stale_checksums(self):
        path = self.directory / "sculith-vanilla.scpack"
        path.write_bytes(b"updated")
        with self.assertRaises(ValueError):
            manifest(self.directory, self.directory, self.revision)
        path.with_suffix(".scpack.sha256").write_text(f"{digest(path)}  wrong-file\n")
        with self.assertRaises(ValueError):
            manifest(self.directory, self.directory, self.revision)
