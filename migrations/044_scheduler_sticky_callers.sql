ALTER TABLE scheduler_seat_bindings
    ADD PRIMARY KEY (scope_kind, pool_id, model_family, identity_id, api_key_id);
CREATE INDEX idx_sched_seat_expires ON scheduler_seat_bindings (expires_at_ms);
CREATE INDEX idx_sched_seat_node ON scheduler_seat_bindings (node_type, node_id);
