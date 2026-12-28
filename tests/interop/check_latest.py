#!/usr/bin/env python3
"""Read the two official release indexes and compare them with reviewed Sculith profiles."""

import argparse
import ast
import datetime as dt
import json
from http.client import HTTPException
from pathlib import Path
import re
import sys
from urllib.request import HTTPRedirectHandler, Request, build_opener

URLS = {
    "java": "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
    "bedrock": "https://net-secondary.web.minecraft-services.net/api/v1.0/download/links",
}
LIMIT = 2 << 20
# Source of these pins: 26.4.1 Piston metadata and the two stable BDS links.
# An update of the last BDS component alone still requires review.
JAVA, JAVA_PROTOCOL = "26.4.1", 779
JAVA_META = "9e644161ef390571bf01f72f722d6a428aedbbfd"
JAVA_SERVER = "20079a472e74225dc17f924ae69eb7710b372f58"
BDS, BEDROCK_PROTOCOL = "1.26.71.1", 2259


def need(value, why):
    if not value:
        raise ValueError(why)


def unique(items):
    obj = {}
    for k, v in items:
        need(k not in obj, f"duplicate metadata field {k}")
        obj[k] = v
    return obj


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError(f"official index redirected ({code})")


def read_index(key, directory, timeout):
    if directory is not None:
        with (directory / (key + ".json")).open("rb") as f:
            raw = f.read(LIMIT + 1)
    else:
        # Never follow a downloadUrl from either document.
        url = URLS[key]
        req = Request(url, headers={"Accept": "application/json", "Cache-Control": "no-cache"})
        with build_opener(NoRedirect()).open(req, timeout=timeout) as reply:
            need(reply.status == 200 and reply.geturl() == url, "unexpected metadata response")
            need(reply.headers.get_content_type() == "application/json", "expected JSON metadata")
            raw = reply.read(LIMIT + 1)
    need(len(raw) <= LIMIT, f"oversized {key} index")
    return json.loads(raw.decode("utf-8"), object_pairs_hook=unique)


def select_java(doc):
    selected = doc["latest"]["release"]
    need(re.fullmatch(r"[0-9]+(?:\.[0-9]+){1,3}", selected), "expected numeric Java release")
    records = doc["versions"]
    need(isinstance(records, list), "expected Java versions list")
    entries = [r for r in records if r["id"] == selected]
    need(
        len(entries) == 1 and entries[0]["type"] == "release", "missing, duplicate or non-release Java entry"
    )
    entry = entries[0]
    stamp = dt.datetime.fromisoformat(entry["releaseTime"])
    need(stamp.tzinfo is not None, "missing release time zone")
    for record in records:
        if record["type"] == "release" and record["id"] != selected:
            need(dt.datetime.fromisoformat(record["releaseTime"]) <= stamp, "a newer Java release exists")
    sha = entry["sha1"]
    need(
        re.fullmatch("[0-9a-f]{40}", sha)
        and entry["url"] == f"https://piston-meta.mojang.com/v1/packages/{sha}/{selected}.json",
        "invalid Java release metadata link",
    )
    return {"version": selected, "metadata_sha1": sha, "release_time": entry["releaseTime"]}


def select_bedrock(doc):
    links = doc["result"]["links"]
    need(isinstance(links, list), "expected Minecraft download list")

    def find(kind):
        matches = [item["downloadUrl"] for item in links if item["downloadType"] == kind]
        need(len(matches) == 1, f"missing or duplicate {kind}")
        return matches[0]

    builds = {}
    for os_name, folder in (("Windows", "win"), ("Linux", "linux")):
        url = find("serverBedrock" + os_name)
        prefix = f"https://www.minecraft.net/bedrockdedicatedserver/bin-{folder}/bedrock-server-"
        match = re.fullmatch(re.escape(prefix) + r"([0-9]+(?:\.[0-9]+){3})\.zip", url)
        need(match, f"invalid stable Bedrock {os_name} link")
        builds[os_name] = match[1]
    need(builds["Windows"] == builds["Linux"], f"platform releases disagree {builds}")
    server = re.fullmatch(
        r"https://piston-data\.mojang\.com/v1/objects/([0-9a-f]{40})/server\.jar", find("serverJar")
    )
    need(server, "invalid Java server link in download index")
    return builds, server[1]


def check_profiles(source):
    # Inspect source text only. The common save format's 26.3 is not a client version.
    def load(path):
        return (source / path).read_text(encoding="utf-8")

    def one(pattern, text):
        matches = re.findall(pattern, text, re.MULTILINE)
        need(len(matches) == 1, f"missing or ambiguous source field {pattern}")
        return matches[0]

    version = "V_" + JAVA.replace(".", "_")
    for path in ("tools/sculith-codegen/src/packet.rs", "crates/sculith-data/src/generated/packet.rs"):
        current = one(
            r"^\s*pub const CURRENT_MC_VERSION: JavaMinecraftVersion = JavaMinecraftVersion::(\w+);",
            load(path),
        )
        need(current == version, f"Java default mismatch in {path}")
    java = load("crates/sculith-util/src/version.rs")
    need(
        int(one(rf"^\s*Self::{version} => (\d+),", java)) == JAVA_PROTOCOL
        and one(rf"^\s*{JAVA_PROTOCOL} => Self::(\w+),", java) == version,
        "Java wire mapping mismatch",
    )
    family = one(rf"^\s*{BEDROCK_PROTOCOL} => Self::(\w+),", java)
    need(
        family != "Unknown" and int(one(rf"^\s*Self::{family} => (\d+),", java)) == BEDROCK_PROTOCOL,
        "Bedrock plugin protocol mismatch",
    )
    profiles = load("tests/interop/java_profiles.py")
    tables = {
        node.targets[0].id: node.value
        for node in ast.parse(profiles).body
        if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name)
    }
    versions = ast.literal_eval(tables["VERSIONS"])
    need(isinstance(tables["PROFILES"], ast.Dict), "missing Java packet profiles")
    ids = [ast.literal_eval(k) for k in tables["PROFILES"].keys]
    need(
        isinstance(versions, dict)
        and max(versions) == JAVA_PROTOCOL
        and versions[JAVA_PROTOCOL] == JAVA
        and ids.count(JAVA_PROTOCOL) == 1,
        "Java test profile mismatch",
    )
    world = load("crates/sculith-world/src/lib.rs")
    game = one(r'^pub const CURRENT_BEDROCK_MC_VERSION: &str = "([^"]+)";', world)
    proto = "CURRENT_BEDROCK_MC_PROTOCOL"
    seen = set()
    while not proto.isdecimal():
        need(proto not in seen, "cyclic Bedrock protocol alias")
        seen.add(proto)
        proto = one(rf"^pub const {proto}: u32 = ([A-Z_0-9]+);", world)
    login = load("tests/interop/bedrock/internal/loginprofile/profile.go")
    tested = one(rf'^\s*case {BEDROCK_PROTOCOL}:\s*d\.ClientData\.GameVersion = "([^"]+)"', login)
    need(
        game == tested == BDS.rsplit(".", 1)[0] and int(proto) == BEDROCK_PROTOCOL,
        "Bedrock server and test profiles must match the reviewed BDS version",
    )


def check(source, directory=None, timeout=8):
    result = {
        "mode": "saved" if directory is not None else "https",
        "latest_verified": False,
        "profiles_match": False,
        "game_tests_run": False,
        "expected": {
            "java": JAVA,
            "java_protocol": JAVA_PROTOCOL,
            "bedrock_server": BDS,
            "bedrock_client": BDS.rsplit(".", 1)[0],
            "bedrock_protocol": BEDROCK_PROTOCOL,
        },
    }
    try:
        need(0 < timeout <= 60, "timeout must be in (0, 60] seconds")
        java = result["java"] = select_java(read_index("java", directory, timeout))
        builds, server = select_bedrock(read_index("bedrock", directory, timeout))
        result.update(bedrock=builds, java_server_sha1=server)
        check_profiles(source)
        seen = (java["version"], java["metadata_sha1"], server, builds["Linux"])
        expected = (JAVA, JAVA_META, JAVA_SERVER, BDS)
        if seen != expected:
            fields = ("java", "metadata_sha1", "java_server_sha1", "bedrock_server")
            result["mismatches"] = {
                name: {"expected": wanted, "actual": got}
                for name, wanted, got in zip(fields, expected, seen, strict=True)
                if wanted != got
            }
            result["status"] = "release_mismatch"
            return 1, result
        result["profiles_match"] = True
        if directory is not None:
            result["status"] = "saved_match_only"
            return 3, result
        result.update(status="official_indexes_match", latest_verified=True)
        return 0, result
    except (OSError, HTTPException, ValueError, TypeError, KeyError, SyntaxError, RecursionError) as exc:
        result.update(status="unverified", error=str(exc))
        return 2, result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument(
        "--metadata-dir", type=Path, help="read existing java.json and bedrock.json without network"
    )
    parser.add_argument("--timeout", type=float, default=8, help="seconds per HTTPS request")
    args = parser.parse_args()
    status, result = check(args.source, args.metadata_dir, args.timeout)
    result["checked_at"] = dt.datetime.now(dt.timezone.utc).isoformat()
    print(json.dumps(result, sort_keys=True, indent=2))
    return status


if __name__ == "__main__":
    sys.exit(main())
