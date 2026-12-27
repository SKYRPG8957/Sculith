"""Check encrypted Bedrock delivery and automatic and dedicated Java packs over loopback."""
import argparse
from functools import partial
import hashlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import io
import json
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
from threading import Thread
from urllib.request import urlopen
import zipfile
import zlib

from java_native import NativeJava, setup
from prepare_flat import command, running, wait
from shared_resources import ROOT, free_port


def make_source(root):
    pack = root / "source"
    (pack / "textures/blocks").mkdir(parents=True)
    (pack / "animations").mkdir()
    fixture = ROOT / "crates/sculith-packs/tests/fixtures/pack"
    shutil.copyfile(fixture / "manifest.json", pack / "manifest.json")

    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

    raw = b"".join(b"\0" + color * 16 for color in (b"\xff\0\0\xff", b"\0\xff\0\xff") for _ in range(16))
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 16, 32, 8, 6, 0, 0, 0))
           + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))
    (pack / "textures/blocks/grass_top.png").write_bytes(png)
    (pack / "textures/flipbook_textures.json").write_text(json.dumps([{
        "flipbook_texture": "textures/blocks/grass_top", "atlas_tile": "grass_top",
        "ticks_per_frame": 3, "frames": [0, 1], "blend_frames": True,
    }]))
    (pack / "animations/player.animation.json").write_text(json.dumps({"animations": {
        "animation.player.walk": {"loop": True, "animation_length": 1, "bones": {
            "rightArm": {"rotation": {"0.0": [0, 0, 0], "1.0": [90, 0, 0]}}}}
    }}))
    return png


def add_layers(pack):
    (pack / "entity").mkdir()
    (pack / "entity/avatar.json").write_text("// player bindings\n" + json.dumps({
        "minecraft:client_entity": {"description": {
            "identifier": "minecraft:player",
            "animations": {"base": "animation.z.base", "over": "animation.a.replace"},
            "scripts": {"animate": [
                {"base": "q.is_moving"},
                {"base": "(q.is_moving && q.is_on_ground) && !(q.is_sprinting || q.is_swimming)"},
                "over",
                {"base": "q.is_swimming"},
            ]},
        }},
    }))
    layers = {
        "animation.z.base": {"loop": True, "blend_weight": "1.0", "bones": {"rightArm": {"rotation": {
            "0": ["15", 0, 0], "0.5": {"pre": [15, 0, 0], "post": [33, 0, 0]}, "1": [51, 0, 0],
        }}}},
        "animation.a.replace": {"loop": True, "override_previous_animation": True,
                                "bones": {"rightArm": {"rotation": [75, 0, 0], "position": {
                                    "0": [0, 0, 0], "0.75": [0, 0, 0],
                                    "0.25": {"post": [0, 8, 0], "lerp_mode": "catmullrom"},
                                    "0.5": {"post": [0, 8, 0], "lerp_mode": "catmullrom"},
                                }}}},
    }
    (pack / "animations/layers.json").write_text("/* animation layers */\n" + json.dumps({"animations": layers}))


def check_java(port, protocol, mode, png, exact, external, export):
    seen = []

    def verify(url, digest, required):
        assert required == (mode != "standalone")
        if mode == "external":
            assert url == external
        else:
            assert url.startswith(f"http://127.0.0.1:{port}/sculith/packs/")
        with urlopen(url, timeout=10) as response:
            data = response.read(2 * 1024 * 1024)
        assert hashlib.sha1(data).hexdigest() == digest
        if mode in ("auto", "layers"):
            with zipfile.ZipFile(io.BytesIO(data)) as archive:
                assert "contents.json" not in archive.namelist()
                name = "assets/minecraft/textures/block/grass_block_top.png"
                assert archive.read(name) == png
                assert json.loads(archive.read(name + ".mcmeta"))["animation"]["frames"] == [0, 1]
                clips = archive.read("assets/sculith/player_animations.json")
                sequence = json.loads(clips)
                tracks = sequence["clips"]
                assert tracks[0]["condition"] == "moving"
                if mode == "layers":
                    assert [(c["condition"], c["replace"], c["channels"][0]["keys"][0][1])
                            for c in tracks] == [("moving", False, 15), ("always", True, 75), ("swimming", False, 15)]
                    guarded, = sequence["guarded"]
                    assert guarded["at"] == 1 and "condition" not in guarded
                    assert guarded["require"] == ["moving", "grounded"] and guarded["exclude"] == ["sprinting", "swimming"]
                    assert guarded["channels"] == tracks[0]["channels"]
                    keys = tracks[0]["channels"][0]["keys"]
                    assert [row[1] for row in keys] == [15, 15, 33, 51]
                    assert 0.49999 < keys[1][0] < keys[2][0] == 0.5
                    curve = tracks[1]["channels"][1]
                    assert curve["property"] == "position" and curve["catmullrom"] == [False, True, True, False]
                else:
                    assert len(tracks) == 1 and "guarded" not in sequence
                if export:
                    export.write_bytes(clips)
        else:
            assert data == exact
        seen.append(digest)

    client = NativeJava(port, protocol, mode != "local")
    try:
        client.configure(verify)
        client.join()
        assert len(seen) == 1
        print(f"PASS Java {client.version} {mode} sha1={seen[0]}", flush=True)
    finally:
        client.socket.close()
    return seen[0]


def check(args, root, external, exact, mode):
    port, bedrock = free_port(), free_port()
    while port == bedrock:
        bedrock = free_port()
    options = {
        ("networking.bedrock", "enabled"): "true",
        ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): json.dumps(f"127.0.0.1:{bedrock}"),
        ("networking.bedrock", "view_distance"): "2",
        ("networking.bedrock", "simulation_distance"): "2",
        ("resource_pack.shared", "required"): "false" if mode == "standalone" else "true",
    }
    if mode != "standalone":
        options["resource_pack.shared", "source"] = '"source"'
        options["resource_pack.shared", "encrypt"] = "true"
    if mode in ("local", "standalone"):
        options["resource_pack.shared", "java_pack"] = '"dedicated.zip"'
        (root / "dedicated.zip").write_bytes(exact)
    if mode == "external":
        options["resource_pack.java", "enabled"] = "true"
        options["resource_pack.java", "force"] = "true"
        options["resource_pack.java", "url"] = json.dumps(external)
        options["resource_pack.java", "sha1"] = json.dumps(hashlib.sha1(exact).hexdigest())
    png = make_source(root) if mode != "standalone" else None
    setup(root, port, options)
    log = root / "service.log"
    with running(args.server, root, log) as process:
        key = root / "data/bedrock-pack.key"
        if mode == "standalone":
            assert not key.exists() and not (root / "source").exists()
        else:
            assert key.stat().st_size == 32
        digests = {check_java(port, p, mode, png, exact, external, args.export) for p in (777, 778, 779)}
        assert len(digests) == 1
        if mode in ("local", "standalone"):
            saved = key.read_bytes() if key.exists() else None
            label = "Java" if mode == "standalone" else "Shared"
            for replacement, message in [(b"invalid", "reload failed"), (dedicated("Revised"), "reloaded")]:
                (root / "dedicated.zip").write_bytes(replacement)
                offset = log.stat().st_size
                command(process, "reload resourcepack")
                wait(process, log, f"{label} resource pack {message}", offset)
                expected = exact if replacement == b"invalid" else replacement
                digest = check_java(port, 779, mode, png, expected, external, None)
                assert (digest in digests) == (replacement == b"invalid")
            assert (key.read_bytes() if key.exists() else None) == saved
            print("PASS reload rejected broken Java archive and published the valid replacement")
        assert not (root / "source/contents.json").exists()
        for probe in args.probes:
            flags = ["--no-pack"] if png is None else ["--encrypted-fixture", hashlib.sha256(png).hexdigest()]
            subprocess.run([str(probe.resolve()), f"http://127.0.0.1:{bedrock}", *flags],
                           check=True, timeout=40, cwd=root)
        if mode == "auto":
            add_layers(root / "source")
            offset = log.stat().st_size
            command(process, "reload resourcepack")
            wait(process, log, "Shared resource pack reloaded", offset)
            updated = {check_java(port, p, "layers", png, exact, external, args.export_layers)
                       for p in (777, 778, 779)}
            assert len(updated) == 1 and updated.isdisjoint(digests)
            print("PASS player layers in script order after reload on all native Java versions")


def dedicated(description):
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr("pack.mcmeta", json.dumps({"pack": {
            "description": description, "min_format": [97, 1], "max_format": [104, 0],
        }}))
    return out.getvalue()


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("probes", nargs="+", type=Path)
    cli.add_argument("--export", type=Path, help="write only the synthetic Java animation for Companion tests")
    cli.add_argument("--export-layers", type=Path, help="write the layered clip sequence for Companion tests")
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="edition-packs-") as temp:
        base = Path(temp)
        files = base / "files"
        files.mkdir()
        exact = dedicated("Java test")
        (files / "dedicated.zip").write_bytes(exact)
        with ThreadingHTTPServer(("127.0.0.1", 0), partial(SimpleHTTPRequestHandler, directory=files)) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                for mode in ("auto", "local", "external", "standalone"):
                    root = base / mode
                    root.mkdir()
                    check(args, root, f"http://127.0.0.1:{server.server_port}/dedicated.zip", exact, mode)
            finally:
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    main()
