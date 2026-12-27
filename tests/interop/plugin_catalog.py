"""Check /plugin choices and OP revocation on an isolated loopback server."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import time

from java_native import NativeJava, setup
from prepare_flat import command, running, wait
from shared_resources import free_port, read_nbt, string, varint
from teleport_chunks import confirm_position

PLUGIN = "sculith-wasm-audio-probe"
FILE = "Probe File.wasm"
RENAMED = "Changed File.wasm"
EMPTY = ("", "")
AVAILABLE = (json.dumps(FILE), "")
ACTIVE = ("", PLUGIN)


class CatalogJava(NativeJava):
    def __init__(self, stack, port, protocol):
        super().__init__(port, protocol, True)
        stack.callback(self.socket.close)
        self.sb = self.profile["serverbound"]["play"]
        self.cb = self.profile["clientbound"]["play"]
        self.configure()
        self.join()
        self.socket.settimeout(12)
        self.tx = 0

    def packet(self, key):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            packet, fields = self.receive()
            if packet == self.cb["disconnect"]:
                raise AssertionError((self.name, read_nbt(fields)))
            if packet == self.cb["commands"]:
                tree = fields.data.tobytes()
                assert all(s.encode() not in tree for s in (FILE, RENAMED, PLUGIN)), "static plugin choice"
            if packet == self.cb[key]:
                return fields
            if packet == self.cb["keep_alive"]:
                self.send(self.sb["keep_alive"], fields.rest())
            elif packet == self.cb["chunk_batch_finished"]:
                self.send(self.sb["chunk_batch_received"], struct.pack(">f", 10.0))
            elif packet == self.cb["player_position"]:
                confirm_position(self, fields)
        raise TimeoutError((self.name, key))

    def role(self, process, grant):
        command(process, f"{'op' if grant else 'deop'} {self.name}")
        self.packet("commands")

    def suggestion(self, verb):
        # Read one transaction at a time. The server can coalesce pending requests.
        query = f"/plugin {verb} "
        self.tx += 1
        self.send(self.sb["command_suggestion"], varint(self.tx) + string(query))
        fields = self.packet("command_suggestions")
        tx, start, length, count = (fields.vi() for _ in range(4))
        assert tx == self.tx and count <= 1, (query, tx, self.tx, count)
        text = ""
        if count:
            text = fields.text()
            assert text and (start, length) == (len(query), 0), (query, start, length, text)
            tooltip = fields.take(1)
            assert tooltip in (b"\0", b"\1")
            if tooltip == b"\1":
                read_nbt(fields)
        assert not fields.rest(), "trailing suggestion payload"
        return text

    def choices(self, loading=False):
        # Query the new option first. Two requests straddling a valid transition
        # may then see neither option, but cannot fabricate a simultaneous pair.
        if loading:
            active = self.suggestion("unload")
            return self.suggestion("load"), active
        return self.suggestion("load"), self.suggestion("unload")

    def expect(self, expected, member=None, *, previous=EMPTY, seconds=0, interval=.25):
        deadline = time.monotonic() + seconds
        while True:
            pair = self.choices(loading=expected == ACTIVE)
            assert not all(pair), ("simultaneous plugin choices", pair)
            if member:
                other = member.choices()
                assert other == EMPTY, ("member received choices", other)
            if pair == expected:
                print("JAVA_CHOICES", self.name, pair, flush=True)
                return
            # Only wait for a pending transition, never poll past a bad reply.
            if pair not in (previous, EMPTY) or time.monotonic() >= deadline:
                raise AssertionError((self.name, pair, "expected", expected))
            time.sleep(interval)


def install(root, wasm):
    staged = root / "staged.wasm"
    shutil.copyfile(wasm, staged)
    return staged.rename(root / "plugins" / FILE)


def witness_rename(process, witness, target):
    # Prove that a fresh catalog change really happened after deop.
    witness.role(process, True)
    witness.expect(AVAILABLE)
    target.rename(target.with_name(RENAMED))
    witness.expect((json.dumps(RENAMED), ""), previous=AVAILABLE, seconds=12, interval=.2)


def java_check(process, root, stack, port, args):
    actor = CatalogJava(stack, port, args.protocol)
    member = CatalogJava(stack, port, 777 if args.protocol == 779 else 779)
    actor.expect(EMPTY, member)
    actor.role(process, True)
    actor.expect(EMPTY, member, seconds=25)
    target = install(root, args.wasm)
    actor.expect(AVAILABLE, member, seconds=25)
    actor.send(actor.sb["chat_command"], string("plugin load " + AVAILABLE[0]))
    actor.expect(ACTIVE, member, previous=AVAILABLE, seconds=25)
    actor.send(actor.sb["chat_command"], string("plugin unload " + PLUGIN))
    actor.expect(AVAILABLE, member, previous=ACTIVE, seconds=25)
    actor.role(process, False)
    actor.expect(EMPTY, member)
    witness_rename(process, member, target)
    actor.expect(EMPTY)
    member.role(process, False)
    actor.expect(EMPTY, member)


def finish(client, log):
    if client.poll() is None:
        client.kill()
        client.wait()
    print(log.read_text(encoding="utf-8", errors="replace")[-1800:].rstrip(), flush=True)


def bedrock_check(process, root, stack, java_port, port, args):
    clients = {}
    for role in ("member", "actor"):
        log = root / f"{role}.log"
        client = stack.enter_context(subprocess.Popen(
            [args.bedrock, str(port), role], cwd=root, stdin=subprocess.DEVNULL,
            stdout=stack.enter_context(log.open("w")), stderr=subprocess.STDOUT,
        ))
        stack.callback(finish, client, log)
        clients[role] = (client, log)
        identity = f"protocol={args.bedrock_protocol} actor={str(role == 'actor').lower()}"
        wait(client, log, f"BEDROCK_READY {identity}", seconds=35)

    actor, log = clients["actor"]
    command(process, "op PlugActor")
    wait(actor, log, "BEDROCK_GRANTED", seconds=15)
    target = install(root, args.wasm)
    wait(actor, log, "BEDROCK_UNLOADED", seconds=35)
    command(process, "deop PlugActor")
    wait(actor, log, "BEDROCK_REVOKED", seconds=15)
    witness = CatalogJava(stack, java_port, args.protocol)
    witness.expect(EMPTY)
    witness_rename(process, witness, target)
    witness.role(process, False)
    witness.expect(EMPTY)

    if args.check_idle:
        # Cross the server's ten-second idle limit without any player commands.
        # The clients must keep reading the catalog and answering latency probes.
        time.sleep(11.25)
    # A separate packet barrier keeps both sessions observing through the rename.
    command(process, "gamemode creative @a")
    for role, (client, log) in clients.items():
        identity = f"protocol={args.bedrock_protocol} actor={str(role == 'actor').lower()}"
        wait(client, log, f"BEDROCK_DONE {identity}", seconds=12)
        if client.wait(timeout=10):
            raise RuntimeError(f"Bedrock failed: {log.name}")
        if args.check_idle:
            replies = [int(line.split()[1]) for line in log.read_text(encoding="utf-8").splitlines()
                       if line.startswith("BEDROCK_LATENCY_REPLIES ")]
            assert len(replies) == 1 and replies[0] > 0, (role, replies)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("wasm", type=Path, help="release component from tests/interop/plugin")
    cli.add_argument("--protocol", type=int, choices=(777, 778, 779), default=779, help="Java actor or witness")
    cli.add_argument("--bedrock", type=Path, help="prebuilt cmd/catalog client, otherwise test Java only")
    cli.add_argument("--bedrock-protocol", type=int, choices=(2225, 2259))
    cli.add_argument("--check-idle", action="store_true", help="observe both Bedrock sessions beyond the idle limit")
    args = cli.parse_args()
    if args.check_idle and not args.bedrock:
        cli.error("--check-idle requires Bedrock clients")
    if bool(args.bedrock) != bool(args.bedrock_protocol):
        cli.error("--bedrock and --bedrock-protocol must be used together")
    if not __debug__:
        cli.error("Python assertions are required")
    with tempfile.TemporaryDirectory(prefix="plugin-catalog-") as temp:
        root = Path(temp)
        (root / "plugins").mkdir()
        port = free_port()
        settings = {
            ("commands", "log_console"): "true",
            (f"plugins.overrides.{PLUGIN}", "allow_unsigned"): "true",
            ("plugins", "hot_reload"): "false",
            ("logging", "color"): "false",
            ("networking.lan_broadcast", "enabled"): "false",
        }
        if args.bedrock:
            args.bedrock = args.bedrock.resolve(strict=True)
            bedrock_port = free_port()
            while bedrock_port == port:
                bedrock_port = free_port()
            settings.update({
                ("", "default_gamemode"): '"Survival"',
                ("", "force_gamemode"): "true",
                ("networking.bedrock", "enabled"): "true",
                ("networking.bedrock", "online_mode"): "false",
                ("networking.bedrock.authentication", "enabled"): "false",
                ("networking.bedrock.nethernet", "address"): json.dumps(f"127.0.0.1:{bedrock_port}"),
                ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
                ("networking.bedrock", "view_distance"): "4",
                ("networking.bedrock", "simulation_distance"): "4",
            })
        setup(root, port, settings)
        log = root / "server.log"
        with running(args.server, root, log) as process, ExitStack() as stack:
            start = log.stat().st_size
            command(process, "plugin hotreload disable")
            wait(process, log, "Hot reloading has been disabled", start, 10)
            if args.bedrock:
                bedrock_check(process, root, stack, port, bedrock_port, args)
            else:
                java_check(process, root, stack, port, args)
    print(f"PLUGIN_PROBE_PASS java={args.protocol} bedrock={bool(args.bedrock)} plugin={PLUGIN}")


if __name__ == "__main__":
    main()
