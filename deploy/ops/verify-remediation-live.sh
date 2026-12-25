#!/usr/bin/env bash
# Post-deploy / on-demand verification that the account remediation module is wired
# in the live vm2api container and no account is stuck in a 401 probe loop or
# unremediated Class-A ban.
#
# Safe & read-only: probes POST /api/integration/v1/remediation/recover with `{}`
# (wired image returns HTTP 401 invalid_integration_token or 400; missing returns 404/503).
set -euo pipefail

BG_ENV="/opt/vm2api/bluegreen/bg.env"
BG_HOST_DEFAULT="127.0.0.1"
if [[ -f "$BG_ENV" ]]; then
  BG_HOST_FROM_ENV=$(grep -E '^BG_HOST=' "$BG_ENV" | tail -n 1 | cut -d= -f2- | tr -d '"' | tr -d "'" || true)
  [[ -n "$BG_HOST_FROM_ENV" ]] && BG_HOST_DEFAULT="$BG_HOST_FROM_ENV"
fi

API_BASE="${VM2API_API_BASE:-http://${BG_HOST_DEFAULT}:8787}"
PG_CONTAINER="${VM2API_PG_CONTAINER:-vm2api-postgres}"
PG_USER="${VM2API_PG_USER:-vm2api}"
PG_DB="${VM2API_PG_DB:-vm2api}"

TMP_BODY=$(mktemp)
trap 'rm -f "$TMP_BODY"' EXIT

HTTP_CODE=$(curl -sS -m 5 -o "$TMP_BODY" -w '%{http_code}' \
  -X POST "${API_BASE%/}/api/integration/v1/remediation/recover" \
  -H "Content-Type: application/json" \
  -d '{}')

BODY=$(cat "$TMP_BODY")
if [[ "$HTTP_CODE" == "401" || "$HTTP_CODE" == "400" ]]; then
  echo "[OK] /api/integration/v1/remediation/recover is wired (HTTP ${HTTP_CODE})"
else
  echo "[FAIL] /api/integration/v1/remediation/recover returned HTTP ${HTTP_CODE} (expected 401/400): ${BODY}" >&2
  echo "       Check that the deployed image was built from deploy/afo-prod with remediation enabled." >&2
  exit 1
fi

if docker ps --format '{{.Names}}' | grep -qx "$PG_CONTAINER"; then
  LOOPING_401=$(docker exec "$PG_CONTAINER" psql -U "$PG_USER" -d "$PG_DB" -t -A -c "
    SELECT count(*) FROM (
      SELECT coalesce(final_account_id, account_id) AS acct
      FROM usage_logs
      WHERE created_at::timestamptz >= now() - interval '15 minutes'
        AND status = 401
        AND protocol = 'google.gemini'
      GROUP BY 1
      HAVING count(*) >= 5
    ) t;
  ")
  STALE_BANS=$(docker exec "$PG_CONTAINER" psql -U "$PG_USER" -d "$PG_DB" -t -A -c "
    SELECT count(*)
    FROM scheduler_credential_health_states h
    JOIN accounts a
      ON h.node_type IN ('account', 'claude_vm')
     AND (h.node_id = a.id OR h.node_id = a.vm_id)
    WHERE a.deleted_at IS NULL
      AND h.code IN ('account_banned', 'credential_revoked')
      AND h.updated_at::timestamptz < now() - interval '5 minutes'
      AND (a.status != 'disabled' OR a.schedulable != 0);
  ")
  echo "[INFO] gemini_401_loops_15m=${LOOPING_401} stale_unremediated_claude_bans=${STALE_BANS}"
  if (( LOOPING_401 > 0 || STALE_BANS > 0 )); then
    echo "[WARN] Detected active 401 probe loops or unremediated Class-A bans!" >&2
    exit 2
  fi
fi

echo "[OK] Remediation live verification passed."
