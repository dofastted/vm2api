ALTER TABLE scheduler_seat_bindings
    ADD PRIMARY KEY (scope_kind, pool_id, model_family, identity_id, api_key_id);
CREATE INDEX idx_sched_seat_expires ON scheduler_seat_bindings (expires_at_ms);
CREATE INDEX idx_sched_seat_node ON scheduler_seat_bindings (node_type, node_id);

-- Deleting a binding must not remove the ordering fence for an older in-flight batch.
CREATE SEQUENCE scheduler_seat_writer_epoch;
CREATE TABLE scheduler_seat_revisions (
    binding_key JSONB PRIMARY KEY,
    writer_epoch BIGINT NOT NULL,
    batch_id BIGINT NOT NULL
);
