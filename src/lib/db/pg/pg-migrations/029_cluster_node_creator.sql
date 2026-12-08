-- Keep the creator's stable account ID and name at the time the node was added.
-- Existing nodes have no recorded creator.
ALTER TABLE cluster_nodes ADD COLUMN created_by_user_id TEXT;
ALTER TABLE cluster_nodes ADD COLUMN created_by_username TEXT;
ALTER TABLE cluster_nodes ADD COLUMN created_by_source TEXT CHECK (created_by_source IN ('session', 'master_key'));
