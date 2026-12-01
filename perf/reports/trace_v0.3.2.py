#!/usr/bin/env python3
"""Recompute every figure published in REPORT_v0.3.2.md from the raw results and check it.

Usage: python3 trace_v0.3.2.py ../evidence/v0.3.2-2026-11-28
Prints one row per published figure (published value, recomputed value, source) and exits 1 on any mismatch.
Standard library only.
"""
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

R = Path(sys.argv[1] if len(sys.argv) > 1 else "results")
rows = []
failed = 0


def step(name):
    return json.loads((R / f"{name}.json").read_text(encoding="utf-8"))


def check(metric, published, value, source, fmt="{:.1f}"):
    """published is the string the report prints; value is recomputed and formatted with fmt."""
    global failed
    got = fmt.format(value) if not isinstance(value, str) else value
    ok = got == published
    failed += not ok
    rows.append((metric, published, got, source, "ok" if ok else "MISMATCH"))


# ---- resources (docker stats samples grouped by phase; stack = engine + PostgreSQL + Qdrant per sample time)
phases = [l.split(" ", 1) for l in (R / "phases.log").read_text().splitlines() if l.strip()]


def phase_of(t):
    cur = "before"
    for pt, n in phases:
        if t >= pt:
            cur = n
    return cur


UNIT = {"b": 1, "kib": 1024, "mib": 1024**2, "gib": 1024**3, "kb": 1e3, "mb": 1e6, "gb": 1e9}
mem = defaultdict(list)
stack = defaultdict(lambda: defaultdict(float))
for line in (R / "resources.jsonl").read_text(encoding="utf-8").splitlines():
    try:
        r = json.loads(line)
    except ValueError:
        continue
    s = r["s"]
    n = s.get("Name", "")
    svc = "engine" if n.endswith("memquira-1") else "postgres" if "postgres" in n else "qdrant" if "qdrant" in n else "mock"
    m = re.match(r"([\d.]+)\s*([A-Za-z]+)", s.get("MemUsage", "0B"))
    mib = float(m.group(1)) * UNIT[m.group(2).lower()] / 1024**2 if m else 0.0
    ph = phase_of(r["t"])
    mem[(ph, svc)].append(mib)
    if svc != "mock":
        stack[ph][r["t"]] += mib

measured = ["idle", "ingest-ladder", "seed", "reads", "sustained", "delete"]
engine_all = [v for ph in measured for v in mem[(ph, "engine")]]
stack_all = [v for ph in measured for v in stack[ph].values()]
idle_stack = list(stack["idle"].values())
SRC_RES = "resources.jsonl (docker stats MemUsage, phases from phases.log)"

# ---- 1. primary metrics, in the order of the report's headline table
d = step("context-s10k-warm-vus1")
check("context p95, 10,000 memories, 1 client (ms)", "19.1", d["ok_latency_ms"]["p95"], "context-s10k-warm-vus1.json ok_latency_ms.p95")
check("  sample count", "1847", d["ok_latency_ms"]["count"], "context-s10k-warm-vus1.json ok_latency_ms.count", "{}")
check("  errors", "0", d["errors"], "context-s10k-warm-vus1.json errors", "{}")
d = step("search-s1k-warm-vus1")
check("search p50, 1,000 memories, 1 client (ms)", "5.8", d["ok_latency_ms"]["p50"], "search-s1k-warm-vus1.json ok_latency_ms.p50")
check("  sample count", "4646", d["ok_latency_ms"]["count"], "search-s1k-warm-vus1.json ok_latency_ms.count", "{}")
check("engine RAM idle, mean (MiB)", "11", sum(mem[("idle", "engine")]) / len(mem[("idle", "engine")]), SRC_RES + ", idle, engine", "{:.0f}")
check("engine RAM max, all measured phases (MiB)", "99", max(engine_all), SRC_RES + ", engine", "{:.0f}")
check("engine + PostgreSQL + Qdrant max (MiB)", "469", max(stack_all), SRC_RES + ", per-sample sum", "{:.0f}")
d = step("sustained-context-s10k-warm-vus16")
check("sustained context: requests", "46078", d["requests"], "sustained-context-s10k-warm-vus16.json requests", "{}")
check("sustained context: errors", "0", d["errors"], "sustained-context-s10k-warm-vus16.json errors", "{}")
check("sustained context: clients", "16", d["vus"], "sustained-context-s10k-warm-vus16.json vus", "{}")
check("sustained context: measured seconds", "600", d["duration_s"], "sustained-context-s10k-warm-vus16.json duration_s", "{}")
check("sustained context: admitted req/s", "76.8", d["admitted_rps"], "sustained-context-s10k-warm-vus16.json admitted_rps")
check("sustained context: p50 (ms)", "205", d["ok_latency_ms"]["p50"], "sustained-context-s10k-warm-vus16.json ok_latency_ms.p50", "{:.0f}")
check("sustained context: p95 (ms)", "250", d["ok_latency_ms"]["p95"], "sustained-context-s10k-warm-vus16.json ok_latency_ms.p95", "{:.0f}")
check("sustained context: p99 (ms)", "274", d["ok_latency_ms"]["p99"], "sustained-context-s10k-warm-vus16.json ok_latency_ms.p99", "{:.0f}")
startup = [json.loads(l) for l in (R / "startup.jsonl").read_text().splitlines() if l.strip()]
restarts = [s["ready_ms"] for s in startup if s["label"].startswith("restart")]
check("restart to ready, 5 restarts (ms)", "750-812", f"{min(restarts)}-{max(restarts)}", "startup.jsonl ready_ms (restart 1-5)")
check("first start on empty databases (ms)", "1290", startup[0]["ready_ms"], "startup.jsonl ready_ms (first start)", "{}")
env = (R / "environment.txt").read_text(encoding="utf-8", errors="replace")
b = int(re.search(r"binary /usr/local/bin/memquira-api (\d+) bytes", env).group(1))
check("memquira-api binary (MB, decimal)", "50.1", b / 1e6, "environment.txt binary /usr/local/bin/memquira-api")
img_host = int(re.search(r"image memquira-api:0.3.2 \S+ (\d+) bytes", env).group(1))
check("image size, benchmark host containerd store (MB)", "166.6", img_host / 1e6, "environment.txt image memquira-api:0.3.2")
bh = R / "build-host-image.txt"
if bh.exists():
    img_build = int(re.search(r"size_bytes (\d+)", bh.read_text()).group(1))
    check("image size, build host (MB)", "163.0", img_build / 1e6, "build-host-image.txt size_bytes")

# ---- 2. supporting figures used in the report text
for name, pub_p50, pub_p95 in [("search-s10k-warm-vus1", "19.0", "21.3"), ("search-s1k-cold-vus1", "6.8", "7.9"),
                               ("search-t100-warm-vus1", "4.5", "5.3"), ("context-s10k-warm-vus16", "195.3", "241.8")]:
    d = step(name)
    check(f"{name} p50 (ms)", pub_p50, d["ok_latency_ms"]["p50"], f"{name}.json ok_latency_ms.p50")
    check(f"{name} p95 (ms)", pub_p95, d["ok_latency_ms"]["p95"], f"{name}.json ok_latency_ms.p95")
for name, pub in [("search-s10k-warm-vus16", "64.3"), ("context-s10k-warm-vus16", "80.7"),
                  ("overload-search-s10k-warm-vus64", "61.6"), ("overload-context-s10k-warm-vus64", "72.7"),
                  ("ingest-ladder-vus1", "9.5"), ("ingest-ladder-vus4", "39.2"), ("seed-del-vus8", "18.4")]:
    check(f"{name} admitted req/s", pub, step(name)["admitted_rps"], f"{name}.json admitted_rps")
for name, pub in [("overload-search-s10k-warm-vus64", "2172"), ("overload-context-s10k-warm-vus64", "3656")]:
    d = step(name)
    check(f"{name} 503 responses", pub, d["errors_by_status"].get("503", 0), f"{name}.json errors_by_status.503", "{}")
    check(f"{name} non-503 errors", "0", d["errors"] - d["errors_by_status"].get("503", 0), f"{name}.json errors", "{}")
for name in ["overload-search-s10k-warm-vus32", "overload-context-s10k-warm-vus32"]:
    check(f"{name} errors", "0", step(name)["errors"], f"{name}.json errors", "{}")
check("delete one memory p50, 1 client (ms)", "6.9", step("delete-vus1")["ok_latency_ms"]["p50"], "delete-vus1.json ok_latency_ms.p50")
check("ingest 1 client p50 (ms)", "104.5", step("ingest-ladder-vus1")["ok_latency_ms"]["p50"], "ingest-ladder-vus1.json ok_latency_ms.p50")
lists = [step(f"list-{ds}-vus1")["ok_latency_ms"]["p50"] for ds in ("s1k", "s10k", "t100")]
check("list (50) p50 range, 1 client (ms)", "1.2-6.3", f"{min(lists):.1f}-{max(lists):.1f}", "list-*-vus1.json ok_latency_ms.p50")
check("engine RAM during sustained, min-max (MiB)", "97-99", f"{min(mem[('sustained','engine')]):.0f}-{max(mem[('sustained','engine')]):.0f}", SRC_RES + ", sustained, engine")
check("stack RAM idle, mean (MiB)", "71", sum(idle_stack) / len(idle_stack), SRC_RES + ", idle, per-sample sum", "{:.0f}")
sl = (R / "slice_stats.txt").read_text()
check("stack cgroup memory.max (bytes)", "4294967296", re.search(r"memory\.max (\d+)", sl).group(1), "slice_stats.txt memory.max")
check("stack cgroup peak incl. page cache (MiB)", "1504", int(re.search(r"memory\.peak (\d+)", sl).group(1)) / 1024**2, "slice_stats.txt memory.peak", "{:.0f}")
check("stack cgroup OOM kills", "0", re.search(r"oom_kill (\d+)", sl).group(1), "slice_stats.txt memory.events oom_kill")
check("stack cgroup CPUs", "0,2", re.search(r"cpuset\.cpus\.effective (\S+)", sl).group(1), "slice_stats.txt cpuset.cpus.effective")
check("vector dimensions", "1536", re.search(r'memcore_vectors vectors=\{"size":(\d+)', env).group(1), "environment.txt vector collections")
check("engine warn+error log lines", "0", re.search(r"engine warn\+error log lines: (\d+)", env).group(1), "environment.txt")
st = [json.loads(l) for l in (R / "storage.jsonl").read_text().splitlines() if l.strip()]
s27 = next(s for s in st if s["label"] == "after seeding del")
check("memories stored at peak (fact vectors)", "27000", s27["fact_points"], "storage.jsonl after seeding del fact_points", "{}")
check("PostgreSQL database at 27,000 (MB)", "147.1", s27["postgres_db_bytes"] / 1e6, "storage.jsonl postgres_db_bytes")
check("PostgreSQL on disk at 27,000 (MB)", "355.9", s27["postgres_disk_bytes"] / 1e6, "storage.jsonl postgres_disk_bytes")
check("Qdrant allocated at 27,000 (MB)", "440.5", s27["qdrant_disk_bytes"] / 1e6, "storage.jsonl qdrant_disk_bytes")
check("Qdrant apparent at 27,000 (MB)", "1172.0", s27["qdrant_apparent_bytes"] / 1e6, "storage.jsonl qdrant_apparent_bytes")
mk = json.loads((R / "mock_stats.json").read_text())
check("mock embedding requests", "423300", mk["embeddings"]["count"], "mock_stats.json embeddings.count", "{}")
check("mock embedding mean service time (ms)", "0.87", mk["embeddings"]["mean_ms"], "mock_stats.json embeddings.mean_ms", "{:.2f}")
ds = json.loads((R / "dataset.json").read_text())
check("dataset seed", "20261128", ds["seed"], "dataset.json seed", "{}")
check("writes in the run", "27000", ds["writes"], "dataset.json writes", "{}")
reads = sum(step(f.stem)["requests"] for f in R.glob("*.json")
            if f.stem.startswith(("search-", "context-", "list-", "overload-", "sustained-")))
check("measured read requests, end of seeding to end of deletes", "392018", reads, "step files requests (search, context, list, overload, sustained)", "{}")
sc = sum(step(f.stem)["requests"] for f in R.glob("*.json")
         if f.stem.startswith(("search-", "context-", "overload-", "sustained-", "post-restart-")))
check("measured search + context requests, whole run", "207826", sc, "step files requests (search, context, overload, sustained, post-restart)", "{}")

w = max(len(r[0]) for r in rows)
print(f"{'figure':<{w}}  published  recomputed  status    source")
for m, p, g, s, st_ in rows:
    print(f"{m:<{w}}  {p:<9}  {g:<10}  {st_:<8}  {s}")
print(f"\n{len(rows)} figures, {failed} mismatches")

# ---- 3. every table row of the report, rebuilt from the raw files and compared with the report text
report = (Path(__file__).resolve().parent / "REPORT_v0.3.2.md").read_text(encoding="utf-8")
cpu = defaultdict(list)
for line in (R / "resources.jsonl").read_text(encoding="utf-8").splitlines():
    try:
        r = json.loads(line)
    except ValueError:
        continue
    if r["s"].get("Name", "").endswith("memquira-1"):
        cpu[phase_of(r["t"])].append(float(r["s"].get("CPUPerc", "0%").rstrip("%") or 0))


def table_row(name, label):
    d = step(name)
    l = d.get("ok_latency_ms") or d.get("latency_ms") or {}
    by = d.get("errors_by_status") or {}
    errs = f"{d['errors']}" + (" (" + ", ".join(f"{k}: {v}" for k, v in by.items()) + ")" if by else "")
    return (f"| {label} | {d['vus']} | {d['requests']:,} | {errs} | {d.get('offered_rps', 0):.1f} | {d.get('admitted_rps', 0):.1f} | "
            f"{l.get('mean', 0):.1f} | {l.get('p50', 0):.1f} | {l.get('p95', 0):.1f} | {l.get('p99', 0):.1f} |")


expected = []
for ds_, dn in (("s1k", "1 × 1,000"), ("s10k", "1 × 10,000"), ("t100", "100 × 100")):
    for op in ("search", "context"):
        for pool in ("warm", "cold"):
            for v in (1, 4, 16):
                expected.append((f"{op}-{ds_}-{pool}-vus{v}", f"{op}, {dn}, {'repeated' if pool == 'warm' else 'unique'} queries"))
    for v in (1, 4, 16):
        expected.append((f"list-{ds_}-vus{v}", f"list (50), {dn}"))
for op in ("search", "context"):
    for v in (32, 64):
        expected.append((f"overload-{op}-s10k-warm-vus{v}", f"{op}, 1 × 10,000, repeated queries"))
for v in (1, 4, 8, 16):
    expected.append((f"ingest-ladder-vus{v}", "ingest (one message → one memory)"))
for ds_ in ("s1k", "s10k", "t100", "del"):
    expected.append((f"seed-{ds_}-vus8", f"ingest, seeding {ds_}"))
expected += [("delete-vus1", "delete one memory"), ("delete-vus8", "delete one memory"),
             ("sustained-context-s10k-warm-vus16", "sustained context (10 min)"),
             ("post-restart-context-s10k-cold-vus1", "context after the restarts, unique queries")]
lines = [table_row(n, l) for n, l in expected]
for ph in ("idle", "ingest-ladder", "seed", "reads", "sustained", "delete"):
    e = mem[(ph, "engine")]; pg = mem[(ph, "postgres")]; q = mem[(ph, "qdrant")]; stv = list(stack[ph].values()); c = cpu[ph]
    lines.append(f"| {ph} | {sum(e)/len(e):.0f} / {max(e):.0f} | {max(pg):.0f} | {max(q):.0f} | {max(stv):.0f} | {sum(c)/len(c):.0f} |")
for x in st:
    lines.append(f"| {x['label']} | {x.get('fact_points')} | {x.get('episode_points')} | {x.get('postgres_db_bytes', 0)/1e6:.1f} MB | "
                 f"{(x.get('postgres_disk_bytes') or 0)/1e6:.1f} MB | {(x.get('qdrant_disk_bytes') or 0)/1e6:.1f} MB | "
                 f"{(x.get('qdrant_apparent_bytes') or 0)/1e6:.1f} MB |")
report_rows = {l for l in report.splitlines() if l.startswith("| ")}
missing = [l for l in lines if l not in report_rows]
for l in missing:
    print("TABLE ROW NOT IN REPORT:", l)
print(f"{len(lines)} table rows rebuilt from raw files, {len(missing)} not matching the report")
sys.exit(1 if failed or missing else 0)
