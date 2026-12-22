-- Session provenance outlives the scheduler's expiring / movable seat.
-- Keys are scoped digests, never raw prompts, user identifiers or credentials.
CREATE TABLE claude_session_trust (
    session_digest TEXT PRIMARY KEY,
    last_success_at TIMESTAMPTZ NOT NULL DEFAULT statement_timestamp()
);
CREATE INDEX claude_session_trust_last_success ON claude_session_trust (last_success_at);

ALTER TABLE scheduler_pools ADD COLUMN reject_foreign_session TEXT
    CHECK (reject_foreign_session IN ('off', 'observe', 'enforce'));
