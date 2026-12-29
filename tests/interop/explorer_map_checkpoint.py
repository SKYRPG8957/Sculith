"""Crash an isolated server after a shipwreck map transfer and verify recovery."""
import argparse
from contextlib import closing
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile

from explorer_maps import Cartographer, NAME, PREVIEW, PROTOCOL, map_slots
from java_native import setup
from prepare_flat import command, running, wait
from shared_resources import free_port, stop_server


class CheckpointViewer(Cartographer):
    def swap_map(self, revision):
        # The only storage transfer in this world is the chest -> hotbar swap.
        # Start before sending it, since even the slot reply may arrive after fsync.
        self.swap_offset = self.log.stat().st_size
        super().swap_map(revision)


def crash_after_transfer(server, root, port):
    log = root / "transfer.log"
    env = dict(os.environ, SCULITH_NO_UPDATE="1", NO_COLOR="1",
               RUST_LOG="info,sculith_core::server::transfer_checkpoint=debug")
    # running() flushes the world on exit. Keep the player connected until the
    # child dies so neither that flush nor a disconnect save can mask a lost map.
    with log.open("w") as output, subprocess.Popen(
        [server.resolve(strict=True)], cwd=root, stdin=subprocess.PIPE, stdout=output,
        stderr=subprocess.STDOUT, text=True, env=env,
    ) as process:
        try:
            wait(process, log, "Server is now running", seconds=90)
            # Give the seed and level metadata a clean baseline. From this point
            # onward the only opportunity to persist the new ID is the transfer.
            start = log.stat().st_size
            command(process, "save-all flush")
            wait(process, log, "Saved the game", start, seconds=60)
            assert not (root / "world/.sculith-maps.dat").exists()
            with closing(CheckpointViewer(port, process, log)) as viewer:
                command(process, f"gamemode creative {NAME}")
                command(process, "clear @a")
                viewer.open_shipwreck()
                wait(process, log, " is durable", viewer.swap_offset)
                with log.open("rb") as events:
                    events.seek(viewer.swap_offset)
                    revisions = re.findall(rb"Inventory checkpoint (\d+) is durable", events.read())
                assert len(revisions) == 1, revisions
                process.kill()
                status = process.wait(timeout=15)
                if os.name == "posix":
                    assert status == -signal.SIGKILL, status
                else:
                    assert status != 0, status
                return int(revisions[0])
        except Exception:
            print(log.read_text(errors="replace")[-3000:], flush=True)
            raise
        finally:
            stop_server(process)


def verify_recovery(viewer):
    slots = map_slots()
    treasure = slots.pop(0)
    viewer.open_chest(224, 62, 145, None, 1, slots)
    inventory = viewer.contents[1][27:]
    assert inventory == [None] * 27 + [treasure] + [None] * 8, inventory
    viewer.close_chest()
    # Validate the original ID, red X and all 16,384 pixels before issuing any
    # more maps. Reusing ID zero must not make an orphaned item look recovered.
    viewer.wait_for(lambda: viewer.image, "map item survived but its image did not")
    assert viewer.image == PREVIEW, viewer.image
    viewer.command_maps(insert=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="explorer-map-checkpoint-") as directory:
        root = Path(directory)
        port = free_port()
        setup(root, port, {
            ("world", "generator"): '"normal"',
            ("world", "autosave_ticks"): "0",
            ("player_data", "save_player_cron_interval"): "3600",
            ("networking.java", "view_distance"): "4",
            ("networking.java", "simulation_distance"): "4",
            ("logging", "color"): "false",
        })
        with (root / "server.properties").open("a", encoding="utf-8") as config:
            config.write("level-seed=0\nspawn-protection=0\ngenerate-structures=true\n")
        revision = crash_after_transfer(args.server, root, port)
        log = root / "recovery.log"
        with running(args.server, root, log) as process, closing(Cartographer(port, process, log)) as viewer:
            verify_recovery(viewer)
        print(f"PASS MAP_CHECKPOINT protocol={PROTOCOL} revision={revision} chest=0 hotbar=1 "
              f"id=0 next=1,2 sha256={PREVIEW}", flush=True)


if __name__ == "__main__":
    main()
