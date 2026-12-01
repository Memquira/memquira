# Memquira 0.3.2 engine performance

**Synthetic workload · mock model provider · one run on 2026-11-28**

This report measures the open-source Memquira engine, version 0.3.2, together with the two stores it runs on
(PostgreSQL and Qdrant). It does **not** measure:
- language-model or embedding-model time;
- the hosted service;
- any other system.

Every figure below can be recomputed from the raw files with one script (see [Traceability](#traceability)).

## At a glance

| Figure | Value | Conditions | Samples |
|---|---|---|---|
| Context retrieval, p95 | **19.1 ms** | 10,000 memories in one user, 1 client | 1,847 requests |
| Search, median | **5.8 ms** | 1,000 memories in one user, 1 client, repeated query text (unique text: 6.8 ms) | 4,646 requests |
| Engine memory, idle | **11 MiB** | after first start, empty databases | 60 s of samples |
| Engine memory, maximum under load | **99 MiB** | highest sample across all load phases | samples every ~3 s for 61 min |
| Engine + PostgreSQL + Qdrant, maximum, excluding page cache | **469 MiB** | highest per-sample sum of `docker stats` usage across all load phases | same |
| Same three, cgroup peak including page cache | **1,504 MiB** | peak of the shared stack cgroup (cap 4,096 MiB); 0 out-of-memory events | whole run |
| Sustained context load | **46,078 requests, 0 errors** | 10 minutes, 16 clients, 10,000 memories | 46,078 requests |
| Sustained context throughput | **76.8 req/s** | same 10 minutes; every request succeeded, so offered = admitted | 46,078 requests |
| Restart to ready | **0.75–0.81 s** | five restarts with about 25,500 memories stored | 5 restarts |
| First start to ready | **1.29 s** | empty databases, including the database migrations | 1 start |
| Native binary | **50 MB** | `memquira-api`, Linux x86-64 (50,092,472 bytes) | — |
| Container image | **163 MB** | `memquira-api:0.3.2`, 163,024,123 bytes on the build host (166.6 MB on the benchmark host's containerd store) | — |

Latency figures are client-observed HTTP times for successful requests. Search and context each include one call to
a local mock embedding service (mean service time 0.87 ms).

In the sustained run:
- p50 was 205 ms;
- p95 was 250 ms;
- p99 was 274 ms.

Those times reflect 16 clients queueing on one CPU core.

## What these numbers are, and are not

- **Synthetic workload.** Original generated sentences (seed 20261128), one fact per message, no real conversations.
  No third-party dataset is used.
- **Mock model provider.** A deterministic local service answers the engine's extraction, classification and embedding
  calls in about a millisecond.
  - **No figure includes external model latency.**
  - With a real provider, every write waits for extraction and embedding.
  - Every search and context request waits for one query embedding, because the production template has no
    query-embedding cache.
- **Realistic vectors.** The mock returns 1,536-dimension embeddings, the size of common hosted embedding models.
  Qdrant stores them as 1,536-dimension Cosine vectors with HNSW (m 16, ef_construct 100).
- **Hardware and CPU affinity.** One AWS c7i.xlarge: Intel Xeon Platinum 8488C, 4 vCPUs (2 cores × 2 threads).
  - The engine, PostgreSQL and Qdrant were pinned to the two hyperthreads of one physical core (CPUs 0 and 2).
  - The load generator and the mock ran on the other core.
- **Memory cap.**
  - The three stack containers shared one cgroup capped at 4 GiB, with swap off.
  - Each container also had its own 1 GiB limit (the production template's).
  - The mock and the load generator were outside the cap.
- **Concurrency.** Closed-loop clients (k6): each client sends its next request when the previous one returns.
  - Normal steps ran at 1, 4 and 16 clients.
  - Overload steps ran at 32 and 64.
  - The sustained run used 16.
- **Successful requests versus overload responses.** The engine admits 16 reads and 4 writes at a time (production
  template). Above that it queues, then refuses with `503`.
  - Latency is reported for successful requests only.
  - Refusals are counted separately.
  - Offered and admitted rates are given separately.
- **Engine versus engine and storage.**
  - "Engine" is the Memquira process alone.
  - "Stack" is the engine plus PostgreSQL plus Qdrant.
  - Memory is `docker stats` usage, sampled about every 3 s, which excludes page cache.
- **Sample counts.**
  - Each read step ran 10 s of warm-up (not measured), then 30 s measured.
  - Every table row gives its request count.
  - This is one run, so run-to-run variance is not measured.

**This report does not claim:**
- production end-to-end latency;
- the hosted service's performance;
- minimum or recommended hardware. One physical core and a 4 GiB cap are the test conditions, not a sizing guide.

It makes no comparison with other systems.

## Configuration

| Item | Value |
|---|---|
| Engine | Memquira 0.3.2, image `memquira-api:0.3.2` (release commit `8c28846`, features `postgres,qdrant`) |
| Stores | PostgreSQL 16.14, Qdrant 1.18.0 (digest-pinned images) |
| Engine settings | The production template (`.env.production.example`). Benchmark changes only: a static API key, rate limiting and quotas off, plain-HTTP access to the local mock |
| Host | AWS c7i.xlarge, us-east-1, Ubuntu 24.04, Linux 7.0, Docker 29; load generator k6 1.1.0 |
| Data | 1 user × 1,000 memories; 1 × 10,000; 100 users × 100; 2,000 memories for deletes; 4,000 for the write ladder. 27,000 writes in all |
| Duration | About 62 minutes of measurement |

## Findings

1. **Retrieval latency is low with one client.**
   - With 10,000 memories in one user:
     - context returns at p50 15.6 ms / p95 19.1 ms;
     - search returns at p50 19.0 ms / p95 21.3 ms.
   - With 1,000 memories in one user, or 100 users of 100 memories, search is at p50 4.5–6.8 ms.
   - Listing a page of 50 memories takes p50 1.2–6.3 ms.
   - Deleting one memory takes p50 6.9 ms.
2. **Throughput levels off, then the engine sheds load.**
   - On 10,000 memories, throughput levels off from 4 clients: search at about 64 req/s and context at about 80 req/s.
   - More clients add queueing latency, with 0 errors up to 32 clients.
   - At 64 clients, four times the read limit:
     - the engine keeps serving about the same rate (61.6 and 72.7 req/s);
     - it refuses the excess with `503`;
     - there were no other errors and no timeouts.
3. **Stable over ten minutes.**
   - 46,078 context requests at 16 clients, 0 errors, 76.8 req/s.
   - p50 205 ms, p95 250 ms, p99 274 ms.
   - Engine memory stayed between 97 and 99 MiB.
4. **Small footprint.**
   - The engine used 11 MiB idle and at most 99 MiB under load.
   - Engine, PostgreSQL and Qdrant together used 71 MiB idle (mean) and at most 469 MiB.
   - Including filesystem page cache, the stack cgroup peaked at 1,504 MiB of its 4,096 MiB cap.
   - There were no out-of-memory events.
5. **Fast restarts.**
   - After each of five restarts with about 25,500 memories stored, the engine answered its readiness check in
     0.75–0.81 s.
   - The first start, which runs the database migrations, took 1.29 s.
6. **Writes are bounded by the database on one core.**
   - One client writes 9.5 memories/s at 105 ms each. That runs the full write path against the mock: extraction,
     embedding, classification and storage.
   - From 4 clients on, the write limit of 4 in flight caps throughput at about 39 writes/s.
   - Throughput falls to 18 writes/s as the store grows to 27,000 memories, with PostgreSQL using most of the core.
   - With a real model, provider latency dominates write time instead.
7. **Storage.** 27,000 memories, each with a fact vector and an episode vector, took:
   - 147 MB of PostgreSQL data (356 MB on disk, including WAL);
   - 441 MB of Qdrant disk.

## Results

Latency is client-observed (ms), successful requests only; errors are listed separately. Offered = requests sent per second by closed-loop clients; admitted = successful requests per second.

| Step | Clients | Requests | Errors | Offered req/s | Admitted req/s | Mean | p50 | p95 | p99 |
|---|---|---|---|---|---|---|---|---|---|
| search, 1 × 1,000, repeated queries | 1 | 4,646 | 0 | 154.9 | 154.9 | 6.3 | 5.8 | 8.7 | 14.4 |
| search, 1 × 1,000, repeated queries | 4 | 7,624 | 0 | 254.1 | 254.1 | 15.6 | 15.4 | 20.4 | 27.6 |
| search, 1 × 1,000, repeated queries | 16 | 7,790 | 0 | 259.7 | 259.7 | 61.5 | 60.5 | 78.4 | 91.2 |
| search, 1 × 1,000, unique queries | 1 | 4,176 | 0 | 139.2 | 139.2 | 7.0 | 6.8 | 7.9 | 12.8 |
| search, 1 × 1,000, unique queries | 4 | 6,384 | 0 | 212.8 | 212.8 | 18.6 | 18.4 | 24.9 | 31.9 |
| search, 1 × 1,000, unique queries | 16 | 6,561 | 0 | 218.7 | 218.7 | 73.0 | 71.8 | 94.7 | 108.4 |
| context, 1 × 1,000, repeated queries | 1 | 2,175 | 0 | 72.5 | 72.5 | 13.6 | 13.2 | 14.9 | 26.4 |
| context, 1 × 1,000, repeated queries | 4 | 2,897 | 0 | 96.6 | 96.6 | 41.3 | 40.3 | 53.6 | 66.6 |
| context, 1 × 1,000, repeated queries | 16 | 2,889 | 0 | 96.3 | 96.3 | 166.2 | 163.2 | 205.8 | 227.2 |
| context, 1 × 1,000, unique queries | 1 | 2,154 | 0 | 71.8 | 71.8 | 13.8 | 13.3 | 16.3 | 23.4 |
| context, 1 × 1,000, unique queries | 4 | 2,860 | 0 | 95.3 | 95.3 | 41.8 | 40.9 | 53.9 | 68.1 |
| context, 1 × 1,000, unique queries | 16 | 2,787 | 0 | 92.9 | 92.9 | 172.4 | 169.3 | 210.1 | 234.9 |
| list (50), 1 × 1,000 | 1 | 15,932 | 0 | 531.1 | 531.1 | 1.8 | 1.7 | 2.1 | 2.8 |
| list (50), 1 × 1,000 | 4 | 25,847 | 0 | 861.6 | 861.6 | 4.5 | 4.3 | 7.3 | 9.3 |
| list (50), 1 × 1,000 | 16 | 26,723 | 0 | 890.8 | 890.8 | 17.8 | 17.6 | 25.8 | 31.2 |
| search, 1 × 10,000, repeated queries | 1 | 1,528 | 0 | 50.9 | 50.9 | 19.5 | 19.0 | 21.3 | 32.8 |
| search, 1 × 10,000, repeated queries | 4 | 1,933 | 0 | 64.4 | 64.4 | 62.0 | 60.9 | 82.8 | 97.0 |
| search, 1 × 10,000, repeated queries | 16 | 1,929 | 0 | 64.3 | 64.3 | 249.6 | 248.7 | 319.8 | 353.3 |
| search, 1 × 10,000, unique queries | 1 | 1,052 | 0 | 35.1 | 35.1 | 28.4 | 27.6 | 33.7 | 47.0 |
| search, 1 × 10,000, unique queries | 4 | 1,279 | 0 | 42.6 | 42.6 | 93.8 | 92.4 | 126.9 | 141.2 |
| search, 1 × 10,000, unique queries | 16 | 1,301 | 0 | 43.4 | 43.4 | 371.1 | 371.8 | 477.8 | 520.1 |
| context, 1 × 10,000, repeated queries | 1 | 1,847 | 0 | 61.6 | 61.6 | 16.1 | 15.6 | 19.1 | 29.9 |
| context, 1 × 10,000, repeated queries | 4 | 2,401 | 0 | 80.0 | 80.0 | 49.8 | 49.0 | 65.3 | 75.2 |
| context, 1 × 10,000, repeated queries | 16 | 2,420 | 0 | 80.7 | 80.7 | 198.4 | 195.3 | 241.8 | 267.5 |
| context, 1 × 10,000, unique queries | 1 | 1,853 | 0 | 61.8 | 61.8 | 16.0 | 15.7 | 18.6 | 27.8 |
| context, 1 × 10,000, unique queries | 4 | 2,390 | 0 | 79.7 | 79.7 | 50.1 | 49.2 | 66.3 | 80.3 |
| context, 1 × 10,000, unique queries | 16 | 2,274 | 0 | 75.8 | 75.8 | 211.3 | 209.1 | 252.0 | 288.4 |
| list (50), 1 × 10,000 | 1 | 4,480 | 0 | 149.3 | 149.3 | 6.5 | 6.3 | 7.3 | 11.5 |
| list (50), 1 × 10,000 | 4 | 5,504 | 0 | 183.5 | 183.5 | 21.7 | 21.4 | 30.7 | 36.7 |
| list (50), 1 × 10,000 | 16 | 5,509 | 0 | 183.6 | 183.6 | 87.1 | 86.9 | 118.5 | 132.0 |
| search, 100 × 100, repeated queries | 1 | 6,179 | 0 | 206.0 | 206.0 | 4.7 | 4.5 | 5.3 | 8.8 |
| search, 100 × 100, repeated queries | 4 | 10,642 | 0 | 354.7 | 354.7 | 11.1 | 10.8 | 14.4 | 19.9 |
| search, 100 × 100, repeated queries | 16 | 11,024 | 0 | 367.5 | 367.5 | 43.4 | 42.4 | 57.3 | 67.2 |
| search, 100 × 100, unique queries | 1 | 5,943 | 0 | 198.1 | 198.1 | 4.9 | 4.7 | 5.5 | 9.3 |
| search, 100 × 100, unique queries | 4 | 10,255 | 0 | 341.8 | 341.8 | 11.5 | 11.2 | 15.1 | 21.6 |
| search, 100 × 100, unique queries | 16 | 10,665 | 0 | 355.5 | 355.5 | 44.9 | 43.9 | 58.5 | 70.6 |
| context, 100 × 100, repeated queries | 1 | 2,155 | 0 | 71.8 | 71.8 | 13.8 | 13.3 | 15.7 | 25.0 |
| context, 100 × 100, repeated queries | 4 | 2,908 | 0 | 96.9 | 96.9 | 41.1 | 40.3 | 53.5 | 66.9 |
| context, 100 × 100, repeated queries | 16 | 2,934 | 0 | 97.8 | 97.8 | 163.6 | 160.7 | 197.2 | 215.5 |
| context, 100 × 100, unique queries | 1 | 2,155 | 0 | 71.8 | 71.8 | 13.8 | 13.3 | 16.1 | 26.3 |
| context, 100 × 100, unique queries | 4 | 2,916 | 0 | 97.2 | 97.2 | 41.0 | 40.1 | 52.2 | 66.0 |
| context, 100 × 100, unique queries | 16 | 2,940 | 0 | 98.0 | 98.0 | 163.5 | 160.9 | 195.4 | 211.6 |
| list (50), 100 × 100 | 1 | 21,533 | 0 | 717.8 | 717.8 | 1.3 | 1.2 | 1.7 | 2.4 |
| list (50), 100 × 100 | 4 | 39,505 | 0 | 1316.8 | 1316.8 | 2.9 | 2.7 | 4.9 | 6.5 |
| list (50), 100 × 100 | 16 | 40,997 | 0 | 1366.6 | 1366.6 | 11.6 | 10.1 | 24.4 | 30.7 |

**Overload (above the 16-read admission limit; the engine sheds excess requests with 503 by design):**

| Step | Clients | Requests | Errors | Offered req/s | Admitted req/s | Mean | p50 | p95 | p99 |
|---|---|---|---|---|---|---|---|---|---|
| search, 1 × 10,000, repeated queries | 32 | 1,883 | 0 | 62.8 | 62.8 | 513.7 | 508.7 | 589.8 | 766.1 |
| search, 1 × 10,000, repeated queries | 64 | 4,021 | 2172 (503: 2172) | 134.0 | 61.6 | 1039.0 | 1016.2 | 1120.0 | 1851.4 |
| context, 1 × 10,000, repeated queries | 32 | 2,302 | 0 | 76.7 | 76.7 | 419.3 | 414.7 | 460.5 | 536.8 |
| context, 1 × 10,000, repeated queries | 64 | 5,838 | 3656 (503: 3656) | 194.6 | 72.7 | 856.6 | 839.6 | 915.6 | 1554.0 |

**Writes and deletes:**

| Step | Clients | Requests | Errors | Offered req/s | Admitted req/s | Mean | p50 | p95 | p99 |
|---|---|---|---|---|---|---|---|---|---|
| ingest (one message → one memory) | 1 | 400 | 0 | 9.5 | 9.5 | 105.0 | 104.5 | 109.9 | 112.4 |
| ingest (one message → one memory) | 4 | 800 | 0 | 39.2 | 39.2 | 101.6 | 106.6 | 115.2 | 121.9 |
| ingest (one message → one memory) | 8 | 1,200 | 0 | 38.7 | 38.7 | 206.0 | 213.7 | 232.3 | 242.4 |
| ingest (one message → one memory) | 16 | 1,600 | 0 | 37.9 | 37.9 | 419.9 | 423.1 | 478.1 | 571.1 |
| ingest, seeding s1k | 8 | 1,000 | 0 | 38.6 | 38.6 | 206.3 | 215.1 | 241.9 | 255.2 |
| ingest, seeding s10k | 8 | 10,000 | 0 | 31.1 | 31.1 | 256.7 | 251.2 | 346.9 | 458.8 |
| ingest, seeding t100 | 8 | 10,000 | 0 | 24.0 | 24.0 | 332.4 | 311.9 | 521.7 | 707.5 |
| ingest, seeding del | 8 | 2,000 | 0 | 18.4 | 18.4 | 434.6 | 386.1 | 758.8 | 876.5 |
| delete one memory | 1 | 500 | 0 | 136.1 | 136.1 | 7.1 | 6.9 | 8.0 | 13.7 |
| delete one memory | 8 | 1,000 | 0 | 421.5 | 421.5 | 18.4 | 17.4 | 24.6 | 27.5 |
| sustained context (10 min) | 16 | 46,078 | 0 | 76.8 | 76.8 | 208.2 | 205.4 | 250.0 | 273.9 |
| context after the restarts, unique queries | 1 | 1,838 | 0 | 61.3 | 61.3 | 16.2 | 15.7 | 20.4 | 29.6 |

## Resources

| Phase | Engine RAM mean / max (MiB) | PostgreSQL max | Qdrant max | Stack max (sum) | Engine CPU mean (% of one vCPU) |
|---|---|---|---|---|---|
| idle | 11 / 12 | 52 | 21 | 84 | 1 |
| ingest-ladder | 18 / 23 | 111 | 68 | 201 | 17 |
| seed | 22 / 24 | 256 | 207 | 458 | 16 |
| reads | 61 / 98 | 270 | 132 | 468 | 69 |
| sustained | 97 / 99 | 241 | 132 | 469 | 91 |
| delete | 66 / 98 | 237 | 131 | 466 | 28 |

## Storage (allocated on disk)

| After | Facts (vectors) | Episodes (vectors) | PostgreSQL database | PostgreSQL on disk | Qdrant on disk | Qdrant apparent |
|---|---|---|---|---|---|---|
| empty | 0 | 0 | 8.6 MB | 48.9 MB | 1.2 MB | 724.3 MB |
| after seeding s1k | 5000 | 5000 | 35.5 MB | 126.5 MB | 119.8 MB | 823.4 MB |
| after seeding s10k | 15000 | 15000 | 86.7 MB | 278.8 MB | 289.6 MB | 1030.1 MB |
| after seeding t100 | 25000 | 25000 | 137.2 MB | 345.9 MB | 459.9 MB | 1170.1 MB |
| after seeding del | 27000 | 27000 | 147.1 MB | 355.9 MB | 440.5 MB | 1172.0 MB |
| after deletes | 25500 | 27000 | 369.1 MB | 561.1 MB | 441.0 MB | 1172.0 MB |
| final | 25500 | 27000 | 371.2 MB | 563.2 MB | 441.0 MB | 1172.0 MB |

Qdrant preallocates sparse files, so its apparent size overstates disk use; the on-disk column is allocated space.

## Observations to investigate (not claims)

- **Embedding calls per write.**
  - The mock served 423,300 embedding requests.
  - Search and context account for about 262,000: 207,826 measured requests, plus an estimated 54,000 warm-up
    requests.
  - That leaves roughly 6 embedding requests per single-fact write (an estimate).
- **PostgreSQL growth.**
  - PostgreSQL grew by 222 MB between the end of seeding and the end of the deletes.
  - That period had 392,018 measured read requests and 1,500 deletes.
  - The growth is not attributed. The kit now snapshots storage after each phase.
- **Search and per-user size.** Search latency grows with the number of memories per user, for one client:
  - 4.5–6.8 ms at 100 or 1,000 memories;
  - 19 ms at 10,000.

  Context stays at 13–16 ms.

## Limitations

- One run on one instance type; run-to-run variance is not measured.
- Synthetic data: short sentences, one fact per message.
- Mock model provider: no model latency, rate limits or provider errors. The mock's own service time (mean 0.87 ms per
  embedding) is inside the search, context and write figures.
- The load generator shares the host, on the other physical core.
- The hosted service runs on different hardware with real models. These figures say nothing about its latency.
- The engine's `/metrics` counters reset on restart, so only the last minute's counters were kept.

## Reproduce

> **Warning: run this kit only in an isolated environment.** `run.sh` deletes the Docker volumes of the Compose
> project `memquira-perf` (`docker compose down -v`) when it starts, and the kit's cleanup command does the same.
> With `STACK_MEM_LIMIT` it also creates a systemd slice with sudo. Use a dedicated, disposable machine or VM, not a
> host that runs a Memquira deployment, other databases or other workloads.

The kit is in `perf/`:
- a data generator;
- the mock provider;
- the compose file;
- the engine settings;
- the k6 script;
- the runner;
- the analysis script.

On a 4-vCPU Linux host with Docker, run:

```bash
cd perf
sudo -v   # STACK_MEM_LIMIT creates a systemd slice
STACK_CPUS=0,2 TOOLS_CPUS=1,3 STACK_MEM_LIMIT=4G taskset -c 1,3 ./run.sh   # about 75 minutes
python3 analyze.py results > results/RESULTS.md
```

On another host, give `STACK_CPUS` the two hyperthreads of one core: run `lscpu -e` and pick two CPUs with the same
`CORE`.

The run above used the kit before three small fixes made afterwards.
`evidence/v0.3.2-2026-11-28/EXECUTED_KIT.md` lists the digest of every file as executed and the changes made after
the run. None of those changes affects how requests are sent or timed.

## Traceability

`evidence/v0.3.2-2026-11-28/` holds the raw files from this run:
- one JSON per step;
- `resources.jsonl` (docker stats);
- `storage.jsonl`, `startup.jsonl` and `phases.log`;
- `environment.txt`: CPU, topology, container limits, vector configuration and engine settings without secrets;
- `slice_stats.txt` (the stack cgroup);
- `mock_stats.json`, `engine_metrics.txt` and `vmstat.txt`;
- `MANIFEST.sha256`.

This command recomputes each of the 64 figures the report cites, printing its source file and field. It also rebuilds
all 74 table rows from the raw files, and it fails on any mismatch:

```bash
python3 reports/trace_v0.3.2.py evidence/v0.3.2-2026-11-28
```

The step files' `path` field still has its pre-correction label. In fact every search and context request included
one query embedding; see `EXECUTED_KIT.md`.
