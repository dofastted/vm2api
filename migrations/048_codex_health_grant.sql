ALTER TABLE scheduler_credential_health_states ADD COLUMN IF NOT EXISTS codex_grant TEXT;
-- Old UPSERTs replace the seven legacy columns but cannot change this snapshot.
ALTER TABLE scheduler_node_penalties ADD COLUMN IF NOT EXISTS codex_penalty JSONB;
