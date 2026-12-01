// k6 load script for the Memquira performance runs (k6 >= 0.50).
//
//   k6 run -e OP=search -e DATASET=s10k -e POOL=warm -e VUS=16 -e DURATION=60s -e WARMUP=15s -e OUT=r.json load.js
//
// OP: ingest | search | context | list | delete   (START / COUNT select a slice for ingest and delete)
//   ingest  writes the DATASET's messages once each (shared iterations), one message per request
//   search  POST /memories/search (limit 10) for a query of the DATASET's users
//   context POST /memories/context (default budget 1,500 tokens, prefix packing)
//   list    GET /users/{user}/memories?limit=50 (first page)
//   delete  deletes every memory of the DATASET's single user (ids listed in setup), each once
// POOL (search/context): warm = a small set of query texts repeated; cold = every query text new. With the engine's
//   query-embedding cache on (MEMQUIRA_QUERY_EMBEDDING_CACHE_CAPACITY > 0) repeated queries skip the embedding call;
//   with it off (the default and the production template) every query is embedded.
// Only requests in the measured phase (after WARMUP) are summarised. Times are the client-observed HTTP durations.
import http from "k6/http";
import exec from "k6/execution";
import { SharedArray } from "k6/data";
import { Trend, Counter } from "k6/metrics";

const BASE = __ENV.BASE_URL || "http://127.0.0.1:8080";
const OP = __ENV.OP || "search";
const DATASET = __ENV.DATASET || "s1k";
const POOL = __ENV.POOL || "warm";
const VUS = parseInt(__ENV.VUS || "1", 10);
const DURATION = __ENV.DURATION || "60s";
const WARMUP = __ENV.WARMUP || "10s";
const DATA = __ENV.DATA_DIR || "data";
// ingest and delete: work on items [START, START + COUNT) of the dataset (default: all).
const START = parseInt(__ENV.START || "0", 10);
const COUNT = __ENV.COUNT ? parseInt(__ENV.COUNT, 10) : null;
const HEADERS = {
  Authorization: `Bearer ${__ENV.API_KEY || "perf-benchmark-key"}`,
  "X-Organization-ID": __ENV.ORG || "perf",
  "Content-Type": "application/json",
};

const writes = new SharedArray("writes", () =>
  OP === "ingest"
    ? open(`${DATA}/writes.jsonl`).split("\n").filter((l) => l).map((l) => JSON.parse(l)).filter((r) => r.dataset === DATASET)
        .slice(START, COUNT === null ? undefined : START + COUNT)
    : []);
const queries = new SharedArray("queries", () =>
  OP === "search" || OP === "context" || OP === "list"
    ? open(`${DATA}/queries.jsonl`).split("\n").filter((l) => l).map((l) => JSON.parse(l))
        .filter((r) => r.dataset === DATASET && (OP === "list" || r.pool === POOL))
    : []);

const opMs = new Trend("op_ms", true);          // every measured request
const okMs = new Trend("op_ok_ms", true);        // successful requests only
const STATUSES = ["429", "500", "502", "503", "504", "0"];  // "0": no response (timeout or connection error)
const errBy = Object.fromEntries(STATUSES.concat(["other"]).map((s) => [s, new Counter(`op_err_${s}`)]));
const opOk = new Counter("op_ok");
const opErr = new Counter("op_err");

function warmMs() {
  const m = /^(\d+)(ms|s|m)$/.exec(WARMUP);
  return !m ? 0 : parseInt(m[1], 10) * ({ ms: 1, s: 1000, m: 60000 }[m[2]]);
}

const shared = OP === "ingest" || OP === "delete";
export const options = {
  discardResponseBodies: false,
  summaryTrendStats: ["count", "avg", "min", "med", "p(95)", "p(99)", "max"],
  scenarios: shared
    ? { main: { executor: "shared-iterations", vus: VUS, iterations: OP === "ingest" ? writes.length : (COUNT || parseInt(__ENV.ITERATIONS || "1", 10)), maxDuration: __ENV.MAX_DURATION || "60m", tags: { phase: "main" } } }
    : warmMs() > 0
      ? {
          warmup: { executor: "constant-vus", vus: VUS, duration: WARMUP, tags: { phase: "warmup" } },
          main: { executor: "constant-vus", vus: VUS, duration: DURATION, startTime: WARMUP, tags: { phase: "main" } },
        }
      : { main: { executor: "constant-vus", vus: VUS, duration: DURATION, tags: { phase: "main" } } },
  thresholds: Object.assign(
    { "op_ms{phase:main}": ["max>=0"], "op_ok_ms{phase:main}": ["max>=0"], "op_ok{phase:main}": ["count>=0"], "op_err{phase:main}": ["count>=0"] },
    Object.fromEntries(STATUSES.concat(["other"]).map((s) => [`op_err_${s}{phase:main}`, ["count>=0"]]))),
};

export function setup() {
  if (OP !== "delete") return { ids: [] };
  const user = `bench-${DATASET}-000`;
  const ids = [];
  let cursor = null;
  for (let page = 0; page < 1000; page++) {
    const q = `limit=100${cursor ? `&cursor=${encodeURIComponent(cursor)}` : ""}`;
    const r = http.get(`${BASE}/api/v1/users/${user}/memories?${q}`, { headers: HEADERS });
    const body = r.json();
    for (const m of body.memories || []) ids.push(m.id);
    cursor = body.next_cursor;
    if (!cursor) break;
  }
  return { ids: ids.slice(START, COUNT === null ? undefined : START + COUNT), user };
}

function record(res, okStatus) {
  const tags = { phase: exec.scenario.name };
  opMs.add(res.timings.duration, tags);
  if (res.status === okStatus) {
    opOk.add(1, tags);
    okMs.add(res.timings.duration, tags);
  } else {
    opErr.add(1, tags);
    const s = String(res.status);
    (errBy[s] || errBy.other).add(1, tags);
  }
}

export default function (data) {
  const i = exec.scenario.iterationInTest;
  if (OP === "ingest") {
    const w = writes[i];
    const body = { user_id: w.user_id, messages: [{ role: "user", content: w.content, message_id: w.message_id }] };
    record(http.post(`${BASE}/api/v1/memories`, JSON.stringify(body), { headers: HEADERS }), 200);
  } else if (OP === "delete") {
    if (i >= data.ids.length) return;
    record(http.del(`${BASE}/api/v1/users/${data.user}/memories/${data.ids[i]}`, null, { headers: HEADERS }), 200);
  } else {
    const q = queries[(i * 7919 + exec.vu.idInTest) % queries.length];
    let res;
    if (OP === "search") {
      res = http.post(`${BASE}/api/v1/memories/search`, JSON.stringify({ user_id: q.user_id, query: q.query, limit: 10 }), { headers: HEADERS });
    } else if (OP === "context") {
      res = http.post(`${BASE}/api/v1/memories/context`, JSON.stringify({ user_id: q.user_id, query: q.query }), { headers: HEADERS });
    } else {
      res = http.get(`${BASE}/api/v1/users/${q.user_id}/memories?limit=50`, { headers: HEADERS });
    }
    record(res, 200);
  }
}

export function handleSummary(data) {
  const pick = (name) => (data.metrics[name] ? data.metrics[name].values : null);
  const main = pick("op_ms{phase:main}");
  const okLat = pick("op_ok_ms{phase:main}");
  const errorsByStatus = {};
  for (const s of STATUSES.concat(["other"])) {
    const c = (pick(`op_err_${s}{phase:main}`) || {}).count || 0;
    if (c) errorsByStatus[s] = c;
  }
  const ok = (pick("op_ok{phase:main}") || {}).count || 0;
  const err = (pick("op_err{phase:main}") || {}).count || 0;
  const seconds = shared ? data.state.testRunDurationMs / 1000 : parseFloat(DURATION) * ({ s: 1, m: 60 }[DURATION.slice(-1)] || 1);
  const out = {
    op: OP, dataset: DATASET, pool: (OP === "search" || OP === "context") ? POOL : null, vus: VUS,
    duration_s: seconds, warmup_ms: shared ? 0 : warmMs(),
    requests: ok + err, ok, errors: err, error_rate: ok + err ? err / (ok + err) : 0,
    // Closed-loop clients: offered = every request the clients sent per second; admitted = successful ones.
    offered_rps: seconds ? (ok + err) / seconds : 0,
    admitted_rps: seconds ? ok / seconds : 0,
    throughput_rps: seconds ? (ok + err) / seconds : 0,
    // Request path: whether the request waits on the provider mock (cold query, ingest) or not (warm query, list, delete).
    // search and context embed the query on every request unless MEMQUIRA_QUERY_EMBEDDING_CACHE_CAPACITY > 0
    // (default 0 = off, as in the production template); list and delete never call the provider.
    path: OP === "ingest" ? "engine + stores + mock (extraction, embeddings)"
      : (OP === "search" || OP === "context") ? "engine + stores + one mock query embedding"
      : "engine + stores only",
    errors_by_status: errorsByStatus,
    latency_ms: main ? { mean: main.avg, p50: main.med, p95: main["p(95)"], p99: main["p(99)"], min: main.min, max: main.max, count: main.count } : null,
    ok_latency_ms: okLat ? { mean: okLat.avg, p50: okLat.med, p95: okLat["p(95)"], p99: okLat["p(99)"], min: okLat.min, max: okLat.max, count: okLat.count } : null,
  };
  const file = __ENV.OUT || "summary.json";
  return { [file]: JSON.stringify(out, null, 1), stdout: `${OP} ${DATASET} ${out.pool || ""} vus=${VUS}: ${out.requests} req, ${out.errors} err, offered ${out.offered_rps.toFixed(1)} / admitted ${out.admitted_rps.toFixed(1)} rps, p50 ${main ? main.med.toFixed(1) : "-"} p95 ${main ? main["p(95)"].toFixed(1) : "-"} p99 ${main ? main["p(99)"].toFixed(1) : "-"} ms\n` };
}
