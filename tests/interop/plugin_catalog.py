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
from java_profiles import wire_id
from pick_events import WIRE_ITEMS
from prepare_flat import command, running, wait
from shared_resources import Fields, free_port, read_nbt, string, varint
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
        self.outline = varint(self.entity) + bytes((0, 0, 0x40, 0xff))
        self.outline_ids = []
        self.sounds = []
        self.replacements = []

    def packet(self, key, observe=None):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            packet, fields = self.receive()
            body = fields.data[fields.offset:]
            if body == self.outline:
                self.outline_ids.append(packet)
            if packet == self.cb["recipe_book_add"] and body[-1:] == b"\x01":
                # A refresh replaces the whole book. The plugin adds one named
                # result with lore, which must disappear from both clients on unload.
                payload = bytes(body)
                names = payload.count(b"Festival token")
                assert names == payload.count(b"Round seven") and names <= 1
                self.replacements.append((Fields(body).vi(), names))
            if packet == self.cb["sound"]:
                sound = Fields(body)
                holder = sound.vi()
                if holder and sound.vi() == 0 and sound.take(20) == struct.pack(">iiiff", -10, -484, 31, 2.5, .75):
                    assert len(sound.rest()) == 8, "bad sound seed"
                    self.sounds.append(holder)
            elif packet == self.cb["stop_sound"] and body == b"\x02" + string("minecraft:entity.experience_orb.pickup"):
                self.sounds.append("stop")
            if observe:
                observe(packet, Fields(body))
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

    def wait_for_book(self, previous, expected):
        deadline = time.monotonic() + 8
        while len(self.replacements) == previous:
            assert time.monotonic() < deadline, (self.name, "no live recipe refresh", expected)
            nonce = struct.pack(">q", time.monotonic_ns())
            self.send(self.sb["ping_request"], nonce)
            assert self.packet("pong_response").rest() == nonce
            time.sleep(.04)
        changes = self.replacements[previous:]
        assert all(n == expected for _, n in changes), (self.name, changes)
        return changes[-1][0]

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


def check_recipe(process, client, *, unload=None, inactive=False):
    # Exercise the real survival grid and decode the server's authoritative slot
    # changes. These are the only two component types in this probe's recipe.
    protocol = client.protocol
    name_id = wire_id(protocol, "data_component_type", 6)
    lore_id = wire_id(protocol, "data_component_type", 11)
    contents = {}
    revision = 0

    def stack(fields):
        count = fields.vi()
        if not count:
            return None
        item = WIRE_ITEMS[protocol][fields.vi()]
        added, removed = fields.vi(), fields.vi()
        assert not removed and added <= 2, (protocol, item, added, removed)
        name, lore = None, []
        for _ in range(added):
            component = fields.vi()
            if component == name_id:
                name = read_nbt(fields)
            elif component == lore_id:
                assert fields.vi() == 1
                line = read_nbt(fields)
                lore.append(line.get("text") if isinstance(line, dict) else line)
            else:
                raise AssertionError((protocol, item, "unexpected component", component))
        return item, count, name, lore

    def observe(packet, fields):
        nonlocal revision
        if packet == client.cb["set_player_inventory"]:
            slot = fields.vi()
            contents[slot + 36 if slot < 9 else slot] = stack(fields)
        elif packet in (client.cb["container_set_slot"], client.cb["container_set_content"]):
            if fields.vi() != 0:
                return
            revision = fields.vi()
            if packet == client.cb["container_set_slot"]:
                slot, = struct.unpack(">h", fields.take(2))
                contents[slot] = stack(fields)
            else:
                assert fields.vi() == 46
                contents.update((index, stack(fields)) for index in range(46))
                stack(fields)  # carried
        else:
            return
        assert not fields.rest(), (protocol, "trailing inventory data")

    def barrier():
        nonce = struct.pack(">q", time.monotonic_ns())
        client.send(client.sb["ping_request"], nonce)
        assert client.packet("pong_response", observe).rest() == nonce

    def click(slot):
        client.send(client.sb["container_click"],
                    varint(0) + varint(revision) + struct.pack(">hb", slot, 0) + bytes(3))
        barrier()

    def token(count):
        return "diamond", count, "Festival token", ["Round seven"]

    plain = ("diamond", 1, None, [])
    command(process, f"give {client.name} minecraft:nether_star 2")
    command(process, f"give {client.name} minecraft:diamond 1")
    deadline = time.monotonic() + 8
    while contents.get(36) != ("nether_star", 2, None, []) or contents.get(37) != plain:
        assert time.monotonic() < deadline, (protocol, "missing materials", contents)
        time.sleep(.05)
        barrier()
    click(36)
    click(1)
    if not inactive:
        assert contents.get(0) == token(2), (protocol, "recipe preview", contents)
    if unload is not None:
        unload()
        deadline = time.monotonic() + 8
        while contents.get(0):
            assert time.monotonic() < deadline, (protocol, "stale preview", contents)
            time.sleep(.05)
            barrier()
    if inactive or unload is not None:
        click(0)
        click(36)
        assert not contents.get(0) and not contents.get(36), (protocol, "unloaded output", contents)
        assert contents.get(1) == ("nether_star", 2, None, []), (protocol, "lost input", contents)
        print(f"WASM_RECIPE_REMOVED protocol={protocol} open_grid={unload is not None}", flush=True)
        return
    for count in (2, 4):
        click(0)
        click(36)
        assert contents.get(36) == token(count), (protocol, "crafted token", count, contents)
    assert not contents.get(0) and not contents.get(1), (protocol, "unconsumed input", contents)
    # The same base item with no name or lore must swap rather than merge.
    for slot in (36, 37, 36):
        click(slot)
    assert contents.get(36) == plain and contents.get(37) == token(4), (protocol, "swap", contents)
    print(f"WASM_RECIPE_PASS protocol={protocol} name=Festival_token lore=Round_seven crafted=4 plain=1", flush=True)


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
    before_load = {client: len(client.replacements) for client in (actor, member)}
    actor.send(actor.sb["chat_command"], string("plugin load " + AVAILABLE[0]))
    actor.expect(ACTIVE, member, previous=AVAILABLE, seconds=25)
    # Both command replies are FIFO barriers after the guest's on_load call.
    # On 777 a 778/779 entity-data ID is a leash packet, not a glow update.
    for client in (actor, member):
        expected = client.cb["set_entity_data"]
        assert client.outline_ids == [expected], (client.protocol, expected, client.outline_ids)
        print(f"WASM_OUTLINE_PASS protocol={client.protocol} id={expected} payload={client.outline.hex()}", flush=True)
        holder = 623 if client.protocol == 777 else 451
        assert client.sounds == [holder, "stop"], (client.protocol, "orb pickup", client.sounds)
        print(f"WASM_SOUND_PASS protocol={client.protocol} holder={holder} stopped=true", flush=True)
    loaded = {client: client.wait_for_book(start, 1) for client, start in before_load.items()}
    check_recipe(process, member)
    before_reload = {client: len(client.replacements) for client in (actor, member)}
    command(process, "reload")
    for client, start in before_reload.items():
        assert client.wait_for_book(start, 1) == loaded[client]
    check_recipe(process, actor)

    before_unload = {}

    def unload():
        for client in (actor, member):
            before_unload[client] = len(client.replacements)
        actor.send(actor.sb["chat_command"], string("plugin unload " + PLUGIN))
        actor.expect(AVAILABLE, previous=ACTIVE, seconds=25)

    for client in (actor, member):
        command(process, f"clear {client.name}")
    check_recipe(process, member, unload=unload)
    for client, start in before_unload.items():
        remaining = client.wait_for_book(start, 0)
        assert remaining == loaded[client] - 1, (client.name, remaining, loaded[client])
        print(f"WASM_BOOK_PASS protocol={client.protocol} loaded={loaded[client]} unloaded={remaining}", flush=True)
    check_recipe(process, actor, inactive=True)
    actor.expect(AVAILABLE, member)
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
            ("", "default_gamemode"): '"Survival"',
            ("", "force_gamemode"): "true",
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
