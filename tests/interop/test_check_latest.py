"""Offline tests. The opener is always mocked, even when a test fails."""

from email.message import Message
import http.client
import io
import json
from pathlib import Path
import unittest
from unittest.mock import patch
import check_latest as check

SOURCE = {
    "tools/sculith-codegen/src/packet.rs": "  pub const CURRENT_MC_VERSION: JavaMinecraftVersion = JavaMinecraftVersion::V_26_4_1;",
    "crates/sculith-data/src/generated/packet.rs": "pub const CURRENT_MC_VERSION: JavaMinecraftVersion = JavaMinecraftVersion::V_26_4_1;",
    "crates/sculith-util/src/version.rs": "    Self::V_26_4_1 => 779,\n    779 => Self::V_26_4_1,\n    2259 => Self::V_1_26_70,\n    Self::V_1_26_70 => 2259,",
    "tests/interop/java_profiles.py": 'VERSIONS = {777:"26.3",778:"26.4",779:"26.4.1"}\nPROFILES = {777:old,778:new,779:new}',
    "crates/sculith-world/src/lib.rs": """
pub const CURRENT_MC_VERSION: &str = "26.3";
pub const BEDROCK_26_70_PROTOCOL: u32 = 2259;
pub const BEDROCK_26_71_PROTOCOL: u32 = BEDROCK_26_70_PROTOCOL;
pub const CURRENT_BEDROCK_MC_VERSION: &str = "1.26.71";
pub const CURRENT_BEDROCK_MC_PROTOCOL: u32 = BEDROCK_26_71_PROTOCOL;
""",
    "tests/interop/bedrock/internal/loginprofile/profile.go": 'case 2259:\n    d.ClientData.GameVersion = "1.26.71"\n',
}


def entry(version, time, kind="release"):
    return {
        "id": version,
        "type": kind,
        "releaseTime": time + "T00:00:00+00:00",
        "sha1": check.JAVA_META,
        "url": f"https://piston-meta.mojang.com/v1/packages/{check.JAVA_META}/{version}.json",
    }


def documents():
    java = {
        "latest": {"release": "26.4.1", "snapshot": "27w01a"},
        "versions": [
            entry("27w01a", "2027-01-01", "snapshot"),
            entry("26.4.1", "2026-12-17"),
            entry("26.4", "2026-12-08"),
        ],
    }

    def bed(platform, directory, version):
        return {
            "downloadType": "serverBedrock" + platform,
            "downloadUrl": f"https://www.minecraft.net/bedrockdedicatedserver/bin-{directory}/bedrock-server-{version}.zip",
        }

    links = [
        bed("Windows", "win", "1.26.71.1"),
        bed("Linux", "linux", "1.26.71.1"),
        bed("PreviewWindows", "win-preview", "1.27.0.22"),
        bed("PreviewLinux", "linux-preview", "1.27.0.22"),
        {
            "downloadType": "serverJar",
            "downloadUrl": f"https://piston-data.mojang.com/v1/objects/{check.JAVA_SERVER}/server.jar",
        },
    ]
    return java, {"result": {"links": links}}


class Metadata(unittest.TestCase):
    def setUp(self):
        opener = patch.object(check, "build_opener")
        self.opener = opener.start()
        self.addCleanup(opener.stop)
        self.http = self.opener.return_value.open
        self.source = SOURCE.copy()
        source = patch.object(Path, "read_text", lambda path, **kwargs: self.source[str(path)])
        source.start()
        self.addCleanup(source.stop)
        self.java, self.bed = documents()

    def run_check(self):
        def mock_response(req, timeout):
            body = {check.URLS["java"]: self.java, check.URLS["bedrock"]: self.bed}[req.full_url]
            reply = io.BytesIO(body if isinstance(body, bytes) else json.dumps(body).encode())
            reply.status = 200
            reply.geturl = lambda: req.full_url
            reply.headers = Message()
            reply.headers["Content-Type"] = "application/json; charset=utf-8"
            return reply

        self.http.side_effect = mock_response
        return check.check(Path("."), timeout=4)

    def rejected(self, code=2):
        status, report = self.run_check()
        self.assertEqual(status, code, report)
        self.assertFalse(report["latest_verified"])
        self.assertFalse(report["game_tests_run"])

    def test_uses_only_release_even_if_preview_is_newer(self):
        code, report = self.run_check()
        self.assertEqual(code, 0, report)
        self.assertTrue(report["latest_verified"])
        self.assertFalse(report["game_tests_run"])
        self.assertEqual(report["java"]["version"], "26.4.1")
        self.assertEqual(report["bedrock"], {"Linux": "1.26.71.1", "Windows": "1.26.71.1"})
        self.assertEqual(
            [(call.args[0].full_url, call.kwargs["timeout"]) for call in self.http.call_args_list],
            [(url, 4) for url in check.URLS.values()],
        )
        self.assertTrue(all(isinstance(c.args[0], check.NoRedirect) for c in self.opener.call_args_list))

    def test_release_may_equal_snapshot_pointer(self):
        self.java["latest"]["snapshot"] = "26.4.1"
        self.assertEqual(self.run_check()[0], 0)

    def test_java_missing_duplicate_wrong_type_older_or_foreign(self):
        for mode in ("missing", "duplicate", "snapshot", "stale", "foreign", "bad_timestamp"):
            with self.subTest(mode=mode):
                self.java, self.bed = documents()
                e = self.java["versions"][1]
                if mode == "missing":
                    del self.java["latest"]["release"]
                if mode == "duplicate":
                    self.java["versions"].append(e.copy())
                if mode == "snapshot":
                    e["type"] = "snapshot"
                if mode == "stale":
                    self.java["latest"]["release"] = "26.4"
                if mode == "foreign":
                    e["url"] = "https://example.invalid/26.4.1.json"
                if mode == "bad_timestamp":
                    e["releaseTime"] = "2026-12-17"
                self.rejected()

    def test_stable_only_and_exact_download_links(self):
        for mode in (
            "missing",
            "duplicate",
            "preview_only",
            "preview_path",
            "swapped",
            "version",
            "host",
            "suffix",
            "no_server",
        ):
            with self.subTest(mode=mode):
                self.java, self.bed = documents()
                links = self.bed["result"]["links"]
                if mode == "missing":
                    links.pop(0)
                if mode == "duplicate":
                    links.append(links[0].copy())
                if mode == "preview_only":
                    del links[:2]
                if mode == "preview_path":
                    links[0]["downloadUrl"] = links[2]["downloadUrl"]
                if mode == "swapped":
                    links[1]["downloadUrl"] = links[0]["downloadUrl"]
                if mode == "version":
                    links[0]["downloadUrl"] = links[0]["downloadUrl"].replace(".71.1", ".71.2")
                if mode == "host":
                    links[0]["downloadUrl"] = links[0]["downloadUrl"].replace(".net/", ".net.other/")
                if mode == "suffix":
                    links[0]["downloadUrl"] += "?foo"
                if mode == "no_server":
                    links.pop(-1)
                self.rejected()

    def test_java_new_release_or_changed_jar(self):
        self.java["latest"]["release"] = "26.4.2"
        self.java["versions"].append(entry("26.4.2", "2026-12-24"))
        self.rejected(1)
        self.java, self.bed = documents()
        self.bed["result"]["links"][-1]["downloadUrl"] = (
            f"https://piston-data.mojang.com/v1/objects/{'f' * 40}/server.jar"
        )
        self.rejected(1)

    def test_same_release_with_changed_metadata_still_requires_review(self):
        current = self.java["versions"][1]
        other = "1" * 40
        current["sha1"] = other
        current["url"] = current["url"].replace(check.JAVA_META, other)
        status, report = self.run_check()
        self.assertEqual(status, 1)
        self.assertEqual(report["status"], "release_mismatch")
        self.assertEqual(
            report["mismatches"], {"metadata_sha1": {"expected": check.JAVA_META, "actual": other}}
        )
        self.assertFalse(report["latest_verified"])
        self.assertFalse(report["profiles_match"])

    def test_bds_build_revision_matters(self):
        for item in self.bed["result"]["links"][:2]:
            item["downloadUrl"] = item["downloadUrl"].replace("71.1.zip", "71.2.zip")
        self.rejected(1)

    def test_profile_disagreement_and_alias_loop(self):
        for index, before, after in (
            (0, "26_4_1", "26_4"),
            (1, "26_4_1", "26_4"),
            (2, "779", "778"),
            (2, "2259 =>", "2260 =>"),
            (2, "=> 2259", "=> 2225"),
            (3, "779:new", "780:new"),
            (3, "26.4.1", "26.4"),
            (4, "2259", "2225"),
            (4, "= BEDROCK_26_70", "= BEDROCK_26_71"),
            (5, "1.26.71", "1.26.70"),
        ):
            with self.subTest(source=index, before=before):
                self.source = SOURCE.copy()
                loc = list(SOURCE)[index]
                self.source[loc] = SOURCE[loc].replace(before, after)
                self.rejected()

    def test_timeout_incomplete_or_invalid_response(self):
        for err in (TimeoutError("unreachable"), http.client.IncompleteRead(b"short")):
            self.http.side_effect = err
            code, report = check.check(Path("."))
            self.assertEqual(code, 2)
            self.assertFalse(report["latest_verified"])
        for malformed in (b'{"latest":1,"latest":2}', b'{"latest":', b"<html>", b"[" * (check.LIMIT + 1)):
            self.java = malformed
            self.rejected()
        with self.assertRaises(ValueError):
            check.NoRedirect().redirect_request(None, None, 302, "", "", "https://example.invalid/server.jar")

    def test_offline_success_never_reports_fresh_and_no_network_fallback(self):
        files = {"java.json": self.java, "bedrock.json": self.bed}

        def read(path, *unused):
            return io.BytesIO(json.dumps(files[path.name]).encode())

        with patch.object(Path, "open", read):
            code, report = check.check(Path("."), Path("saved"))
            self.assertEqual(code, 3, report)
            self.assertTrue(report["profiles_match"])
            self.assertFalse(report["latest_verified"])
        with patch.object(Path, "open", side_effect=FileNotFoundError("missing file")):
            code, report = check.check(Path("."), Path("saved"))
            self.assertEqual(code, 2)
            self.assertFalse(report["latest_verified"])
        self.opener.assert_not_called()


if __name__ == "__main__":
    unittest.main()
