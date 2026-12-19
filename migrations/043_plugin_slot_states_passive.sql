-- 043_plugin_slot_states_passive.sql
-- Additive-only PG18 migration adding passive real-time degradation observation
-- metadata and manual-recovery restriction state to `plugin_slot_states`.

ALTER TABLE plugin_slot_states
  ADD COLUMN IF NOT EXISTS detection_source TEXT;

ALTER TABLE plugin_slot_states
  ADD COLUMN IF NOT EXISTS last_signals_json TEXT;

ALTER TABLE plugin_slot_states
  ADD COLUMN IF NOT EXISTS restricted BOOLEAN NOT NULL DEFAULT FALSE;

ALTER TABLE plugin_slot_states
  ADD COLUMN IF NOT EXISTS restricted_at TEXT;

ALTER TABLE plugin_slot_states
  ADD COLUMN IF NOT EXISTS restricted_reason TEXT;

CREATE INDEX IF NOT EXISTS idx_plugin_slot_states_restricted
  ON plugin_slot_states (plugin_id, vm_id)
  WHERE restricted = TRUE;
