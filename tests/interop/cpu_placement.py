"""Explicit Linux logical-CPU separation for local benchmark processes."""
from dataclasses import dataclass
import os
import re
import sys


def parse_cpu_list(text):
    if not text or len(text) > 8192:
        raise ValueError("supply a bounded CPU list such as 2,4-5")
    cpus = set()
    for item in text.split(","):
        if not re.fullmatch(r"[0-9]{1,4}(?:-[0-9]{1,4})?", item):
            raise ValueError("use comma-separated logical CPU IDs or ranges")
        first, _, last = item.partition("-")
        start, stop = int(first), int(last or first)
        if start > stop or stop >= 8192:
            raise ValueError("invalid logical CPU range")
        for cpu in range(start, stop + 1):
            if cpu in cpus:
                raise ValueError("duplicate logical CPU ID")
            cpus.add(cpu)
    return cpus


@dataclass(frozen=True)
class CpuPlacement:
    server: frozenset
    load: frozenset

    @staticmethod
    def build(server, load, available):
        if server is None and load is None:
            return None
        if server is None or load is None:
            raise ValueError("provide both server and load CPU masks")
        if not available:
            raise ValueError("CPU placement requires a Linux affinity-capable host")
        server, load = parse_cpu_list(server), parse_cpu_list(load)
        if server & load:
            raise ValueError("server and load CPU masks overlap")
        if not (server | load) <= available:
            raise ValueError("requested logical CPUs are not available to this process")
        return CpuPlacement(frozenset(server), frozenset(load))

    @staticmethod
    def launch(script, mask, command):
        return [sys.executable, os.fspath(script), ",".join(map(str, sorted(mask))), *command]

    def verify(self, server_pid, load_pid=None):
        actual_server = os.sched_getaffinity(server_pid)
        actual_supervisor = os.sched_getaffinity(0)
        if actual_server != self.server or actual_supervisor != self.load:
            raise RuntimeError("benchmark CPU affinity changed or was not applied")
        if load_pid is not None and os.sched_getaffinity(load_pid) != self.load:
            raise RuntimeError("Bedrock load process did not inherit the load CPU mask")
        return {"server_logical_cpus": sorted(actual_server), "load_logical_cpus": sorted(actual_supervisor)}


if __name__ == "__main__":
    if len(sys.argv) < 3 or not os.path.isabs(sys.argv[2]):
        raise SystemExit("usage: cpu_placement.py CPU_LIST /absolute/executable [args ...]")
    requested = parse_cpu_list(sys.argv[1])
    os.sched_setaffinity(0, requested)
    if os.sched_getaffinity(0) != requested:
        raise SystemExit("unable to apply the selected logical CPU set exactly")
    os.execv(sys.argv[2], sys.argv[2:])
