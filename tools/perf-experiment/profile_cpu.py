"""CPU thread attribution diagnostic only. Same pinned server and play workload."""
import argparse
import json
import os
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PIN = "a42d1755d00a4188d24056f6d78c68a55dd21d6b"
sys.path.insert(0, str(ROOT / "baseline/tests/interop"))
import movement_compare as mc

HZ = os.sysconf("SC_CLK_TCK")


def parse_stat(line):
    left, right = line.rfind(")"), line.index("(")
    fields = line[left + 2:].split()
    return (line[:right].strip(), fields[19], line[right+1:left],
            int(fields[11])+int(fields[12]))


def snapshot(pid):
    base = Path("/proc") / str(pid)
    start = time.time_ns()
    total = parse_stat((base / "stat").read_text())[3]
    threads = []
    for entry in (base / "task").iterdir():
        try:
            threads.append(parse_stat((entry / "stat").read_text()))
        except (FileNotFoundError, ProcessLookupError):
            continue
    return dict(unix_ns=(start+time.time_ns())//2, total_ticks=total, threads=threads)


def summarize(samples, start, seconds):
    a,b = (min(samples,key=lambda s:abs(s["unix_ns"]-t)) for t in
           (start,start+seconds*1_000_000_000))
    boundary=max(abs(a["unix_ns"]-start),abs(b["unix_ns"]-start-seconds*1_000_000_000))
    if boundary>600_000_000 or b["unix_ns"]<=a["unix_ns"]:
        raise ValueError("invalid CPU sampling boundary")
    before={(t[0],t[1]):t for t in a["threads"]}
    after={(t[0],t[1]):t for t in b["threads"]}
    groups={}
    for key in before.keys() & after.keys():
        old,new=before[key],after[key]
        delta=new[3]-old[3]
        if delta<0: raise ValueError("thread CPU counter reversed")
        name=new[2]
        if name.rsplit("-",1)[-1].isdigit():
            name=name.rsplit("-",1)[0]
        groups[name]=groups.get(name,0)+delta
    total=b["total_ticks"]-a["total_ticks"]
    if total<=0: raise ValueError("no measured CPU work")
    attributed=sum(groups.values())
    return dict(total_cpu_s=total/HZ,thread_cpu_s={k:v/HZ for k,v in sorted(groups.items(),key=lambda x:-x[1])},
                attributed_fraction=attributed/total,unattributed_cpu_s=(total-attributed)/HZ,
                measurement_seconds=(b["unix_ns"]-a["unix_ns"])/1e9,boundary_error_ms=boundary/1e6,
                start_threads=len(before),end_threads=len(after),stable_threads=len(before.keys()&after.keys()))


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--server",type=Path,required=True)
    p.add_argument("--client",type=Path,required=True)
    p.add_argument("--output",type=Path,required=True)
    args=p.parse_args()
    server=args.server.resolve(strict=True); client=args.client.resolve(strict=True)
    if subprocess.check_output([server,"--build-revision"],text=True).strip()!=PIN:
        raise ValueError("wrong baseline revision")
    out=args.output.resolve();out.mkdir(parents=True,exist_ok=False)
    original_settings=mc.settings
    original_client=mc.run_client
    def seeded(kind,root,port):
        marker=original_settings(kind,root,port)
        with (root/"server.properties").open("a",encoding="utf8") as f:
            f.write('engine.seed="0"\n')
        return marker
    mc.settings=seeded
    report={"baseline":PIN,"diagnostic_only":True,"trials":[],"errors":[]}
    for i in range(3):
        name=f"{i+1:02d}-baseline-cpu"
        points=[]; errors=[]
        def monitored(cmd,root,stream,server_proc,samples):
            done=threading.Event()
            def poll():
                while not done.is_set():
                    try:
                        points.append(snapshot(server_proc.pid))
                    except OSError as exc:
                        errors.append(str(exc))
                    done.wait(0.5)
            worker=threading.Thread(target=poll,daemon=True)
            worker.start()
            try: return original_client(cmd,root,stream,server_proc,samples)
            finally:
                done.set();worker.join()
        mc.run_client=monitored
        try:
            row=mc.run("sculith",server,client,out,name,100,True,2259)
            profile=summarize(points,row["start_unix_ns"],60)
            result={"name":name,"profile":profile,"client":row,"sample_count":len(points),"sample_errors":errors}
            report["trials"].append(result)
            print("CPU_DIAGNOSTIC",json.dumps(result,separators=(",",":")),flush=True)
        except Exception as exc:
            report["errors"].append({"trial":name,"error":str(exc)})
            print("CPU_DIAGNOSTIC_ERROR",name,str(exc),flush=True)
        (out/f"{name}.thread-samples.json").write_text(json.dumps(points,allow_nan=False))
        (out/"cpu_profile_report.json").write_text(json.dumps(report,indent=2,allow_nan=False)+"\n")
    return int(bool(report["errors"]))

if __name__=="__main__":
    sys.exit(main())
