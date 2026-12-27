"""Build the optional release files from the exact checkout used for the Windows ZIP."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
from zipfile import ZipFile


VERSIONS = ("26.3", "26.4")
MODULES = ("fabric-api-base-", "fabric-resource-loader-v1-", "fabric-screen-api-v1-")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def fetch(spec):
    target, expected, url, directory = spec
    path = directory / expected[:16] / url.rsplit("/", 1)[1]
    path.parent.mkdir()
    subprocess.run([
        "curl", "--fail", "--silent", "--show-error", "--location", "--retry", "3",
        "--proto", "=https", "--max-time", "180", "--max-filesize", str(64 << 20),
        "--output", path, url,
    ], check=True)
    if digest(path) != expected:
        raise ValueError(f"Wrong SHA-256 for {url}")
    return target, path


def dependencies(work):
    lock = Path(__file__).with_name("companion.lock").read_text(encoding="utf-8")
    specs = [(*line.split(), work) for line in lock.splitlines() if line and not line.startswith("#")]
    with ThreadPoolExecutor(max_workers=4) as pool:
        return list(pool.map(fetch, specs))


def classpath(version, jars, build):
    paths = []
    for target, jar in jars:
        if target not in ("both", version):
            continue
        if not jar.name.startswith("fabric-api-"):
            paths.append(jar)
            continue
        with ZipFile(jar) as api:
            for prefix in MODULES:
                name, = [n for n in api.namelist() if n.startswith("META-INF/jars/" + prefix) and n.endswith(".jar")]
                module = build / Path(name).name
                module.write_bytes(api.read(name))
                paths.append(module)
    return os.pathsep.join(map(str, paths))


def check_loader(version, jars, build, jar):
    game = build / f"client-{version}"
    mods = game / "mods"
    mods.mkdir(parents=True)
    # Test the complete mod files in mods/. Only the game and loader belong
    # on the runtime classpath, not the API modules extracted for javac.
    paths = [game]
    # 26.4.1 uses the same libraries and Fabric API as 26.4. Load just one game JAR.
    libraries = "26.4" if version == "26.4.1" else version
    for target, path in jars:
        if target in ("both", version if path.name == "client.jar" else libraries):
            if path.name.startswith("fabric-api-"):
                shutil.copyfile(path, mods / path.name)
            else:
                paths.append(path)
    shutil.copyfile(jar, mods / jar.name)
    cp = os.pathsep.join(map(str, paths))
    subprocess.run([
        "javac", "--release", "25", "-proc:none", "-encoding", "UTF-8", "-cp", cp, "-d", game,
        Path(__file__).with_name("CompanionLoadTest.java"),
    ], check=True)
    subprocess.run([
        "java", "-Xmx512m", "-Djava.awt.headless=true", "-Dfabric.side=client",
        "-cp", cp, "CompanionLoadTest", version,
    ], cwd=game, check=True, timeout=90)
    print(f"Verified Fabric form and animation hooks for {version}")


def companion(source, build, version, jars):
    build.mkdir()
    cp = classpath(version, jars, build)
    jar = build / f"sculith-companion-{version}.jar"
    subprocess.run([
        sys.executable, source / "companion/build.py", "--classpath", cp,
        "--minecraft", version, "--output", jar,
    ], check=True)
    clients = ["26.4", "26.4.1"] if version == "26.4" else [version]
    with ZipFile(jar) as package:
        meta = json.loads(package.read("fabric.mod.json"))
        expected = clients if len(clients) > 1 else version
        if meta["depends"]["minecraft"] != expected or "sculith-companion.mixins.json" not in package.namelist():
            raise ValueError(f"Invalid Companion build for {version}")
        if package.read("META-INF/LICENSE") != (source / "LICENSE").read_bytes():
            raise ValueError("Missing or mismatched Companion license")
        for name in package.namelist():
            if name not in ("META-INF/LICENSE", "fabric.mod.json", "sculith-companion.mixins.json") and not (
                name.startswith("dev/sculith/companion/") and name.endswith(".class")
            ):
                raise ValueError(f"Unexpected file in {jar.name}: {name}")
    test = "dev/sculith/companion/PlayerAnimationsTest"
    cp = os.pathsep.join((str(jar), cp))
    subprocess.run([
        "javac", "--release", "25", "-proc:none", "-encoding", "UTF-8", "-cp", cp, "-d", build,
        source / "companion/src/test/java" / (test + ".java"),
    ], check=True)
    subprocess.run([
        "java", "-Djava.awt.headless=true", "-cp", os.pathsep.join((str(build), cp)), test.replace("/", "."),
    ], check=True)
    for client in clients:
        check_loader(client, jars, build, jar)
    return jar


def prepare(source, output):
    pack = source / "packs/sculith-vanilla/sculith-vanilla.scpack"
    subprocess.run([sys.executable, pack.with_name("build.py"), "--check"], cwd=source, check=True)
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        jars = dependencies(work)
        assets = [pack, *(companion(source, work / v, v, jars) for v in VERSIONS)]
        output.mkdir(parents=True, exist_ok=True)
        for asset in assets:
            destination = output / asset.name
            with destination.open("xb") as f:
                f.write(asset.read_bytes())
            line = f"{digest(destination)}  {destination.name}"
            with destination.with_suffix(destination.suffix + ".sha256").open("x", encoding="ascii", newline="\n") as f:
                f.write(line + "\n")
            print(line)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    options = parser.parse_args()
    prepare(options.source.resolve(), options.output.resolve())
