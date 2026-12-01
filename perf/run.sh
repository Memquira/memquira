#!/usr/bin/env bash
# Memquira performance run: one command, from this directory, on a host with Docker and k6.
#
#   ./run.sh                     # full run (about 75 minutes on a 4-vCPU host)
#   QUICK=1 SCALE=0.05 ./run.sh  # rehearsal: small datasets, short steps (numbers not meaningful)
#
# Environment: STACK_CPUS / TOOLS_CPUS (compose.yml), PERF_PORT (default 8080), MEMQUIRA_IMAGE, K6 (default k6),
# SCALE (dataset size multiplier, default 1), QUICK (short durations), RESULTS (default results).
# Writes results/: one JSON summary per k6 step, resources.jsonl (docker stats every ~2 s), phases.log,
# environment.txt, storage.jsonl, startup.jsonl, mock_stats.json. Then: python analyze.py results > RESULTS.md
set -euo pipefail
cd "$(dirname "$0")"
# K6 may be a command line, e.g. "docker run --rm -i --network host -u $(id -u):$(id -g) -v $PWD:/perf -w /perf grafana/k6:1.1.0"
K6=${K6:-k6}
PY=${PY:-python3}
PORT=${PERF_PORT:-8080}
BASE=http://127.0.0.1:${PORT}
R=${RESULTS:-results}
SCALE=${SCALE:-1}
if [ "${QUICK:-0}" = 1 ]; then DUR=5s; WARM=2s; SUSTAIN=20s; IDLE=6; else DUR=30s; WARM=10s; SUSTAIN=10m; IDLE=60; fi
C="docker compose -f compose.yml"
# Optional combined memory limit for the stack (engine + PostgreSQL + Qdrant), on systemd hosts: a slice with
# MemoryMax=STACK_MEM_LIMIT (e.g. 4G) and AllowedCPUs=STACK_CPUS becomes the three containers' cgroup parent.
# Scope: those three containers only (not the mock, k6 or the Docker daemon). Swap is off for the slice.
if [ -n "${STACK_MEM_LIMIT:-}" ]; then
  printf '[Slice]\nMemoryMax=%s\nMemorySwapMax=0\nAllowedCPUs=%s\n' "$STACK_MEM_LIMIT" "${STACK_CPUS:-0,1}" | sudo tee /etc/systemd/system/memquira-perf.slice >/dev/null
  sudo systemctl daemon-reload && sudo systemctl start memquira-perf.slice
  C="$C -f compose.slice.yml"
  # systemd nests a dashed slice name (memquira-perf.slice lives under memquira.slice): ask for its real path.
  SLICE_P=/sys/fs/cgroup$(systemctl show memquira-perf.slice -p ControlGroup --value)
fi
mkdir -p "$R"
now() { date -u +%Y-%m-%dT%H:%M:%S.%3NZ 2>/dev/null || date -u +%Y-%m-%dT%H:%M:%SZ; }
phase() { echo "$(now) $1" >> "$R/phases.log"; echo "== $1"; }
k6run() {  # name, then -e arguments
  local name=$1; shift
  $K6 run -q --no-color -e BASE_URL="$BASE" -e DATA_DIR=data -e OUT="$R/$name.json" "$@" load.js | tail -1
  # Stop rule: a step with more than 1 % errors stops the run for review (nothing is retried).
  local rate; rate=$(sed -n 's/.*"error_rate": *\([0-9.e-]*\).*/\1/p' "$R/$name.json")
  # Overload steps (ALLOW_SHED=1, above the read admission limit) may shed load with 503 by design: exempt.
  if [ "${ALLOW_SHED:-0}" != 1 ] && awk -v r="${rate:-1}" 'BEGIN { exit !(r > 0.01) }'; then phase "STOP: $name error rate $rate > 1 %"; exit 3; fi
}
ready_ms() {  # milliseconds from $1 (date +%s%N, taken before the start command) until /health/ready answers 200
  local t0=$1 t1
  for _ in $(seq 1 2400); do
    if curl -s -o /dev/null -m 1 -w '%{http_code}' "$BASE/health/ready" | grep -q 200; then t1=$(date +%s%N); echo $(( (t1 - t0) / 1000000 )); return; fi
    sleep 0.05
  done
  echo -1
}
storage() {  # label
  # Qdrant preallocates sparse files: report allocated disk use (du -sk) next to apparent size (du -sb).
  local pg pgd qd qda vec epi
  pg=$($C exec -T postgres psql -U memcore -d memcore -tAc "select pg_database_size('memcore')" | tr -d '[:space:]')
  pgd=$($C exec -T postgres sh -c 'echo $(( $(du -sk /var/lib/postgresql/data | cut -f1) * 1024 ))' | tr -d '[:space:]')
  qd=$($C exec -T qdrant sh -c 'echo $(( $(du -sk /qdrant/storage | cut -f1) * 1024 ))' | tr -d '[:space:]')
  qda=$($C exec -T qdrant sh -c 'du -sb /qdrant/storage | cut -f1' | tr -d '[:space:]')
  vec=$($C exec -T memquira curl -s http://qdrant:6333/collections/memcore_vectors | sed -n 's/.*"points_count":\([0-9]*\).*/\1/p')
  epi=$($C exec -T memquira curl -s http://qdrant:6333/collections/memcore_vectors_episodes | sed -n 's/.*"points_count":\([0-9]*\).*/\1/p')
  echo "{\"at\":\"$(now)\",\"label\":\"$1\",\"postgres_db_bytes\":${pg:-null},\"postgres_disk_bytes\":${pgd:-null},\"qdrant_disk_bytes\":${qd:-null},\"qdrant_apparent_bytes\":${qda:-null},\"fact_points\":${vec:-null},\"episode_points\":${epi:-null}}" >> "$R/storage.jsonl"
}

phase environment
{
  echo "date: $(now)"; uname -a | sed 's/ [^ ]* / <host> /'; (lscpu 2>/dev/null || true)
  echo "-- CPU topology (lscpu -e)"; (lscpu -e=CPU,CORE,SOCKET,NODE,ONLINE 2>/dev/null || true)
  echo "-- thread siblings"; (cat /sys/devices/system/cpu/cpu*/topology/thread_siblings_list 2>/dev/null | sort -u || true)
  echo "-- memory"; (free -b 2>/dev/null || true); (grep -E 'MemTotal|SwapTotal' /proc/meminfo 2>/dev/null || true)
  echo "-- affinity: STACK_CPUS=${STACK_CPUS:-0,1} TOOLS_CPUS=${TOOLS_CPUS:-2,3} STACK_MEM_LIMIT=${STACK_MEM_LIMIT:-none}"
  echo "-- this shell's CPU affinity: $(taskset -pc $$ 2>/dev/null | sed 's/.*: //')"
  echo "-- k6 command: $K6"
  docker version --format 'docker {{.Server.Version}}'; $K6 version
  for i in ${MEMQUIRA_IMAGE:-memquira-api:0.3.2} postgres:16.14 qdrant/qdrant:v1.18.0 python:3.13-slim; do
    docker image inspect "$i" --format "image $i {{.Id}} {{.Size}} bytes" 2>/dev/null || echo "image $i (pulled at start)"
  done
  docker run --rm --entrypoint sh "${MEMQUIRA_IMAGE:-memquira-api:0.3.2}" -c 'stat -c "binary %n %s bytes" /usr/local/bin/memquira-api /usr/local/bin/memquira-maintenance'
  echo "engine.env:"; grep -v '^#' engine.env | grep -v -i -E 'key|pepper' || true
} > "$R/environment.txt" 2>&1

phase dataset
"$PY" gen_dataset.py --out data --scale "$SCALE" | tee "$R/dataset.json"

phase cold-start-empty
$C down -v --remove-orphans >/dev/null 2>&1 || true
$C up -d postgres qdrant mock --wait >/dev/null
t0=$(date +%s%N); $C up -d --no-deps memquira >/dev/null
echo "{\"at\":\"$(now)\",\"label\":\"first start, empty databases (migrations)\",\"ready_ms\":$(ready_ms "$t0")}" >> "$R/startup.jsonl"
CIDS=$($C ps -q)
{
  for c in $CIDS; do docker inspect -f '{{.Name}} cpuset={{.HostConfig.CpusetCpus}} mem={{.HostConfig.Memory}} cgroup_parent={{.HostConfig.CgroupParent}}' "$c"; done
  if [ -n "${STACK_MEM_LIMIT:-}" ]; then
    echo "slice memory.max=$(cat $SLICE_P/memory.max 2>/dev/null) cpuset=$(cat $SLICE_P/cpuset.cpus.effective 2>/dev/null)"
  fi
  echo "-- vector collections (size, distance, HNSW)"
  for col in memcore_vectors memcore_vectors_episodes; do
    $C exec -T memquira curl -s "http://qdrant:6333/collections/$col" | tr -d '\n' | sed -n 's/.*"vectors":\({[^}]*}\).*"hnsw_config":\({[^}]*}\).*/'"$col"' vectors=\1 hnsw=\2/p'; echo
  done
  echo "-- engine readiness"; curl -s "$BASE/health/ready" | head -c 600; echo
} >> "$R/environment.txt" 2>&1
( command -v vmstat >/dev/null && vmstat -n -t 2 > "$R/vmstat.txt" ) &
VMSTAT=$!

( while :; do docker stats --no-stream --format '{{json .}}' $CIDS | sed "s/^/{\"t\":\"$(now)\",\"s\":/; s/\$/}/" >> "$R/resources.jsonl"; sleep 1; done ) &
SAMPLER=$!
trap 'kill $SAMPLER $VMSTAT 2>/dev/null || true; pkill -f "vmstat -n -t 2" 2>/dev/null || true' EXIT

phase idle
sleep "$IDLE"
storage empty

phase ingest-ladder
n_ing=$(grep -c '"dataset": "ing"' data/writes.jsonl)
start=0
for v in 1 4 8 16; do
  cnt=$(( n_ing * (v == 1 ? 1 : v == 4 ? 2 : v == 8 ? 3 : 4) / 10 ))
  k6run "ingest-ladder-vus$v" -e OP=ingest -e DATASET=ing -e VUS=$v -e START=$start -e COUNT=$cnt
  start=$(( start + cnt ))
done

phase seed
for ds in s1k s10k t100 del; do k6run "seed-$ds-vus8" -e OP=ingest -e DATASET=$ds -e VUS=8; storage "after seeding $ds"; done

phase reads
for ds in s1k s10k t100; do
  for op in search context; do
    for pool in warm cold; do
      for v in 1 4 16; do k6run "$op-$ds-$pool-vus$v" -e OP=$op -e DATASET=$ds -e POOL=$pool -e VUS=$v -e DURATION=$DUR -e WARMUP=$WARM; done
    done
  done
  for v in 1 4 16; do k6run "list-$ds-vus$v" -e OP=list -e DATASET=$ds -e VUS=$v -e DURATION=$DUR -e WARMUP=$WARM; done
done
# Overload: 32 and 64 clients exceed MEMQUIRA_ADMISSION_READ_MAX_IN_FLIGHT=16; the engine sheds the excess (503).
for op in search context; do for v in 32 64; do
  ALLOW_SHED=1 k6run "overload-$op-s10k-warm-vus$v" -e OP=$op -e DATASET=s10k -e POOL=warm -e VUS=$v -e DURATION=$DUR -e WARMUP=$WARM
done; done

storage "after reads"
phase sustained
k6run "sustained-context-s10k-warm-vus16" -e OP=context -e DATASET=s10k -e POOL=warm -e VUS=16 -e DURATION=$SUSTAIN -e WARMUP=$WARM

storage "after sustained"
phase delete
n_del=$(grep -c '"dataset": "del"' data/writes.jsonl)
k6run "delete-vus1" -e OP=delete -e DATASET=del -e VUS=1 -e START=0 -e COUNT=$(( n_del / 4 ))
k6run "delete-vus8" -e OP=delete -e DATASET=del -e VUS=8 -e START=0 -e COUNT=$(( n_del / 2 ))
storage "after deletes"

phase restarts
for i in 1 2 3 4 5; do
  $C stop memquira >/dev/null
  t0=$(date +%s%N); $C start memquira >/dev/null
  echo "{\"at\":\"$(now)\",\"label\":\"restart $i with data\",\"ready_ms\":$(ready_ms "$t0")}" >> "$R/startup.jsonl"
done
k6run "post-restart-context-s10k-cold-vus1" -e OP=context -e DATASET=s10k -e POOL=cold -e VUS=1 -e DURATION=$DUR -e WARMUP=0s

phase collect
curl -s http://127.0.0.1:9000/stats > "$R/mock_stats.json"
curl -s -H "Authorization: Bearer perf-benchmark-key" "$BASE/metrics" > "$R/engine_metrics.txt" || true  # gitleaks:allow (fixed benchmark key, not a secret)
if [ -n "${STACK_MEM_LIMIT:-}" ]; then
  echo "slice memory.peak=$(cat $SLICE_P/memory.peak 2>/dev/null) memory.events: $(tr '\n' ' ' < $SLICE_P/memory.events 2>/dev/null)" >> "$R/environment.txt"
fi
storage final
$C logs memquira 2>&1 | grep -c -i -E '"level":"(error|warn)"' | sed 's/^/engine warn+error log lines: /' >> "$R/environment.txt" || true
kill $SAMPLER 2>/dev/null || true
phase done
echo "next: python3 analyze.py $R > $R/RESULTS.md ; then: docker compose -f compose.yml down -v"
