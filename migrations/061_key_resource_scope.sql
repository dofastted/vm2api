-- An older gateway looks up the bare HMAC. Keep the unique hmac:<digest>
-- marker in key so a legacy writer cannot register the same secret again.
ALTER TABLE api_keys
  ADD COLUMN access_mode TEXT,
  ADD COLUMN platforms JSONB,
  ADD CONSTRAINT api_keys_scope_ck CHECK (
    (access_mode IS NULL AND platforms IS NULL) OR COALESCE((
      key_mode = 'standard' AND access_mode IN ('all', 'scoped')
      AND jsonb_typeof(platforms) = 'array'
      AND platforms <@ '["anthropic", "openai", "google"]'::jsonb
      AND (access_mode <> 'all' OR platforms = '[]'::jsonb)
      AND key_hash LIKE 'scope:%' AND key = 'hmac:' || substr(key_hash, 7)
    ), FALSE)
  );
