-- A fingerprint can carry both user turns and a shared client directive.
-- Keep the exact guard, other signatures and unknown legacy data intact.
UPDATE refusal_guards
SET chunk_signatures = CASE
  WHEN jsonb_typeof(chunk_signatures::jsonb) = 'array' THEN (
    SELECT jsonb_agg(entry ORDER BY pos)::text
    FROM jsonb_array_elements(chunk_signatures::jsonb) WITH ORDINALITY AS chunks(entry, pos)
    WHERE entry->>'kind' IS DISTINCT FROM 'custom_system'
  )
  -- Single-object legacy encoding and arrays with no remaining entries become NULL.
END
WHERE chunk_signatures IS NOT NULL AND CASE
  WHEN pg_input_is_valid(chunk_signatures, 'jsonb') THEN
    chunk_signatures::jsonb @> '[{"kind":"custom_system"}]'::jsonb
    OR chunk_signatures::jsonb->>'kind' = 'custom_system'
  ELSE false
END;
