"""Drive a simultaneous Bedrock join and play benchmark on a disposable world copy."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import threading
import time
from uuid import uuid4

from burst_ticks import CADENCE_CHECK, BurstTicks, within_tick_budget
from host_metrics import process_counters
from shared_resources import configure, enable_fixture_modules, free_port, stop_server, write_engine_settings
from world_ticks import world_report


CPU_QUOTA_COUNTERS = {
    "nr_periods": "host_cpu_quota_periods",
    "nr_throttled": "host_cpu_throttled_periods",
    "throttled_usec": "host_cpu_throttled_usec",
}


def host_counters(server_pid, client_pid):
    """Read cumulative Linux counters without instrumenting either packet path."""
    values = {"time": time.monotonic()}
    if os.name != "posix" or not Path("/proc/self/stat").is_file():
        return values
    for role, pid in (("server", server_pid), ("client", client_pid)):
        values.update({f"{role}_{k}": v for k, v in process_counters(pid).items()})
    loopback_bytes = Path("/sys/class/net/lo/statistics/tx_bytes")
    if loopback_bytes.exists():
        values["loopback_bytes"] = int(loopback_bytes.read_text())
    snmp = Path("/proc/net/snmp")
    if snmp.exists():
        udp = [line.split()[1:] for line in snmp.read_text().splitlines() if line.startswith("Udp:")]
        if len(udp) == 2:
            counters = dict(zip(*udp))
            values["host_udp_rcvbuf_errors"] = int(counters["RcvbufErrors"])
    cpu_stat = Path("/sys/fs/cgroup/cpu.stat")
    if cpu_stat.is_file():
        quota = dict(line.split() for line in cpu_stat.read_text().splitlines())
        for name, label in CPU_QUOTA_COUNTERS.items():
            if name in quota:
                values[label] = int(quota[name])
    return values


def host_interval(start, end):
    elapsed = end["time"] - start["time"]
    detail = {"wall_s": round(elapsed, 3)}
    for role in ("server", "client"):
        key = f"{role}_cpu_s"
        if key in start and key in end and elapsed > 0:
            detail[f"{role}_mean_cpu_cores"] = round((end[key] - start[key]) / elapsed, 3)
    for key in ("loopback_bytes", "host_udp_rcvbuf_errors", *CPU_QUOTA_COUNTERS.values()):
        if key in start and key in end:
            detail[key] = end[key] - start[key]
    return detail


class ArrowWave:
    """Fire one repeating command block and observe its world tick during play."""

    def __init__(self, size, arena, command, server, log_path, finished):
        cx, cy, cz = arena
        self.block = (cx + 8, cy + 4, cz + 8)
        self.point = " ".join(map(str, self.block))
        coordinates = ", ".join(map(str, self.block))
        self.changed_block = rf"Changed the block at {coordinates}\b"
        self.modified_block = rf"Modified block data of {coordinates}\b"
        self.block_success = rf"{coordinates} has the following block data: (-?\d+)\s*$"
        self.seed_point = f"{cx + 9} {cy + 4} {cz + 8}"
        self.child_point = f"{cx + 11} {cy + 4} {cz + 8}"
        self.tag = f"burst_arrow_{uuid4().hex}"
        self.size = size
        self.command = command
        self.server = server
        self.log_path = log_path
        self.finished = finished
        x, y, z = self.block
        self.command_event = re.compile(
            r"SCULITH_BENCH_COMMAND_WAVE world=([0-9a-f-]{36}) command_block_tick=(\d+) "
            rf"x={x} y={y} z={z} success_count=(-?\d+) dispatch_ns=(\d+)\b"
        )
        self.report = {"seed_count": size, "block_position": self.block, "tag": self.tag}

    def expect(self, feed, pattern):
        pattern = re.compile(pattern)
        deadline = time.monotonic() + 8
        while not self.finished.is_set() and self.server.poll() is None and time.monotonic() < deadline:
            offset = feed.tell()
            line = feed.readline()
            if line.endswith(b"\n"):
                if match := pattern.search(line.decode(errors="replace")):
                    return match
            else:
                feed.seek(offset)
                self.finished.wait(0.02)
        raise RuntimeError(f"Arrow-wave response missing for {pattern.pattern}. See {self.log_path}")

    def selector(self, tag):
        return f"@e[type=minecraft:arrow,tag={tag}]"

    def summon(self, point, tag):
        tags = json.dumps([self.tag, tag])
        return f"summon minecraft:arrow {point} {{Tags:{tags},NoGravity:1b}}"

    def entity_count(self, feed, tag, expected):
        self.command(f"execute if entity {self.selector(tag)}")
        actual = int(self.expect(feed, r"Test passed\. Count: (\d+)\s*$")[1])
        if actual != expected:
            raise RuntimeError(f"Expected {expected} live arrows for {tag}, found {actual}")
        return actual

    def stage(self):
        seed_tag = f"{self.tag}_seed"
        child = self.summon(self.child_point, f"{self.tag}_child")
        burst = f"execute as {self.selector(seed_tag)} run {child}"
        with self.log_path.open("rb") as feed:
            feed.seek(0, os.SEEK_END)
            self.command("gamerule command_blocks_work true")
            self.command(f"setblock {self.point} minecraft:repeating_command_block")
            self.expect(feed, self.changed_block)
            # Fire on the next eligible tick, with ample time to remove the block before it repeats.
            self.command(
                f"data merge block {self.point} {{Command:{json.dumps(burst)},auto:0b,"
                "TrackOutput:0b,TickDelay:1200,ExecuteOnFirstTick:1b,SuccessCount:0}"
            )
            self.expect(feed, self.modified_block)
            seed = self.summon(self.seed_point, seed_tag)
            for _ in range(self.size):
                self.command(seed)
            self.entity_count(feed, seed_tag, self.size)

    def hold(self, feed, seconds):
        # Count only the tagged wave and use the world trace to check every tick in between.
        counts = []
        if self.finished.wait(1):
            raise RuntimeError("play ended before the hold")
        target = time.monotonic()
        self.report["hold_start_unix_ns"] = time.time_ns()
        self.report["hold_counts"] = counts
        for i in range(6):
            if self.finished.wait(max(0, target + i * seconds / 6 - time.monotonic())):
                raise RuntimeError("play ended during the hold")
            counts.append(self.entity_count(feed, self.tag, 2 * self.size))
        if self.finished.wait(max(0, target + seconds + 0.1 - time.monotonic())):
            raise RuntimeError("play ended before clearing the arrows")

    def run(self, play_seconds, expected_players, hold_seconds=0):
        try:
            # Keep the wave away from the Go client's quarter-interval block updates.
            if self.finished.wait(play_seconds * 0.4):
                raise RuntimeError("Play ended before the arrow wave could start")
            with self.log_path.open("rb") as feed:
                feed.seek(0, os.SEEK_END)
                self.command(f"data merge block {self.point} {{auto:1b}}")
                wake = self.expect(feed, self.command_event)
                world, tick, successes, dispatch = wake.groups()
                self.report.update(world=world, command_block_tick=int(tick),
                                   dispatch_ns=int(dispatch), dispatch_success_count=int(successes))
                step = self.expect(
                    feed, rf"SCULITH_BENCH_WORLD_TICK world={world} command_block_tick={tick} "
                    r"elapsed_ns=(\d+) chunk_ns=(\d+) player_ns=(\d+) entity_ns=(\d+) "
                    r"block_entity_ns=(\d+) players=(\d+) entities=(\d+) coordinated=(true|false)\b",
                )
                elapsed, chunks, players_ns, entities_ns, blocks, players, entities = map(int, step.groups()[:-1])
                self.report.update(world_tick_ns=elapsed, world_tick_ms=elapsed / 1_000_000,
                                   chunk_ns=chunks, player_ns=players_ns, entity_ns=entities_ns,
                                   block_entity_ns=blocks, players=players, entities=entities,
                                   coordinated=step[8] == "true")
                self.command(f"data get block {self.point} SuccessCount")
                self.report["success_count"] = int(self.expect(feed, self.block_success)[1])
                self.command(f"setblock {self.point} minecraft:air")
                self.expect(feed, self.changed_block)
                self.report["child_count"] = self.entity_count(feed, f"{self.tag}_child", self.size)
                self.report["live_arrow_count"] = self.entity_count(feed, self.tag, 2 * self.size)
                if hold_seconds:
                    self.hold(feed, hold_seconds)
                # Record the boundary before writing to stdin. A late reply can
                # explain a failed trial, but cannot satisfy the in-play check.
                cleanup = {"log_offset": feed.seek(0, os.SEEK_END), "start_unix_ns": time.time_ns()}
                self.report["cleanup"] = cleanup
                started = time.monotonic()
                try:
                    self.command(f"kill {self.selector(self.tag)}")
                    self.expect(feed, rf"Killed {2 * self.size} entities\b")
                finally:
                    cleanup.update(wait_ms=round((time.monotonic() - started) * 1000, 3),
                                   play_ended=self.finished.is_set(), server_exit=self.server.poll())
                if int(successes) != self.size or self.report["success_count"] != self.size:
                    raise RuntimeError(f"The arrow wave should have succeeded {self.size} times")
                if players != expected_players or self.report["coordinated"]:
                    raise RuntimeError(f"Expected {expected_players} players and an independent world tick")
        except (OSError, RuntimeError) as error:
            self.report["error"] = str(error)

    def verify(self):
        with self.log_path.open(encoding="utf-8", errors="replace") as feed:
            executions = sum(self.command_event.search(line) is not None for line in feed)
        self.report["command_executions"] = executions
        if executions != 1:
            self.report.setdefault("error", f"Expected one command-block execution, observed {executions}")
        if "live_arrow_count" not in self.report:
            self.report.setdefault("error", "The arrow wave did not complete during play")
        return "error" not in self.report


parser = argparse.ArgumentParser()
parser.add_argument("--server", type=Path, required=True)
parser.add_argument("--wine", type=Path)
source = parser.add_mutually_exclusive_group(required=True)
source.add_argument("--world", type=Path, help="stopped test world to copy")
source.add_argument("--empty-flat", action="store_true", help="generate an isolated flat world for a smoke test")
parser.add_argument("--flat-copy", action="store_true", help="generate flat chunks around a stopped flat fixture")
parser.add_argument("--arena", nargs=3, type=int, metavar=("X","Y","Z"), default=(0,-59,0), help="arena centre at player foot height")
parser.add_argument("--client", type=Path, required=True, help="built cmd/burst executable")
parser.add_argument("--rpg", type=Path, help="RPG Wasm plugin. Omit for a run without plugins")
parser.add_argument("--full-pack", action="store_true", help="install all Sculith Vanilla modules")
parser.add_argument("--players", type=int, default=100, help="Bedrock clients")
parser.add_argument("--java-players", type=int, default=0, help="additional Java viewers in the same arena")
parser.add_argument("--java-protocol", type=int, nargs="+", choices=(777, 778, 779), default=[779],
                    help="distribute Java viewers across these protocols in order")
parser.add_argument("--hold-seconds", type=int, default=0, help="keep both groups of arrows alive for a timed window")
parser.add_argument("--play", type=int, default=60)
parser.add_argument("--pigs", type=int, default=0, help="load the pigs module and summon this many pigs (default 0)")
parser.add_argument("--port", type=int, default=19132)
parser.add_argument("--rpg-smoke", action="store_true")
parser.add_argument("--terrain-smoke", action="store_true")
parser.add_argument("--required-pack", action="store_true", help="require an uncached Bedrock model, sound and texture pack with 2.3 MB of incompressible transfer data")
parser.add_argument(
    "--distant-terrain", action="store_true",
    help="check tile delivery to each viewer, actor ordering and a 32-tile cap. "
         "With --empty-flat, also require all three tile widths after surveying each distance band.",
)
parser.add_argument("--require-budgets", action="store_true", help="exit with status 2 if any measured latency or delivery budget is missed")
parser.add_argument("--encounter", action="store_true", help="grant XP, damage every player and verify a synchronized heal")
parser.add_argument("--arrow-wave", type=int, choices=(256, 1024), help="time one repeating command-block arrow wave during play")
parser.add_argument("--trace-spawn-queue", action="store_true", help="trace sampled server delivery for a diagnostic arrow run")
parser.add_argument("--threshold", type=int, default=256)
parser.add_argument("--compression-level", type=int, choices=range(10), default=4)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
if args.trace_spawn_queue and not args.arrow_wave:
    parser.error("--trace-spawn-queue requires --arrow-wave")
if args.flat_copy and not args.world:
    parser.error("--flat-copy requires --world")
if args.distant_terrain and not args.required_pack:
    parser.error("--distant-terrain needs --required-pack")
if not 2 <= args.players <= 250 or args.play < 4 or not 0 <= args.pigs <= 256:
    parser.error("players 2–250, play at least four seconds, pigs 0–256")
if (args.rpg_smoke or args.encounter) and not args.rpg:
    parser.error("--rpg-smoke and --encounter require --rpg")
if args.java_players < 0 or args.players + args.java_players > 250:
    parser.error("use at most 250 clients in total")
if args.java_players and (len(set(args.java_protocol)) != len(args.java_protocol) or len(args.java_protocol) > args.java_players):
    parser.error("each requested Java protocol needs at least one viewer and may only be listed once")
if args.java_players and (not args.arrow_wave or args.required_pack or args.encounter):
    parser.error("mixed load needs --arrow-wave and runs without --required-pack or --encounter")
if args.hold_seconds and (
    not args.arrow_wave or args.pigs or args.hold_seconds < 5 or args.hold_seconds + 3 > args.play * 0.6
):
    parser.error("hold at least 5 seconds, allow 3 seconds for checks after the wave, and use no pigs")
if args.world and args.world.resolve() in args.output.resolve().parents:
    parser.error("write reports outside the source world")
cx, cy, cz = args.arena
# Change the floor material. A new solid block at foot height can suffocate a mob.
marker_x, marker_y, marker_z = cx + 3, cy - 1, cz + 4
# Keep the standard 8 by 8 layout and fit larger groups inside the arena walls.
pig_width = max(8, math.ceil(math.sqrt(args.pigs)))

def position(x, y, z):
    return f"{cx+x} {cy+y} {cz+z}"

out = args.output.resolve()
out.parent.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix="sculith-burst-") as tmp:
    root = Path(tmp)
    if args.world:
        if not (args.world / "level.dat").is_file():
            parser.error("--world must point to a stopped playable test world")
        shutil.copytree(args.world.resolve(strict=True), root / "world")
    (root / "plugins").mkdir()
    if args.rpg:
        shutil.copy2(args.rpg, root / "plugins/sculith-rpg.wasm")
    server_cmd = ([str(args.wine.resolve())] if args.wine else []) + [str(args.server.resolve())]
    env = dict(os.environ, RUST_LOG="info", NO_COLOR="1", RUST_BACKTRACE="1", SCULITH_NO_UPDATE="1")
    env["RUST_LOG"] += ",sculith::benchmark=trace"
    if args.trace_spawn_queue:
        env["RUST_LOG"] += ",sculith::bedrock_outgoing=trace"
    subprocess.run(server_cmd + ["--init-settings"], cwd=root, env=env, check=True, stdout=subprocess.DEVNULL, timeout=90)
    changes = {
        ("", "allow_nether"): "false", ("", "allow_end"): "false", ("", "default_gamemode"): '"Survival"',
        ("", "force_gamemode"): "true",
        ("logging", "color"): "false", ("networking.java", "enabled"): "false",
        ("networking.bedrock", "online_mode"): "false", ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): f'"127.0.0.1:{args.port}"', ("networking.bedrock.nethernet","external_ip"): '"127.0.0.1"',
        ("networking.bedrock","view_distance"): "16", ("networking.bedrock","simulation_distance"): "4",
        ("networking.bedrock.compression","threshold"): str(args.threshold),
        ("networking.bedrock.compression","level"): str(args.compression_level),
        ("networking.lan_broadcast","enabled"): "false",
    }
    if args.rpg and (root / "server.properties").is_file():
        changes[("plugins.overrides.sculith-rpg", "allow_unsigned")] = "true"
    if args.empty_flat or args.flat_copy:
        changes[("world", "generator")] = '"flat"'
    java = None
    if args.java_players:
        from mixed_viewers import JavaCohort
        port = free_port()
        changes.update({
            ("networking.java", "enabled"): "true",
            ("networking.java", "address"): f'"127.0.0.1:{port}"',
            ("networking.java", "online_mode"): "false",
            ("networking.java", "encryption"): "false",
            ("networking.java.authentication", "enabled"): "false",
        })
        java = JavaCohort(port, args.java_players, args.arena, args.arrow_wave, args.play, args.java_protocol)
    pack_settings = {}
    pack_test_bytes = 2_304_000
    if args.required_pack:
        fixture = Path(__file__).resolve().parents[2] / "crates/sculith-packs/tests/fixtures"
        shutil.copytree(fixture / "pack", root / "source")
        shutil.copy2(fixture / "textures.json", root / "mapping.json")
        if args.distant_terrain:
            assets = Path(__file__).resolve().parents[2] / "examples/distant-terrain"
            for src in (assets / "pack").rglob("*"):
                if src.is_file() and src.name != "manifest.json":
                    dest = root / "source" / src.relative_to(assets / "pack")
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(src, dest)
            mapping_path = root / "mapping.json"
            mapping = json.loads(mapping_path.read_text())
            mapping["models"].extend(json.loads((assets / "mapping.json").read_text())["models"])
            mapping_path.write_text(json.dumps(mapping))
        (root / "source/credits.bin").write_bytes(hashlib.shake_256(b"Sculith pack burst").digest(pack_test_bytes))
        pack_settings = {"source": '"source"', "mapping": '"mapping.json"', "required": "true"}
    properties = root / "server.properties"
    if properties.is_file() and "config-version=1" in properties.read_text(encoding="utf-8").splitlines():
        changes.update({("resource_pack.shared", key): value for key, value in pack_settings.items()})
        write_engine_settings(properties, changes)
        with properties.open("a", encoding="utf-8") as config:
            config.write("spawn-mobs=false\nspawn-monsters=false\n")
            if java:
                # The two listeners have separate view and simulation settings.
                config.write("java-view-distance=16\njava-simulation-distance=4\n")
        if args.full_pack or args.pigs:
            enable_fixture_modules(root, "all" if args.full_pack else "pigs")
    else:
        if args.full_pack or java or args.empty_flat or args.flat_copy:
            raise RuntimeError("the selected mode requires server.properties with config-version=1")
        # The benchmark also compares older binaries with legacy TOML settings.
        cfg = root / "sculith.toml"
        if not cfg.exists():
            cfg = root / "pumpkin.toml"
        changes[("world", "enable_spawn_chunks")] = "false"
        changes[("networking.rcon", "enabled")] = "false"
        configure(cfg, changes)
        if pack_settings:
            with cfg.open("a") as config:
                config.write("\n[resource_pack.shared]\n")
                for key, value in pack_settings.items():
                    config.write(f"{key}={value}\n")
    log_path = out.with_suffix(".server.log")
    profile = out.with_suffix(".ticks.tsv")
    measure_world = bool(java or args.hold_seconds)
    play_start_ns = None
    if measure_world:
        if profile.exists():
            parser.error(f"use a fresh output path to preserve the previous profile: {profile}")
        env.update(SCULITH_BENCH_TICK_PHASES="1", SCULITH_BENCH_TICK_PHASES_OUTPUT="tick-phases.tsv")
    ticks = BurstTicks()
    started = threading.Event()
    built = threading.Event()
    loaded = threading.Event()
    if measure_world:
        with args.server.open("rb") as binary:
            server_digest = hashlib.file_digest(binary, "sha256").hexdigest()
        with args.client.open("rb") as probe:
            client_digest = hashlib.file_digest(probe, "sha256").hexdigest()
    phase = "setup"
    setup = {"server_content": None, "pig_summon_replies": 0}
    with log_path.open("w") as log:
        server = subprocess.Popen(server_cmd, cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.STDOUT, text=True, errors="replace", bufsize=1)
        def capture():
            for line in server.stdout:
                ticks.record(line)
                log.write(line)
                log.flush()
                if phase == "setup":
                    if "Sculith content: " in line:
                        setup["server_content"] = line.partition("Sculith content: ")[2].strip()
                    elif line.strip() == "Summoned new Pig":
                        setup["pig_summon_replies"] += 1
                if "Started server" in line:
                    started.set()
                if "The time is " in line: loaded.set()
                if "players online" in line:
                    built.set()
        reader = threading.Thread(target=capture,daemon=True)
        reader.start()
        lock = threading.Lock()
        def command(line):
            with lock:
                server.stdin.write(line + "\n")
                server.stdin.flush()
        def wait(event, duration):
            end=time.monotonic()+duration
            while not event.wait(0.1):
                if server.poll() is not None or time.monotonic()>end:
                    raise RuntimeError(f"Server stopped or timed out. See {log_path}")
        fin = threading.Event()
        builder = None
        arrow_wave = None
        arrow_worker = None
        try:
            wait(started,120)
            # Apply this before the preparation client can load the first chunks.
            command("gamerule minecraft:spawn_mobs false")
            builder = subprocess.Popen([str(args.client.resolve()),"-address",f"127.0.0.1:{args.port}","-prepare"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
            with out.with_suffix(".setup.log").open("w") as setup_log:
                for line in builder.stdout:
                    setup_log.write(line)
                    setup_log.flush()
                    if line.startswith("ARENA_BUILDER_READY"):
                        match = re.search(r"threshold=(-?\d+)", line)
                        advertised_threshold = int(match[1]) if match else None
                        break
                else: raise RuntimeError(f"Arena preparation client failed. See {setup_log.name}")
            command("gamemode creative ArenaBuilder")
            if tuple(args.arena) != (0,-59,0):
                command(f"tp ArenaBuilder {position(0,4,0)}")
            command(f"forceload add {cx-16} {cz-16} {cx+16} {cz+16}")
            deadline=time.monotonic()+50
            while not loaded.is_set() and time.monotonic()<deadline:
                command(f"execute if loaded {position(-16,-1,-16)} if loaded {position(16,-1,16)} run time query daytime")
                loaded.wait(0.3)
            if not loaded.is_set():
                raise RuntimeError(f"Test arena chunks did not load. See {log_path}")
            for line in [
                "gamerule minecraft:natural_health_regeneration false", "gamerule minecraft:respawn_radius 0",
                "gamerule minecraft:max_entity_cramming 0", "gamerule minecraft:advance_time false",
                f"fill {position(-16,-1,-16)} {position(16,-1,16)} minecraft:stone",
                f"fill {position(-16,0,-16)} {position(16,4,16)} minecraft:air", f"setworldspawn {position(0,0,0)}",
                f"fill {position(-16,0,-16)} {position(16,0,-16)} minecraft:stone", f"fill {position(-16,0,16)} {position(16,0,16)} minecraft:stone",
                f"fill {position(-16,0,-15)} {position(-16,0,15)} minecraft:stone", f"fill {position(16,0,-15)} {position(16,0,15)} minecraft:stone",
            ]:
                command(line)
            for i in range(args.pigs):
                row, col = divmod(i, pig_width)
                location = position(col - pig_width // 2, 0, row - pig_width // 2)
                command(f"summon minecraft:pig {location} {{PersistenceRequired:1b,Invulnerable:1b}}")
            command("list")
            wait(built,90)
            loaded.clear()
            command(f"execute if block {position(0,-1,0)} minecraft:stone if block {position(0,0,0)} minecraft:air if block {position(-16,0,-16)} minecraft:stone if block {position(16,0,16)} minecraft:stone run time query daytime")
            wait(loaded, 20)
            if args.distant_terrain:
                # Visit a 2x2 patch in each LOD band before the simultaneous login.
                # Build all three with ordinary chunks, then let the preparation client leave.
                for offset in (23, 34, 50):
                    chunk_x = cx // 16 + offset
                    chunk_z = cz // 16
                    x, z = chunk_x * 16, chunk_z * 16
                    loaded.clear()
                    command(f"tp ArenaBuilder {x+8} {cy+8} {z+8}")
                    deadline = time.monotonic() + 60
                    while not loaded.is_set() and time.monotonic() < deadline:
                        command(f"execute if loaded {x} {cy} {z} if loaded {x+31} {cy} {z+31} run time query daytime")
                        loaded.wait(0.3)
                    if not loaded.is_set():
                        raise RuntimeError(f"Distant terrain at {x}/{z} did not load")
                command("save-all flush")
                built.clear()
                command("list")
                wait(built, 90)
            builder.stdin.close()
            builder.wait(timeout=15)
            if args.terrain_smoke:
                with subprocess.Popen([str(args.client.resolve()), "-address", f"127.0.0.1:{args.port}", "-terrain-smoke"],
                                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) as travel:
                    with out.with_suffix(".travel.log").open("w") as trace:
                        for line in travel.stdout:
                            trace.write(line)
                            trace.flush()
                            if line.startswith("TERRAIN_TELEPORT "):
                                _, chunk_x, chunk_z = line.split()
                                command(f"tp TerrainProbe {int(chunk_x)*16+0.5} {cy} {int(chunk_z)*16+0.5}")
                    if travel.wait():
                        raise RuntimeError(f"Bedrock terrain travel failed. See {out.with_suffix('.travel.log')}")
            if args.rpg_smoke:
                check = subprocess.Popen([str(args.client.resolve()),"-address",f"127.0.0.1:{args.port}","-rpg-smoke"],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
                try:
                    with out.with_suffix(".rpg.log").open("w") as check_log:
                        for line in check.stdout:
                            check_log.write(line)
                            check_log.flush()
                            if line.startswith("RPG_AWARD"):
                                command("gamerule minecraft:natural_health_regeneration false")
                                command("experience add RpgProbe 105 points")
                                command("damage RpgProbe 6")
                                built.clear()
                                command("list")
                                wait(built,5)
                                check.stdin.write("applied\n")
                                check.stdin.flush()
                    if check.wait(timeout=10):
                        raise RuntimeError(f"RPG check failed. See {out.with_suffix('.rpg.log')}")
                finally:
                    if check.poll() is None: check.kill();check.wait()
            if args.arrow_wave:
                arrow_wave = ArrowWave(args.arrow_wave, args.arena, command, server, log_path, fin)
                arrow_wave.stage()
            if java:
                java.join()
            time.sleep(1)
            phase = "join"
            wave_flags = ["-arrow-wave", str(args.arrow_wave)] if args.arrow_wave else []
            if not args.rpg:
                wave_flags.append("-movement-only")
            client=subprocess.Popen([str(args.client.resolve()),"-address",f"127.0.0.1:{args.port}","-players",str(args.players),
                "-marker-x",str(marker_x),"-marker-y",str(marker_y),"-marker-z",str(marker_z),
                "-output",str(out),"-play",f"{args.play}s"] + wave_flags + (["-encounter"] if args.encounter else []),stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
            counters = {}
            try:
                with out.with_suffix(".clients.log").open("w") as client_log:
                    for line in client.stdout:
                        observed = time.monotonic_ns()
                        client_log.write(line)
                        client_log.flush()
                        if line.strip() == "JOIN" or line.startswith("PLAY ") or line.strip() == "FINISHED":
                            marker = line.split()[0]
                            ticks.mark(marker, observed)
                            if marker == "PLAY":
                                play_start_ns = int(line.split()[1])
                                if java:
                                    java.start(play_start_ns)
                            counters[marker] = host_counters(server.pid, client.pid)
                        if line.startswith("PLAY "):
                            phase="play"
                            if arrow_wave:
                                arrow_worker = threading.Thread(
                                    target=arrow_wave.run,
                                    args=(args.play, args.players + args.java_players, args.hold_seconds),
                                )
                                arrow_worker.start()
                        if arrow_wave and line.strip() == "FINISHED":
                            fin.set()
                        if line.startswith("MARK "):
                            wave=int(line.split()[1])
                            command(f"setblock {marker_x + wave} {marker_y} {marker_z} minecraft:gold_block")
                            if args.encounter and wave==1:
                                command("experience add @a 105 points")
                                command("execute as @a run damage @s 4")
                result=client.wait(timeout=10)
            finally:
                if client.poll() is None: client.kill(); client.wait()
                fin.set()
                if java:
                    java.close()
                if arrow_worker:
                    arrow_worker.join()
            if not out.exists():
                raise RuntimeError(f"No client report. See {out.with_suffix('.clients.log')}")
            report=json.loads(out.read_text())
            report.update(ticks.report())
            report.update(view_chunks=16,simulation_chunks=4,pigs_requested=args.pigs,
                compression_threshold=args.threshold,execution="Windows x64 under Wine" if args.wine else "native",
                motion_budget_ms=150,tick_budget_ms=50)
            report["advertised_compression_threshold"] = advertised_threshold
            report["compression_level"] = args.compression_level
            cpu_max=Path("/sys/fs/cgroup/cpu.max")
            if os.name == "posix" and cpu_max.is_file(): report["cohost_cpu_max"]=cpu_max.read_text().strip()
            if hasattr(os, "sched_getaffinity"):
                report["cohost_cpu_affinity"] = sorted(os.sched_getaffinity(0))
            report["clients_and_server_on_same_host"]=True
            report["world_preparation"] = "fresh flat" if args.empty_flat else "flat copy" if args.flat_copy else "copy"
            report["rpg_loaded"] = bool(args.rpg)
            report["play_start_unix_ns"] = play_start_ns
            report["shared_players"] = args.players + args.java_players
            report["arena_centre"] = [cx, cy, cz]
            report["marker_y"] = marker_y
            report.update(setup)
            report["input_hz"]=20
            report["online_authentication"]=False
            report["rpg_encounter_enabled"]=args.encounter
            report["resource_pack_required"] = args.required_pack
            if args.required_pack:
                report["incompressible_pack_test_bytes"] = pack_test_bytes
            report["host_intervals"] = {
                label: host_interval(counters[start], counters[end])
                for label, start, end in (("join", "JOIN", "PLAY"), ("play", "PLAY", "FINISHED"))
                if start in counters and end in counters
            }
            report["peak_rss_mib"] = {
                role: max(values[f"{role}_peak_rss_mib"] for values in counters.values() if f"{role}_peak_rss_mib" in values)
                for role in ("server", "client") if any(f"{role}_peak_rss_mib" in values for values in counters.values())
            }
            report["checks"]={
                "compression_threshold_negotiated": advertised_threshold == min(args.threshold, 65535),
                "everyone_spawned_and_alive": report["spawned"]==args.players==report["survived"],
                "everyone_saw_a_measured_peer": report["viewers_with_matched_peer"]==args.players,
                "everyone_granted_radius_16": report["clients_granted_radius_16"]==args.players,
                "everyone_had_peer_skin_before_spawn": report["known_peer_before_actor_spawn"]==args.players,
                "every_client_sent_at_least_95_percent_of_inputs": report["minimum_input_rate_percent"]>=95,
                "every_viewer_matched_at_least_95_percent_of_peer_inputs": report.get("minimum_matched_peer_inputs_percent",0)>=95,
                "no_viewer_motion_gap_above_250_ms": report["per_viewer_max_motion_gap"].get("max_ms",float("inf"))<=250,
                "everyone_saw_three_world_edits": report["viewers_receiving_three_markers"]==args.players,
                "pig_summons_confirmed": setup["pig_summon_replies"] == args.pigs,
                "expected_pig_viewers": report["viewers_receiving_pigs"] == (args.players if args.pigs else 0),
                CADENCE_CHECK: within_tick_budget(report["tick_phases"]),
                "remote_motion_p95_within_150_ms_for_every_viewer": report["per_viewer_motion_p95"].get("max_ms",float("inf"))<=150,
                "world_edits_p95_within_150_ms": report["world_block_to_visible_update"].get("p95_ms",float("inf"))<=150,
            }
            if args.rpg:
                report["checks"]["everyone_received_rpg_reply"] = report["rpg_replies"] == args.players
            if args.encounter:
                report["checks"]["everyone_healed"]=report["rpg_heal_feedback"]["samples"]==args.players
                report["checks"]["rpg_heal_p95_within_150_ms"]=report["rpg_heal_feedback"].get("p95_ms",float("inf"))<=150
            if args.required_pack:
                report["checks"]["everyone_received_the_same_full_pack"] = (
                    list(report["resource_pack_copies_by_sha256"].values()) == [args.players]
                    and report["resource_pack_bytes_received"] >= args.players * pack_test_bytes
                )
            terrain_checks = {}
            if args.distant_terrain:
                terrain_checks = {
                    "every_viewer_received_distant_terrain": report.get("viewers_receiving_lod_tiles", 0) == args.players,
                    "lod_actor_order_and_budget": (
                        report.get("lod_invalid_sequences", -1) == 0
                        and 0 < report.get("lod_peak_per_viewer", 0) <= 32
                    ),
                }
                # Only the previsited, freshly generated flat arena guarantees
                # homogeneous 2x2 footprints that can merge into 32-block tiles.
                if args.empty_flat:
                    terrain_checks["each_viewer_received_three_terrain_scales"] = (
                        report.get("viewers_receiving_all_lod_scales") == args.players
                    )
                report["checks"].update(terrain_checks)
            if coverage := report.get("initial_terrain_coverage"):
                report["checks"]["initial_view_delivered_during_workload"] = coverage["viewers_receiving_every_position"] == args.players
            wave_verified = True
            if arrow_wave:
                wave_verified = arrow_wave.verify()
                report["arrow_wave"] = arrow_wave.report
                report["checks"]["arrow_wave_verified_during_play"] = wave_verified
                receipts = report.get("arrow_receipts", {})
                report["checks"]["everyone_received_identical_child_arrows"] = (
                    receipts.get("expected_per_viewer") == args.arrow_wave
                    and receipts.get("complete_viewers") == args.players
                    and receipts.get("identical_ids") is True
                    and all(receipts.get(key) == 0 for key in ("zero_ids", "duplicates", "overflow"))
                    and len(set(receipts.get("common_runtime_ids", []))) == args.arrow_wave
                )
                report["checks"]["arrow_wave_world_tick_within_50_ms"] = (
                    wave_verified and arrow_wave.report["world_tick_ns"] <= 50_000_000
                )
            if java:
                peers = java.report(report.get("arrow_receipts", {}), play_start_ns)
                report["java"] = peers
                report["checks"]["everyone_java_connected_and_moving"] = peers["complete"] and peers["moving"]
                report["checks"]["everyone_matched_cross_edition_arrows"] = peers["ids_match_bedrock"]
            if measure_world:
                if wave_verified and server.poll() is None:
                    report["world_tail_observed"] = ticks.wait_for_world_tail(arrow_wave.report["world"])
                stop_server(server)
                reader.join(timeout=10)
                report["server_sha256"] = server_digest
                report["client_sha256"] = client_digest
                report["hold_seconds"] = args.hold_seconds
                report["source_kind"] = "fresh" if args.empty_flat else "copy"
                try:
                    if server.returncode != 0 or not wave_verified or play_start_ns is None:
                        raise ValueError("server shutdown, command wave or start marker incomplete")
                    shutil.copyfile(root / "tick-phases.tsv", profile)
                    report["ticks_sha256"] = hashlib.sha256(profile.read_bytes()).hexdigest()
                    windows = world_report(
                        profile, report["arrow_wave"], play_start_ns, args.play,
                        report["shared_players"], args.hold_seconds,
                    )
                    report["shared_world"] = windows
                    report["checks"]["shared_world_tps_and_p95"] = all(v["passed"] for v in windows.values())
                except (ValueError, OSError, KeyError) as exc:
                    report["shared_world_error"] = str(exc)
                    report["checks"]["shared_world_tps_and_p95"] = None
            report["all_budgets_met"]=all(report["checks"].values())
            out.write_text(json.dumps(report,indent=2)+"\n")
            print(json.dumps({k:v for k,v in report.items() if k not in ("tick_windows","client_errors","arrow_receipts","java")},ensure_ascii=False), flush=True)
            functional_checks = [value for key, value in report["checks"].items()
                                 if key.startswith("everyone_") or key == "compression_threshold_negotiated"]
            functional_checks.extend(terrain_checks.values())
            if result or not wave_verified or not all(functional_checks) or "shared_world_error" in report:
                raise SystemExit(1)
            if args.require_budgets and not report["all_budgets_met"]:
                if report["checks"][CADENCE_CHECK] is None:
                    raise SystemExit(f"Incomplete server cadence {report['tick_phases']}")
                raise SystemExit(2)
        finally:
            fin.set()
            if java:
                java.close()
            if builder is not None and builder.poll() is None:
                builder.kill()
                builder.wait()
            stop_server(server)
            reader.join(timeout=10)
