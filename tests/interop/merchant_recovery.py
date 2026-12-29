"""Stop a dedicated child after an open trade is saved and verify the buyer on restart."""
import argparse
from collections import Counter
from contextlib import closing
import os
from pathlib import Path
import re
import signal
import struct
import subprocess
import tempfile

from cartographer_trades import VILLAGER, cost
from explorer_maps import item
from full_pack_encounters import NAME, Observer, PROTOCOL
from java_native import setup
from prepare_flat import command, running, wait
from shared_resources import Fields, free_port, varint


OFFER = (
    'summon villager 224.5 120 147.5 {NoAI:1b,PersistenceRequired:1b,Xp:70,'
    'VillagerDataFinalized:1b,VillagerData:{type:"minecraft:plains",'
    'profession:"minecraft:cartographer",level:3},Offers:{Recipes:['
    '{buy:{id:"minecraft:emerald",count:12},buyB:{id:"minecraft:compass",count:1},'
    'sell:{id:"minecraft:diamond",count:1},maxUses:12,uses:0,rewardExp:0b,xp:0}]}}'
)


def tally(stacks):
    totals = Counter()
    for stack in stacks:
        if stack:
            name, count, patch = stack
            assert not patch
            totals[name] += count
    return totals


class Buyer(Observer):
    villager = window = offer = inventory = menu = None

    def receive(self):
        packet, fields = super().receive()
        data = Fields(fields.data[fields.offset:])
        if packet == self.cb["add_entity"]:
            actor = data.vi()
            data.take(16)
            if data.vi() == VILLAGER and struct.unpack(">ddd", data.take(24)) == (224.5, 120, 147.5):
                self.villager = actor
        elif packet == self.cb["open_screen"]:
            self.window = data.vi()
            self.menu = None
        elif packet == self.cb["merchant_offers"]:
            window = data.vi()
            assert window == self.window
            assert data.vi() == 1
            assert cost(data) == ("emerald", 12)
            assert item(data) == ("diamond", 1, {})
            assert data.take(1) == b"\x01"
            assert cost(data) == ("compass", 1)
            stock = struct.unpack(">?iiiifi", data.take(25))
            assert not stock[0] and stock[2] == 12
            self.offer = stock[1]
        elif packet == self.cb["container_set_content"]:
            window, revision, length = data.vi(), data.vi(), data.vi()
            if window == 0 or window == self.window:
                assert length == (46 if not window else 39), (window, length)
                stacks = [item(data) for _ in range(length)]
                assert item(data) is None and not data.rest()
                if window == 0:
                    self.inventory = stacks
                else:
                    self.menu = (revision, stacks)
        elif packet == self.cb["container_set_slot"]:
            window, revision = data.vi(), data.vi()
            index, = struct.unpack(">h", data.take(2))
            if window == self.window and self.menu:
                stacks = self.menu[1]
                assert 0 <= index < len(stacks)
                stacks[index] = item(data)
                self.menu = (revision, stacks)
            elif window == 0 and self.inventory:
                assert 0 <= index < len(self.inventory)
                self.inventory[index] = item(data)
        return packet, fields

    def place_inputs(self):
        command(self.process, f"gamemode creative {NAME}")
        self.teleport("overworld", 224.5, 120, 145.5)
        self.ready("overworld", 224, 120, 145)
        self.fill("overworld", (222, 119, 144), (226, 119, 149), "stone")
        self.fill("overworld", (222, 120, 144), (226, 123, 149), "air")
        command(self.process, f"gamemode survival {NAME}")
        command(self.process, f"clear {NAME}")
        command(self.process, f"give {NAME} emerald 24")
        command(self.process, f"give {NAME} compass 2")
        command(self.process, OFFER)
        self.wait_for(lambda: self.villager, "missing villager")
        self.send(self.sb["interact"], varint(self.villager) + bytes((0, 0, 0)))
        self.wait_for(lambda: self.offer is not None and self.menu, "no trader inventory")
        assert self.offer == 0
        assert tally(self.menu[1]) == {"emerald": 24, "compass": 2}, self.menu
        self.send(self.sb["select_trade"], varint(0))
        self.wait_for(lambda: self.menu[1][2], "missing merchant preview")
        self.pump(.25)
        assert self.menu[1][:3] == [("emerald", 24, {}), ("compass", 2, {}), ("diamond", 1, {})], self.menu
        assert not tally(self.menu[1][3:])
        print("MERCHANT_INPUTS", self.menu[1][:3], flush=True)

    def buy(self):
        self.send(self.sb["container_click"], varint(self.window) + varint(self.menu[0]) +
                  bytes((0, 2, 0, 2, 0, 0)))
        self.wait_for(lambda: tally(self.menu[1][3:])["diamond"] == 1, "no purchase")
        self.pump(.25)
        assert self.menu[1][:3] == [("emerald", 12, {}), ("compass", 1, {}), ("diamond", 1, {})], self.menu
        assert tally(self.menu[1][3:]) == {"diamond": 1}
        print("MERCHANT_PURCHASE", self.menu[1][:3], flush=True)

    def check_sales(self, expected):
        self.wait_for(lambda: self.villager, "missing saved villager")
        result = self.query(
            "data get entity @e[type=minecraft:villager,limit=1,sort=nearest,x=224,y=120,z=147]",
            r"following entity data: (\{.*\})",
        )[1]
        assert re.findall(r"\buses: (\d+)", result) == [str(expected)], result

    def throw_results(self):
        self.query("tick freeze", "The game is frozen")
        for button in (0, 1):
            # Throw a single result, then throw the final stack with Ctrl+Q.
            self.send(self.sb["container_click"], varint(self.window) + varint(self.menu[0]) +
                      bytes((0, 2, button, 4, 0, 0)))
            self.wait_for(lambda: (not self.menu[1][0] if button else self.menu[1][0][1] == 12),
                          "payment did not update after dropping a result")
            self.pump(.1)
            self.check_sales(button + 1)
            expected = [None] * 3 if button else [("emerald", 12, {}), ("compass", 1, {}), ("diamond", 1, {})]
            assert self.menu[1][:3] == expected and not tally(self.menu[1][3:]), self.menu
            drop = self.query("data get entity @e[type=minecraft:item,limit=1]", r"following entity data: (\{.*\})")[1]
            assert 'count: 1, id: "minecraft:diamond"' in drop, drop
            self.query("kill @e[type=minecraft:item]", "Killed")
            print(f"MERCHANT_THROW button={button} sales={button + 1} item=diamond", flush=True)


def save_and_stop(server, root, port, purchase):
    log = root / "trade.log"
    with log.open("w") as output, subprocess.Popen(
        [server.resolve(strict=True)], cwd=root, stdin=subprocess.PIPE, stdout=output,
        stderr=subprocess.STDOUT, text=True, env=dict(os.environ, SCULITH_NO_UPDATE="1", NO_COLOR="1", RUST_LOG="info"),
    ) as process:
        try:
            wait(process, log, "Server is now running", seconds=90)
            with closing(Buyer(port, process, log)) as viewer:
                viewer.place_inputs()
                if purchase:
                    viewer.buy()
                viewer.check_sales(int(purchase))
                offset = log.stat().st_size
                command(process, "save-all flush")
                wait(process, log, "Saved the game", offset, seconds=60)
                viewer.pump(.1)
                assert f"{NAME} left the game" not in log.read_text(errors="replace")
                process.kill()
                status = process.wait(timeout=15)
                if os.name == "posix":
                    assert status == -signal.SIGKILL, status
                else:
                    assert status != 0, status
        except Exception:
            print(log.read_text(errors="replace")[-2000:])
            raise
        finally:
            if process.poll() is None:
                process.kill()


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="merchant-throw-") as directory:
        root = Path(directory)
        port = free_port()
        setup(root, port, {("logging", "color"): "false"})
        log = root / "throw.log"
        with running(args.server, root, log) as process, closing(Buyer(port, process, log)) as viewer:
            viewer.place_inputs()
            viewer.throw_results()
    for purchase in (False, True):
        with tempfile.TemporaryDirectory(prefix="merchant-recovery-") as directory:
            root = Path(directory)
            port = free_port()
            setup(root, port, {("logging", "color"): "false", ("world", "autosave_ticks"): "0"})
            save_and_stop(args.server, root, port, purchase)
            expected = {"emerald": 12, "compass": 1, "diamond": 1} if purchase else {"emerald": 24, "compass": 2}
            for boot in (1, 2):
                log = root / f"return-{boot}.log"
                with running(args.server, root, log) as process, closing(Buyer(port, process, log)) as viewer:
                    viewer.wait_for(lambda: viewer.inventory, "missing player inventory")
                    viewer.pump(.3)
                    viewer.check_sales(int(purchase))
                    result = tally(viewer.inventory)
                    print(f"MERCHANT_RESTORE Java={PROTOCOL} purchased={purchase} boot={boot} items={dict(result)}", flush=True)
                    assert result == expected, (result, expected)


if __name__ == "__main__":
    main()
