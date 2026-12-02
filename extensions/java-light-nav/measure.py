"""Sample Linux process groups or descendant trees without including the driver."""
import os
from pathlib import Path

PAGE = os.sysconf("SC_PAGE_SIZE")
HZ = os.sysconf("SC_CLK_TCK")


def sample(roots, *, groups=False, extra_roots=()):
    processes = {}
    for path in Path("/proc").glob("[0-9]*/stat"):
        try:
            stat = path.read_text().rsplit(")", 1)[1].split()
            if stat[0] == "Z":
                continue
            processes[int(path.parent.name)] = (
                int(stat[1]), int(stat[2]), max(0, int(stat[21])) * PAGE,
                sum(int(stat[i]) for i in (11, 12, 13, 14)),
            )
        except (OSError, IndexError, ValueError):
            continue

    roots = set(roots)
    seen = ({pid for pid, value in processes.items() if value[1] in roots}
            if groups else roots.intersection(processes))
    seen.update(set(extra_roots).intersection(processes))
    while (children := {pid for pid, value in processes.items() if value[0] in seen} - seen):
        seen |= children
    return {
        "processes": len(seen),
        "rss_mib": round(sum(processes[pid][2] for pid in seen) / 2**20, 2),
        "cpu_seconds": round(sum(processes[pid][3] for pid in seen) / HZ, 3),
    }
