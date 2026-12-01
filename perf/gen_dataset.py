#!/usr/bin/env python3
"""Generate the synthetic benchmark dataset (standard library only, deterministic).

Every sentence is assembled from the original word lists below: no third-party or proprietary text. The same seed
always gives byte-identical output.

Output (JSON Lines, one record per line) in --out:
  writes.jsonl   {"user_id", "message_id", "content"}     one message = one memory write
  queries.jsonl  {"user_id", "query", "pool"}              pool "warm" (a small set repeated) or "cold" (each unique)

Datasets (user id prefix: size):
  s1k   1 user  x  1,000 memories
  s10k  1 user  x 10,000 memories
  t100  100 users x 100 memories (multi-tenant: every query is filtered to one user of many)
  del   1 user  x  2,000 memories (deleted during the run)
  ing   ingestion-only user (written during the ingestion ladder, never read)

Usage: python gen_dataset.py --out data [--seed 20261128] [--scale 1.0]
"""
from __future__ import annotations

import argparse
import json
import random
from pathlib import Path

NAMES = [
    "Avel", "Brin", "Corra", "Dovan", "Elsi", "Farro", "Gessa", "Halden", "Iril", "Jorvi", "Kesta", "Lumo",
    "Marn", "Nessa", "Orrin", "Pella", "Quill", "Rosk", "Sefa", "Tarro", "Ulva", "Venn", "Wyla", "Yorr",
]
PLACES = [
    "the harbour market", "the north library", "the glass studio", "the river trail", "the old observatory",
    "the night bakery", "the tram depot", "the hill garden", "the robotics lab", "the jazz cellar",
    "the ferry pier", "the chess club", "the climbing gym", "the seed bank", "the print shop", "the tea house",
]
THINGS = [
    "a blue kayak", "sourdough bread", "a mechanical keyboard", "watercolour paints", "a vintage radio",
    "trail shoes", "a cast-iron pan", "a telescope", "a ceramic teapot", "a folding bike", "a linen notebook",
    "a drone kit", "oolong tea", "a violin", "a wool scarf", "a solar lantern", "a bonsai tree", "a chess set",
]
TOPICS = [
    "graph databases", "bird migration", "Rust async runtimes", "ancient pottery", "tidal energy", "jazz harmony",
    "urban beekeeping", "sailing knots", "compiler design", "fermentation", "glacier mapping", "typography",
    "orbital mechanics", "soil chemistry", "film restoration", "railway history", "wind tunnels", "origami",
]
DAYS = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]
MONTHS = ["January", "March", "April", "June", "August", "September", "October", "December"]

TEMPLATES = [
    ("preference", "I prefer {thing} over anything else when I visit {place}."),
    ("preference", "My favourite subject to read about is {topic}, especially on {day} evenings."),
    ("profile", "I work as a volunteer at {place} and my colleague there is {name}."),
    ("project", "I am building a small project about {topic} with {name}, due in {month}."),
    ("task", "Remind me to bring {thing} to {place} on {day}."),
    ("goal", "This year I want to learn {topic} well enough to teach {name}."),
    ("knowledge", "{name} told me that {place} opens early on {day} mornings."),
    ("skill", "I can repair {thing} and I once taught {name} how to do it."),
    ("other", "Last {month} I lost {thing} near {place} and {name} found it."),
]
WARM_QUERIES = [
    "What do I prefer when I visit places?", "Who is my colleague?", "What project am I building?",
    "What should I bring and where?", "What do I want to learn this year?", "When does it open early?",
    "What can I repair?", "What did I lose?", "What do I like to read about?", "Who found what I lost?",
]


def sentence(rng: random.Random, serial: int) -> tuple[str, str]:
    memory_type, template = rng.choice(TEMPLATES)
    text = template.format(
        name=rng.choice(NAMES), place=rng.choice(PLACES), thing=rng.choice(THINGS), topic=rng.choice(TOPICS),
        day=rng.choice(DAYS), month=rng.choice(MONTHS),
    )
    # A serial keeps every sentence unique (and below the engine's near-duplicate threshold).
    return memory_type, f"{text} (note {serial})"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--seed", type=int, default=20261128)
    ap.add_argument("--scale", type=float, default=1.0, help="multiply every dataset size (rehearsals use < 1)")
    args = ap.parse_args()
    rng = random.Random(args.seed)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    def n(x: int) -> int:
        return max(1, int(x * args.scale))

    datasets = {"s1k": (1, n(1000)), "s10k": (1, n(10000)), "t100": (n(100), n(100)), "del": (1, n(2000)),
                "ing": (1, n(4000))}
    serial = 0
    with (out / "writes.jsonl").open("w", encoding="utf-8", newline="\n") as w:
        for prefix, (users, per_user) in datasets.items():
            for u in range(users):
                user = f"bench-{prefix}-{u:03d}"
                for i in range(per_user):
                    serial += 1
                    _, content = sentence(rng, serial)
                    w.write(json.dumps({"dataset": prefix, "user_id": user, "message_id": f"{user}-m{i:05d}",
                                        "content": content}) + "\n")
    with (out / "queries.jsonl").open("w", encoding="utf-8", newline="\n") as q:
        for prefix, (users, _) in datasets.items():
            if prefix in ("del", "ing"):
                continue
            for k in range(2000):
                user = f"bench-{prefix}-{rng.randrange(users):03d}"
                q.write(json.dumps({"dataset": prefix, "user_id": user, "pool": "warm",
                                    "query": WARM_QUERIES[k % len(WARM_QUERIES)]}) + "\n")
                _, text = sentence(rng, 10_000_000 + k)
                q.write(json.dumps({"dataset": prefix, "user_id": user, "pool": "cold",
                                    "query": f"What do you know about this: {text}"}) + "\n")
    print(json.dumps({"seed": args.seed, "scale": args.scale, "datasets": datasets, "writes": serial}))


if __name__ == "__main__":
    main()
