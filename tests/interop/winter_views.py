"""Check live and late observers of the same entity with both Bedrock registries."""
import argparse
from contextlib import ExitStack
import json
import re
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory

from inventory_requests import native
from java_native import setup
from prepare_flat import command, running, wait
from shared_resources import ROOT, free_port


def verify_blocks(log, blocks, protocol):
    states = {}
    for line in log.read_text().splitlines():
        if line.startswith("BLOCK "):
            x, y, z, state = map(int, line.split()[1:])
            states[x, y, z] = state
    if len(states) != 50:
        raise RuntimeError(f"{log.name} received {len(states)}/50 distinct positions")
    errors = []
    for index, (name, data) in enumerate(blocks):
        x, z = 2 + index % 5, 2 + index // 5
        actual = states[x, -61, z]
        control = states[x + 7, -61, z]
        expected = [control] if protocol == 2225 else data["states"]
        if not control or not actual or actual not in expected or control in data["states"]:
            errors.append((name, actual, control, expected))
    if errors:
        raise RuntimeError(f"wrong block views in {log.name}: {errors}")
    print(f"WINTER_VIEW_PASS protocol={protocol} log={log.name} hands=2 drops=6 blocks={len(blocks)}")


def check_drops(service, log, blocks):
    start = log.stat().st_size
    expected = []
    tool = "minecraft:diamond_pickaxe"
    for index, (name, _) in enumerate(blocks):
        pos = f"{2 + index % 5} -61 {9 + index // 5}"
        command(service, f"setblock {pos} minecraft:{name}")
        command(service, f"loot spawn {pos} mine {pos} {tool}")
        expected.append((name, 0 if name == "brittle_ice" else 1))
        if name.endswith("_slab"):
            command(service, f"setblock {pos} minecraft:{name}[type=double]")
            command(service, f"loot spawn {pos} mine {pos} {tool}")
            expected.append((name, 2))
        elif name == "brittle_ice":
            silk = tool + "[minecraft:enchantments={silk_touch:1}]"
            command(service, f"loot spawn {pos} mine {pos} {silk}")
            expected.append((name, 1))
    command(service, "save-all flush")
    wait(service, log, "Saved the game", start, 60)
    lines = log.read_bytes()[start:].decode(errors="replace")
    found = [(name, int(count)) for count, name in re.findall(
        r"Dropped (\d+) .*?from loot table minecraft:blocks/(\w+)", lines)]
    if found != expected:
        raise RuntimeError(f"expected {expected}, got {found}")
    print(f"WINTER_DROPS_PASS blocks={len(blocks)} checks={len(found)}")


def start_world(root):
    port = free_port()
    setup(root, port, {
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "enabled"): "true",
        ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): json.dumps(f"127.0.0.1:{port}"),
        ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
        ("networking.lan_broadcast", "enabled"): "false",
        ("networking.bedrock", "view_distance"): "2",
        ("networking.bedrock", "simulation_distance"): "2",
    })
    return port


def connect_pair(root, port, probes, stack, stage, logs):
    clients = []
    for protocol, probe in probes:
        log = root / f"{stage}-{protocol}.log"
        output = stack.enter_context(log.open("w"))
        client = stack.enter_context(subprocess.Popen(
            [str(probe.resolve()), f"http://127.0.0.1:{port}", f"--winter-{stage}"],
            cwd=root, stdout=output, stderr=subprocess.STDOUT,
        ))
        stack.callback(client.terminate)
        logs.append(log)
        clients.append((client, log, protocol))
    for client, log, _ in clients:
        wait(client, log, "SPAWN ", seconds=20)
    return clients


def check(root, server, probes):
    catalog = json.loads((ROOT / "assets/bedrock/26_70.json").read_text())
    blocks = [(name, entry) for name, entry in catalog.items() if "legacy_block" in entry]
    if len(blocks) != 25:
        raise RuntimeError("update the two 5x5 winter grids with the block catalogue")
    port = start_world(root)
    logs = []
    with running(server, root, root / "server.log") as service, ExitStack() as stack:
        def pair(stage):
            return connect_pair(root, port, probes, stack, stage, logs)

        def ready(clients):
            for client, log, protocol in clients:
                wait(client, log, f"WINTER_ITEMS_READY protocol={protocol} ", seconds=12)

        try:
            command(service, "time set midnight")
            command(service, "defaultgamemode survival")
            native(service, port, root, dict(probes)[2259].resolve(),
                   "--craft-slab", "CraftSlab", [("calcite", 4)],
                   setup=("setblock 3 -60 0 minecraft:crafting_table\n",))
            native(service, port, root, dict(probes)[2259].resolve(),
                   "--craft-snow", "CraftSnow", [("snow_block", 5)])
            print("WINTER_CRAFT_PASS protocol=2259 calcite=3 slabs=6 snow=4 bricks=4")
            command(service, "defaultgamemode creative")
            live = pair("live")
            command(service, "tp @a 0 -60 0")
            command(service, "summon minecraft:frostbite 6 -60 0 {NoAI:1b}")
            for client, log, _ in live:
                wait(client, log, "WINTER_ACTOR ", seconds=12)
            target = "item replace entity @e[type=minecraft:frostbite]"
            command(service, f"{target} weapon.mainhand with minecraft:ice_ball")
            command(service, f"{target} weapon.offhand with minecraft:frostbite_spawn_egg")
            items = ("ice_ball", "frostbite_spawn_egg", "snowball", "zombie_spawn_egg",
                     "calcite_slab", "stone_brick_slab")
            for count, item in enumerate(items, 2):
                command(service, f'summon minecraft:item {count} -59 4 '
                        f'{{Item:{{id:"minecraft:{item}",count:{count}}},PickupDelay:600s}}')
            ready(live)
            late = pair("late")
            ready(late)
            actors = [line for log in logs for line in log.read_text().splitlines()
                      if line.startswith("WINTER_ACTOR ")]
            if len(actors) != 4 or len({line.split()[1] for line in actors}) != 1:
                raise RuntimeError(f"observers did not see one shared actor: {actors}")
            check_drops(service, root / "server.log", blocks)
            for index, (name, data) in enumerate(blocks):
                x, z = 2 + index % 5, 2 + index // 5
                command(service, f"setblock {x} -61 {z} minecraft:{name}")
                command(service, f"setblock {x + 7} -61 {z} minecraft:{data['legacy_block']}")
            for client, log, protocol in live + late:
                if client.wait(timeout=18):
                    raise RuntimeError(f"invalid view in {log.name}")
                verify_blocks(log, blocks, protocol)
        except Exception:
            for log in logs:
                print(log.name, log.read_text(errors="replace")[-1700:], flush=True)
            raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "legacy", "current"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    with TemporaryDirectory(prefix="sculith-item-views-") as tmp:
        check(Path(tmp), args.server, [(2225, args.legacy), (2259, args.current)])


if __name__ == "__main__":
    main()
