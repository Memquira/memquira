# Engine performance benchmark

> **Warning: run this kit only in an isolated environment.** `run.sh` deletes the Docker volumes of the Compose
> project `memquira-perf` (`docker compose down -v`) when it starts, and the cleanup command below does the same.
> With `STACK_MEM_LIMIT` it also creates a systemd slice with sudo. Use a dedicated, disposable machine or VM, not a
> host that runs a Memquira deployment, other databases or other workloads.

Measures the Memquira engine with its databases (PostgreSQL and Qdrant) on synthetic data. A deterministic mock
answers instead of the model provider. Everything here is original: the data generator, the mock and the scripts. No
third-party dataset is used.

**What the numbers mean.** Each request is timed by the client (k6) on the same host. The time covers:
- the engine;
- PostgreSQL and Qdrant;
- the local hop to the mock provider, and the mock's own service time (reported separately in `mock_stats.json`).

It does **not** include language-model or embedding-model latency. With a real provider, every write also waits for
extraction and embedding, and every search and context request waits for one query embedding: the engine's
query-embedding cache is off by default and in the production template. Model time usually dominates end-to-end time.

## Files

| File | Purpose |
|---|---|
| `gen_dataset.py` | Synthetic writes and queries, seeded, standard library only |
| `mock_provider.py` | OpenAI-compatible mock: chat completions (extraction and classification) and 1,536-dimension embeddings |
| `compose.yml` | The released engine image, PostgreSQL 16.14 and Qdrant 1.18.0 (pinned digests), plus the mock, on one host |
| `engine.env` | Engine settings: the production template (`.env.production.example`), with the benchmark changes marked `BENCH` |
| `load.js` | k6 script: `ingest`, `search`, `context`, `list`, `delete` |
| `run.sh` | Runs every step and collects resources, storage and startup times |
| `analyze.py` | Turns `results/` into Markdown tables |

## Workload

- **Datasets** (`gen_dataset.py`; one message is one memory write, and the mock extracts one fact from it):

  | Name | Users × memories |
  |---|---|
  | `s1k` | 1 × 1,000 |
  | `s10k` | 1 × 10,000 |
  | `t100` | 100 × 100 (multi-tenant) |
  | `del` | 1 × 2,000 (deleted during the run) |
  | `ing` | 1 × 4,000 (ingestion ladder) |

- **Ingestion.**
  - A ladder at 1, 4, 8 and 16 concurrent clients on `ing`.
  - Then the read datasets are seeded at 8 clients.
  - Every write runs the engine's full write path: extraction, embedding, classification when related facts exist, and
    storage of the fact, the episode and the vectors.
- **Reads.**
  - Search (limit 10) and context (default 1,500-token budget, `prefix` packing), for each dataset:
    - with a **warm** pool (10 query texts repeated) and a **cold** pool (every query text new).
    - With the engine's query-embedding cache on (`MEMQUIRA_QUERY_EMBEDDING_CACHE_CAPACITY` > 0), repeated queries skip
      the embedding call. It is off by default and in the production template, which `engine.env` follows, so there every
      query is embedded and the pools differ only by query text.
  - Each at 1, 4 and 16 clients; search and context on `s10k` warm also at 32 and 64.
  - **Overload steps** (32 and 64 clients) exceed the production template's read admission limit (16 in flight):
    the engine sheds the excess with `503`. They are reported as overload behaviour, with errors by status and the
    latency of successful requests, and are exempt from the stop rule.
  - List: first page, limit 50.
- **Step timing:** each read step is a 10 s warm-up (not measured), then 30 s measured.
- **Sustained:** context on `s10k`, warm, 16 clients, for 10 minutes.
- **Delete:** 500 deletions at 1 client, then 1,000 at 8 clients.
- **Startup:**
  - first start on empty databases (including migrations);
  - five restarts with the data loaded, timed from the start command to the first `200` from `/health/ready`;
  - then one context step with unique query text (the `cold` pool, no warm-up) right after the last restart. Only the
    engine restarts; PostgreSQL and Qdrant keep running. As in every other step, each query is embedded.

## Metrics

For each step:
- requests, successes, errors (by HTTP status) and error rate;
- offered req/s (every request the closed-loop clients sent) and admitted req/s (the successful ones). They differ only
  when the engine sheds load (503);
- mean, p50, p95, p99 and max latency (k6 percentiles over every measured request), and the same for successful
  requests only;
- the request path:
  - *engine + stores only*: list, delete;
  - *engine + stores + one mock query embedding*: search and context. The engine's query-embedding cache is off by
    default (`MEMQUIRA_QUERY_EMBEDDING_CACHE_CAPACITY=0`, also in the production template), so every query is embedded;
    the *warm* and *cold* pools differ only by repeated versus unique query text;
  - *engine + stores + mock (extraction, embeddings)*: ingestion.

  The mock's service time is in `mock_stats.json`.

  Neither is real model latency.

**Memory limit.**
- Each stack container keeps the production template's 1 GiB limit.
- With `STACK_MEM_LIMIT=4G` (systemd hosts, needs sudo), the engine, PostgreSQL and Qdrant also share one cgroup,
  `memquira-perf.slice`: `MemoryMax=4G`, swap off, `AllowedCPUs=$STACK_CPUS`. That caps their combined memory.
- The mock, k6 and the Docker daemon are outside that limit.
- The slice's peak memory and any OOM events go to `environment.txt`.

Every second or two:
- `docker stats` per container (engine, PostgreSQL, Qdrant, mock): RAM and CPU.
- The tables group these samples by phase and also sum the stack (engine + PostgreSQL + Qdrant).

Storage at each stage:
- `pg_database_size`;
- Qdrant's storage directory size;
- point counts.

## CPU placement

`STACK_CPUS` (engine, PostgreSQL, Qdrant) and `TOOLS_CPUS` (mock; run k6 there too, e.g. `taskset -c 2,3 ./run.sh`)
keep the load generator off the measured CPUs. On a 4-vCPU cloud instance, run `lscpu -e` and give the stack the two
hyperthreads of one physical core (the same `CORE` value). That is the CPU of a 2-vCPU instance.

## Run

Requirements: Docker with Compose, k6, Python 3.10+, and the image `memquira-api:<version>` (build it from the
release tag, or pull it).

```bash
cd perf
STACK_CPUS=0,2 TOOLS_CPUS=1,3 taskset -c 1,3 ./run.sh          # about 75 minutes
python3 analyze.py results > results/RESULTS.md
docker compose -f compose.yml down -v
```

Without a local k6, run it from its image on the tools CPUs:
`K6="docker run --rm -i --network host --cpuset-cpus 1,3 -u $(id -u):$(id -g) -v $PWD:/perf -w /perf grafana/k6:1.1.0" ./run.sh`.

Rehearsal (minutes, numbers meaningless): `QUICK=1 SCALE=0.05 ./run.sh`.

A step with more than 1 % errors stops the run (exit 3, `STOP` in `phases.log`); nothing is retried.

Storage: Qdrant preallocates sparse files, so its directory's apparent size (`du -sb`) far exceeds its disk use. Both
are recorded; quote the allocated figure (`qdrant_disk_bytes`).

## Published runs

| Run | Report | Raw evidence |
|---|---|---|
| 0.3.2, 2026-11-28, AWS c7i.xlarge (stack on one physical core, 4 GiB cap) | `reports/REPORT_v0.3.2.md` | `evidence/v0.3.2-2026-11-28/` (`MANIFEST.sha256`, `EXECUTED_KIT.md`) |

`python3 reports/trace_v0.3.2.py evidence/v0.3.2-2026-11-28` recomputes every figure and table row in that report from the raw files.

## Limitations

- One host, one run, synthetic data: short sentences, one fact per message, no real conversations.
- A mock provider instead of a model: no model latency, no rate limits, no provider errors.
- The load generator shares the host (on separate CPUs).
- The results describe the named release on the named hardware only.
