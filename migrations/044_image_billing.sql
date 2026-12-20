ALTER TABLE usage_logs
  ADD COLUMN image_billing_snapshot JSONB,
  ADD CONSTRAINT usage_logs_image_snapshot_ck CHECK (
    image_billing_snapshot IS NULL OR COALESCE((
      jsonb_typeof(image_billing_snapshot) = 'object'
      AND image_billing_snapshot->'v' = '1'::jsonb
      AND image_billing_snapshot->'locked' = 'true'::jsonb
      AND image_billing_snapshot->>'mode' IN ('actual','per_request','per_image')
    ), FALSE)
  ) NOT VALID;

CREATE FUNCTION protect_image_billing_snapshot() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  IF ROW(OLD.image_billing_snapshot, OLD.request_id, OLD.api_key_id,
         OLD.image_model, OLD.image_usage, OLD.image_input_tokens, OLD.image_output_tokens,
         OLD.image_cost, OLD.total_cost, OLD.actual_cost, OLD.rate_multiplier,
         OLD.input_cost, OLD.output_cost, OLD.cache_read_cost, OLD.cache_creation_cost,
         OLD.web_search_cost, OLD.advisor_cost, OLD.pricing_model, OLD.price_source,
         OLD.price_version, OLD.final_state)
     IS DISTINCT FROM
     ROW(NEW.image_billing_snapshot, NEW.request_id, NEW.api_key_id,
         NEW.image_model, NEW.image_usage, NEW.image_input_tokens, NEW.image_output_tokens,
         NEW.image_cost, NEW.total_cost, NEW.actual_cost, NEW.rate_multiplier,
         NEW.input_cost, NEW.output_cost, NEW.cache_read_cost, NEW.cache_creation_cost,
         NEW.web_search_cost, NEW.advisor_cost, NEW.pricing_model, NEW.price_source,
         NEW.price_version, NEW.final_state) THEN
    RAISE EXCEPTION 'image_billing_locked' USING ERRCODE = '23514';
  END IF;
  RETURN NEW;
END;
$$;
CREATE TRIGGER usage_logs_protect_image_billing
  BEFORE UPDATE ON usage_logs FOR EACH ROW
  WHEN (OLD.image_billing_snapshot IS NOT NULL)
  EXECUTE FUNCTION protect_image_billing_snapshot();

CREATE TABLE image_billing_holds (
  request_id TEXT PRIMARY KEY,
  api_key_id TEXT NOT NULL REFERENCES api_keys(id) ON DELETE RESTRICT,
  reserved_usd NUMERIC(20,8) NOT NULL CHECK (reserved_usd >= 0),
  deadline_at TIMESTAMPTZ NOT NULL,
  quote JSONB NOT NULL CHECK (jsonb_typeof(quote) = 'object'),
  evidence JSONB CHECK (evidence IS NULL OR jsonb_typeof(evidence) = 'object')
);
CREATE INDEX image_billing_holds_key_idx ON image_billing_holds (api_key_id);
CREATE INDEX image_billing_holds_deadline_idx ON image_billing_holds (deadline_at);

-- The write-behind billing path also lazily creates this ledger.
CREATE TABLE IF NOT EXISTS billing_applied_ops (
  op_id TEXT PRIMARY KEY,
  api_key_id TEXT NOT NULL,
  applied_at TEXT NOT NULL
);
