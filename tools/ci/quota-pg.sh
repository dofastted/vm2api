#!/usr/bin/env bash
# Hard request quota, idempotent settlement and same-key batching on a real
# PostgreSQL. A missing server fails this entry point instead of skipping, and
# PostgreSQL's own counters have to show the isolated schemas of the run.
#
#   VM2API_TEST_PG_URL           required, postgres://USER@127.0.0.1:PORT/DB
#   VM2API_TEST_REDIS_URL        required, redis://127.0.0.1:PORT/0
#   VM2API_TEST_REDIS_STATE_URL  required, a second server on another port
#   QUOTA_TEST_BIN               optional, a prebuilt gateway-store test binary
#   QUOTA_AFTER_WORKSPACE        optional, set when the workspace tests have just
#                                passed on PostgreSQL: skip the cases they covered
set -euo pipefail

: "${VM2API_TEST_PG_URL:?real PostgreSQL required}"
: "${VM2API_TEST_REDIS_URL:?cache Redis required}"
: "${VM2API_TEST_REDIS_STATE_URL:?state Redis required}"

# Checked before the first connection. The value may hold a password, so a
# refusal names the variable only. No query string: it can redirect the host.
refuse() { echo "quota-pg refused: $1" >&2; exit 64; }
port='([1-9][0-9]{0,4})'
[[ $VM2API_TEST_PG_URL =~ ^postgres(ql)?://[A-Za-z0-9_]+(:[^][:space:]@/?#[]*)?@127\.0\.0\.1:$port/[A-Za-z0-9_]+$ ]] ||
  refuse "VM2API_TEST_PG_URL must be a loopback PostgreSQL, postgres://USER@127.0.0.1:PORT/DB"
[[ $VM2API_TEST_REDIS_URL =~ ^redis://127\.0\.0\.1:$port/0$ ]] ||
  refuse "VM2API_TEST_REDIS_URL must be redis://127.0.0.1:PORT/0"
cache_port=${BASH_REMATCH[1]}
[[ $VM2API_TEST_REDIS_STATE_URL =~ ^redis://127\.0\.0\.1:$port/0$ ]] ||
  refuse "VM2API_TEST_REDIS_STATE_URL must be redis://127.0.0.1:PORT/0"
[ "$cache_port" != "${BASH_REMATCH[1]}" ] || refuse "the two Redis servers must differ"
# libpq would let these override the address checked above.
unset PGHOST PGHOSTADDR PGPORT PGSERVICE PGSERVICEFILE PGOPTIONS

quota=auth::request_quota_tests
window=auth::atomic_window_tests
log=$(mktemp)
trap 'rm -f "$log"' EXIT

sql() { psql "$VM2API_TEST_PG_URL" -XAtq -v ON_ERROR_STOP=1 -c "$1"; }
schemas() { sql "SELECT n_tup_ins FROM pg_stat_sys_tables WHERE relname='pg_namespace'"; }
leftovers() { sql "SELECT count(*) FROM pg_namespace WHERE nspname LIKE 't\_reqhold\_%'"; }

# suite NAME MINIMUM ARGS: an empty filter also exits zero, so count the passes.
suite() {
  local name=$1 minimum=$2
  shift 2
  if [ -n "${QUOTA_TEST_BIN:-}" ]; then
    "$QUOTA_TEST_BIN" --test-threads=1 "$@" 2>&1 | tee "$log"
  else
    # The workspace feature set reuses the binaries of the preceding test step.
    cargo test --workspace --locked --lib -- --test-threads=1 "$@" 2>&1 | tee "$log"
  fi
  passed=$(sed -n 's/^test result: ok\. \([0-9]*\) passed.*/\1/p' "$log" | awk '{n+=$1} END {print n+0}')
  echo "quota-pg suite=$name passed=$passed minimum=$minimum"
  [ "$passed" -ge "$minimum" ]
}

sql "SELECT version(), current_setting('fsync'), current_setting('synchronous_commit')"
before=$(schemas)
old=$(leftovers)
if [ -n "${QUOTA_AFTER_WORKSPACE:-}" ]; then
  # Fault injection again, serial and counted, plus the one case needing Redis.
  schemas_expected=22
  suite quota 12 --show-output "$quota::faults::" \
    "$quota::state_redis_only_rejects_and_pg_still_guards_after_expiry"
else
  schemas_expected=67
  suite quota 58 --show-output "$quota::"
fi
# Backends publish their counters when they disconnect.
sleep 1
created=$(($(schemas) - before))
echo "quota-pg schemas_created=$created minimum=$schemas_expected"
[ "$created" -ge "$schemas_expected" ]

suite recovery 3 --ignored \
  "$quota::topology::two_process_recovery" \
  "$quota::notify_behind_a_long_commit_queue_" \
  "$quota::process_exit_leaves_unknown_held_and_terminal_recoverable"
suite permits 11 --ignored \
  "$window::ingress_" "$window::voided_admission_" "$window::unconfirmed_admission_"
# Without Redis these return at once and still count as passed.
suite redis 2 --show-output \
  "$quota::reconciled_bill_never_exposes_the_stale_redis_window" \
  "$window::p1_2_foreign_flusher_retires_"

left=$(($(leftovers) - old))
echo "quota-pg schemas_left=$left"
[ "$left" = 0 ]
