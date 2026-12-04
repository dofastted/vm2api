-- 081_usage_logs_scheduler_session — which conversation the scheduler bound, and why it left its account.
--
-- usage_logs.scheduler_session_id: the session id handed to the Rust scheduler, the only
--   one that identifies a conversation across account switches (docs/session-account-switch.md).
-- request_attempts.selection_notes_json: the scheduler's affinity notes for the attempt,
--   with the reason the bound account was passed over.
--
-- Additive nullable columns, no backfill and no index: readers range-scan created_at.
-- Mirrors PostgreSQL migration 022_usage_logs_scheduler_session.sql.

ALTER TABLE usage_logs ADD COLUMN scheduler_session_id TEXT;
ALTER TABLE request_attempts ADD COLUMN selection_notes_json TEXT;
