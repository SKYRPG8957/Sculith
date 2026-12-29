"""Compare a clean Paper export with Sculith's seed-zero worldgen fixtures."""
import argparse
from array import array
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import zipfile

HERE = Path(__file__).resolve().parent
ASSETS = HERE.parents[2] / "assets"
SERVER = "26.4.1"
BUILD = "26.4.1-93"


def build(root, output):
    """Compile against an already installed Paper server, without starting it."""
    version = root / "versions" / SERVER / f"paper-{SERVER}.jar"
    libraries = sorted((root / "libraries").rglob("*.jar"))
    if not version.is_file() or not libraries:
        raise ValueError(f"missing Paper {BUILD} server or libraries under {root}")
    with tempfile.TemporaryDirectory() as classes:
        classpath = os.pathsep.join(map(str, [version, *libraries]))
        subprocess.run(["javac", "-proc:none", "-classpath", classpath, "-d", classes,
                        str(HERE / "TerrainReference.java")], check=True)
        with zipfile.ZipFile(output, "x", zipfile.ZIP_DEFLATED) as jar:
            jar.writestr("META-INF/MANIFEST.MF",
                         "Manifest-Version: 1.0\r\npaperweight-mappings-namespace: mojang\r\n\r\n")
            jar.writestr("plugin.yml", "name: TerrainReference\nversion: 1.0.0\n"
                         "main: sculith.tests.TerrainReference\napi-version: '1.21.4'\n")
            for path in sorted(Path(classes).rglob("*.class")):
                jar.write(path, path.relative_to(classes))


def state_ids():
    table = json.loads((ASSETS / "java/26_4_registries.json").read_text())["block_state"]
    return {first + i: low + i for low, high, first in table for i in range(high - low + 1)}


def fingerprint(file, table, sections):
    if file.stat().st_size != sections * 4096 * 2:
        raise ValueError(f"unexpected length for {file.name}")
    ids = array("H", file.read_bytes())
    if sys.byteorder == "little":
        ids.byteswap()
    # The protocol table lists ranges in Sculith order. Unknown IDs must
    # stop verification instead of turning into an air or stone placeholder.
    mapped = array("I", (table[i] for i in ids))
    per_section = []
    for start in range(0, len(mapped), 4096):
        checksum = 0xCBF29CE484222325
        for value in mapped[start:start + 4096]:
            checksum = ((checksum ^ value) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
        per_section.append(str(checksum))
    if sys.byteorder == "little":
        mapped.byteswap()
    return hashlib.sha256(mapped).hexdigest(), per_section


def check(root):
    version = (root / "version.txt").read_text().strip()
    if not re.search(rf"(?<![\w.]){re.escape(BUILD)}(?![\w.])", version):
        raise ValueError(f"need Paper {BUILD}, got {version}")
    table = state_ids()
    captures = set()
    blocks = errors = 0
    for dimension in ("overworld", "nether", "end"):
        prefix = "" if dimension == "overworld" else dimension + "_"
        filename = ASSETS / "tests" / (prefix + "stage_hashes.json")
        stages = ["carvers", "features"]
        if dimension == "nether":
            stages.insert(0, "surface")
        changed = False
        for point in json.loads(filename.read_text()):
            if point["dimension"] != dimension:
                raise ValueError(f"wrong dimension in {filename.name}")
            hashes = point["stages"]
            changed |= hashes["minecraft:carvers"]["hash"] != hashes["minecraft:features"]["hash"]
            for stage in stages:
                path = root / f"{dimension}-{stage}-{point['x']}-{point['z']}.ids"
                if path.name in captures:
                    raise ValueError(f"duplicate terrain capture {path.name}")
                expected = point["stages"]["minecraft:" + stage]
                digest, indexes = fingerprint(path, table, len(expected["sections"]))
                captures.add(path.name)
                blocks += len(indexes) * 4096
                if digest != expected["hash"] or indexes != expected["sections"]:
                    bad = [i for i, pair in enumerate(zip(indexes, expected["sections"], strict=True))
                           if pair[0] != pair[1]]
                    print(f"FAIL {path.name} sections={bad} observed={digest}")
                    errors += 1
        if not changed:
            raise ValueError(f"{dimension} has no sample distinguishing terrain from features")
    checked = len(captures)
    if captures != {p.name for p in root.glob("*.ids")}:
        raise ValueError("unexpected terrain captures")
    if errors or checked != 42:
        raise SystemExit(f"{errors} different in {checked} captures, expected 42 captures")
    print(f"PASS Paper {BUILD} captures={checked} states={blocks}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    compile_action = actions.add_parser("build")
    compile_action.add_argument("paper", type=Path)
    compile_action.add_argument("jar", type=Path)
    actions.add_parser("check").add_argument("capture", type=Path)
    args = parser.parse_args()
    if args.action == "build":
        build(args.paper, args.jar)
    else:
        check(args.capture)
