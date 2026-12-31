"""Ordinary native storage requests against a real chest in the copied world."""

import time

from inventory_requests import native
from prepare_flat import command, wait


def check_playlist(server, log):
    # Bedrock transfers use a regular chest window. The Java-only component
    # must survive withdrawing a single item and merging it back into the stack.
    offset = log.stat().st_size
    command(server, "execute if block 3 -61 0 minecraft:jukebox[playlist_mode=true] run data get block 3 -60 0")
    wait(server, log, "has the following block data", offset, 10)
    result, = (line for line in log.read_bytes()[offset:].decode().splitlines()
               if "has the following block data" in line)
    assert result.count("minecraft:dispense_behavior") == 1 and "minecraft:dropper" in result, result
    command(server, "forceload remove 3 0")


def check(server, port, root, probe, callbacks):
    server.stdin.write("defaultgamemode survival\n")
    server.stdin.flush()
    time.sleep(.2)
    try:
        native(server, port, root, probe, "--storage-inventory", "StoreNative", setup=(
            "forceload add 3 0\n",
            "setblock 3 -61 0 minecraft:jukebox\n",
            "setblock 3 -60 0 minecraft:chest\n",
            'item replace block 3 -60 0 container.0 with minecraft:diamond_block[dispense_behavior="minecraft:dropper"] 64\n',
            "item replace block 3 -60 0 container.1 with minecraft:grass_block 64\n",
        ))
        check_playlist(server, root / "server.log")
        if callbacks:
            # The next viewer must load the saved chunk, not reuse the live chest.
            log = root / "server.log"
            offset = log.stat().st_size
            deadline = time.monotonic() + 12
            while b"The time is " not in log.read_bytes()[offset:]:
                assert server.poll() is None and time.monotonic() < deadline, "storage chunk did not unload"
                server.stdin.write("execute unless loaded 3 -60 0 run time query daytime\n")
                server.stdin.flush()
                time.sleep(.2)
            native(server, port, root, probe, "--storage-click-deny", "StoreClickDeny")
            native(server, port, root, probe, "--storage-drop-deny", "StoreDropDeny")
            native(server, port, root, probe, "--storage-mutate", "StoreMutNative")
    finally:
        server.stdin.write("defaultgamemode creative\n")
        server.stdin.flush()
    if callbacks:
        rows = (root / "server.log").read_text().splitlines()
        for name, veto, mutate in [("StoreClickDeny", True, False), ("StoreDropDeny", False, False),
                                   ("StoreMutNative", False, True)]:
            clicks = [row for row in rows if f"PROBE_INVENTORY_CLICK player={name} " in row]
            assert len(clicks) == 1, clicks
            assert "slot=0 raw=0 type=Unknown button=-1 window=Some(Generic9x3) clicked=64 cursor=0 before=64 screen_before=64" in clicks[0], clicks
            assert f"cancelled={str(veto).lower()} mutated={str(mutate).lower()}" in clicks[0], clicks
            interacts = [row for row in rows if f"PROBE_INVENTORY_INTERACT player={name} " in row]
            assert len(interacts) == (0 if veto else 1), interacts
        drops = [row for row in rows if "PROBE_INVENTORY_DROP" in row and "player=StoreDropDeny" in row]
        assert len(drops) == 1 and "count=1 cancelled=true" in drops[0], drops
    return "native playlist chest transfers, retained dispenser component and invalid request readback; with callbacks, saved chunk reload, vetoes and mutation"
