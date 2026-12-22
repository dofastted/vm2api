-- An empty host health state requires a pinned model test before admission.
DELETE FROM scheduler_node_penalties WHERE node_type = 'gemini_env';
DELETE FROM scheduler_credential_health_states
WHERE node_type = 'gemini_env' AND source <> 'model_test';

-- Keep the operator's schedulable flag, identity and configuration.
UPDATE settings SET value = (
    SELECT COALESCE(jsonb_object_agg(slot, CASE WHEN jsonb_typeof(pref) = 'object'
        THEN pref - 'unschedulable' - 'auto_stop' ELSE pref END), '{}'::jsonb)::text
    FROM jsonb_each(value::jsonb) AS prefs(slot, pref)
)
WHERE key = 'gemini_slot_prefs'
  AND CASE WHEN pg_input_is_valid(value, 'jsonb')
           THEN jsonb_typeof(value::jsonb) = 'object'
           ELSE false END;
