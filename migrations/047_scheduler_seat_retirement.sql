-- Per-key fences are only needed within the current writer's term. Old
-- binaries using 045 also pass through this INSERT ... RETURNING gate.
CREATE TABLE scheduler_seat_writer_floor (
    singleton BOOLEAN PRIMARY KEY CHECK (singleton),
    writer_epoch BIGINT NOT NULL
);
INSERT INTO scheduler_seat_writer_floor
    SELECT TRUE, COALESCE(MAX(writer_epoch), 0) FROM scheduler_seat_revisions;

CREATE FUNCTION scheduler_fence_seat_writer() RETURNS trigger
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
DECLARE
    epoch BIGINT;
BEGIN
    -- Retain a shared lock through the binding write. A promotion must wait
    -- for accepted batches to commit, even when they touch disjoint keys.
    SELECT writer_epoch INTO epoch FROM scheduler_seat_writer_floor
        WHERE writer_epoch >= NEW.writer_epoch FOR SHARE;
    IF NOT FOUND THEN
        -- Take the exclusive row lock directly on advancement. Concurrent
        -- first batches must never upgrade two shared locks against each other.
        SELECT writer_epoch INTO STRICT epoch FROM scheduler_seat_writer_floor FOR UPDATE;
        IF NEW.writer_epoch > epoch THEN
            epoch := NEW.writer_epoch;
            UPDATE scheduler_seat_writer_floor SET writer_epoch = epoch;
            DELETE FROM scheduler_seat_revisions WHERE writer_epoch < epoch;
        END IF;
    END IF;
    IF NEW.writer_epoch < epoch THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER scheduler_seat_writer_guard BEFORE INSERT ON scheduler_seat_revisions
    FOR EACH ROW EXECUTE FUNCTION scheduler_fence_seat_writer();
