"""Diagnostic only: attribute the unchanged pinned baseline's 100-client run.
No timing from this instrumented run may be used as a scored A/B result.
"""
import argparse
import csv
import json
import os
import statistics
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PIN = "a42d1755d00a4188d24056f6d78c68a55dd21d6b"
sys.path.insert(0, str(ROOT / "baseline/tests/interop"))
import movement_compare as mc
from world_ticks import read_world
from tick_costs import records, distribution, PRELUDE, PLAYER, INPUT

def summarize(output, row):
    ticks_path = output.with_suffix(".ticks.tsv")
    with ticks_path.open(newline="") as f:
        data = csv.reader(f, delimiter="\t")
        header = next(data)
        if len(header) != 5 or header[:2] != ["meta", "1"] or header[3] != "0":
            raise ValueError("invalid tick profile")
        worlds = {r[1] for r in data if r[0] == "world"}
    if len(worlds) != 1:
        raise ValueError("expected exactly one measured world")
    world = worlds.pop()
    selected = {t.number:t for t in read_world(ticks_path, world)
                if row["first_tick"] <= t.number <= row["last_tick"]}
    if len(selected) != row["completed_ticks"] or any(t.players != 100 for t in selected.values()):
        raise ValueError("incomplete selected tick window")
    counts = selected.keys()
    player = records(output.with_suffix(".player.tsv"), "player", world, counts, header[2], len(PLAYER)+len(INPUT))
    prelude = records(output.with_suffix(".prelude.tsv"), "prelude", world, counts, header[2], len(PRELUDE))
    phases=[]; inputs=[]
    for n,t in selected.items():
        if t.phases_ns is None:
            raise ValueError("missing world phases")
        pre, snapshot, visibility, packets = t.phases_ns
        if sum(prelude[n]) != pre:
            raise ValueError("prelude phases inconsistent")
        p=player[n][:len(PLAYER)]
        detail=player[n][len(PLAYER):]
        if detail[0]+detail[4] > p[0] or max(detail[1:3])>detail[0] or max(detail[5:7])>detail[4]:
            raise ValueError("nested input phases inconsistent")
        parts={"movement_between_ticks":t.movement_ns,**dict(zip(PRELUDE,prelude[n],strict=True)),
               **dict(zip(PLAYER,p,strict=True)),"tracker_snapshot":snapshot,
               "tracker_visibility":visibility,"tracker_packets":packets}
        residual=t.work_ns-sum(parts.values())
        if residual<0:
            raise ValueError("overlapping or invalid phase measurements")
        parts["other"]=residual
        phases.append(parts); inputs.append(dict(zip(INPUT,detail,strict=True)))
    return dict(tick_count=len(phases),mean_work_ms=statistics.mean(t.work_ns for t in selected.values())/1e6,
                phase_ms=distribution(phases),nested_input=distribution(inputs),client=row)

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--server",type=Path,required=True)
    p.add_argument("--client",type=Path,required=True)
    p.add_argument("--output",type=Path,required=True)
    args=p.parse_args()
    server=args.server.resolve(strict=True); client=args.client.resolve(strict=True)
    assert subprocess.check_output([server,"--build-revision"],text=True).strip()==PIN
    out=args.output.resolve();out.mkdir(parents=True,exist_ok=False)
    original=mc.settings
    def seeded(kind,root,port):
        result=original(kind,root,port)
        with (root/"server.properties").open("a",encoding="utf8") as f:
            f.write('engine.seed="0"\n')
        return result
    mc.settings=seeded
    report={"baseline":PIN,"diagnostic_only":True,"trials":[],"errors":[]}
    for i in range(3):
        name=f"{i+1:02d}-baseline-profile"
        output=out/f"{name}.json"
        os.environ["SCULITH_BENCH_PLAYER_PHASES_OUTPUT"]=str(output.with_suffix(".player.tsv"))
        os.environ["SCULITH_BENCH_PRELUDE_PHASES_OUTPUT"]=str(output.with_suffix(".prelude.tsv"))
        try:
            row=mc.run("sculith",server,client,out,name,100,True,2259)
            result=summarize(output,row)
            report["trials"].append(result)
            print("DIAGNOSTIC_PHASES",json.dumps(result,separators=(",",":")),flush=True)
        except Exception as e:
            report["errors"].append({"trial":name,"error":str(e)})
            print("DIAGNOSTIC_ERROR",name,str(e),flush=True)
        (out/"profile_report.json").write_text(json.dumps(report,indent=2,allow_nan=False)+"\n")
    return int(bool(report["errors"]))

if __name__=="__main__":
    sys.exit(main())
