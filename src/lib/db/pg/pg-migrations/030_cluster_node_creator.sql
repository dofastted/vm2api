-- Keep the creator's stable account ID and name at the time the node was added.
-- Existing nodes have no recorded creator. created_by_source is 'session' or 'master_key';
-- the server derives it from the authenticated request, so no CHECK is declared (a CHECK
-- makes ADD COLUMN non-additive for the blue/green migration guard).
ALTER TABLE cluster_nodes ADD COLUMN IF NOT EXISTS created_by_user_id TEXT;
ALTER TABLE cluster_nodes ADD COLUMN IF NOT EXISTS created_by_username TEXT;
ALTER TABLE cluster_nodes ADD COLUMN IF NOT EXISTS created_by_source TEXT;
