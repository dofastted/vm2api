-- Existing holds have unknown dispatch history. They must never be aged out.
ALTER TABLE request_quota_holds
    ADD COLUMN owner_id text,
    ADD COLUMN prepare_until timestamptz,
    ADD COLUMN scheduler_request_id text,
    ADD COLUMN dispatch_intent_at timestamptz,
    ADD COLUMN terminal_delta text,
    ADD COLUMN recover_after timestamptz,
    ADD CONSTRAINT request_hold_recovery_shape CHECK (
        (terminal_delta IS NULL) = (recover_after IS NULL)
        AND (prepare_until IS NULL OR
            (owner_id IS NOT NULL AND dispatch_intent_at IS NULL AND terminal_delta IS NULL))
    );
CREATE INDEX request_hold_prepared ON request_quota_holds(prepare_until) WHERE prepare_until IS NOT NULL;
CREATE INDEX request_hold_pending ON request_quota_holds(recover_after) WHERE recover_after IS NOT NULL;

-- A previously admitted operation can still be billed after a limit change.
-- Key updates and new reservations serialize on the same api_keys row.
-- Legacy gateways record incurred usage without reservations, so rejecting it would roll back the entire billing batch.
CREATE FUNCTION guard_request_budget() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.quota_requests > 0 AND
       NEW.quota_requests IS DISTINCT FROM OLD.quota_requests AND
       COALESCE(to_jsonb(NEW)->>'key_mode','standard')='standard' AND
       (SELECT count(*) FROM request_quota_holds WHERE api_key_id=NEW.id)
          > NEW.quota_requests - COALESCE(NEW.quota_requests_used,0) THEN
        RAISE EXCEPTION 'request limit conflicts with held or consumed units' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER guard_request_budget BEFORE UPDATE OF quota_requests ON api_keys
    FOR EACH ROW EXECUTE FUNCTION guard_request_budget();

-- Only explicit release instructions go here. No sweep of live Redis owners.
CREATE TABLE execution_release_retries (
    board text NOT NULL,
    epoch text NOT NULL,
    owner_id text NOT NULL,
    node_id text NOT NULL,
    retry_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (board,epoch,owner_id)
);
CREATE INDEX execution_release_pending ON execution_release_retries(board,epoch,retry_at);
