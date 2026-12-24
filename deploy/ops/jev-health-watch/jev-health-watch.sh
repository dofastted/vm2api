#!/usr/bin/env bash
set -euo pipefail

LOG_FILE="/opt/vm2api/data/jev-health-watch.log"
STATE_FILE="/opt/vm2api/data/jev-health-watch.last_alert"
ENV_FILE="/opt/vm2api/config/jev-alert.env"
COOLDOWN_SEC=900

if [[ -f "$ENV_FILE" ]]; then
  # shellcheck disable=SC1090
  source "$ENV_FILE"
fi

ROW=$(docker exec vm2api-postgres psql -U vm2api -d vm2api -t -A -F "|" -c "
SELECT
  count(*) FILTER (WHERE provider <> 'deepseek_fallback') AS total,
  count(*) FILTER (WHERE provider <> 'deepseek_fallback' AND http_status IN (401, 402)) AS err_auth,
  count(*) FILTER (WHERE provider <> 'deepseek_fallback' AND http_status = 429) AS err_429,
  count(*) FILTER (WHERE provider <> 'deepseek_fallback' AND (outcome ILIKE '%timeout%' OR http_status IS NULL OR http_status = 0)) AS err_timeout,
  count(*) FILTER (WHERE provider <> 'deepseek_fallback' AND http_status IS DISTINCT FROM 200) AS err_non200,
  coalesce(round((percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) FILTER (WHERE provider <> 'deepseek_fallback'))::numeric, 1), 0) AS p95_ms,
  count(*) FILTER (WHERE provider = 'deepseek_fallback') AS fb_total,
  count(*) FILTER (WHERE provider = 'deepseek_fallback' AND outcome = 'success') AS fb_ok
FROM jev_usage_events
WHERE created_at::timestamptz >= now() - interval '5 minutes';
")

IFS="|" read -r TOTAL ERR_AUTH ERR_429 ERR_TIMEOUT ERR_NON200 P95_MS FB_TOTAL FB_OK <<< "$ROW"
NOW_ISO=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
LEVEL="OK"
REASONS=()

if (( ERR_AUTH > 0 )); then
  LEVEL="CRITICAL"
  REASONS+=("401/402=${ERR_AUTH} (TypeSafe余额不足或Key失效, 已启用fallback=${FB_OK}/${FB_TOTAL})")
fi

if (( FB_TOTAL > 0 )); then
  [[ "$LEVEL" != "CRITICAL" ]] && LEVEL="WARNING"
  REASONS+=("已触发DeepSeek备份降级=${FB_OK}/${FB_TOTAL}")
fi

if (( TOTAL >= 5 )); then
  FAIL_RATE_X100=$(( ERR_NON200 * 10000 / TOTAL ))
  if (( FAIL_RATE_X100 > 200 )); then
    [[ "$LEVEL" != "CRITICAL" ]] && LEVEL="WARNING"
    REASONS+=("非200失败率=$((FAIL_RATE_X100/100)).$((FAIL_RATE_X100%100))% (429=${ERR_429}, timeout=${ERR_TIMEOUT}, total=${TOTAL})")
  fi
fi

P95_INT=${P95_MS%.*}
if (( P95_INT > 1000 )); then
  [[ "$LEVEL" != "CRITICAL" ]] && LEVEL="WARNING"
  REASONS+=("P95延迟=${P95_MS}ms (>1000ms)")
fi

MSG="[${NOW_ISO}] level=${LEVEL} total_5m=${TOTAL} err_401_402=${ERR_AUTH} err_429=${ERR_429} err_timeout=${ERR_TIMEOUT} p95_ms=${P95_MS} fb_5m=${FB_OK}/${FB_TOTAL}"
if (( ${#REASONS[@]} > 0 )); then
  MSG="${MSG} reasons=\"$(IFS="; "; echo "${REASONS[*]}")\""
fi

echo "$MSG" >> "$LOG_FILE"
# 保留最近 2000 行
if [[ $(wc -l < "$LOG_FILE") -gt 2500 ]]; then
  tail -n 2000 "$LOG_FILE" > "${LOG_FILE}.tmp" && mv "${LOG_FILE}.tmp" "$LOG_FILE"
fi

if [[ "$LEVEL" != "OK" ]]; then
  logger -t vm2api-jev-watch -p user.err "$MSG"
  NOW_EPOCH=$(date +%s)
  LAST_EPOCH=0
  [[ -f "$STATE_FILE" ]] && LAST_EPOCH=$(cat "$STATE_FILE" 2>/dev/null || echo 0)
  if (( NOW_EPOCH - LAST_EPOCH >= COOLDOWN_SEC )); then
    echo "$NOW_EPOCH" > "$STATE_FILE"
    if [[ -n "${ALERT_WEBHOOK_URL:-}" ]]; then
      TEXT="🚨 [vm2api JEV ${LEVEL}] ${MSG}"
      PAYLOAD=$(python3 -c "import json,sys; t=sys.argv[1]; print(json.dumps({\"msg_type\":\"text\",\"content\":{\"text\":t},\"text\":t}, ensure_ascii=False))" "$TEXT")
      curl -fsS -m 5 -H "Content-Type: application/json" -d "$PAYLOAD" "$ALERT_WEBHOOK_URL" >/dev/null 2>&1 || true
    fi
  fi
fi
