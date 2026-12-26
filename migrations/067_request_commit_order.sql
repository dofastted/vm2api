-- A reservation holds an advisory lock per key, then only KEY SHARE on the key
-- row. Settlement updates the same row and no longer waits for its COMMIT.
-- hold_xid marks a writer which follows that protocol. The fence below covers
-- gateways which still rely on FOR NO KEY UPDATE during a rolling upgrade.
--
-- intent_xid and intent_snapshot are causal evidence, not clocks: the snapshot
-- that armed the row must already contain the committed hold. xid order alone
-- proves nothing, and commit timestamps follow the wall clock.
ALTER TABLE request_quota_holds
    ADD COLUMN hold_xid xid8,
    ADD COLUMN intent_xid xid8,
    ADD COLUMN intent_snapshot pg_snapshot,
    ADD CONSTRAINT request_hold_commit_order CHECK (
        CASE WHEN intent_xid IS NULL AND intent_snapshot IS NULL
             -- Rows from before this migration have no hold_xid.
             THEN hold_xid IS NULL OR dispatch_intent_at IS NULL
             ELSE hold_xid IS NOT NULL AND intent_xid IS NOT NULL
              AND intent_snapshot IS NOT NULL AND dispatch_intent_at IS NOT NULL
              AND hold_xid <> intent_xid
              AND pg_visible_in_snapshot(hold_xid, intent_snapshot)
        END
    );

-- An older gateway locks the row, not the advisory key, and its INSERT snapshot
-- can predate a hold committed under KEY SHARE. Upgrade the row lock, which waits
-- for that holder, then count again. Taking the advisory lock here could deadlock:
-- new gateways take it before the row. Skipping the row is the old "quota full".
-- A logical restore has no hold_xid either, but its rows are existing debt and
-- must all come back, even for a key which is already over its limit.
-- OR REPLACE: restoring a dump from before 067 leaves these functions behind.
CREATE OR REPLACE FUNCTION fence_legacy_request_hold() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    room boolean;
BEGIN
    PERFORM 1 FROM api_keys WHERE id=NEW.api_key_id FOR UPDATE;
    SELECT COALESCE(k.quota_requests,0)<=0 OR
           (SELECT count(*) FROM request_quota_holds WHERE api_key_id=k.id)
             < k.quota_requests::numeric - COALESCE(k.quota_requests_used,0)
      INTO room FROM api_keys k WHERE k.id=NEW.api_key_id;
    IF NOT room THEN
        RETURN NULL;
    END IF;
    IF NEW.dispatch_intent_at IS NULL THEN
        NEW.hold_xid := pg_current_xact_id();
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER fence_legacy_request_hold BEFORE INSERT ON request_quota_holds
    FOR EACH ROW WHEN (NEW.hold_xid IS NULL
                       AND current_setting('vm2api.restore', true) IS DISTINCT FROM 'on')
    EXECUTE FUNCTION fence_legacy_request_hold();

-- STABLE is deliberate: record the snapshot of the arming UPDATE itself, not a
-- newer one taken inside the trigger. Both intent paths and old gateways pass here.
CREATE OR REPLACE FUNCTION record_request_intent() RETURNS trigger LANGUAGE plpgsql STABLE AS $$
BEGIN
    NEW.intent_xid := pg_current_xact_id();
    NEW.intent_snapshot := pg_current_snapshot();
    RETURN NEW;
END $$;
CREATE TRIGGER record_request_intent BEFORE UPDATE OF dispatch_intent_at ON request_quota_holds
    FOR EACH ROW WHEN (OLD.hold_xid IS NOT NULL AND OLD.dispatch_intent_at IS NULL
                       AND NEW.dispatch_intent_at IS NOT NULL)
    EXECUTE FUNCTION record_request_intent();

-- A plain UPDATE takes NO KEY UPDATE, which no longer conflicts with a
-- reservation. Wait for its KEY SHARE before counting. New reservations then
-- block on the row and read the new limit.
CREATE OR REPLACE FUNCTION guard_request_budget() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.quota_requests > 0 AND
       NEW.quota_requests IS DISTINCT FROM OLD.quota_requests AND
       COALESCE(to_jsonb(NEW)->>'key_mode','standard')='standard' THEN
        PERFORM 1 FROM api_keys WHERE id=OLD.id FOR UPDATE;
        IF (SELECT count(*) FROM request_quota_holds WHERE api_key_id=NEW.id)
              > NEW.quota_requests - COALESCE(NEW.quota_requests_used,0) THEN
            RAISE EXCEPTION 'request limit conflicts with held or consumed units' USING ERRCODE='23514';
        END IF;
    END IF;
    RETURN NEW;
END $$;
