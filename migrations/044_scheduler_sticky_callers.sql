ALTER TABLE scheduler_sticky_bindings
    DROP CONSTRAINT scheduler_sticky_bindings_pkey,
    ADD PRIMARY KEY (scope_kind, pool_id, model_family, identity_id, api_key_id);
