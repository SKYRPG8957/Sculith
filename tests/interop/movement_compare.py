"""Compare Bedrock movement on Sculith and the Dragonfly version pinned by the Go probes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

from prepare_flat import wait
from shared_resources import free_port, stop_server, write_engine_settings
from world_ticks import WorldTick, measure, read_world, timing_breakdown

ROOT = Path(__file__).resolve().parent
DURATION = 60
EDGE = 3


def instrument(original):
    """Observe the Overworld tick body, retaining the upstream scheduling and game code."""
    start = "func (t ticker) tick(tx *Tx) {"
    unlock = "\tw.set.Unlock()\n\n\tif tryAdvanceDay {"
    imports = 'import (\n\t"maps"'
    for marker in (start, unlock, imports):
        if original.count(marker) != 1:
            raise ValueError("check Dragonfly's current tick boundaries before comparing")
    original = original.replace(imports, 'import (\n\t"fmt"\n\t"maps"')
    original = original.replace(start, "var comparisonEpoch = time.Now()\n\n" + start + "\n\tentered := time.Now()")
    return original.replace(unlock, r'''	w.set.Unlock()
	if w.Dimension() == Overworld {
		defer func() {
			fmt.Printf("DF_WORLD_TICK %d %d %d %d\n", tick, comparisonEpoch.UnixNano() + entered.Sub(comparisonEpoch).Nanoseconds(), time.Since(entered).Nanoseconds(), len(viewers))
		}()
	}

	if tryAdvanceDay {''')


def dragonfly(output):
    # Go forbids overlays inside the module cache. Instrument a temporary copy.
    dependency = json.loads(subprocess.check_output(
        ["go", "mod", "download", "-json", "github.com/df-mc/dragonfly"], cwd=ROOT / "bedrock",
    ))
    module = Path(dependency["Dir"])
    target = output / "dragonfly"
    shutil.copyfile(module / "LICENSE", output / "DRAGONFLY-LICENSE.txt")
    with tempfile.TemporaryDirectory(prefix="sculith-dragonfly-build-") as folder:
        tree = Path(folder) / "source"
        shutil.copytree(module, tree, copy_function=shutil.copyfile)
        tick = tree / "server/world/tick.go"
        tick.write_text(instrument(tick.read_text(encoding="utf-8")), encoding="utf-8")
        subprocess.run(["go", "build", "-mod=readonly", "-o", target, "."], cwd=tree,
                       check=True, env=dict(os.environ, GOWORK="off"))
    print("MOVEMENT_REFERENCE", dependency["Version"], dependency["Sum"], flush=True)
    return target


def settings(kind, root, port):
    address = f"127.0.0.1:{port}"
    if kind == "dragonfly":
        (root / "config.toml").write_text(f"""[Network]
Address = "{address}"
Transport = ["nethernet"]
[Network.NetherNet]
Address = "{address}"
UDPPorts = "{port}"
Domain = "self"
KeyFile = ""
[Server]
AuthEnabled = false
DisableJoinQuitMessages = true
[World]
SaveData = true
[Players]
MaxCount = 150
MaximumChunkRadius = 16
SaveData = true
[Resources]
AutoBuildPack = false
""")
        return "Dragonfly server started."
    write_engine_settings(root / "server.properties", {
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("", "default_gamemode"): '"Survival"', ("", "force_gamemode"): "true",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): json.dumps(address),
        ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
        ("networking.lan_broadcast", "enabled"): "false",
        ("networking.bedrock", "max_players"): "150",
        ("networking.bedrock", "view_distance"): "16",
        ("networking.bedrock", "simulation_distance"): "6",
        ("world", "generator"): '"flat"', ("world", "spawn_mobs"): "false",
        ("logging", "color"): "false",
    })
    return "Server is now running"


def profile(kind, log, path):
    if kind == "dragonfly":
        ticks = []
        for line in log.read_text(errors="replace").splitlines():
            if line.startswith("DF_WORLD_TICK "):
                number, start, elapsed, count = map(int, line.split()[1:])
                ticks.append(WorldTick(number, start, start + elapsed, count, 0, False))
        return ticks
    worlds = {line.split("\t")[1] for line in path.read_text().splitlines() if line.startswith("world\t")}
    if len(worlds) != 1:
        raise ValueError(f"expected one measured world, got {len(worlds)}")
    return read_world(path, worlds.pop())


def run(kind, binary, client, directory, name):
    log = directory / f"{name}.server.log"
    output = directory / f"{name}.json"
    ticks = directory / f"{name}.ticks.tsv"
    trace = directory / f"{name}.client.log"
    port = free_port()
    with tempfile.TemporaryDirectory(prefix="sculith-movement-") as tmp:
        root = Path(tmp)
        marker = settings(kind, root, port)
        env = dict(os.environ, NO_COLOR="1", RUST_LOG="info", SCULITH_NO_UPDATE="1")
        if kind == "sculith":
            env.update(SCULITH_BENCH_TICK_PHASES="1", SCULITH_BENCH_TICK_PHASES_OUTPUT=str(ticks))
        with log.open("w") as stream, subprocess.Popen(
            [binary], cwd=root, env=env, stdin=subprocess.PIPE, text=True,
            stdout=stream, stderr=subprocess.STDOUT,
        ) as server:
            try:
                wait(server, log, marker, seconds=75)
                cmd = [
                    client, "-address", f"127.0.0.1:{port}", "-movement-only", "-players", "100",
                    "-join-interval", "100ms", "-play", f"{DURATION + 2 * EDGE}s", "-output", output,
                ]
                with trace.open("w") as out:
                    status = subprocess.run(cmd, cwd=root, stdout=out, stderr=subprocess.STDOUT, timeout=185)
            finally:
                if kind == "sculith":
                    stop_server(server)
                elif server.poll() is None:
                    server.send_signal(signal.SIGINT)
                    try:
                        server.wait(timeout=60)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()
        if server.returncode != 0:
            raise ValueError(f"{name} exit code {server.returncode}")
    data = json.loads(output.read_bytes())
    print("MOVEMENT_CLIENTS", name, data["spawned"], data["survived"], data["clients_granted_radius_16"], flush=True)
    if (status.returncode or data["bedrock_protocol"] != 2225 or data["spawned"] != 100
            or data["survived"] != 100 or data["clients_granted_radius_16"] != 100
            or data["minimum_input_rate_percent"] < 95 or data["minimum_peer_motion_changes"] == 0):
        raise ValueError("incomplete admission, view distance or movement")
    start, = (int(line.split()[1]) for line in trace.read_text().splitlines() if line.startswith("PLAY "))
    # Keep three seconds of identical active play before and after the measured interval.
    records = profile(kind, log, ticks)
    row = measure(records, start + EDGE * 1_000_000_000, DURATION, 100)
    row["timing"] = timing_breakdown(records, row)
    row.update(name=name, min_peer_updates=data["minimum_peer_motion_changes"],
               input_percent=data["minimum_input_rate_percent"],
               matched_percent=data.get("minimum_matched_peer_inputs_percent"),
               max_gap_ms=data["per_viewer_max_motion_gap"].get("max_ms"))
    print("MOVEMENT_RESULT", json.dumps(row, separators=(",", ":")), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--client", type=Path, required=True, help="cmd/burst for Bedrock 2225")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("choose at least one round")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    client = args.client.resolve(strict=True)
    servers = {"sculith": args.server.resolve(strict=True), "dragonfly": dragonfly(output)}
    for name, path in dict(servers, client=client).items():
        with path.open("rb") as file:
            print("MOVEMENT_SHA256", name, hashlib.file_digest(file, "sha256").hexdigest(), flush=True)
    failed = []
    for n in range(args.rounds):
        for kind in (list(servers) if n % 2 == 0 else reversed(servers)):
            name = f"{n + 1:02d}-{kind}"
            try:
                run(kind, servers[kind], client, output, name)
            except (ValueError, OSError, KeyError, RuntimeError, subprocess.TimeoutExpired) as exc:
                failed.append(name)
                print("MOVEMENT_INVALID", name, str(exc), flush=True)
                for ext in ("server", "client"):
                    log = output / f"{name}.{ext}.log"
                    if log.is_file():
                        lines = log.read_text(errors="replace").splitlines()
                        print([line[:160] for line in lines if not line.startswith("DF_WORLD_TICK ")][-6:])
        if len(failed) == 2 and n == 0:
            break
    if failed:
        raise SystemExit(f"incomplete comparisons {failed}")


if __name__ == "__main__":
    main()
