"""Ensure a valid data pack song cannot kick a creative player or replace their hotbar."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import struct
import tempfile
import time

from java_native import NativeJava, play_packets, setup
from java_profiles import VERSIONS, wire_id
from prepare_flat import command, running, wait
from shared_resources import ROOT, free_port, varint


def install(root):
    pack = root / "world/datapacks/slot_test"
    songs = pack / "data/sculith_test/jukebox_song"
    songs.mkdir(parents=True)
    (pack / "pack.mcmeta").write_text(json.dumps({"pack": {
        "description": "Creative inventory regression", "min_format": 129, "max_format": 129,
    }}), encoding="utf-8")
    (songs / "click.json").write_text(json.dumps({
        "sound_event": "minecraft:ui.button.click", "description": "Click",
        "length_in_seconds": 1.0, "comparator_output": 1,
    }), encoding="utf-8")


def edit(client, payload, expected, nonce):
    sb = client.profile["serverbound"]["play"]
    cb = client.profile["clientbound"]["play"]
    client.send(sb["set_creative_mode_slot"], struct.pack(">h", 36) + payload)
    ping = struct.pack(">q", nonce)
    client.send(sb["ping_request"], ping)
    corrected = pong = False
    for packet, fields in play_packets(client, deadline=time.monotonic() + 12):
        if packet == cb["container_set_slot"] and fields.vi() == 0:
            fields.vi()
            if fields.take(2) == struct.pack(">h", 36):
                got = fields.rest()
                assert got == expected, (client.name, nonce, got.hex(), expected.hex())
                corrected = got
        elif packet == cb["pong_response"]:
            pong |= fields.rest() == ping
        if corrected and pong:
            return corrected
    raise AssertionError((client.name, nonce, corrected, pong))


def check(client, component):
    # Stone x3. Both the original and a later valid edit must be echoed.
    saved = bytes([3, 1, 0, 0])
    edit(client, saved, saved, 3401)
    holder = client.jukebox_songs.index("sculith_test:click") + 1
    assert holder == (23 if client.protocol == 777 else 24), (client.name, client.jukebox_songs)
    patch = varint(wire_id(client.protocol, "data_component_type", component))
    encoded = varint(holder)
    custom = bytes([1, 1, 1, 0]) + patch + varint(len(encoded)) + encoded
    restored = edit(client, custom, saved, 3402)
    following = bytes([2, 1, 0, 0])
    edit(client, following, following, 3403)
    print(f"PASS CREATIVE_SONG protocol={client.protocol} known_core={client.known} "
          f"registries={client.registry_count} holder={holder} packet={restored.hex()} "
          f"preserved=3 following=2 pong=3", flush=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    components = json.loads((ROOT / "assets/data_component.json").read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="creative-songs-") as folder:
        root = Path(folder)
        log, port = root / "server.log", free_port()
        setup(root, port, {("logging", "color"): "false"})
        install(root)
        with running(args.server, root, log) as process, ExitStack() as cleanup:
            command(process, 'datapack enable "file/slot_test"')
            wait(process, log, "Enabling data pack")
            for protocol in VERSIONS:
                for known in (True, False):
                    client = NativeJava(port, protocol, known)
                    cleanup.callback(client.socket.close)
                    client.configure()
                    client.join()
                    command(process, f"gamemode creative {client.name}")
                    # Wait for the mode switch to reach this session.
                    cb = client.profile["clientbound"]["play"]
                    for packet, fields in play_packets(client, deadline=time.monotonic() + 12):
                        if packet == cb["game_event"] and fields.take(1) == b"\x03":
                            assert struct.unpack(">f", fields.take(4))[0] == 1
                            break
                    else:
                        raise AssertionError(("no creative mode", client.name))
                    check(client, components["minecraft:jukebox_playable"]["id"])


if __name__ == "__main__":
    main()
