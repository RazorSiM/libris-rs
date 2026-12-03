# Libris Benchmark Report: Node (Hono) vs Pure Rust (Axum, 100,000 Books)

Generated on 2026-12-03T16:54:36.484Z

## Environment & Dataset
- **CPU:** AMD Ryzen 9 5900X 12-Core Processor (24 threads), 31 GiB RAM
- **Node Backend:** `@libris/api-hono` (v26.14.0, Hono + Drizzle + Better Auth + Redis 8.10.3, single-thread event loop)
- **Rust Backend:** Pure Rust `Axum 0.8 + Tokio + SQLx 0.8` (rustc 1.99.1 (58cf8f9c3 2026-10-13) (built from a source tarball), release build, Postgres-only sessions/cache/queues, multi-thread Tokio)
- **Database:** PostgreSQL 17 (isolated `libris_bench_node` and `libris_bench_rust` DBs, `VACUUM ANALYZE` after seed)
- **Seeded Dataset:** **100,000** organized books, **100,000** book files, **2,000** reading progress rows, **5,000** progress history rows, **2,000** reading aggregate rows
- **Load Generator:** `oha 1.17.0` (2s warmup + 8s timed run per scenario, 100% HTTP 200 verified)

## Startup & Memory Footprint

| Metric | Node (Hono) | Pure Rust (Axum) | Delta |
|---|---:|---:|---:|
| Cold Boot (median of 3: 401/404/405 ms vs 34/33/33 ms) | 404 ms | 33 ms | 12.2x faster |
| Idle RSS (after boot) | 200.6 MiB | 24.1 MiB | 8.3x smaller |
| Post-Load RSS | 455.5 MiB | 57.9 MiB | 7.9x smaller |
| Peak RSS (`VmHWM`) | 500.7 MiB | 73.0 MiB | 6.9x smaller |

## Cold-Cache Latency (First Request After Boot)

| Endpoint | Node (ms) | Rust (ms) |
|---|---:|---:|
| `GET /api/stats` | 77.45 ms | 53.24 ms |
| `GET /opds/books` | 39.08 ms | 2.98 ms |

## Throughput & Latency (Concurrency = 10)

| Scenario | Node req/s | Rust req/s | Speedup | Node p50 | Rust p50 | Node p95 | Rust p95 | Node p99 | Rust p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `GET /api/health/live` | 4,309 | 160,083 | **37.15x** | 2.20 ms | 0.06 ms | 3.18 ms | 0.08 ms | 3.74 ms | 0.10 ms |
| `GET /api/library?page=1&limit=24&sort=title_asc` | 161 | 1,352 | **8.39x** | 49.52 ms | 7.64 ms | 103.64 ms | 8.09 ms | 107.84 ms | 8.23 ms |
| `GET /api/search/suggest?q=dune` | 600 | 16,176 | **26.95x** | 17.20 ms | 0.61 ms | 19.80 ms | 0.69 ms | 21.04 ms | 0.75 ms |
| `GET /api/search/suggest?q=chronicle` | 583 | 692 | **1.19x** | 17.15 ms | 14.81 ms | 19.78 ms | 16.65 ms | 21.00 ms | 17.50 ms |
| `GET /api/library/facets` | 97 | 30,004 | **308.24x** | 106.59 ms | 0.33 ms | 123.50 ms | 0.39 ms | 129.11 ms | 0.44 ms |
| `GET /api/stats (warm cache)` | 2,074 | 28,395 | **13.69x** | 4.54 ms | 0.34 ms | 6.42 ms | 0.40 ms | 7.41 ms | 0.44 ms |
| `GET /opds/books (warm cache)` | 419 | 29,658 | **70.76x** | 20.96 ms | 0.33 ms | 48.99 ms | 0.39 ms | 66.95 ms | 0.44 ms |
| `PUT /kosync/syncs/progress` | 430 | 409 | **0.95x** | 19.36 ms | 20.98 ms | 60.92 ms | 62.11 ms | 87.22 ms | 98.63 ms |

## Throughput & Latency (Concurrency = 50)

| Scenario | Node req/s | Rust req/s | Speedup | Node p50 | Rust p50 | Node p95 | Rust p95 | Node p99 | Rust p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `GET /api/health/live` | 4,533 | 255,304 | **56.32x** | 10.44 ms | 0.18 ms | 13.07 ms | 0.36 ms | 20.90 ms | 0.45 ms |
| `GET /api/library?page=1&limit=24&sort=title_asc` | 197 | 2,018 | **10.22x** | 253.54 ms | 24.85 ms | 318.26 ms | 28.54 ms | 333.24 ms | 29.90 ms |
| `GET /api/search/suggest?q=dune` | 981 | 21,015 | **21.42x** | 51.01 ms | 2.35 ms | 59.34 ms | 2.74 ms | 65.10 ms | 2.89 ms |
| `GET /api/search/suggest?q=chronicle` | 1,016 | 1,134 | **1.12x** | 49.20 ms | 43.70 ms | 57.41 ms | 54.64 ms | 64.46 ms | 57.52 ms |
| `GET /api/library/facets` | 101 | 38,899 | **386.86x** | 506.72 ms | 1.26 ms | 551.66 ms | 1.51 ms | 844.22 ms | 1.63 ms |
| `GET /api/stats (warm cache)` | 2,644 | 33,731 | **12.76x** | 19.04 ms | 1.48 ms | 20.38 ms | 1.66 ms | 31.18 ms | 1.74 ms |
| `GET /opds/books (warm cache)` | 415 | 37,986 | **91.61x** | 115.09 ms | 1.31 ms | 174.51 ms | 1.47 ms | 211.10 ms | 1.56 ms |
| `PUT /kosync/syncs/progress` | 444 | 450 | **1.01x** | 109.46 ms | 105.87 ms | 150.55 ms | 168.42 ms | 180.90 ms | 208.25 ms |

