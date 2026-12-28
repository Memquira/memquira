# Memquira

**Powerful AI memory. Lightweight by design.**

[Website](https://memquira.com) · [Hosted preview](https://app.memquira.com) ·
[Documentation](https://app.memquira.com/docs/) · [Performance report](perf/reports/REPORT_v0.3.2.md)

Memquira is an open-source AI memory engine, written in Rust, that gives LLMs and AI agents persistent memory. It
turns conversations into durable, per-user memories and returns the relevant ones when your agent needs them, as
search results or as a prompt-ready context block. You run it yourself as one small binary next to PostgreSQL and
Qdrant.

> **Status: 0.5.1, early release.** APIs, configuration and storage formats may change before 1.0. The project
> has not been audited by a third party. Do not store regulated or highly sensitive data in it yet.

- **Persistent semantic memory:**
  - an LLM extracts durable facts from the messages your app already has;
  - you or your agent can correct or delete any of them; a corrected fact is kept as history;
  - your agent recalls them by meaning across sessions.
- **Open source, Rust-native:** one native binary under the Apache 2.0 license.
- **Low-latency retrieval:** in our benchmark, context retrieval over 10,000 memories took 19.1 ms at p95 and search
  over 1,000 memories took 5.8 ms at the median. Both figures cover engine and database time plus one local mock
  embedding call ([Performance](#performance)).
- **Lightweight infrastructure:** the engine, PostgreSQL and Qdrant, and nothing else to operate. In the same
  benchmark, all three together used at most 469 MiB, excluding page cache.
- **Self-hosted engine:** run the engine with Docker Compose on your own infrastructure, with any
  OpenAI-compatible model provider. Your applications call its REST API, Python client or MCP server.
- **Hosted developer preview:** to try Memquira without installing anything, sign up for the free developer
  preview at [app.memquira.com](https://app.memquira.com). The web dashboard lets you add messages and see, search
  and delete the memories extracted from them. Developer tokens give your own applications and MCP clients access to
  the same memories over a subset of the REST API ([hosted API](https://app.memquira.com/docs/mcp/#hosted-developer-preview)),
  within the preview's limits.
- **MCP, Python and REST:** an MCP server for Claude Code and other MCP clients, a typed Python client, and a REST
  API with an OpenAPI spec.

## Performance

Memquira 0.3.2, PostgreSQL and Qdrant together on one physical CPU core and a 4 GiB memory cap, with synthetic
data and a local mock in place of the model provider:

| Measure | Result |
|---|---|
| Context retrieval, 10,000 memories | 19.1 ms at p95 |
| Search, 1,000 memories | 5.8 ms median |
| Sustained context load, 16 clients, 10 minutes | 76.8 requests/s, 0 errors |
| Memory, engine + PostgreSQL + Qdrant | at most 469 MiB, excluding page cache |
| Restart to ready, about 25,500 memories stored | under 1 s |

**Model latency is not included.** With a real provider, every write waits for extraction and embedding, and every
query waits for one embedding call. These are the results of one run, not hardware requirements or a comparison
with other systems.

The [report](perf/reports/REPORT_v0.3.2.md) has the method, every result and the limitations. The [kit](perf/)
holds the raw data and a script that recomputes every figure.

## Integrations

| Integration | Status | Install |
|---|---|---|
| REST API | Available | [API reference](docs/api-reference.md), `GET /openapi.json`, Swagger UI at `/docs` |
| Python client (`memquira`) | Preview, on PyPI | `pip install memquira` ([README](clients/python/)) |
| MCP server (`memquira-mcp`) | Preview, on PyPI; self-hosted or hosted preview | `uvx memquira-mcp` ([README](integrations/mcp-python/)) |

MCP client support is listed below.

| MCP client | Status |
|---|---|
| Claude Code | Verified in real sessions |
| Codex | Client-level: automated tests connect Codex's own MCP client to the server and call its tools. Model-driven use (Codex choosing the tools in a session) has not been tested |
| Cursor | Not directly verified. Setup instructions are provided; Cursor's own client has not been tested |
| Other stdio clients | Not directly verified. The protocol is tested with the official MCP client |

## Core capabilities

- Memory ingestion from chat messages (`POST /api/v1/memories`), with optional `message_id` receipts that make
  retries safe.
- LLM-based fact extraction with typed memories (profile, preference, project, task, ...), confidence and
  importance scores, and add / update / delete / no-op decisions against what is already stored.
- Explicit correction of one memory (`POST /api/v1/users/{user_id}/memories/{memory_id}/correct`): your exact text
  replaces it, without a model call to rewrite it. Detecting outdated memories automatically is not solved: a new message that contradicts a
  stored memory is usually kept next to it.
- Hybrid retrieval: vector search combined with keyword matching by default; optional ranked full-text search
  fused with vector results by Reciprocal Rank Fusion (`rrf`).
- Prompt context assembly within a token budget (`POST /api/v1/memories/context`, `POST /api/v1/context`).
- Per-user listing, single-memory deletion, full user erasure, JSON export and import.
- Multi-tenancy: organization-scoped API keys with scopes, and per-user isolation inside an organization.
- Operations: health and readiness probes, Prometheus metrics, OpenAPI document and Swagger UI, rate limits,
  quotas, provider guardrails and a write journal that rolls back interrupted writes.

## Architecture

```mermaid
flowchart LR
    App[Your application or agent] -- REST + API key --> API[memquira-api<br/>Axum HTTP server]
    API --> Core[memquira-core<br/>memory engine]
    Core --> Providers[memquira-providers<br/>LLM + embeddings]
    Core --> Storage[memquira-storage]
    Providers --> LLM[(OpenAI-compatible<br/>endpoints)]
    Storage --> PG[(PostgreSQL or SQLite<br/>facts, events, keys)]
    Storage --> QD[(Qdrant<br/>vectors)]
```

A write extracts candidate facts from the messages, compares each with related stored facts, applies the
decision and stores the fact with its vector. A read embeds the query, searches vectors and keywords, fuses the
results and returns them, or packs them into a context string. See [docs/architecture.md](docs/architecture.md).

## Requirements

- **Quick start:** Docker with Compose v2. No API keys or external services.
- **Production:** a Linux host with Docker, PostgreSQL 16
  and Qdrant 1.18 (both included in the Compose stack), and an API key for an OpenAI-compatible provider. Size the
  host for your own load. For reference, the [benchmark](#performance) ran the engine, PostgreSQL and Qdrant on one
  physical core (two hyperthreads of an Intel Xeon Platinum 8488C) with a combined 4 GiB memory cap: a test
  condition, not a minimum.
- **Building from source:** Rust 1.89 or newer (edition 2024).

## Quick start

The local stack uses SQLite, an in-memory vector store and deterministic mock models, so it needs no keys and
makes no paid calls. It shows the API, not memory quality.

```bash
git clone https://github.com/memquira/memquira.git
cd memquira
docker compose -f docker/docker-compose.local.yml up -d --build   # first build takes several minutes
curl -s http://127.0.0.1:8080/health/ready
```

Store a memory, search it, and build a context for a later interaction:

```bash
export MEMQUIRA_URL=http://127.0.0.1:8080
export AUTH="Authorization: Bearer memcore_dev_key"   # local development key
export ORG="X-Organization-ID: demo"

curl -s -X POST "$MEMQUIRA_URL/api/v1/memories" -H "$AUTH" -H "$ORG" -H "Content-Type: application/json" \
  -d '{"user_id":"alice","session_id":"chat-1",
       "messages":[{"role":"user","content":"I am vegetarian and I live in Lisbon.","message_id":"m-1"}]}'

curl -s -X POST "$MEMQUIRA_URL/api/v1/memories/search" -H "$AUTH" -H "$ORG" -H "Content-Type: application/json" \
  -d '{"user_id":"alice","query":"vegetarian Lisbon","limit":5}'

curl -s -X POST "$MEMQUIRA_URL/api/v1/memories/context" -H "$AUTH" -H "$ORG" -H "Content-Type: application/json" \
  -d '{"user_id":"alice","query":"Suggest a restaurant for tonight","token_budget":500}'

docker compose -f docker/docker-compose.local.yml down   # add -v to delete the data volume
```

The full walkthrough, including a real model, is in [docs/getting-started.md](docs/getting-started.md).

## API integration

Every protected request carries an API key and the organization it acts for:

```http
POST /api/v1/memories/search
Authorization: Bearer <api_key>
X-Organization-ID: <org_id>
Content-Type: application/json

{"user_id": "alice", "query": "Where does the user live?", "limit": 5}
```

```json
{
  "status": "success",
  "results": [
    {"fact_id": "…", "content": "User lives in Lisbon.", "memory_type": "Profile", "score": 0.032,
     "vector_score": 0.61, "metadata": {}}
  ]
}
```

`user_id` is your application's identifier for the end user; Memquira trusts the calling application for it, so
call the API from your backend, never from a browser. Endpoints, parameters and errors:
[docs/api-reference.md](docs/api-reference.md). The server also serves `GET /openapi.json` and Swagger UI at
`GET /docs`; the committed spec is [openapi/memquira.openapi.json](openapi/memquira.openapi.json).

For Python there is a typed client with sync and async versions and safe retries, in
[clients/python](clients/python/) (`pip install memquira`). Minimal example clients in
Node.js and curl are in [examples/](examples/).

To give an AI coding assistant such as Claude Code a long-term memory, use the MCP server in
[integrations/mcp-python](integrations/mcp-python/) (`memquira-mcp`, preview; `uvx memquira-mcp`). It runs locally over
stdio, acts for one configured user, and offers six tools: remember, search, get context, list, correct
one memory and delete one memory.

## Configuration

Configuration is read from environment variables (an optional `.env` file is loaded at startup). The
`MEMQUIRA_` prefix is the engine's configuration namespace, and the crates and binaries keep the `memquira` name.

| Setting | Purpose |
|---|---|
| `MEMQUIRA_AUTH_MODE=database`, `MEMQUIRA_API_KEY_PEPPER` | Hashed, scoped, organization-bound API keys (`dev` mode with one shared key is for local use only) |
| `MEMQUIRA_POSTGRES_URL`, `MEMQUIRA_QDRANT_URL` | Storage (Qdrant over gRPC, port 6334) |
| `MEMQUIRA_LLM_*`, `MEMQUIRA_EMBEDDING_*` | Extraction model and embedding model, configured independently |
| `MEMQUIRA_SEARCH_MAX_LIMIT=100`, `MEMQUIRA_EPISODES_ENABLED=true` | The search limit is required by `POST /api/v1/memories/context`; episodes add source messages to it and enable message-id deduplication |
| `MEMQUIRA_RATE_LIMIT_*`, `MEMQUIRA_ADMISSION_*`, `MEMQUIRA_QUOTAS_ENABLED` | Abuse and capacity protection |

Starting points: [.env.example](.env.example) (local) and [.env.production.example](.env.production.example)
(production). Reference: [docs/configuration.md](docs/configuration.md). Providers:
[docs/providers.md](docs/providers.md).

## Self-hosting

```bash
cp .env.production.example .env.production   # replace every CHANGE_ME, then chmod 600
docker compose --env-file .env.production -f docker/docker-compose.prod.yml up -d --build
ADMIN_KEY=$(./scripts/ops/bootstrap_admin_key.sh my-org)   # first admin key, then mint scoped app keys
```

The production stack keeps PostgreSQL and Qdrant on an internal network and binds the API to loopback; put a
TLS-terminating reverse proxy in front of it. Deployment, backups, upgrades and maintenance:
[docs/deployment.md](docs/deployment.md) and [docs/operations.md](docs/operations.md).

## Documentation

| Document | Contents |
|---|---|
| [Getting started](docs/getting-started.md) | Local stack, first memories, switching to a real model |
| [Architecture](docs/architecture.md) | Components, write and read paths, storage, tenancy |
| [Configuration](docs/configuration.md) | Environment variables and defaults |
| [API reference](docs/api-reference.md) | Endpoints, authentication, examples, errors |
| [Python client](clients/python/README.md) | Typed sync and async client, retries, use in agents |
| [MCP server](integrations/mcp-python/README.md) | Memquira memory for Claude Code and other MCP clients |
| [Providers](docs/providers.md) | OpenAI, compatible servers, local models, quality tiers |
| [Deployment](docs/deployment.md) | Production Compose stack, keys, reverse proxy, sizing |
| [Operations](docs/operations.md) | Backups, export and import, migrations, maintenance, metrics |
| [Security](docs/security.md) | Threat model, secrets, hardening checklist |
| [Development](docs/development.md) | Building, testing, project layout |
| [Upgrading](docs/upgrading.md) | What changes from version to version, and going back |
| [Troubleshooting](docs/troubleshooting.md) | Common startup and request errors |

## Security

Expose the API only through TLS and only to your own backend; keep PostgreSQL, Qdrant and `/metrics` private; use
database authentication with scoped keys; keep secrets out of git. See [docs/security.md](docs/security.md).
Report vulnerabilities privately as described in [SECURITY.md](SECURITY.md), not in public issues.

## Known limitations

- Pre-1.0: no compatibility promise between releases; back up before upgrades that add migrations.
- Rate limits, circuit breakers and some caches are per process: run one API instance per database.
- Memory quality depends on the extraction model. This project publishes performance results only, no memory-quality
  (accuracy) results; measure quality on your own data.
- Memquira authenticates applications, not end users, and has no user interface or billing.
- The clients in `examples/` are examples, not published SDK packages.

## Contributing

Issues and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) first; everyone taking part follows
the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

Memquira is licensed under the **Apache License, Version 2.0** ([LICENSE](LICENSE)). Copyright and third-party
notices: [licenses/NOTICE](licenses/NOTICE) and
[licenses/THIRD_PARTY_LICENSES.txt](licenses/THIRD_PARTY_LICENSES.txt). The vendored Swagger UI is also Apache-2.0
([crates/memquira-api/assets/swagger-ui/LICENSE](crates/memquira-api/assets/swagger-ui/LICENSE)).
