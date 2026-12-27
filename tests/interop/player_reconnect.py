"""Exercise the same-UUID logout guard through Java 26.3/26.4/26.4.1 and Bedrock 2225 or 2259.

Build the server and plugin in one `cargo build --locked -p sculith
-p sculith-interop-connections` invocation, using the release profile for both
if desired. Build the probe with `go build -o PATH .` from tests/interop/bedrock.
Pass the resulting server revision and both SHA-256 digests. The test generates
two flat Overworld roots or copies the flat world supplied with --world.
Use --external-arena to place the same-dimension destination outside the main
storage root through its normal named-world entry.
"""

import argparse
from contextlib import ExitStack, closing
import hashlib
from itertools import count
import json
import os
from pathlib import Path
import re
import select
import shutil
import socket
import subprocess
import tempfile
import time
from uuid import UUID

from java_profiles import PROFILES
from pick_events import PickJava
from shared_resources import free_port, stop_server, write_engine_settings
from teleport_chunks import confirm_position


JAVA_NAME, BEDROCK_NAME = "HandoffJava", "HandoffBedrock"
BEDROCK_UUID = UUID("ef537841-7e70-4cdc-873c-7ec4d56a6de4")
ARENA = (12.5, -60.0, 9.5)
ADVANCEMENT, CRITERION = "minecraft:adventure/kill_a_mob", "minecraft:blaze"
DUPLICATE_MESSAGES = (
    "multiplayer.disconnect.duplicate_login",
    "disconnectionscreen.loggedinotherlocation",
    "logged in from other location",
    "logged in from another location",
    "logged in from a different location",
)


class DuplicateLogin(Exception):
    pass


def is_duplicate(message):
    return any(marker in message.casefold() for marker in DUPLICATE_MESSAGES)


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def java_id(name):
    return UUID(bytes=hashlib.sha256(name.encode()).digest()[:16])


def matching(actual, expected):
    return actual is not None and all(abs(left - right) < 0.002 for left, right in zip(actual, expected, strict=True))


def wait_for(check, label, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.025)
    raise AssertionError(f"Timed out waiting for {label}")


class JavaPlayer(PickJava):
    def __init__(self, port, name, protocol=779):
        try:
            super().__init__(port, name, protocol=protocol)
            self.socket.settimeout(4)
            incoming, outgoing = self.profile["clientbound"]["config"], self.profile["serverbound"]["config"]
            for _ in range(256):
                packet, fields = self.receive()
                if packet == incoming["select_known_packs"]:
                    self.send(outgoing["select_known_packs"], fields.rest())
                elif packet == incoming["keep_alive"]:
                    self.send(outgoing["keep_alive"], fields.take(8))
                elif packet == incoming["finish_configuration"]:
                    self.send(outgoing["finish_configuration"])
                    break
                elif packet == incoming["disconnect"]:
                    raise AssertionError(("Java configuration disconnect", fields.rest()))
            else:
                raise AssertionError("Java configuration did not finish")
            self.position = None
            self.send(self.sb["player_loaded"])
            self.wait(lambda: self.position is not None, "first Java position")
            self.initial = self.position
        except BaseException as error:
            if hasattr(self, "socket"):
                self.close()
            if is_duplicate(str(error)):
                raise DuplicateLogin(str(error)) from error
            raise

    def close(self):
        self.socket.close()

    def wait(self, check, label):
        deadline = time.monotonic() + 8
        while not check():
            readable, _, _ = select.select([self.socket], [], [], max(0, deadline - time.monotonic()))
            assert readable and time.monotonic() < deadline, (label, self.position, self.contents)
            packet, fields = self.event()
            if packet == self.cb["player_position"]:
                self.position = confirm_position(self, fields)

    def expect_respawn(self, position):
        deadline = time.monotonic() + 8
        dead = ready = False
        while time.monotonic() < deadline:
            packet, fields = self.event()
            if packet == self.cb["player_combat_kill"]:
                assert not dead, "duplicate combat death"
                dead = True
                self.send(self.sb["client_command"], b"\x00")
            elif packet == self.cb["respawn"]:
                assert dead and not ready, "unexpected Java respawn"
                ready = True
                self.send(self.sb["player_loaded"])
            elif packet == self.cb["player_position"]:
                self.position = confirm_position(self, fields)
                if ready:
                    assert matching(self.position, position), ("Java respawn", self.position, position)
                    return
        raise AssertionError(("incomplete Java respawn", dead, ready, self.position))

    def expect_position(self, position):
        self.wait(lambda: matching(self.position, position), f"Java position {position}")

    def expect_inventory(self, count):
        self.wait(lambda: self.contents.get(36) == ("emerald", count), f"{count} Java emeralds")


class BedrockPlayer:
    def __init__(self, probe, port, log, protocol=2259):
        self.log = log
        with log.open("w") as output:
            self.child = subprocess.Popen([probe, f"http://127.0.0.1:{port}", "--reconnect"],
                                          stdin=subprocess.PIPE, stdout=output, stderr=subprocess.STDOUT, text=True)
        try:
            self.initial = wait_for(lambda: self.position(f"RECONNECT_BEDROCK_READY protocol={protocol}"),
                                    f"Bedrock spawn from {log}", timeout=10)
        except BaseException:
            self.stop()
            self.child.stdin.close()
            raise

    def transcript(self):
        text = self.log.read_text()
        if (status := self.child.poll()) is not None:
            if status != 0 and is_duplicate(text):
                raise DuplicateLogin(text.strip())
            raise AssertionError(("Bedrock probe exited", status, text))
        return text

    def position(self, marker):
        points = re.findall(rf"^{re.escape(marker)} xyz=([-\d.]+),([-\d.]+),([-\d.]+)$",
                            self.transcript(), re.MULTILINE)
        if points:
            x, y, z = map(float, points[-1])
            # StartGame and MovePlayer carry the standing player's eye position.
            return x, y - 1.62, z
        return None

    def expect_respawn(self, position):
        wait_for(lambda: "RECONNECT_BEDROCK_RESPAWN_READY" in self.transcript(), "Bedrock respawn response")
        self.expect_position(position)

    def expect_position(self, position):
        wait_for(lambda: matching(self.position("RECONNECT_BEDROCK_MOVED"), position),
                 f"Bedrock position {position} from {self.log}")

    def expect_inventory(self, count):
        def has_count():
            states = re.findall(r"^RECONNECT_BEDROCK_SLOT emerald=(true|false) count=(\d+)$",
                                self.transcript(), re.MULTILINE)
            return bool(states) and states[-1] == ("true", str(count))

        wait_for(has_count, f"{count} Bedrock emeralds from {self.log}")

    def close(self):
        try:
            if self.child.poll() is None:
                self.child.stdin.write("quit\n")
                self.child.stdin.flush()
                self.child.wait(timeout=6)
            assert self.child.returncode == 0, self.log.read_text()
        finally:
            self.stop()
            self.child.stdin.close()

    def stop(self):
        if self.child.poll() is None:
            self.child.terminate()
            try:
                self.child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=3)


def console(server, line):
    server.stdin.write(line + "\n")
    server.stdin.flush()


def log_has(log, marker, offset=0):
    return wait_for(lambda: marker in log.read_text()[offset:], marker)


def retry_login(connect):
    def try_connect():
        try:
            return connect()
        except DuplicateLogin:
            return None

    return wait_for(try_connect, "same UUID admission after the old save")


def assert_level(server, log, name, level):
    offset = len(log.read_text())
    console(server, f"experience query {name} levels")
    response = re.compile(rf"{name} has {level} experience levels\b")
    wait_for(lambda: response.search(log.read_text()[offset:]), f"level {level} for {name} in {log}")


def verify_saved_player(edition, name, profile, connect, server, log, root, level, restart):
    offset = len(log.read_text())
    player = retry_login(connect)
    try:
        log_has(log, f"PROBE_RECONNECT_JOIN player={name} uuid={profile} world=arena dimension=minecraft:overworld",
                offset)
        assert matching(player.initial, ARENA), (edition, player.initial, ARENA)
        player.expect_inventory(7)
        assert_level(server, log, name, level)
        progress = root / "world/players/advancements" / f"{profile}.json"
        assert json.loads(progress.read_text())[ADVANCEMENT][CRITERION], progress
        print(f"RECONNECT_RESTORED edition={edition} restart={restart} world=arena xyz={player.initial} "
              f"emeralds=7 level={level}", flush=True)
    finally:
        player.close()
    log_has(log, f"{name} left the game", offset)


def run_case(edition, name, profile, connect, java_port, server, log, root, fence_dir, level):
    save = root / "world/players/data" / f"{profile}.dat"
    progress = root / "world/players/advancements" / f"{profile}.json"
    assert not save.exists() and not progress.exists(), name
    join_marker = f"PROBE_RECONNECT_JOIN player={name} uuid={profile} world="
    leave_marker = f"{name} left the game"
    offset = len(log.read_text())
    original = connect()
    try:
        log_has(log, join_marker + "world dimension=minecraft:overworld", offset)
        primary = original.initial
        assert not matching(primary, ARENA), primary
        console(server, f"give {name} minecraft:emerald 2")
        original.expect_inventory(2)
    finally:
        original.close()
    log_has(log, leave_marker, offset)
    # A real client reconnects as soon as the leave is visible. No file polling or login retries.
    gate = fence_dir / str(profile)
    moving = connect()
    try:
        before, prior_progress = save.read_bytes(), progress.read_bytes()
        assert before and prior_progress, f"missing primary save for {name}"
        assert matching(moving.initial, primary), (edition, moving.initial, primary)
        moving.expect_inventory(2)
        print(f"RECONNECT_FIRST_TRY edition={edition} uuid={profile} emeralds=2", flush=True)
        console(server, f"reconnect_arena {edition}")
        moving.expect_position(ARENA)
        console(server, f"give {name} minecraft:emerald 5")
        moving.expect_inventory(7)
        console(server, f"experience set {name} {level} levels")
        assert_level(server, log, name, level)
        offset = len(log.read_text())
        console(server, f"advancement grant {name} only {ADVANCEMENT} {CRITERION}")
        log_has(log, f"Granted criterion '{CRITERION}'", offset)
        gate.touch(exist_ok=False)
    finally:
        moving.close()

    peer_name = "ReconnectPeerJ" if edition == "java" else "ReconnectPeerB"
    try:
        log_has(log, f"PROBE_RECONNECT_DEPARTURE_HELD player={name} uuid={profile}", offset)
        try:
            premature = connect()
        except DuplicateLogin:
            print(f"RECONNECT_DENIED edition={edition} uuid={profile} before_write=true", flush=True)
        else:
            premature.close()
            raise AssertionError(f"{name} rejoined before the old session saved")
        peer = JavaPlayer(java_port, peer_name)
        try:
            log_has(log, f"PROBE_RECONNECT_JOIN player={peer_name} uuid={java_id(peer_name)} world=world", offset)
            assert save.read_bytes() == before and progress.read_bytes() == prior_progress, name
            assert leave_marker not in log.read_text()[offset:], name
            print(f"RECONNECT_OTHER_UUID_ACCEPTED held_edition={edition} uuid={java_id(peer_name)}", flush=True)
        finally:
            peer.close()
    finally:
        gate.unlink(missing_ok=True)

    log_has(log, f"PROBE_RECONNECT_DEPARTURE_RELEASED player={name} released=true", offset)
    log_has(log, leave_marker, offset)
    wait_for(lambda: save.is_file() and save.read_bytes() != before, f"arena save for {name}")
    verify_saved_player(edition, name, profile, connect, server, log, root, level, 0)


def verify_world_locations(cases, java_port, server, log, restart, final):
    """Check command scope, saved personal spawns and inventory rules in two Overworlds."""
    witness = "ReconnectGuard"
    marker = "14 -58 10"
    spawn_x = {"java": 10, "bedrock": 11}

    def assert_block(name, block):
        offset = len(log.read_text())
        console(server, f"execute at {name} if block {marker} minecraft:{block} run time query daytime")
        try:
            log_has(log, "The time is ", offset)
        except AssertionError as exc:
            raise AssertionError((name, marker, block, log.read_text()[offset:][-600:])) from exc

    with ExitStack() as clients:
        offset = len(log.read_text())
        peer = clients.enter_context(closing(retry_login(lambda: JavaPlayer(java_port, witness))))
        log_has(log, f"PROBE_RECONNECT_JOIN player={witness} uuid={java_id(witness)} world=world ", offset)
        console(server, f"tp {witness} 12.5 -60 9.5")
        peer.expect_position(ARENA)
        players = {}
        for edition, name, profile, connect, level in cases:
            player = clients.enter_context(closing(retry_login(connect)))
            log_has(log, f"PROBE_RECONNECT_JOIN player={name} uuid={profile} world=arena ", offset)
            assert matching(player.initial, ARENA), (edition, player.initial)
            player.expect_inventory(7)
            players[edition] = player

        if restart == 0:
            console(server, f"execute at {witness} run setblock {marker} minecraft:stone")
            assert_block(witness, "stone")
            console(server, f"execute at {JAVA_NAME} run setblock {marker} minecraft:dirt")
            assert_block(BEDROCK_NAME, "dirt")
            console(server, f"execute at {BEDROCK_NAME} run setblock {marker} minecraft:cobblestone")
            console(server, f"execute at {JAVA_NAME} run gamerule keep_inventory true")
            for edition, name, *_ in cases:
                console(server, f"execute at {name} run spawnpoint {name} {spawn_x[edition]} -60 12")

        assert_block(witness, "stone")
        assert_block(JAVA_NAME, "cobblestone")
        assert_block(BEDROCK_NAME, "cobblestone")
        print(f"WORLD_COMMAND_PASS restart={restart} primary=stone arena=cobblestone xyz={marker}", flush=True)

        if final:
            for edition, name, _, _, level in cases:
                player = players[edition]
                position = (spawn_x[edition] + .5, -59.9, 12.5)
                console(server, f"execute at {name} run kill {name}")
                player.expect_respawn(position)
                assert_block(name, "cobblestone")
                assert_block(witness, "stone")
                assert_level(server, log, name, level)
                # Require a new slot update. A pre-death stack in the probe cannot pass.
                console(server, f"give {name} minecraft:emerald 1")
                player.expect_inventory(8)
                print(f"WORLD_RESPAWN_PASS edition={edition} world=arena xyz={position} "
                      f"level={level} emeralds=8", flush=True)
    for name in (witness, JAVA_NAME, BEDROCK_NAME):
        log_has(log, f"{name} left the game", offset)


def both_transports_port(java_port):
    for _ in range(8):
        port = free_port()
        if port == java_port:
            continue
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as trial:
            try:
                trial.bind(("127.0.0.1", port))
            except OSError:
                continue
            return port
    raise RuntimeError("could not reserve a private TCP/UDP test port")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("connections_plugin", type=Path, help="native fixture built alongside the server")
    parser.add_argument("bedrock_probe", type=Path, help="Go executable from tests/interop/bedrock")
    parser.add_argument("--java-protocol", type=int, choices=tuple(PROFILES), nargs="+", default=[779],
                        help="cycle the same Java profile through these versions across restarts")
    parser.add_argument("--bedrock-protocol", type=int, choices=(2225, 2259), default=2259)
    parser.add_argument("--restarts", type=int, choices=(0, 1, 2), default=0)
    parser.add_argument("--world-respawn", action="store_true", help="verify commands and saved spawns after restart")
    parser.add_argument("--revision", required=True)
    parser.add_argument("--sha256", required=True, help="archived server SHA-256")
    parser.add_argument("--connections-sha256", required=True, help="archived native fixture SHA-256")
    parser.add_argument("--world", type=Path, help="optional flat world to copy for both roots")
    parser.add_argument("--external-arena", action="store_true", help="open the arena through a symlink to a sibling root")
    parser.add_argument("--evidence-dir", type=Path, default=Path(tempfile.gettempdir()))
    args = parser.parse_args()
    if args.world_respawn and not args.restarts:
        parser.error("--world-respawn requires at least one restart")
    binary, plugin, probe = (path.resolve(strict=True) for path in (args.server, args.connections_plugin, args.bedrock_probe))
    embedded = subprocess.check_output([binary, "--build-revision"], text=True, timeout=8).strip()
    assert re.fullmatch(r"[0-9a-f]{40}", args.revision) and embedded == args.revision, embedded
    assert (digest(binary), digest(plugin)) == (args.sha256, args.connections_sha256), (binary, plugin)

    root = Path(tempfile.mkdtemp(prefix="sculith-reconnect-", dir=args.evidence_dir)).resolve()
    print(f"EVIDENCE {root}\nREVISION {embedded}\nSHA256 {args.sha256}\nCONNECTIONS_SHA256 {args.connections_sha256}", flush=True)
    world = root / "world"
    arena = root / "arenas/arena" if args.external_arena else world / "arena"
    if args.world:
        shutil.copytree(args.world, world)
        shutil.copytree(args.world, arena)
    if args.external_arena:
        world.mkdir(exist_ok=True)
        arena.mkdir(parents=True, exist_ok=True)
        (world / "arena").symlink_to(arena, target_is_directory=True)
        print(f"RECONNECT_EXTERNAL_ARENA {arena}", flush=True)
    (root / "plugins").mkdir()
    (root / "plugins" / plugin.name).symlink_to(plugin)
    fence_dir = root / "reconnect-fence"
    fence_dir.mkdir()
    java_port = free_port()
    bedrock_port = both_transports_port(java_port)
    write_engine_settings(root / "server.properties", {
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("commands", "use_console"): "true", ("commands", "use_tty"): "false",
        ("networking.java", "enabled"): "true", ("networking.java", "online_mode"): "false",
        ("networking.java", "encryption"): "false", ("networking.java.authentication", "enabled"): "false",
        ("networking.java", "address"): json.dumps(f"127.0.0.1:{java_port}"),
        ("networking.java", "view_distance"): "2", ("networking.java", "simulation_distance"): "2",
        ("networking.bedrock", "enabled"): "true", ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock", "view_distance"): "2", ("networking.bedrock", "simulation_distance"): "2",
        ("networking.bedrock.nethernet", "address"): json.dumps(f"127.0.0.1:{bedrock_port}"),
        ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
        ("networking.lan_broadcast", "enabled"): "false", ("update_checker", "enabled"): "false",
        ("world", "generator"): '"flat"', ("world", "autosave_ticks"): "0", ("world", "spawn_mobs"): "false",
        ("player_data", "save_player_cron_interval"): "3600",
        ("plugins.overrides.sculith-interop-connections", "allow_unsigned"): "true",
    })
    environment = dict(os.environ, NO_COLOR="1", RUST_LOG="info", RAYON_NUM_THREADS="2",
                       SCULITH_INTEROP_RECONNECT_FENCE=str(fence_dir))
    bedrock_logs = count()

    def bedrock():
        return BedrockPlayer(probe, bedrock_port, root / f"bedrock-{next(bedrock_logs)}.log", args.bedrock_protocol)

    versions = []
    for restart in range(args.restarts + 1):
        protocol = args.java_protocol[restart % len(args.java_protocol)]
        versions.append(str(protocol))
        cases = [
            ("java", JAVA_NAME, java_id(JAVA_NAME), lambda p=protocol: JavaPlayer(java_port, JAVA_NAME, p), 13),
            ("bedrock", BEDROCK_NAME, BEDROCK_UUID, bedrock, 17),
        ]
        server_log = root / (f"server-restart-{restart}.log" if restart else "server.log")
        with server_log.open("w") as output:
            server = subprocess.Popen([binary, "--offline"], cwd=root, env=environment, stdin=subprocess.PIPE,
                                      stdout=output, stderr=subprocess.STDOUT, text=True)
            try:
                wait_for(lambda: all(marker in server_log.read_text() for marker in
                                     ("PROBE_RECONNECT_FENCE_READY", "Server is now running")),
                         "isolated server and reconnect fixture", timeout=30)
                for edition, name, profile, connect, level in cases:
                    if restart:
                        verify_saved_player(edition, name, profile, connect, server, server_log, root, level, restart)
                    else:
                        run_case(edition, name, profile, connect, java_port, server, server_log, root, fence_dir, level)
                if args.world_respawn:
                    verify_world_locations(cases, java_port, server, server_log, restart, restart == args.restarts)
            finally:
                for marker in fence_dir.iterdir():
                    marker.unlink()
                stop_server(server)
        transcript = server_log.read_text()
        assert server.returncode == 0 and "The server has stopped." in transcript, server_log
        assert "Saved the game" not in transcript, server_log
    assert (digest(binary), digest(plugin)) == (args.sha256, args.connections_sha256), (binary, plugin)
    print("PLAYER_RECONNECT_WIRE_PASS editions=java,bedrock world=arena independent_uuid=true no_save_all=true "
          f"protocol={args.bedrock_protocol} restarts={args.restarts} java={','.join(versions)}", flush=True)


if __name__ == "__main__":
    main()
