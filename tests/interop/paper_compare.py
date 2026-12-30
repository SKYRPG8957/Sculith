"""Compare a full-pack server and a pinned Paper build with the same Java 779 clients.

Linux only. The clients and both game listeners are confined to IPv4 loopback.
See java_motion/README.md for what each clock does and does not measure.
"""

import argparse
import csv
import hashlib
import json
import os
import re
import select
import shutil
import statistics
import subprocess
import tempfile
import threading
import time
import zipfile
from contextlib import contextmanager
from itertools import islice
from pathlib import Path

from java_native import setup
from prepare_flat import command, wait
from shared_resources import ROOT, free_port
from world_ticks import SECOND, WorldTick, measure, read_world

PROBE = Path(__file__).resolve().with_name("java_motion")
PAPER_VERSION = "26.4.1-94"
PAPER_SHA256 = "63ed116cc87ad2741044ee235b12f1bbcceddbf5699dfbfda6b528e2acf64010"
PAPER_URL = f"https://fill-data.papermc.io/v1/objects/{PAPER_SHA256}/paper-{PAPER_VERSION}.jar"
MOJANG_SHA256 = "ca9ff6a1b27e603d4abb3660eb00884019675471f8cfe99a4f4659d2c79ffa96"
MOJANG_URL = "https://piston-data.mojang.com/v1/objects/20079a472e74225dc17f924ae69eb7710b372f58/server.jar"
WORLD_SETTINGS = {"view": 4, "simulation": 4, "compression": 256, "protocol": 779}
USER_AGENT = "Sculith-interop/0.2.6 (https://github.com/SKYRPG8957/Sculith)"


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def save(path, value):
    path.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def fetch(path, url, expected):
    if not path.is_file():
        path.parent.mkdir(exist_ok=True, parents=True)
        temporary = path.with_suffix(".part")
        subprocess.run(
            [
                "curl",
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--retry",
                "2",
                "--max-time",
                "120",
                "--max-filesize",
                "134217728",
                "--user-agent",
                USER_AGENT,
                "--output",
                temporary,
                url,
            ],
            check=True,
        )
        if digest(temporary) != expected:
            raise ValueError(f"unexpected digest for {path.name}")
        temporary.replace(path)
    elif digest(path) != expected:
        raise ValueError(f"unexpected cached {path.name}")


def prepare(root, cache):
    cache.mkdir(exist_ok=True, parents=True)
    jar = cache / "paper.jar"
    original = cache / "mojang_26.4.1.jar"
    fetch(jar, PAPER_URL, PAPER_SHA256)
    fetch(original, MOJANG_URL, MOJANG_SHA256)
    (root / "cache").mkdir()
    (root / "paper.jar").symlink_to(jar)
    (root / "cache" / original.name).symlink_to(original)
    subprocess.run(
        ["java", "-Dpaperclip.patchonly=true", "-jar", "paper.jar"], cwd=root, check=True, timeout=180
    )
    cp = os.pathsep.join(str(p) for p in sorted((root / "libraries").rglob("*.jar")))
    classes = root / "classes"
    classes.mkdir()
    subprocess.run(
        ["javac", "-proc:none", "-cp", cp, "-d", classes, PROBE / "TickTrace.java"], check=True, timeout=60
    )
    with zipfile.ZipFile(root / "TickTrace.jar", "w") as dest:
        dest.write(PROBE / "plugin.yml", "plugin.yml")
        for path in classes.rglob("*.class"):
            dest.write(path, path.relative_to(classes))
    subprocess.run(
        ["go", "build", "-trimpath", "-o", root / "client", "main.go"], cwd=PROBE, check=True, timeout=120
    )


def paper(root, shared, port, cpus):
    for name in ("cache", "versions", "libraries", "paper.jar"):
        (root / name).symlink_to(shared / name, target_is_directory=name != "paper.jar")
    (root / "eula.txt").write_text("eula=true\n")
    (root / "plugins/bStats").mkdir(parents=True)
    (root / "plugins/bStats/config.yml").write_text("enabled: false\n")
    (root / "config").mkdir()
    # 26.4.1 reads these dimension switches from Paper's global config.
    (root / "config/paper-global.yml").write_text(
        "_version: 32\nmisc:\n  enable-nether: false\n  enable-end: false\n  connection-throttle: -1\n"
        "spark:\n  enabled: false\nupdate-checker:\n  enabled: false\n"
    )
    shutil.copyfile(shared / "TickTrace.jar", root / "plugins/TickTrace.jar")
    path = ROOT / "assets/datapack/data/minecraft/worldgen/flat_level_generator_preset/classic_flat.json"
    flat = json.loads(path.read_bytes())["settings"]
    flat["structure_overrides"] = []
    settings = {
        "level-name": "world",
        "level-seed": 0,
        "level-type": r"minecraft\:flat",
        "generator-settings": json.dumps(flat, separators=(",", ":")),
        "difficulty": "peaceful",
        "gamemode": "creative",
        "force-gamemode": "true",
        "server-port": port,
        "server-ip": "127.0.0.1",
        "max-players": 120,
        "white-list": "false",
        "enforce-whitelist": "false",
        "online-mode": "false",
        "enforce-secure-profile": "false",
        "network-compression-threshold": WORLD_SETTINGS["compression"],
        "spawn-protection": 0,
        "allow-flight": "false",
        "pause-when-empty-seconds": -1,
        "generate-structures": "false",
        "view-distance": WORLD_SETTINGS["view"],
        "simulation-distance": WORLD_SETTINGS["simulation"],
        "spawn-monsters": "false",
        "spawn-animals": "false",
        "enable-query": "false",
        "enable-rcon": "false",
        "max-tick-time": 120000,
    }
    (root / "server.properties").write_text("".join(f"{k}={v}\n" for k, v in settings.items()))
    return [
        "java",
        "-Dterminal.ansi=false",
        "-Dterminal.jline=false",
        f"-XX:ActiveProcessorCount={cpus}",
        "-Xms256m",
        "-Xmx1700m",
        "-jar",
        "paper.jar",
        "--nogui",
    ]


def sculith(root, port, binary):
    java = "networking.java"
    setup(
        root,
        port,
        {
            ("", "default_gamemode"): '"Creative"',
            ("", "force_gamemode"): "true",
            (java, "max_players"): "120",
            (java, "view_distance"): str(WORLD_SETTINGS["view"]),
            (java, "simulation_distance"): str(WORLD_SETTINGS["simulation"]),
            (java + ".compression", "enabled"): "true",
            (java + ".compression", "threshold"): str(WORLD_SETTINGS["compression"]),
            ("networking.lan_broadcast", "enabled"): "false",
            ("logging", "color"): "false",
            ("world", "generate_structures"): "false",
        },
    )
    with (root / "server.properties").open("a") as out:
        out.write("difficulty=peaceful\nlevel-seed=0\nspawn-protection=0\ngenerate-structures=false\n")
    return [str(binary)]


def prepare_world(server, log):
    for line in (
        "gamerule minecraft:spawn_mobs false",
        "gamerule minecraft:advance_time false",
        "gamerule minecraft:advance_weather false",
        "time set day",
        "forceload add -32 -32 47 47",
        "setworldspawn 8 101 8",
    ):
        command(server, line)
    # Tickets do not make the nine playfield columns immediately available.
    start = log.stat().st_size
    for _ in range(60):
        command(server, "fill -5 100 -5 21 100 21 minecraft:stone")
        try:
            wait(server, log, "Successfully filled 729", start, seconds=1)
            break
        except RuntimeError:
            if server.poll() is not None:
                raise
    else:
        raise RuntimeError("incomplete playfield")
    start = log.stat().st_size
    command(server, "save-all flush")
    wait(server, log, "Saved the game", start, seconds=75)


def ticks(root, engine):
    if engine not in ("sculith", "paper"):
        raise ValueError("unknown tick trace")
    if engine == "sculith":
        path = root / "tick-phases.tsv"
        with path.open() as data:
            worlds = {line.split("\t")[1] for line in data if line.startswith("world\t")}
        if len(worlds) != 1:
            raise ValueError("expected one shared world")
        return read_world(path, worlds.pop())
    result = []
    with (root / "paper-tick-trace.tsv").open() as data:
        meta = next(data, "").strip().split("\t")
        if len(meta) != 4 or meta[0] != "recorded" or meta[2:] != ["dropped", "0"]:
            raise ValueError("invalid or incomplete Paper tick trace")
        for line in data:
            number, start, end, players, work = map(int, line.split("\t"))
            if work <= 0 or end <= start:
                raise ValueError("invalid Paper tick")
            # Paper's duration includes work before the first event listener.
            result.append(WorldTick(number, end - work, end, players, 0, False))
        if not result or int(meta[1]) != len(result):
            raise ValueError("Paper tick count mismatch")
    return result


def process_usage(pid):
    root = Path("/proc") / str(pid)
    fields = (root / "stat").read_text().rsplit(")", 1)[1].split()
    cpu = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    rss = re.search(r"^VmRSS:\s+(\d+)", (root / "status").read_text(), re.MULTILINE)
    if rss is None:
        raise RuntimeError("server process did not survive the measurement")
    return cpu, int(rss[1]) / 1024


def host_usage():
    with Path("/proc/stat").open() as fp:
        stolen = {
            int(row[0][3:]): int(row[8])
            for line in fp
            if (row := line.split()) and re.fullmatch(r"cpu[0-9]+", row[0])
        }
    stat = Path("/sys/fs/cgroup/cpu.stat")
    if not stat.exists():
        return stolen, None
    counters = dict(row.split() for row in stat.read_text().splitlines())
    return stolen, int(counters["throttled_usec"]) if "throttled_usec" in counters else None


@contextmanager
def running(command_line, root, env, destination, cpus, *, server=False):
    args = ["taskset", "-c", ",".join(map(str, cpus)), *command_line]
    with (
        destination.open("wb") as log,
        subprocess.Popen(
            args,
            cwd=root,
            stdin=subprocess.PIPE,
            stdout=log if server else subprocess.PIPE,
            stderr=subprocess.STDOUT if server else log,
            bufsize=1 if server else 0,
            text=server,
            env=env,
        ) as process,
    ):
        try:
            yield process
        finally:
            if process.poll() is None:
                try:
                    process.stdin.write("stop\n" if server else b"quit\n")
                    process.stdin.flush()
                    process.wait(timeout=90 if server else 10)
                except (BrokenPipeError, subprocess.TimeoutExpired):
                    process.kill()
                    process.wait(timeout=10)
    if process.returncode:
        raise RuntimeError(f"{destination.name} exit code {process.returncode}")


def event(client, output, expected, timeout):
    if not select.select([client.stdout], [], [], timeout)[0]:
        raise TimeoutError(f"no {expected} within {timeout} seconds")
    raw = client.stdout.readline(1 << 20)
    if not raw or not raw.endswith(b"\n"):
        raise RuntimeError(f"missing or oversized {expected} record")
    output.write(raw)
    output.flush()
    row = json.loads(raw)
    if row.get("event") == "error":
        raise RuntimeError(str(row.get("error"))[:400])
    if row.get("event") != expected:
        raise ValueError(f"wanted {expected}, got {row.get('event')}")
    return row


def validate(observer, players, seconds, start, end):
    planned = players * seconds * 20
    peers = players - 1
    pairs = peers * players
    if (
        observer["protocol"] != WORLD_SETTINGS["protocol"]
        or observer["players"] != players
        or observer["seconds"] != seconds
        or len(observer["clients"]) != players
        or observer["start_ns"] != start
        or observer["end_ns"] != end
        or not 0 <= end - start - seconds * SECOND < SECOND // 20
    ):
        raise ValueError("client interval or protocol mismatch")
    if (
        observer["sent"] != planned
        or observer["send_late_ms"]["n"] != planned
        or observer["send_late_ms"]["max"] >= 50
    ):
        raise ValueError("missed input deadline")
    if observer["min_per_pair"] < 2 or observer["gap_ms"]["n"] != observer["matched"] - pairs:
        raise ValueError("no complete movement interval for every pair")
    if (
        not observer["valid"]
        or observer["matched_pairs"] != pairs
        or observer["final_pairs"] != pairs
        or observer["expected"] != planned * peers
        or observer["matched"] != observer["latency_ms"]["n"]
        or observer["matched"] != sum(r["matched"] for r in observer["clients"])
        or not 0 < observer["matched"] <= observer["expected"]
        or observer["coverage"] != observer["matched"] / observer["expected"]
    ):
        raise ValueError("incomplete peer observations")
    if len({c["entity"] for c in observer["clients"]}) != players:
        raise ValueError("duplicate observer entity")
    for i, row in enumerate(observer["clients"]):
        if (
            not row["valid"]
            or row["name"] != f"Probe{i:03d}"
            or row["matched_peers"] != peers
            or not 2 <= row["min_per_peer"] <= row["matched"] <= peers * 20 * seconds
            or row["initial_peers"] != peers
            or row["final_peers"] != peers
            or row["login_view"] != WORLD_SETTINGS["view"]
            or row["login_simulation"] != WORLD_SETTINGS["simulation"]
            or row["login_gamemode"] != 1
            or row["corrections"]
            or row["matched"] != row["changed"]
            or row["out_of_order"]
            or row["unmatched"]
            or row["peer_replacements"]
        ):
            raise ValueError("client roster, gamemode, or movement mismatch")


def play(server, client, receipts, players, seconds, cpus):
    joined = event(client, receipts, "joined", 180)
    if joined["players"] != players or len(joined["commands"]) != players:
        raise ValueError("wrong number of clients")
    for i, line in enumerate(joined["commands"]):
        if not re.fullmatch(rf"tp Probe{i:03d} \d+\.\d\d 101 \d+\.\d\d", line):
            raise ValueError("bad placement command")
        command(server, line)
    ready = event(client, receipts, "ready", 135)
    if (
        ready["players"] != players
        or ready["peers_each"] != players - 1
        or ready["protocol"] != WORLD_SETTINGS["protocol"]
        or ready["compression"] != WORLD_SETTINGS["compression"]
    ):
        raise ValueError("roster or compression mismatch")
    time.sleep(4)
    stop = threading.Event()
    cpu, rss = process_usage(server.pid)
    samples = [rss]

    def sample():
        while not stop.wait(0.25):
            try:
                samples.append(process_usage(server.pid)[1])
            except (OSError, IndexError, RuntimeError):
                return

    monitor = threading.Thread(target=sample, daemon=True)
    monitor.start()
    try:
        before, throttle = host_usage()
        bot_cpu, _ = process_usage(client.pid)
        begin = time.monotonic()
        client.stdin.write(b"start\n")
        start = event(client, receipts, "started", 15)
        finish = event(client, receipts, "finished", seconds + 45)
        elapsed = time.monotonic() - begin
        final_cpu, final_rss = process_usage(server.pid)
        bot_end, _ = process_usage(client.pid)
        after, throttle_end = host_usage()
    finally:
        stop.set()
        monitor.join(2)
    data = event(client, receipts, "result", 20)
    if (
        start["players"] != players
        or start["seconds"] != seconds
        or start["start_ns"] != finish["start_ns"]
        or data["sent"] != finish["sent"]
    ):
        raise ValueError("inconsistent input timestamps or count")
    validate(data, players, seconds, start["start_ns"], finish["end_ns"])
    return {
        "server_cores": (final_cpu - cpu) / elapsed,
        "server_peak_rss_mib": max(final_rss, *samples),
        "client_cores": (bot_end - bot_cpu) / elapsed,
        "host_span_s": elapsed,
        "terrain": [ready["chunks_min"], ready["chunks_max"]],
        "vm_steal_ms": [(after[i] - before[i]) * 1000 / os.sysconf("SC_CLK_TCK") for i in cpus],
        "host_throttled_ms": None if throttle is None else (throttle_end - throttle) / 1000,
        "start_ns": data["start_ns"],
        "end_ns": data["end_ns"],
        "movement_packets": data["movement_packets"],
        "packets": data["packets"],
        "frame_body_bytes": data["frame_body_bytes"],
        "sent": data["sent"],
        "matched": data["matched"],
        "expected": data["expected"],
        "coverage": data["coverage"],
        "matched_pairs": data["matched_pairs"],
        "final_pairs": data["final_pairs"],
        "min_per_pair": data["min_per_pair"],
        "send_late_ms": data["send_late_ms"],
        "delivery_ms": data["latency_ms"],
        "receipt_gap_ms": data["gap_ms"],
    }


def trial(engine, root, shared, binary, destination, players, seconds, server_cpus, client_cpus):
    port = free_port()
    env = {"PATH": os.environ["PATH"], "LANG": "C.UTF-8", "HOME": str(root), "TMPDIR": str(root)}
    log = destination / "server.log"
    is_paper = engine == "paper"
    if is_paper:
        line = paper(root, shared, port, len(server_cpus))
    else:
        line = sculith(root, port, binary)
        env.update(
            SCULITH_NO_UPDATE="1",
            NO_COLOR="1",
            RUST_LOG="info",
            SCULITH_BENCH_TICK_PHASES="1",
            SCULITH_BENCH_TICK_PHASES_OUTPUT="tick-phases.tsv",
        )
    with running(line, root, env, log, server_cpus, server=True) as game:
        wait(game, log, "Done (" if is_paper else "Server is now running", seconds=240)
        if is_paper:
            wait(game, log, "TickTrace active in one world", seconds=2)
            wait(game, log, "Paper version 26.4.1-94", seconds=2)
        prepare_world(game, log)
        client = [
            shared / "client",
            "-port",
            str(port),
            "-players",
            str(players),
            "-seconds",
            str(seconds),
            "-join-ms",
            "150",
        ]
        with (
            running(
                client,
                root,
                {"PATH": os.environ["PATH"], "GOMAXPROCS": str(len(client_cpus))},
                destination / "client.log",
                client_cpus,
            ) as bot,
            (destination / "events.jsonl").open("wb") as receipts,
        ):
            metrics = play(game, bot, receipts, players, seconds, server_cpus + client_cpus)
    rows = ticks(root, engine)
    start = metrics["start_ns"]
    world = measure(rows, start, seconds, players)
    selected = [row for row in rows if start <= row.end_ns < start + seconds * SECOND]
    clock = destination / "ticks.csv"
    with clock.open("w", newline="") as fp:
        data = csv.writer(fp)
        data.writerow(["tick", "players", "completed_offset_ns", "body_ns", "movement_ns", "work_ns"])
        for row in selected:
            data.writerow(
                [row.number, row.players, row.end_ns - start, row.body_ns, row.movement_ns, row.work_ns]
            )
    return dict(
        metrics,
        valid=True,
        world=world,
        ticks_sha256=digest(clock),
        events_sha256=digest(destination / "events.jsonl"),
        work_mean_ms=statistics.mean(row.work_ns for row in selected) / 1e6,
    )


def emit(name, record):
    print(name, json.dumps(record, separators=(",", ":"), allow_nan=False), flush=True)


def summarize(results):
    pairs = []
    for number, (a, b) in enumerate(zip(results[::2], results[1::2], strict=True), 1):
        expected = ("sculith", "paper") if number % 2 else ("paper", "sculith")
        if a["round"] != number or b["round"] != number or (a["server"], b["server"]) != expected:
            raise ValueError("unpaired Java trials")
        if a["valid"] and b["valid"]:
            pairs.append(a["round"])
    return {
        "attempted_pairs": len(results) // 2,
        "valid_pairs": pairs,
        "repeated": len(pairs) >= 3 and len(pairs) * 2 == len(results),
    }


def compare(args):
    revision = subprocess.check_output([args.binary, "--build-revision"], text=True).strip()
    if not re.fullmatch("[0-9a-f]{40}", revision):
        raise ValueError("build with an exact source revision")
    # Use separate CPU sets for the input clock and the game server.
    cpus = sorted(os.sched_getaffinity(0))
    if len(cpus) < 2:
        raise RuntimeError("need distinct server and observer CPUs")
    split = max(1, len(cpus) // 2)
    server_cpus, client_cpus = cpus[:-split], cpus[-split:]
    results = []
    with tempfile.TemporaryDirectory(prefix="paper-trials-") as folder:
        shared = Path(folder)
        prepare(shared, args.cache)
        source = {
            **WORLD_SETTINGS,
            "revision": revision,
            "server_cpus": server_cpus,
            "client_cpus": client_cpus,
            "sculith_sha256": digest(args.binary),
            "paper_sha256": PAPER_SHA256,
            "paper_version": PAPER_VERSION,
            "client_sha256": digest(shared / "client"),
            "pack_sha256": digest(ROOT / "packs/sculith-vanilla/sculith-vanilla.scpack"),
            "mojang_sha256": MOJANG_SHA256,
            "trace_source_sha256": digest(PROBE / "TickTrace.java"),
            "observer_source_sha256": digest(PROBE / "main.go"),
            "controller_sha256": digest(Path(__file__)),
            "go_version": subprocess.check_output(["go", "version"], text=True).strip(),
            "java_version": subprocess.check_output(["java", "--version"], text=True).splitlines()[0],
            "players": args.players,
            "seconds": args.seconds,
        }
        save(args.output / "settings.json", source)
        emit("JAVA_COMPARE", source)
        for number in range(1, args.rounds + 1):
            order = ("sculith", "paper") if number % 2 else ("paper", "sculith")
            for pos, engine in enumerate(order, 1):
                name = f"{number:02}-{engine}"
                destination = args.output / name
                destination.mkdir()
                row = {"round": number, "order": pos, "server": engine, "revision": revision}
                emit("JAVA_START", row)
                try:
                    with tempfile.TemporaryDirectory(prefix=name + "-", dir=shared) as root:
                        row.update(
                            trial(
                                engine,
                                Path(root),
                                shared,
                                args.binary,
                                destination,
                                args.players,
                                args.seconds,
                                server_cpus,
                                client_cpus,
                            )
                        )
                except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as exc:
                    row.update(valid=False, error=str(exc)[:400])
                save(destination / "result.json", row)
                emit("JAVA_TRIAL", row)
                if row["valid"] and args.print_ticks:
                    # Keep each Actions log line short enough to verify the full CSV independently.
                    with (destination / "ticks.csv").open(newline="") as clock:
                        records = csv.reader(clock)
                        header = next(records)
                        while batch := list(islice(records, 100)):
                            emit(
                                "JAVA_TICKS",
                                {
                                    "round": number,
                                    "server": engine,
                                    "header": header,
                                    "rows": [list(map(int, fields)) for fields in batch],
                                },
                            )
                results.append(row)
    summary = summarize(results)
    save(args.output / "summary.json", summary)
    emit("JAVA_SUMMARY", summary)
    return 0 if len(summary["valid_pairs"]) == args.rounds else 2


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("--output", type=Path, required=True)
    cli.add_argument("--cache", type=Path, required=True, help="verified server JAR downloads")
    cli.add_argument("--players", type=int, default=100)
    cli.add_argument("--seconds", type=int, default=60)
    cli.add_argument("--rounds", type=int, default=3)
    cli.add_argument("--print-ticks", action="store_true", help="also write measured tick data to stdout")
    cli.add_argument(
        "--accept-minecraft-eula",
        action="store_true",
        help="accept the Minecraft EULA at https://www.minecraft.net/eula",
    )
    args = cli.parse_args()
    if not args.accept_minecraft_eula:
        cli.error("the Minecraft EULA is required to run Paper")
    if not (2 <= args.players <= 100 and 6 <= args.seconds <= 180 and 1 <= args.rounds <= 5):
        cli.error("expected 2..100 players, 6..180 seconds and 1..5 rounds")
    args.output = args.output.resolve()
    args.output.mkdir(parents=True)
    args.binary = args.binary.resolve(strict=True)
    args.cache = args.cache.resolve()
    return compare(args)


if __name__ == "__main__":
    raise SystemExit(main())
