-- 036_api_keys_device_id_trust.sql
-- Per-key trust boundary for the inbound client device id used by refusal
-- device bans. 'trusted' (default) keeps today's behavior. 'untrusted' marks a
-- relay key (many end users forwarded through one key, sharing one device id):
-- risk identity then drops device_id/machine_id, so device bans are neither
-- written nor matched for that key, while session bans and refusal fingerprints
-- keep working. Additive only (blue-green safe).

ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS device_id_trust TEXT NOT NULL DEFAULT 'trusted';
