-- Image-only keys may bind every image-capable pool of the live scheduler snapshot
-- (built-in virtual pools included) instead of a fixed set of scheduler_pools rows.
-- Such a key stores no default pool and no api_key_pool_bindings rows.
ALTER TABLE api_keys DROP CONSTRAINT api_keys_image_policy_ck;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_image_policy_ck CHECK (
  CASE key_mode
    WHEN 'standard' THEN image_billing IS NULL
    WHEN 'image_only' THEN COALESCE((
      category = 'oauth' AND group_type = 'all'
      AND ((pool_binding_mode = 'strict_pool'
            AND NULLIF(btrim(default_pool_id), '') IS NOT NULL)
        OR (pool_binding_mode = 'all_resources' AND default_pool_id IS NULL))
      AND ((permission_tier = 'platform' AND owner_id IS NULL)
        OR (permission_tier = 'tenant' AND NULLIF(btrim(owner_id), '') IS NOT NULL))
      AND vm_pool_id IS NULL AND api_endpoint_id IS NULL
      AND allowed_vms::jsonb = '[]'::jsonb
      AND allowed_gemini_envs::jsonb = '[]'::jsonb
      AND allowed_endpoints::jsonb = '[]'::jsonb
      AND jsonb_typeof(allowed_models::jsonb) = 'array'
      AND jsonb_array_length(allowed_models::jsonb) BETWEEN 1 AND 200
      AND jsonb_typeof(image_billing) = 'object'
      AND CASE image_billing->>'mode'
        WHEN 'actual' THEN image_billing = '{"mode":"actual"}'::jsonb
        WHEN 'per_request' THEN TRUE
        WHEN 'per_image' THEN TRUE
        ELSE FALSE
      END
      AND (image_billing - ARRAY['mode','unit_price_usd','model_prices_usd']) = '{}'::jsonb
      AND (NOT (image_billing ? 'unit_price_usd') OR
           jsonb_typeof(image_billing->'unit_price_usd') = 'number')
      AND (NOT (image_billing ? 'model_prices_usd') OR
           jsonb_typeof(image_billing->'model_prices_usd') = 'object')
    ), FALSE)
    ELSE FALSE
  END
);
