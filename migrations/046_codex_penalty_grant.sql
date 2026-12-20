-- Keep the existing conflict key and seven-column writes valid during rollout.
ALTER TABLE scheduler_node_penalties ADD COLUMN IF NOT EXISTS codex_grant TEXT;
