"""Verify Sculith pack selection on a built server before world startup."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "packs/sculith-vanilla/sculith-vanilla.scpack"
COUNTS = re.compile(r"Sculith content: (\d+) entities, (\d+) items, (\d+) modules(?: \[([^\]]+)\])?")


def run(server, folder, argument):
    return subprocess.run(
        [server, argument],
        cwd=folder,
        env=dict(os.environ, SCULITH_NO_UPDATE="1", NO_COLOR="1"),
        input="stop\n",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
    )


def check(server, folder, mode):
    settings = "config-version=1\nupdate-checks=false\n"
    if mode is not None:
        settings += f"vanilla-modules={mode}\n"
    path = folder / "server.properties"
    path.write_text(settings, encoding="utf-8")
    result = run(server, folder, "--check")
    assert result.returncode == 0, result.stdout
    assert path.read_text(encoding="utf-8") == settings
    assert not (folder / "world").exists()
    match = COUNTS.search(result.stdout)
    assert match, result.stdout
    entities, items, count, names = match.groups()
    modules = set(names.split(", ")) if names else set()
    assert len(modules) == int(count)
    return int(entities), int(items), modules


def reject(server, folder, mode):
    settings = f"config-version=1\nupdate-checks=false\nvanilla-modules={mode}\n"
    (folder / "server.properties").write_text(settings, encoding="utf-8")
    for arg in ("--check", "--offline"):
        result = run(server, folder, arg)
        assert result.returncode == 1 and SOURCE.name in result.stdout, result.stdout
        assert not (folder / "world").exists(), "invalid pack reached world startup"


def verify(server, folder):
    base = check(server, folder, None)
    assert not base[2]
    reject(server, folder, "all")
    installed = folder / "packs" / SOURCE.name
    installed.parent.mkdir()
    shutil.copyfile(SOURCE, installed)
    assert check(server, folder, "none") == base
    assert check(server, folder, "pigs") == (base[0] + 1, base[1] + 3, {"pigs"})
    assert check(server, folder, "cows") == (base[0] + 1, base[1] + 4, {"cows"})
    assert check(server, folder, "pigs,cows") == (base[0] + 2, base[1] + 7, {"pigs", "cows"})
    assert check(server, folder, "entity.pig,item.leather") == (base[0] + 1, base[1] + 1, set())
    cube = check(server, folder, "magma_cube")
    assert cube == (base[0] + 1, base[1] + 2, {"magma_cube"})
    people = check(server, folder, "villagers")
    trade = check(server, folder, "villager_trading")
    assert people[0] == trade[0] == base[0] + 1 and people[1] < trade[1]
    assert trade[2] == {"villagers", "villager_trading"}
    mixed = check(server, folder, "villager_trading,magma_cube")
    assert mixed[2] == cube[2] | trade[2]
    assert check(server, folder, "entity.fox,item.diamond") == (base[0] + 1, base[1] + 1, set())
    assert check(server, folder, "mob_goat") == (base[0] + 1, base[1] + 5, {"mob_goat"})
    assert check(server, folder, "mob_breeze") == (base[0] + 3, base[1] + 3, {"mob_breeze"})
    assert check(server, folder, "farming")[0] == base[0]
    herd = check(server, folder, "livestock")
    assert herd[0] == base[0] + 8
    assert herd[2] == {"livestock", "mob_chicken", "mob_cow", "mob_goat", "mob_mooshroom",
                       "mob_pig", "mob_sheep"}
    assert check(server, folder, "livestock,mob_cow") == herd
    ice = check(server, folder, "winter")
    assert ice[2] == {"winter", "brewing", "mob_frostbite"}
    assert check(server, folder, "winter,guardians")[0] == ice[0] + 2
    maps = check(server, folder, "cartography")
    assert maps[0] == base[0] and maps[1] > base[1] and maps[2] == {"cartography"}
    assert check(server, folder, "cartography,decorations")[2] == {"cartography", "decorations"}
    excavation = check(server, folder, "archaeology")
    assert excavation[0] == base[0] and excavation[1] > base[1] and excavation[2] == {"archaeology"}
    assert check(server, folder, "archaeology,mob_sniffer")[0] == base[0] + 1
    assert check(server, folder, "fishing,mob_warden")[2] == {"fishing", "mob_warden"}
    machine = check(server, folder, "redstone")
    assert machine[0] == base[0] and machine[1] > base[1] and machine[2] == {"redstone"}
    assert check(server, folder, "redstone,mob_bee")[0] == base[0] + 1
    end = check(server, folder, "end_portal,end_cities")
    assert {"mob_ender_dragon", "ender_pearls", "mob_shulker"} <= end[2]
    raids = check(server, folder, "raids")
    assert {"raids", "villagers", "mob_pillager", "mob_vindicator", "mob_evoker",
            "mob_witch", "mob_ravager", "archery"} <= raids[2]
    assert "villager_trading" not in raids[2]
    assert check(server, folder, "raids,villager_trading")[2] == raids[2] | trade[2]
    trials = check(server, folder, "trial_chambers")
    assert {"mob_breeze", "mob_husk", "mob_silverfish", "mob_stray", "tridents"} <= trials[2]
    assert "end_portal" not in trials[2] and "trial_chambers" not in end[2]
    reject(server, folder, "mob_breez")
    reject(server, folder, "farming,farming")
    full = check(server, folder, "all")
    assert {"pigs", "cows"} <= full[2]
    assert check(server, folder, ",".join(sorted(full[2])))[0] == full[0]
    assert full == check(server, folder, None)
    for index, registry in enumerate(("entities", "items")):
        assert full[index] == len(json.loads((ROOT / f"assets/{registry}.json").read_bytes()))
    reject(server, folder, "magma_cub")
    installed.write_bytes(b"SCULITH-PACK/2\n{}")
    reject(server, folder, "auto")
    installed.unlink()
    assert check(server, folder, "auto") == base
    reject(server, folder, "villager_trading")
    print(f"PASS Sculith pack selection and world guard ({base[:2]} -> {full[:2]})")


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sculith-content-") as tmp:
        verify(binary, Path(tmp))
