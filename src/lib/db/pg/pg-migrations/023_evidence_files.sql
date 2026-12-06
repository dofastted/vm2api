-- 023_evidence_files.sql
-- Full request bodies kept only for problem requests (upstream refusals,
-- credential revocation/auth failures) plus one rolling "last complete
-- request" snapshot per session. Bodies live as gzip files under
-- data/evidence/; this table stores only metadata, hashes and pin state.
-- Rows pinned by an account event (pinned_until in the future) are never
-- removed by ordinary retention cleanup.
-- Mirrors SQLite migration 082_evidence_files.sql.

CREATE TABLE IF NOT EXISTS evidence_files (
  evidence_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  request_id TEXT NOT NULL,
  account_id TEXT,
  vm_id TEXT,
  session_key TEXT,
  status INTEGER,
  error_code TEXT,
  error_class TEXT,
  path TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  bytes BIGINT NOT NULL DEFAULT 0,
  raw_bytes BIGINT NOT NULL DEFAULT 0,
  hold INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  pinned_until TEXT,
  pinned_at TEXT,
  pin_reason TEXT,
  unpinned_at TEXT,
  unpinned_by TEXT
);

CREATE INDEX IF NOT EXISTS idx_evidence_files_account_created
  ON evidence_files (account_id, created_at);
CREATE INDEX IF NOT EXISTS idx_evidence_files_vm_created
  ON evidence_files (vm_id, created_at);
CREATE INDEX IF NOT EXISTS idx_evidence_files_session_kind
  ON evidence_files (session_key, kind);
CREATE INDEX IF NOT EXISTS idx_evidence_files_request
  ON evidence_files (request_id);
CREATE INDEX IF NOT EXISTS idx_evidence_files_pinned_until
  ON evidence_files (pinned_until);

ALTER TABLE refusal_evidence_logs ADD COLUMN IF NOT EXISTS evidence_json TEXT;
