#!/usr/bin/env python3
"""Turn a run.sh results directory into Markdown tables (standard library only).

Latency percentiles are k6's, computed over every measured request; nothing is derived from means. Resource figures
come from `docker stats` samples (about one per 2 s per container), grouped by the run phase they fall in.

Usage: python analyze.py results > results/RESULTS.md
"""
from __future__ import annotations

import json
import re
import sys
from collections import defaultdict
from pathlib import Path

UNITS = {"b": 1, "kib": 1024, "kb": 1000, "mib": 1024**2, "mb": 1000**2, "gib": 1024**3, "gb": 1000**3}


def mem_bytes(s: str) -> float:
    m = re.match(r"\s*([\d.]+)\s*([a-zA-Z]+)", s)
    return float(m.group(1)) * UNITS.get(m.group(2).lower(), 1) if m else 0.0


def pct(xs: list[float], p: float) -> float:
    if not xs:
        return float("nan")
    s = sorted(xs)
    k = max(0, min(len(s) - 1, int(round(p / 100 * len(s) + 0.5)) - 1))  # nearest rank
    return s[k]


def short(name: str) -> str:
    for svc in ("memquira", "postgres", "qdrant", "mock"):
        if f"-{svc}-" in name or name.endswith(svc):
            return "engine" if svc == "memquira" else svc
    return name


def main() -> None:
    r = Path(sys.argv[1] if len(sys.argv) > 1 else "results")
    out: list[str] = ["# Memquira performance run", ""]
    env = (r / "environment.txt").read_text(encoding="utf-8", errors="replace") if (r / "environment.txt").exists() else ""
    keep = [l for l in env.splitlines() if re.match(r"(date|Linux|Model name|CPU\(s\)|Thread|Core|Mem:|docker|k6|image|binary|engine warn)", l.strip())]
    out += ["## Environment", "", "```text", *keep, "```", ""]

    steps = []
    for f in sorted(r.glob("*.json")):
        if f.name in ("dataset.json", "mock_stats.json"):
            continue
        try:
            d = json.loads(f.read_text(encoding="utf-8"))
        except ValueError:
            continue
        if isinstance(d, dict) and "op" in d:
            d["step"] = f.stem
            steps.append(d)
    out += ["## Requests (client-observed HTTP latency, ms; mock provider, not model latency)", "",
            "Request path: *engine + stores only* = list and delete. *+ one mock query embedding* = search and context (the",
            "query-embedding cache is off by default and in the production template, so every query is embedded; warm/cold",
            "pools differ only by repeated vs unique query text). *+ mock (extraction, embeddings)* = ingestion. The mock's",
            "own service time is in the last section. None of these includes real model latency.", "",
            "| step | request path | VUs | requests | errors (by status) | error rate | offered req/s | admitted req/s | mean | p50 | p95 | p99 | max | successful-only p50 / p95 / p99 |",
            "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for d in steps:
        lat = d.get("latency_ms") or {}
        f = lambda k: f"{lat[k]:.1f}" if k in lat and lat[k] is not None else "-"
        okl = d.get("ok_latency_ms") or {}
        okcol = " / ".join(f"{okl[k]:.1f}" for k in ("p50", "p95", "p99")) if okl else "-"
        by = d.get("errors_by_status") or {}
        errs = f"{d['errors']}" + (" (" + ", ".join(f"{k}: {v}" for k, v in by.items()) + ")" if by else "")
        offered = d.get("offered_rps", d.get("throughput_rps", 0))
        admitted = d.get("admitted_rps", offered * (1 - d["error_rate"]))
        out.append(f"| {d['step']} | {d.get('path', '-')} | {d['vus']} | {d['requests']} | "
                   f"{errs} | {d['error_rate']:.2%} | {offered:.1f} | {admitted:.1f} | {f('mean')} | {f('p50')} | "
                   f"{f('p95')} | {f('p99')} | {f('max')} | {okcol} |")
    out.append("")

    phases = []
    if (r / "phases.log").exists():
        for line in (r / "phases.log").read_text().splitlines():
            t, name = line.split(" ", 1)
            phases.append((t, name))

    def phase_of(t: str) -> str:
        cur = "before"
        for pt, name in phases:
            if t >= pt:
                cur = name
        return cur

    mem = defaultdict(list)
    cpu = defaultdict(list)
    total_mem = defaultdict(lambda: defaultdict(float))
    if (r / "resources.jsonl").exists():
        for line in (r / "resources.jsonl").read_text(encoding="utf-8").splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            s = row["s"]
            ph = phase_of(row["t"])
            svc = short(s.get("Name", ""))
            mb = mem_bytes(s.get("MemUsage", "0B").split("/")[0]) / 1024**2
            mem[(ph, svc)].append(mb)
            cpu[(ph, svc)].append(float(s.get("CPUPerc", "0%").rstrip("%") or 0))
            if svc != "mock":
                total_mem[ph][row["t"]] += mb
    out += ["## Resources by phase (docker stats; CPU in % of one vCPU)", "",
            "| phase | service | samples | RAM MiB mean | RAM MiB max | CPU % mean | CPU % p95 | CPU % max |",
            "|---|---|---|---|---|---|---|---|"]
    for (ph, svc) in sorted(mem):
        m, c = mem[(ph, svc)], cpu[(ph, svc)]
        out.append(f"| {ph} | {svc} | {len(m)} | {sum(m)/len(m):.1f} | {max(m):.1f} | {sum(c)/len(c):.1f} | {pct(c, 95):.1f} | {max(c):.1f} |")
    out += ["", "Stack RAM (engine + PostgreSQL + Qdrant, summed per sample; the mock and k6 are tools, not part of the stack):", "",
            "| phase | samples | MiB mean | MiB max |", "|---|---|---|---|"]
    for ph, rows in total_mem.items():
        v = list(rows.values())
        out.append(f"| {ph} | {len(v)} | {sum(v)/len(v):.1f} | {max(v):.1f} |")
    out.append("")

    for name, title in (("storage.jsonl", "Storage"), ("startup.jsonl", "Startup to readiness")):
        p = r / name
        if p.exists():
            rows = [json.loads(l) for l in p.read_text(encoding="utf-8").splitlines() if l.strip()]
            if rows:
                keys = [k for k in rows[0] if k != "at"]
                out += [f"## {title}", "", "| " + " | ".join(keys) + " |", "|" + "---|" * len(keys)]
                out += ["| " + " | ".join(str(x.get(k)) for k in keys) + " |" for x in rows]
                out.append("")
    if (r / "mock_stats.json").exists():
        out += ["## Mock provider's own service time (excluded from nothing: it is inside the engine's request time)", "",
                "```json", (r / "mock_stats.json").read_text(encoding="utf-8").strip(), "```", ""]
    print("\n".join(out))


if __name__ == "__main__":
    main()
