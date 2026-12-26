"""Linux process counters used by the shared-world and movement workloads."""

import os
from pathlib import Path


def process_counters(pid):
    """Return process CPU seconds and the lifetime RSS high-water mark in MiB when available."""
    proc = Path("/proc") / str(pid)
    counters = {}
    try:
        # The comm field is parenthesized and may itself contain spaces or a closing parenthesis.
        fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
        counters["cpu_s"] = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
        for line in (proc / "status").read_text().splitlines():
            if line.startswith("VmHWM:"):
                counters["peak_rss_mib"] = int(line.split()[1]) / 1024
                break
    except (OSError, AttributeError, IndexError, ValueError, ZeroDivisionError):
        pass  # A process may exit while the driver is collecting a sample.
    return counters
