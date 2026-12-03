#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NODE_REPO="${NODE_REPO:-$ROOT_DIR/../libris}"
NODE_ENTRY="$NODE_REPO/services/api-hono/dist/index.mjs"
NODE_MIGRATIONS="$NODE_REPO/services/api-hono/dist/migrations"
SEED_SQL="$ROOT_DIR/scripts/bench-seed.sql"
REPORT_PATH="$ROOT_DIR/docs/benchmark-report.md"

RUST_BIN="${RUST_BIN:-}"
if [[ -z "$RUST_BIN" ]]; then
  if [[ -n "${CARGO_TARGET_DIR:-}" && -x "$CARGO_TARGET_DIR/release/api" ]]; then
    RUST_BIN="$CARGO_TARGET_DIR/release/api"
  elif [[ -x "$ROOT_DIR/services/api/target/release/api" ]]; then
    RUST_BIN="$ROOT_DIR/services/api/target/release/api"
  else
    echo "ERROR: Rust release binary not found. Set RUST_BIN or run: cd services/api && cargo build --release --bin api" >&2
    exit 1
  fi
fi

if [[ ! -f "$NODE_ENTRY" ]]; then
  echo "ERROR: Node bundle not found at $NODE_ENTRY" >&2
  exit 1
fi

WORK_DIR="/tmp/libris-bench"
RESULTS_DIR="$WORK_DIR/results"
rm -rf "$WORK_DIR"
mkdir -p "$WORK_DIR/node/inbox" "$WORK_DIR/node/library" "$WORK_DIR/rust/inbox" "$WORK_DIR/rust/library" "$RESULTS_DIR"

REDIS_PID=""
ACTIVE_PID=""
PG_DATA="$WORK_DIR/pgdata"
PG_PORT="${PG_PORT:-5434}"
PG_USER="${PG_USER:-bench}"

stop_pid() {
  local pid="$1"
  if [[ -z "$pid" ]]; then
    return 0
  fi
  kill -TERM "$pid" 2>/dev/null || true
  for _ in $(seq 1 50); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || true
      return 0
    fi
    sleep 0.1
  done
  kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

cleanup() {
  stop_pid "$ACTIVE_PID"
  stop_pid "$REDIS_PID"
  if [[ -d "$PG_DATA" ]]; then
    pg_ctl -D "$PG_DATA" stop -m immediate >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

echo ">>> Starting ephemeral PostgreSQL 17 on 127.0.0.1:$PG_PORT..."
initdb -D "$PG_DATA" -U "$PG_USER" --auth=trust --encoding=UTF8 --locale=C.UTF-8 >/dev/null
pg_ctl -D "$PG_DATA" -l "$WORK_DIR/postgres.log" -o "-h 127.0.0.1 -p $PG_PORT -k $WORK_DIR" start >/dev/null
for _ in $(seq 1 40); do
  if pg_isready -h 127.0.0.1 -p "$PG_PORT" -U "$PG_USER" >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done

echo ">>> Starting ephemeral Redis on 127.0.0.1:6389..."
nix shell nixpkgs#redis -c redis-server --bind 127.0.0.1 --port 6389 --save "" --appendonly no >"$WORK_DIR/redis.log" 2>&1 &
REDIS_PID=$!
for _ in $(seq 1 40); do
  if nix shell nixpkgs#redis -c redis-cli -h 127.0.0.1 -p 6389 ping >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done

echo ">>> Creating isolated benchmark databases..."
psql -h 127.0.0.1 -p "$PG_PORT" -U "$PG_USER" -d postgres -v ON_ERROR_STOP=1 <<'SQL' >/dev/null
DROP DATABASE IF EXISTS libris_bench_node;
CREATE DATABASE libris_bench_node;
DROP DATABASE IF EXISTS libris_bench_rust;
CREATE DATABASE libris_bench_rust;
SQL

read_proc_mem_kb() {
  local pid="$1"
  local rss hwm
  rss=$(awk '/^VmRSS:/ {print $2}' "/proc/$pid/status" 2>/dev/null || echo 0)
  hwm=$(awk '/^VmHWM:/ {print $2}' "/proc/$pid/status" 2>/dev/null || echo 0)
  echo "$rss $hwm"
}

wait_healthy() {
  local port="$1"
  for _ in $(seq 1 200); do
    if curl -fsS "http://127.0.0.1:$port/api/health/live" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.02
  done
  echo "ERROR: Server on port $port failed health check" >&2
  return 1
}

run_oha() {
  local out_json="$1"
  local conc="$2"
  shift 2
  # 2s warmup + 8s timed run
  nix shell nixpkgs#oha -c oha -z 2s -c "$conc" --no-tui "$@" >/dev/null
  nix shell nixpkgs#oha -c oha -z 8s -c "$conc" --no-tui --output-format json "$@" >"$out_json"
  node -e '
    const fs = require("fs");
    const d = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
    const codes = d.statusCodeDistribution || {};
    const non200 = Object.entries(codes).filter(([k]) => k !== "200");
    if (non200.length > 0 || !codes["200"]) {
      console.error("Unexpected status codes in " + process.argv[1] + ":", codes);
      process.exit(1);
    }
  ' "$out_json"
}

node_env() {
  exec env \
    NODE_ENV=production \
    PORT=3101 \
    LOG_LEVEL=error \
    POSTGRES_HOST=127.0.0.1 \
    POSTGRES_PORT="$PG_PORT" \
    POSTGRES_USER="$PG_USER" \
    POSTGRES_PASSWORD=bench \
    POSTGRES_DB=libris_bench_node \
    REDIS_HOST=127.0.0.1 \
    REDIS_PORT=6389 \
    LIBRIS_INBOX_PATH="$WORK_DIR/node/inbox" \
    LIBRIS_LIBRARY_PATH="$WORK_DIR/node/library" \
    API_SECRET_KEY=bench-api-secret-key-0123456789abcdef0123456789 \
    BETTER_AUTH_SECRET=bench-auth-secret-key-0123456789abcdef0123456789 \
    BETTER_AUTH_URL=http://127.0.0.1:3101 \
    LIBRIS_COOKIE_SECURE=0 \
    MIGRATIONS_PATH="$NODE_MIGRATIONS" \
    LIBRIS_RATELIMIT_GENERAL_LIMIT=1000000 \
    LIBRIS_RATELIMIT_AUTH_LIMIT=1000000 \
    "$@"
}

rust_serve_bg() {
  exec env \
    APP_NAME=Libris \
    APP_ENV=production \
    APP_DEBUG=false \
    APP_URL=http://127.0.0.1:3102 \
    APP_KEY="base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" \
    DB_CONNECTION=postgres \
    DATABASE_URL="postgres://$PG_USER@127.0.0.1:$PG_PORT/libris_bench_rust" \
    DB_HOST=127.0.0.1 \
    DB_PORT="$PG_PORT" \
    DB_DATABASE=libris_bench_rust \
    DB_USERNAME="$PG_USER" \
    DB_PASSWORD="" \
    DB_MAX_CONNECTIONS=20 \
    LIBRIS_INBOX_PATH="$WORK_DIR/rust/inbox" \
    LIBRIS_LIBRARY_PATH="$WORK_DIR/rust/library" \
    "$RUST_BIN" serve --host 127.0.0.1 --port 3102 >"$WORK_DIR/rust.log" 2>&1
}

KOSYNC_KEY=$(printf '%s' "benchsecret123" | md5sum | awk '{print $1}')
DOC1_HASH=$(printf '%s' "doc-1" | md5sum | awk '{print $1}')
KOSYNC_BODY="{\"document\":\"$DOC1_HASH\",\"progress\":\"/body/DocFragment[1]/body/p[42]\",\"percentage\":0.42,\"device\":\"KOReader-Bench\",\"device_id\":\"bench-dev-1\"}"

# =============================================================================
# 1. NODE BENCHMARK
# =============================================================================
http_json() {
  local label="$1"
  shift
  local resp code body
  resp=$(curl -sS -w "\n%{http_code}" "$@")
  code="${resp##*$'\n'}"
  body="${resp%$'\n'*}"
  if [[ "$code" -lt 200 || "$code" -ge 300 ]]; then
    echo "ERROR [$label] HTTP $code: $body" >&2
    return 1
  fi
  printf '%s' "$body"
}

echo ">>> [Node] Bootstrapping & migrating libris_bench_node..."
node_env node "$NODE_ENTRY" >"$WORK_DIR/node.log" 2>&1 &
ACTIVE_PID=$!
wait_healthy 3101

http_json "node setup" -H "Origin: http://127.0.0.1:3101" -X POST -H "Content-Type: application/json" \
  -d '{"email":"admin@bench.local","password":"BenchPass123!","name":"Bench Admin"}' \
  "http://127.0.0.1:3101/api/setup" >/dev/null

http_json "node sign-in" -H "Origin: http://127.0.0.1:3101" -c "$WORK_DIR/node.cookies" -X POST -H "Content-Type: application/json" \
  -d '{"email":"admin@bench.local","password":"BenchPass123!"}' \
  "http://127.0.0.1:3101/api/auth/sign-in/email" >/dev/null

NODE_APP_PASS=$(http_json "node app-password" -H "Origin: http://127.0.0.1:3101" -b "$WORK_DIR/node.cookies" -X POST -H "Content-Type: application/json" \
  -d '{"name":"bench"}' "http://127.0.0.1:3101/api/app-passwords" | node -e 'const d=JSON.parse(require("fs").readFileSync(0,"utf8")); console.log(d.key);')
NODE_BASIC="Basic $(printf 'libris:%s' "$NODE_APP_PASS" | base64 -w0)"

http_json "node kosync" -H "Origin: http://127.0.0.1:3101" -b "$WORK_DIR/node.cookies" -X PUT -H "Content-Type: application/json" \
  -d '{"username":"benchuser","password":"benchsecret123"}' \
  "http://127.0.0.1:3101/api/credentials/kosync" >/dev/null

stop_pid "$ACTIVE_PID"; ACTIVE_PID=""

echo ">>> [Node] Seeding 100,000 books..."
psql -h 127.0.0.1 -p "$PG_PORT" -U "$PG_USER" -d libris_bench_node -v ON_ERROR_STOP=1 -f "$SEED_SQL"
psql -h 127.0.0.1 -p "$PG_PORT" -U "$PG_USER" -d libris_bench_node -c "UPDATE api_keys SET rate_limit_enabled = false;" >/dev/null

echo ">>> [Node] Measuring cold boot (3 runs)..."
NODE_BOOTS=()
for run in 1 2 3; do
  t0=$(date +%s%N)
  node_env node "$NODE_ENTRY" >"$WORK_DIR/node.log" 2>&1 &
  ACTIVE_PID=$!
  wait_healthy 3101
  t1=$(date +%s%N)
  NODE_BOOTS+=("$(( (t1 - t0) / 1000000 ))")
  if [[ "$run" -lt 3 ]]; then
    stop_pid "$ACTIVE_PID"; ACTIVE_PID=""
  fi
done

NODE_IDLE_MEM=$(read_proc_mem_kb "$ACTIVE_PID")
NODE_COOKIE_HDR=$(awk '{sub(/^#HttpOnly_/, ""); if ($0 !~ /^#/ && NF>=7) printf "%s=%s; ", $6, $7}' "$WORK_DIR/node.cookies" | sed 's/; $//')

echo ">>> [Node] Measuring cold-cache latency for /api/stats and /opds/books..."
NODE_STATS_COLD=$(curl -fsS -o /dev/null -w "%{time_total}" -H "Cookie: $NODE_COOKIE_HDR" "http://127.0.0.1:3101/api/stats")
NODE_OPDS_COLD=$(curl -fsS -o /dev/null -w "%{time_total}" -H "Authorization: $NODE_BASIC" "http://127.0.0.1:3101/opds/books")

for conc in 10 50; do
  echo ">>> [Node] Running oha suite at concurrency=$conc..."
  run_oha "$RESULTS_DIR/node-health-c${conc}.json" "$conc" "http://127.0.0.1:3101/api/health/live"
  run_oha "$RESULTS_DIR/node-library-c${conc}.json" "$conc" -H "Cookie: $NODE_COOKIE_HDR" "http://127.0.0.1:3101/api/library?page=1&limit=24&sort=title_asc"
  run_oha "$RESULTS_DIR/node-search-c${conc}.json" "$conc" -H "Cookie: $NODE_COOKIE_HDR" "http://127.0.0.1:3101/api/search/suggest?q=dune"
  run_oha "$RESULTS_DIR/node-search_fts-c${conc}.json" "$conc" -H "Cookie: $NODE_COOKIE_HDR" "http://127.0.0.1:3101/api/search/suggest?q=chronicle"
  run_oha "$RESULTS_DIR/node-facets-c${conc}.json" "$conc" -H "Cookie: $NODE_COOKIE_HDR" "http://127.0.0.1:3101/api/library/facets"
  run_oha "$RESULTS_DIR/node-stats-c${conc}.json" "$conc" -H "Cookie: $NODE_COOKIE_HDR" "http://127.0.0.1:3101/api/stats"
  run_oha "$RESULTS_DIR/node-opds-c${conc}.json" "$conc" -H "Authorization: $NODE_BASIC" "http://127.0.0.1:3101/opds/books"
  run_oha "$RESULTS_DIR/node-kosync-c${conc}.json" "$conc" -m PUT -H "x-auth-user: benchuser" -H "x-auth-key: $KOSYNC_KEY" -H "Content-Type: application/json" -d "$KOSYNC_BODY" "http://127.0.0.1:3101/kosync/syncs/progress"
done

NODE_POST_MEM=$(read_proc_mem_kb "$ACTIVE_PID")
stop_pid "$ACTIVE_PID"; ACTIVE_PID=""

# =============================================================================
# 2. RUST BENCHMARK
# =============================================================================
echo ">>> [Rust] Migrating & bootstrapping libris_bench_rust..."
cd "$ROOT_DIR/services/api"
env \
  APP_NAME=Libris APP_ENV=production APP_DEBUG=false APP_URL=http://127.0.0.1:3102 \
  APP_KEY="base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" \
  DATABASE_URL="postgres://$PG_USER@127.0.0.1:$PG_PORT/libris_bench_rust" \
  DB_HOST=127.0.0.1 DB_PORT="$PG_PORT" DB_DATABASE=libris_bench_rust DB_USERNAME="$PG_USER" DB_PASSWORD="" \
  LIBRIS_INBOX_PATH="$WORK_DIR/rust/inbox" LIBRIS_LIBRARY_PATH="$WORK_DIR/rust/library" \
  "$RUST_BIN" migrate --force >/dev/null
rust_serve_bg &
ACTIVE_PID=$!
wait_healthy 3102

http_json "rust setup" -H "Origin: http://127.0.0.1:3102" -X POST -H "Content-Type: application/json" \
  -d '{"email":"admin@bench.local","password":"BenchPass123!","name":"Bench Admin"}' \
  "http://127.0.0.1:3102/api/setup" >/dev/null

http_json "rust sign-in" -H "Origin: http://127.0.0.1:3102" -c "$WORK_DIR/rust.cookies" -X POST -H "Content-Type: application/json" \
  -d '{"email":"admin@bench.local","password":"BenchPass123!"}' \
  "http://127.0.0.1:3102/api/auth/sign-in" >/dev/null

RUST_APP_PASS=$(http_json "rust app-password" -H "Origin: http://127.0.0.1:3102" -b "$WORK_DIR/rust.cookies" -X POST -H "Content-Type: application/json" \
  -d '{"name":"bench"}' "http://127.0.0.1:3102/api/app-passwords" | node -e 'const d=JSON.parse(require("fs").readFileSync(0,"utf8")); console.log(d.token);')
RUST_BASIC="Basic $(printf 'libris:%s' "$RUST_APP_PASS" | base64 -w0)"

http_json "rust kosync" -H "Origin: http://127.0.0.1:3102" -b "$WORK_DIR/rust.cookies" -X PUT -H "Content-Type: application/json" \
  -d '{"username":"benchuser","password":"benchsecret123"}' \
  "http://127.0.0.1:3102/api/credentials/kosync" >/dev/null

stop_pid "$ACTIVE_PID"; ACTIVE_PID=""

echo ">>> [Rust] Seeding 100,000 books..."
psql -h 127.0.0.1 -p "$PG_PORT" -U "$PG_USER" -d libris_bench_rust -v ON_ERROR_STOP=1 -f "$SEED_SQL"

echo ">>> [Rust] Measuring cold boot (3 runs)..."
RUST_BOOTS=()
for run in 1 2 3; do
  t0=$(date +%s%N)
  rust_serve_bg &
  ACTIVE_PID=$!
  wait_healthy 3102
  t1=$(date +%s%N)
  RUST_BOOTS+=("$(( (t1 - t0) / 1000000 ))")
  if [[ "$run" -lt 3 ]]; then
    stop_pid "$ACTIVE_PID"; ACTIVE_PID=""
  fi
done

RUST_IDLE_MEM=$(read_proc_mem_kb "$ACTIVE_PID")
RUST_COOKIE_HDR=$(awk '{sub(/^#HttpOnly_/, ""); if ($0 !~ /^#/ && NF>=7) printf "%s=%s; ", $6, $7}' "$WORK_DIR/rust.cookies" | sed 's/; $//')

echo ">>> [Rust] Measuring cold-cache latency for /api/stats and /opds/books..."
RUST_STATS_COLD=$(curl -fsS -o /dev/null -w "%{time_total}" -H "Cookie: $RUST_COOKIE_HDR" "http://127.0.0.1:3102/api/stats")
RUST_OPDS_COLD=$(curl -fsS -o /dev/null -w "%{time_total}" -H "Authorization: $RUST_BASIC" "http://127.0.0.1:3102/opds/books")

for conc in 10 50; do
  echo ">>> [Rust] Running oha suite at concurrency=$conc..."
  run_oha "$RESULTS_DIR/rust-health-c${conc}.json" "$conc" "http://127.0.0.1:3102/api/health/live"
  run_oha "$RESULTS_DIR/rust-library-c${conc}.json" "$conc" -H "Cookie: $RUST_COOKIE_HDR" "http://127.0.0.1:3102/api/library?page=1&limit=24&sort=title_asc"
  run_oha "$RESULTS_DIR/rust-search-c${conc}.json" "$conc" -H "Cookie: $RUST_COOKIE_HDR" "http://127.0.0.1:3102/api/search/suggest?q=dune"
  run_oha "$RESULTS_DIR/rust-search_fts-c${conc}.json" "$conc" -H "Cookie: $RUST_COOKIE_HDR" "http://127.0.0.1:3102/api/search/suggest?q=chronicle"
  run_oha "$RESULTS_DIR/rust-facets-c${conc}.json" "$conc" -H "Cookie: $RUST_COOKIE_HDR" "http://127.0.0.1:3102/api/library/facets"
  run_oha "$RESULTS_DIR/rust-stats-c${conc}.json" "$conc" -H "Cookie: $RUST_COOKIE_HDR" "http://127.0.0.1:3102/api/stats"
  run_oha "$RESULTS_DIR/rust-opds-c${conc}.json" "$conc" -H "Authorization: $RUST_BASIC" "http://127.0.0.1:3102/opds/books"
  run_oha "$RESULTS_DIR/rust-kosync-c${conc}.json" "$conc" -m PUT -H "x-auth-user: benchuser" -H "x-auth-key: $KOSYNC_KEY" -H "Content-Type: application/json" -d "$KOSYNC_BODY" "http://127.0.0.1:3102/kosync/syncs/progress"
done

RUST_POST_MEM=$(read_proc_mem_kb "$ACTIVE_PID")
stop_pid "$ACTIVE_PID"; ACTIVE_PID=""
cd "$ROOT_DIR"

# =============================================================================
# 3. GENERATE MARKDOWN REPORT
# =============================================================================
echo ">>> Generating $REPORT_PATH..."
export RESULTS_DIR REPORT_PATH
export NODE_BOOTS_STR="${NODE_BOOTS[*]}"
export RUST_BOOTS_STR="${RUST_BOOTS[*]}"
export NODE_IDLE_MEM NODE_POST_MEM RUST_IDLE_MEM RUST_POST_MEM
export NODE_STATS_COLD NODE_OPDS_COLD RUST_STATS_COLD RUST_OPDS_COLD
export NODE_VER="$(node --version)"
export RUST_VER="$(rustc --version)"

node <<'EOF'
const fs = require("fs");
const os = require("os");
const path = require("path");

const dir = process.env.RESULTS_DIR;
const scenarios = [
  ["health", "GET /api/health/live", "Pure HTTP router overhead (no DB/Redis)"],
  ["library", "GET /api/library?page=1&limit=24&sort=title_asc", "Session auth + paginated 100k query + JSON"],
  ["search", "GET /api/search/suggest?q=dune", "Session auth + title-prefix / FTS suggest over 100k books"],
  ["search_fts", "GET /api/search/suggest?q=chronicle", "Session auth + mid-title FTS fallback over 100k books"],
  ["facets", "GET /api/library/facets", "Distinct authors/genres/languages/series over 100k books"],
  ["stats", "GET /api/stats (warm cache)", "Redis cache (Node) vs L1 moka + Postgres cache_epochs (Rust)"],
  ["opds", "GET /opds/books (warm cache)", "HTTP Basic app-password auth + cached Atom XML"],
  ["kosync", "PUT /kosync/syncs/progress", "KOReader header auth + progress upsert + history insert"],
];

function readMetrics(runtime, name, conc) {
  const d = JSON.parse(fs.readFileSync(path.join(dir, `${runtime}-${name}-c${conc}.json`), "utf8"));
  const rps = d.summary?.requestsPerSec ?? 0;
  const p50 = (d.latencyPercentiles?.p50 ?? 0) * 1000;
  const p95 = (d.latencyPercentiles?.p95 ?? 0) * 1000;
  const p99 = (d.latencyPercentiles?.p99 ?? 0) * 1000;
  return { rps, p50, p95, p99 };
}

function median(arr) {
  const s = [...arr].sort((a, b) => a - b);
  return s[Math.floor(s.length / 2)];
}

const nodeBoots = process.env.NODE_BOOTS_STR.split(" ").map(Number);
const rustBoots = process.env.RUST_BOOTS_STR.split(" ").map(Number);
const [nodeIdleRss] = process.env.NODE_IDLE_MEM.split(" ").map((kb) => (Number(kb) / 1024).toFixed(1));
const [nodePostRss, nodePeakRss] = process.env.NODE_POST_MEM.split(" ").map((kb) => (Number(kb) / 1024).toFixed(1));
const [rustIdleRss] = process.env.RUST_IDLE_MEM.split(" ").map((kb) => (Number(kb) / 1024).toFixed(1));
const [rustPostRss, rustPeakRss] = process.env.RUST_POST_MEM.split(" ").map((kb) => (Number(kb) / 1024).toFixed(1));

const fmtMs = (v) => `${v.toFixed(2)} ms`;
const fmtRps = (v) => Math.round(v).toLocaleString("en-US");
const fmtX = (r, n) => `${(r / n).toFixed(2)}x`;

const cpus = os.cpus();
const cpuModel = cpus[0]?.model?.trim() || "Unknown CPU";
const ramGiB = Math.round(os.totalmem() / (1024 ** 3));

let md = `# Libris Benchmark Report: Node (Hono) vs Pure Rust (Axum, 100,000 Books)\n\n`;
md += `Generated on ${new Date().toISOString()}\n\n`;
md += `## Environment & Dataset\n`;
md += `- **CPU:** ${cpuModel} (${cpus.length} threads), ${ramGiB} GiB RAM\n`;
md += `- **Node Backend:** \`@libris/api-hono\` (${process.env.NODE_VER}, Hono + Drizzle + Better Auth + Redis 8.10.3, single-thread event loop)\n`;
md += `- **Rust Backend:** Pure Rust \`Axum 0.8 + Tokio + SQLx 0.8\` (${process.env.RUST_VER}, release build, Postgres-only sessions/cache/queues, multi-thread Tokio)\n`;
md += `- **Database:** PostgreSQL 17 (isolated \`libris_bench_node\` and \`libris_bench_rust\` DBs, \`VACUUM ANALYZE\` after seed)\n`;
md += `- **Seeded Dataset:** **100,000** organized books, **100,000** book files, **2,000** reading progress rows, **5,000** progress history rows, **2,000** reading aggregate rows\n`;
md += `- **Load Generator:** \`oha 1.17.0\` (2s warmup + 8s timed run per scenario, 100% HTTP 200 verified)\n\n`;

md += `## Startup & Memory Footprint\n\n`;
md += `| Metric | Node (Hono) | Pure Rust (Axum) | Delta |\n`;
md += `|---|---:|---:|---:|\n`;
md += `| Cold Boot (median of 3: ${nodeBoots.join("/")} ms vs ${rustBoots.join("/")} ms) | ${median(nodeBoots)} ms | ${median(rustBoots)} ms | ${(median(nodeBoots) / Math.max(1, median(rustBoots))).toFixed(1)}x faster |\n`;
md += `| Idle RSS (after boot) | ${nodeIdleRss} MiB | ${rustIdleRss} MiB | ${(Number(nodeIdleRss) / Math.max(0.1, Number(rustIdleRss))).toFixed(1)}x smaller |\n`;
md += `| Post-Load RSS | ${nodePostRss} MiB | ${rustPostRss} MiB | ${(Number(nodePostRss) / Math.max(0.1, Number(rustPostRss))).toFixed(1)}x smaller |\n`;
md += `| Peak RSS (\`VmHWM\`) | ${nodePeakRss} MiB | ${rustPeakRss} MiB | ${(Number(nodePeakRss) / Math.max(0.1, Number(rustPeakRss))).toFixed(1)}x smaller |\n\n`;

md += `## Cold-Cache Latency (First Request After Boot)\n\n`;
md += `| Endpoint | Node (ms) | Rust (ms) |\n`;
md += `|---|---:|---:|\n`;
md += `| \`GET /api/stats\` | ${(Number(process.env.NODE_STATS_COLD) * 1000).toFixed(2)} ms | ${(Number(process.env.RUST_STATS_COLD) * 1000).toFixed(2)} ms |\n`;
md += `| \`GET /opds/books\` | ${(Number(process.env.NODE_OPDS_COLD) * 1000).toFixed(2)} ms | ${(Number(process.env.RUST_OPDS_COLD) * 1000).toFixed(2)} ms |\n\n`;

for (const conc of [10, 50]) {
  md += `## Throughput & Latency (Concurrency = ${conc})\n\n`;
  md += `| Scenario | Node req/s | Rust req/s | Speedup | Node p50 | Rust p50 | Node p95 | Rust p95 | Node p99 | Rust p99 |\n`;
  md += `|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n`;
  for (const [key, label] of scenarios) {
    const n = readMetrics("node", key, conc);
    const r = readMetrics("rust", key, conc);
    md += `| \`${label}\` | ${fmtRps(n.rps)} | ${fmtRps(r.rps)} | **${fmtX(r.rps, n.rps)}** | ${fmtMs(n.p50)} | ${fmtMs(r.p50)} | ${fmtMs(n.p95)} | ${fmtMs(r.p95)} | ${fmtMs(n.p99)} | ${fmtMs(r.p99)} |\n`;
  }
  md += `\n`;
}

fs.writeFileSync(process.env.REPORT_PATH, md, "utf8");
console.log(md);
EOF
