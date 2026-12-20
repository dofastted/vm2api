-- Writer epochs fence batches. These per-session generations must survive
-- both writer changes and physical cleanup of expired bindings.
CREATE TABLE scheduler_seat_generations (
    scope_kind TEXT NOT NULL,
    pool_id TEXT NOT NULL,
    model_family TEXT NOT NULL,
    identity_id TEXT NOT NULL,
    api_key_id TEXT NOT NULL,
    generation BIGINT NOT NULL CHECK (generation > 0),
    retired BOOLEAN NOT NULL,
    legacy_delete BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (scope_kind, pool_id, model_family, identity_id, api_key_id)
);

INSERT INTO scheduler_seat_generations (scope_kind,pool_id,model_family,identity_id,api_key_id,generation,retired)
SELECT scope_kind, pool_id, model_family, identity_id, api_key_id, GREATEST(generation, 1), FALSE
FROM scheduler_seat_bindings WHERE scope_kind = 'session' AND api_key_id <> '';
