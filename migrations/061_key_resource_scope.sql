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
      AND category = 'oauth' AND group_type = 'all'
      AND vm_pool_id IS NULL AND api_endpoint_id IS NULL
      AND allowed_vms::jsonb = '[]'::jsonb
      AND allowed_endpoints::jsonb = '[]'::jsonb
      AND allowed_gemini_envs::jsonb = '[]'::jsonb
      AND ((pool_binding_mode = 'strict_pool' AND key_hash LIKE 'scope:%'
            AND key = 'hmac:' || substr(key_hash, 7))
        OR (access_mode = 'all' AND pool_binding_mode = 'legacy_scope'
            AND default_pool_id IS NULL AND key_hash NOT LIKE 'scope:%'
            AND key = 'hmac:' || key_hash))
    ), FALSE)
  );

-- Legacy JEV may select any member of risk_audit_policy.downgrade_pool.
-- An unbound OAuth key is equivalent only while that route has no channels.
CREATE FUNCTION key_scope_downgrade_pool() RETURNS TEXT LANGUAGE sql STABLE AS $$
  SELECT btrim(value::jsonb ->> 'downgrade_pool', E' \t\n\r') FROM settings
  WHERE key = 'risk_audit_policy' AND value IS JSON OBJECT
$$;

CREATE FUNCTION key_scope_legacy_safe() RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
  SELECT NOT EXISTS (SELECT 1 FROM scheduler_pool_members
    WHERE pool_id = key_scope_downgrade_pool() AND node_type = 'api_endpoint' AND enabled <> 0)
$$;

-- Derive both legacy lookup fields under the key lock, including rotation by
-- a previous panel version. Never publish an intermediate unbound policy.
CREATE FUNCTION sync_key_scope_lookup() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  digest TEXT := regexp_replace(NEW.key_hash, '^scope:', '');
BEGIN
  -- A policy change may be waiting for this key's row lock. Avoid lock inversion.
  IF NEW.access_mode = 'all' AND NOT pg_try_advisory_xact_lock_shared(hashtext(current_schema()), hashtext('key_scope_jev')) THEN
    RAISE EXCEPTION 'Concurrent downgrade policy change' USING ERRCODE = '40001';
  END IF;
  IF NEW.access_mode = 'all' AND key_scope_legacy_safe() AND NOT EXISTS (
    SELECT 1 FROM api_key_pool_bindings WHERE api_key_id = NEW.id
  ) THEN
    NEW.pool_binding_mode := 'legacy_scope';
    NEW.default_pool_id := NULL;
    NEW.key_hash := digest;
  ELSE
    NEW.pool_binding_mode := 'strict_pool';
    NEW.key_hash := 'scope:' || digest;
  END IF;
  RETURN NEW;
END $$;

CREATE TRIGGER key_scope_lookup BEFORE INSERT OR UPDATE OF key_hash, access_mode, pool_binding_mode, default_pool_id
  ON api_keys FOR EACH ROW WHEN (NEW.access_mode IS NOT NULL)
  EXECUTE FUNCTION sync_key_scope_lookup();

-- Pool edits and forced deletion can bypass the key editor. Re-evaluate
-- lookup eligibility even when the affected pool was not the default.
CREATE FUNCTION sync_bound_key_scope() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  UPDATE api_keys k SET default_pool_id = (
    SELECT pool_id FROM api_key_pool_bindings WHERE api_key_id = k.id AND is_default = 1
  ) WHERE k.id IN (NEW.api_key_id, OLD.api_key_id) AND k.access_mode IS NOT NULL;
  RETURN NULL;
END $$;

CREATE TRIGGER bound_key_scope AFTER INSERT OR UPDATE OF api_key_id OR DELETE ON api_key_pool_bindings
  FOR EACH ROW EXECUTE FUNCTION sync_bound_key_scope();

-- A policy change can affect rollback eligibility without editing any key.
-- Serialize it with concurrent key creation, and touch only changing lookups.
CREATE FUNCTION refresh_key_scope_rollback() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
  safe BOOLEAN;
  target TEXT;
BEGIN
  IF TG_TABLE_NAME = 'settings' THEN
    IF COALESCE(NEW.key, OLD.key) <> 'risk_audit_policy' THEN RETURN NULL; END IF;
  ELSIF NEW.node_type IS DISTINCT FROM 'api_endpoint' AND OLD.node_type IS DISTINCT FROM 'api_endpoint' THEN
    RETURN NULL;
  END IF;
  PERFORM pg_advisory_xact_lock(hashtext(current_schema()), hashtext('key_scope_jev'));
  IF TG_TABLE_NAME = 'scheduler_pool_members' THEN
    target := key_scope_downgrade_pool();
    IF target IS NULL OR (target IS DISTINCT FROM NEW.pool_id AND target IS DISTINCT FROM OLD.pool_id) THEN
      RETURN NULL;
    END IF;
  END IF;
  safe := key_scope_legacy_safe();
  UPDATE api_keys k SET key_hash = key_hash
    WHERE access_mode = 'all' AND (pool_binding_mode = 'legacy_scope') <> safe
      AND NOT EXISTS (SELECT 1 FROM api_key_pool_bindings b WHERE b.api_key_id = k.id);
  IF FOUND THEN
    PERFORM pg_notify('vm2api_cache_invalidate', '{"prefixes":["apikey:"],"bypass_all_l2":true}');
  END IF;
  RETURN NULL;
END $$;

CREATE TRIGGER key_scope_jev_policy AFTER INSERT OR UPDATE OF value OR DELETE ON settings
  FOR EACH ROW EXECUTE FUNCTION refresh_key_scope_rollback();
CREATE TRIGGER key_scope_jev_member AFTER INSERT OR UPDATE OF pool_id, node_type, enabled OR DELETE ON scheduler_pool_members
  FOR EACH ROW EXECUTE FUNCTION refresh_key_scope_rollback();
