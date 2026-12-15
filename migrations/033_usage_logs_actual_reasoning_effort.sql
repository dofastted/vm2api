-- 033_usage_logs_actual_reasoning_effort.sql
-- Reasoning effort actually sent upstream after alias mapping and per-model clamping
-- (e.g. requested `ultra` -> actual `xhigh`); `reasoning_effort` keeps the requested value.
-- Nullable with no default, so historical rows stay NULL.

ALTER TABLE usage_logs ADD COLUMN IF NOT EXISTS actual_reasoning_effort TEXT;
