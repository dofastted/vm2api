-- 084_usage_logs_actual_reasoning_effort — actual reasoning effort dispatched
-- upstream alongside the inbound/requested reasoning_effort.
--
-- When the gateway maps or clamps an inbound effort (e.g. Gemini ultra -> xhigh
-- or gemini-4-carbon ultra/xhigh -> high, max -> xhigh, Responses minimal -> low),
-- reasoning_effort preserves the requested level while actual_reasoning_effort
-- records the dispatched level so logs can display requested/actual (e.g. ultra/xhigh).
-- Historical rows stay NULL.
--
-- Additive nullable column, no backfill and no index.
-- Mirrors PostgreSQL migration 025_usage_logs_actual_reasoning_effort.sql.

ALTER TABLE usage_logs ADD COLUMN actual_reasoning_effort TEXT;
