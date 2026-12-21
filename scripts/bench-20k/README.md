# Phase 0 — 20K RPM × 100K-Context Replay Benchmark Suite

End-to-end reproducible benchmark harness for measuring `vm2api` control-plane overhead, PostgreSQL 18 + Redis 8 I/O saturation, concurrent panel read/write contention, and closed-loop zero-loss/zero-drift data integrity.

## Components

The separate Rust dispatch experiment runs with `CLI_REPLAY=/path/to/cli-replay bash scripts/bench-20k/run-dispatch.sh` from the repository root on Linux. It starts isolated PG and Redis containers, exercises a wired Rust gateway, and reuses the offline billing reconciliation below. Use `--faults-only` for the quota and process restart checks. The script prints its output directory and removes only the containers it created. It needs Docker, Cargo, Bash, GNU timeout, Python 3, Node and the project's JS dependencies.

`dispatch-report.mjs` reports nearest-rank p50/p95/p99 in milliseconds. `handoff` precedes request construction, `wire` measures delivery to the test upstream, and `upstream_eof`, `text_sse` and `end_sse` measure separate response events. `offered_wire` includes generator backpressure. The default experiment uses a test-only board and event ledger. Both arms keep the real PG hard quota gate.

### Two independent Rust gateways

Run on an idle Linux host with `CLI_REPLAY` set as above.

```sh
bash scripts/bench-20k/run-dispatch.sh --dual
DISPATCH_BALANCED=1 bash scripts/bench-20k/run-dispatch.sh --dual
bash scripts/bench-20k/run-dispatch.sh --dual-faults
```

For an interleaved comparison with the previous shared scheduler, point `DISPATCH_BASELINE_BIN` to its separately built `e2e_gateway_integration` executable. Optional `DISPATCH_BIN` selects a prebuilt current executable. Both binaries must be Linux builds with the same profile and dual gateway fixture. Copy the executables out of Cargo's target tree before rebuilding. `DISPATCH_PROFILE` accepts `light` (100 ms), `pressure` (40 ms), or `both` (default).

```sh
DISPATCH_PROFILE=pressure bash scripts/bench-20k/run-dispatch.sh --dual-compare
DISPATCH_PROFILE=pressure DISPATCH_BALANCED=1 bash scripts/bench-20k/run-dispatch.sh --dual-compare
```

The three arms are static allocation (`split`), the previous shared binary (`previous`) and the current shared binary (`shared`). Each adjacent pair of shared variants alternates order across four replicates. Retain the filenames when rerunning the report because `-previous.out` identifies the previous executable.

For instrumented shared runs, `grant` and `busy` sum successful and unsuccessful Redis command durations per request, including transport and runtime scheduling. `sleep` is the measured event wait and `rounding` is its difference from the original integer-millisecond queue metric. `residual` includes local scheduling and other uninstrumented time. `slow5_mean_*` uses the same slowest 5% of requests ranked by `sched_minus_queue`. The four means for grant, busy, residual and rounding sum to the mean non-queue duration in this cohort. Do not add independent percentiles. Release lag and write RTT are per batch and are outside the acquiring request's critical path.

The `slow5_sse_mean_*` columns instead rank streaming requests by ingress to dispatch. Their `pg`, `queue`, non-queue scheduler `work` and `other` (outside PG and the scheduler) components cover the same requests. The dual fixture restricts every third ID to the second endpoint.

The dual runs compare one local unit per endpoint per process (`split`) with two units per endpoint across both processes (`shared`). They use fixed 3:1 or 1:1 arrival sequences, two endpoints with different tiers and capabilities, 30 warmups, 84 measured requests per round and four interleaved rounds per arm per burst interval. The uncoordinated negative control intentionally exceeds capacity against a gated fake upstream and is excluded from timing comparisons. The fault runner kills and restarts only its own isolated containers while the gateways remain alive.

`dispatch_rps` uses the first client start to last upstream receipt, excluding final drain. `handoff_sse` and `handoff_json` start in gateway middleware. `sched_minus_queue` subtracts the integer-millisecond queue wait per request, including sub-millisecond rounding and other scheduler work. `tail_*` are maximum outstanding counts sampled once per run after the last response. `drain` includes final reconciliation and verification. Empty columns are unmeasured. Raw rows and process IDs remain in the printed temporary directory.

The gateway defaults to `KIN_EXECUTION_BOARD=local`. Opt-in `redis` uses the dedicated state Redis with AOF enabled, appendfsync always, noeviction, CONFIG GET permission and Pub/Sub. All participants need identical node identities, capacity configuration, Redis prefix and state database. Never mix local and shared owners on the same capacity. Drain before switching modes. Unconfirmed owners stay fenced after a crash. Verify upstream completion before any manual recovery. A lost or rolled-back Redis volume requires stopping admission and reconciling in-flight work before restarting gateways.

| Script | Responsibility |
| --- | --- |
| `build-corpus.py` | Compiles byte-length-preserving redacted 100K-token (`350–450 KB/req`) multi-turn Anthropic request corpus (`corpus-100k.jsonl` + `manifest.json`). |
| `docker-compose.bench.yml` | Isolated PostgreSQL 18 (`127.0.0.1:55432`) + Redis 8 (`127.0.0.1:56379`) under project `vm2api-bench`. |
| `mock-upstream.mjs` | Multi-worker Anthropic SSE mock upstream with configurable TTFT, stream latency, fault injection, `x-mock-upstream-ms` / `x-mock-ttft-ms` headers, and `/__stats`. |
| `sut-probe-preload.mjs` | Zero-invasive `NODE_OPTIONS=--import` preload exposing `/metrics` (`eventLoopDelayMs`, `atomicsWait`, `memory`, `cpuUsage`) and `POST /reset`. |
| `bootstrap-sut.mjs` | Initializes isolated PG/Redis + mock upstream + 1..N SUT instances and writes `session.json`. |
| `load-runner.mjs` | True open-loop constant-rate proxy load generator (pre-encoded `Buffer` replay, optional `worker_threads`, overhead stripping) + concurrent admin/tenant panel read/write pollers. |
| `metrics-collector.mjs` | O(1) PG 18 catalog sampler, Redis 8 `INFO` + `commandstats` parser, SUT probe & `PgLogWriter` sampler, and `diffSnapshots()`. |
| `verify-closed-loop.mjs` | Post-drain zero-loss & zero-drift verifier for PG `usage_logs`, `api_keys` billing reconciliation, `PgLogWriter` counters, and Redis evictions / `vm2api:live:inflight` orphans. |
| `run-phase0.mjs` | One-click stepped RPM sweep orchestrator with automatic knee detection, bottleneck attribution, and Markdown + JSON baseline report generation. |

## Quickstart

### 1. Build 100K-Context Redacted Corpus

```bash
python3 scripts/bench-20k/build-corpus.py \
  --out-dir .local/bench-20k/corpus \
  --verify-redaction
```

### 2. Start Isolated PG 18 + Redis 8 Topology

```bash
docker compose -p vm2api-bench -f scripts/bench-20k/docker-compose.bench.yml up -d
```

### 3. Run Stepped Phase 0 Baseline Sweep

```bash
# Baseline (origin/dev)
node scripts/bench-20k/run-phase0.mjs \
  --label baseline-dev \
  --sut-dir /mnt/x/vm2api \
  --instances 1 \
  --corpus .local/bench-20k/corpus/corpus-100k.jsonl \
  --steps 600,1500,3000,6000,10000,20000 \
  --step-sec 20 \
  --panel-pollers 20 \
  --workers 4 \
  --out-report .local/bench-20k/reports/baseline-dev.md

# Optimized branch (feat/redis-pg-io-optimization)
node scripts/bench-20k/run-phase0.mjs \
  --label opt-redis-pg \
  --sut-dir /mnt/x/vm2api-wt-redis-pg-opt \
  --instances 1 \
  --corpus .local/bench-20k/corpus/corpus-100k.jsonl \
  --steps 600,1500,3000,6000,10000,20000 \
  --step-sec 20 \
  --panel-pollers 20 \
  --workers 4 \
  --out-report .local/bench-20k/reports/opt-redis-pg.md
```

Each `--out-report <path>.md` writes both `<path>.md` (human-readable baseline tables + bottleneck attribution) and `<path>.json` (full structured telemetry).

### 4. Tear Down Bench Containers

```bash
docker compose -p vm2api-bench -f scripts/bench-20k/docker-compose.bench.yml down -v
```

## Standalone Tool Usage

### Open-Loop Load Runner (`load-runner.mjs`)

```bash
node scripts/bench-20k/load-runner.mjs \
  --session .local/bench-20k/session.json \
  --corpus .local/bench-20k/corpus/corpus-100k.jsonl \
  --target-rpm 6000 \
  --duration-sec 20 \
  --max-inflight 12000 \
  --workers 4 \
  --routing sticky \
  --panel-pollers 20 \
  --out .local/bench-20k/step-6000.json
```

### Telemetry Snapshot (`metrics-collector.mjs`)

```bash
node scripts/bench-20k/metrics-collector.mjs --session .local/bench-20k/session.json --reset-probes
node scripts/bench-20k/metrics-collector.mjs --session .local/bench-20k/session.json --out .local/bench-20k/snap.json
```

### Closed-Loop Integrity Verifier (`verify-closed-loop.mjs`)

```bash
node scripts/bench-20k/verify-closed-loop.mjs \
  --session .local/bench-20k/session.json \
  --expected-completed 2000 \
  --drain-timeout-ms 15000 \
  --out .local/bench-20k/closed-loop.json
```

Exits with code `0` when all assertions pass (`usage_logs` 0 loss, `api_keys` 0 billing drift, `PgLogWriter` 0 drops/errors/overflow/fallbacks, Redis 0 evictions & 0 `vm2api:live:inflight` orphans) and code `2` on any discrepancy.

## Syntax & Format Check (Zero Docker Required)

```bash
find scripts/bench-20k -name '*.mjs' -print0 | xargs -0 -n1 node --check
npx biome check scripts/bench-20k/*.mjs
```
