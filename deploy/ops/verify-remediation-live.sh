#!/usr/bin/env bash
# Post-deploy / on-demand verification that the account remediation module is wired
# in the live vm2api container and no account is stuck in a 401 probe loop or
# unremediated Class-A ban.
#
# Safe & read-only: sends an empty JSON body `{}` to POST /api/panel/remediation/recover
# which must return HTTP 400 (invalid_json) when the remediation handler is wired,
# rather than 404 (missing from image) or 503 (remediation_unavailable).
set -euo pipefail

API_BASE="${VM2API_API_BASE:-http://127.0.0.1:8787}"
API_KEY="${VM2API_API_KEY:-}"
PG_CONTAINER="${VM2API_PG_CONTAINER:-vm2api-postgres}"
PG_USER="${VM2API_PG_USER:-vm2api}"
PG_DB="${VM2API_PG_DB:-vm2api}"

if [[ -z "$API_KEY" ]]; then
  for c in vm2api-blue vm2api-green vm2api; do
    if docker ps --format '{{.Names}}' | grep -qx "$c"; then
      API_KEY=$(docker exec "$c" printenv VM2API_API_KEY 2>/dev/null || docker exec "$c" printenv API_KEY 2>/dev/null || true)
      [[ -n "$API_KEY" ]] && break
    fi
  done
fi

if [[ -z "$API_KEY" ]]; then
  echo "[FAIL] VM2API_API_KEY not set and could not be read from running vm2api container" >&2
  exit 1
fi

TMP_BODY=$(mktemp)
trap 'rm -f "$TMP_BODY"' EXIT

HTTP_CODE=$(curl -sS -m 5 -o "$TMP_BODY" -w '%{http_code}' \
  -X POST "${API_BASE%/}/api/panel/remediation/recover" \
  -H "Authorization: Bearer ${API_KEY}" \
  -H "Content-Type: application/json" \
  -d '{}')

BODY=$(cat "$TMP_BODY")
if [[ "$HTTP_CODE" == "400" ]]; then
  echo "[OK] /api/panel/remediation/recover is wired (HTTP 400 invalid_json on empty body)"
else
  echo "[FAIL] /api/panel/remediation/recover returned HTTP ${HTTP_CODE} (expected 400): ${BODY}" >&2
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
