-- Durable Codex lifecycle accounting. Drain/stop ALL gateways before this migration.
-- Retained logs establish an identity/owner/time-scoped lower bound once; reads never
-- rescan logs. Audit originals before moving counters, retain unassignable residuals.
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS usage_source TEXT;
ALTER TABLE credential_lifecycles ADD COLUMN IF NOT EXISTS accounting_successor_id TEXT;
-- Small durable deduplication keys, intentionally independent of usage-log retention.
CREATE TABLE IF NOT EXISTS codex_lifecycle_accounted_events (event_id TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS credential_lifecycle_repair_audit (
  lifecycle_id TEXT PRIMARY KEY,
  before_row JSONB NOT NULL,
  repaired_at TEXT NOT NULL,
  reason TEXT NOT NULL
);

CREATE OR REPLACE FUNCTION vm2_codex_usage_columns() RETURNS TEXT[]
LANGUAGE sql IMMUTABLE AS $$ SELECT ARRAY['requests','success_requests','error_requests','status_429_count','status_401_count','status_403_count','status_5xx_count','status_529_count','attempt_errors','input_tokens','output_tokens','cache_read_tokens','cache_creation_tokens','total_cost','actual_cost','duration_ms_sum','ttft_ms_sum','ttft_count']::text[] $$;

CREATE OR REPLACE FUNCTION vm2_lifecycle_lock(p_slot TEXT) RETURNS VOID
LANGUAGE sql AS $$ SELECT pg_advisory_xact_lock(hashtextextended('vm2:lifecycle:' || p_slot, 0)) $$;

CREATE OR REPLACE FUNCTION vm2_audit_lifecycle(p_row credential_lifecycles, p_reason TEXT)
RETURNS VOID LANGUAGE sql AS $$
  INSERT INTO credential_lifecycle_repair_audit(lifecycle_id,before_row,repaired_at,reason)
  VALUES(p_row.lifecycle_id,to_jsonb(p_row),to_char(clock_timestamp() AT TIME ZONE 'UTC',
    'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),p_reason) ON CONFLICT DO NOTHING
$$;

-- Follow only explicit same-identity consolidations (never a slot/account switch).
CREATE OR REPLACE FUNCTION vm2_canonical_lifecycle(p_id TEXT) RETURNS TEXT
LANGUAGE sql STABLE AS $$
  WITH RECURSIVE chain AS (
    SELECT lifecycle_id,accounting_successor_id,ARRAY[lifecycle_id] AS visited
      FROM credential_lifecycles WHERE lifecycle_id=p_id
    UNION ALL
    SELECT n.lifecycle_id,n.accounting_successor_id,c.visited||n.lifecycle_id
      FROM chain c JOIN credential_lifecycles n ON n.lifecycle_id=c.accounting_successor_id
      WHERE NOT n.lifecycle_id=ANY(c.visited)
  ) SELECT lifecycle_id FROM chain ORDER BY cardinality(visited) DESC LIMIT 1
$$;

-- One-time reconciliation; do not infer account identity from an organization/slot total.
DO $$
DECLARE cur credential_lifecycles; donor credential_lifecycles; desired JSONB;
  field TEXT; difference NUMERIC; taken NUMERIC; current_value JSONB;
  first_at TEXT; last_at TEXT; changed BOOLEAN;
BEGIN
  FOR cur IN SELECT DISTINCT ON (c.slot_id) c.* FROM credential_lifecycles c
    WHERE c.provider='openai' AND c.status='active'
    ORDER BY c.slot_id,c.loaded_at DESC,c.created_at DESC,c.lifecycle_id DESC
  LOOP
    -- These are additive writer buckets, not read projections. Consolidate only
    -- exact identities/owners with no intervening account generation. No logs needed.
    FOR donor IN SELECT * FROM credential_lifecycles prior_row
      WHERE prior_row.provider='openai' AND prior_row.slot_id=cur.slot_id AND prior_row.status='active'
        AND prior_row.lifecycle_id<>cur.lifecycle_id AND prior_row.credential_key=cur.credential_key
        AND prior_row.owner_user_id IS NOT DISTINCT FROM cur.owner_user_id
        AND cur.credential_key<>'openai:slot:'||cur.slot_id
        AND NOT EXISTS(SELECT FROM credential_lifecycles middle
          WHERE middle.provider='openai' AND middle.slot_id=cur.slot_id
            AND middle.created_at>prior_row.created_at AND middle.created_at<cur.created_at
            AND (middle.credential_key<>cur.credential_key
              OR middle.owner_user_id IS DISTINCT FROM cur.owner_user_id))
    LOOP
      PERFORM vm2_audit_lifecycle(cur,'same_identity_consolidation');
      PERFORM vm2_audit_lifecycle(donor,'same_identity_consolidation');
      FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
        EXECUTE format('UPDATE credential_lifecycles SET %I=%I+$1 WHERE lifecycle_id=$2',field,field)
          USING (to_jsonb(donor)->>field)::numeric,cur.lifecycle_id;
        EXECUTE format('UPDATE credential_lifecycles SET %I=0 WHERE lifecycle_id=$1',field)
          USING donor.lifecycle_id;
      END LOOP;
      UPDATE credential_lifecycles SET loaded_at=LEAST(loaded_at,donor.loaded_at),
        first_used_at=LEAST(first_used_at,donor.first_used_at),
        last_used_at=GREATEST(last_used_at,donor.last_used_at)
        WHERE lifecycle_id=cur.lifecycle_id;
      UPDATE credential_lifecycles SET status='migrated',ended_at=cur.created_at,
        active_since=NULL,end_reason='same_credential_reimported',accounting_successor_id=cur.lifecycle_id
        WHERE lifecycle_id=donor.lifecycle_id;
      SELECT * INTO cur FROM credential_lifecycles WHERE lifecycle_id=cur.lifecycle_id;
    END LOOP;
    IF NOT EXISTS (SELECT FROM credential_lifecycles prior_row
      WHERE prior_row.slot_id=cur.slot_id AND prior_row.provider=cur.provider
        AND prior_row.lifecycle_id<>cur.lifecycle_id AND prior_row.status='active'
        AND prior_row.owner_user_id IS NOT DISTINCT FROM cur.owner_user_id
        AND prior_row.load_source IN ('traffic_auto_open','backfill')
        AND prior_row.loaded_at<=cur.loaded_at AND prior_row.last_used_at>=cur.loaded_at
        AND prior_row.credential_key IN (cur.credential_key,'openai:slot:'||cur.slot_id))
    THEN CONTINUE; END IF;
    SELECT jsonb_build_object('requests',COUNT(*),
      'success_requests',COUNT(*) FILTER(WHERE u.status>=200 AND u.status<300 AND COALESCE(BTRIM(u.error_code),'')=''),
      'error_requests',COUNT(*) FILTER(WHERE NOT(COALESCE(u.status,0)>=200 AND COALESCE(u.status,0)<300 AND COALESCE(BTRIM(u.error_code),'')='')),
      'status_429_count',COUNT(*) FILTER(WHERE COALESCE(NULLIF(u.upstream_status,0),u.status)=429),
      'status_401_count',COUNT(*) FILTER(WHERE COALESCE(NULLIF(u.upstream_status,0),u.status)=401),
      'status_403_count',COUNT(*) FILTER(WHERE COALESCE(NULLIF(u.upstream_status,0),u.status)=403),
      'status_5xx_count',COUNT(*) FILTER(WHERE COALESCE(NULLIF(u.upstream_status,0),u.status) BETWEEN 500 AND 599),
      'status_529_count',COUNT(*) FILTER(WHERE COALESCE(NULLIF(u.upstream_status,0),u.status)=529),
      'attempt_errors',0,
      'input_tokens',COALESCE(SUM(u.input_tokens),0),
      'output_tokens',COALESCE(SUM(u.output_tokens),0),
      'cache_read_tokens',COALESCE(SUM(u.cache_read_tokens),0),
      'cache_creation_tokens',COALESCE(SUM(u.cache_creation_tokens),0),
      'total_cost',COALESCE(SUM(u.total_cost),0),
      'actual_cost',COALESCE(SUM(u.actual_cost),0),
      'duration_ms_sum',COALESCE(SUM(u.duration_ms),0),
      'ttft_ms_sum',COALESCE(SUM(u.first_token_ms) FILTER(WHERE u.first_token_ms>=0),0),
      'ttft_count',COUNT(*) FILTER(WHERE u.first_token_ms>=0)),MIN(u.created_at),MAX(u.created_at)
      INTO desired,first_at,last_at FROM usage_logs u
      WHERE u.vm_id=cur.slot_id AND u.created_at>=cur.loaded_at AND u.created_at::timestamptz-make_interval(secs=>GREATEST(COALESCE(u.duration_ms,0),0)/1000.0)>=cur.loaded_at::timestamptz
        AND (cur.ended_at IS NULL OR u.created_at::timestamptz-make_interval(secs=>GREATEST(COALESCE(u.duration_ms,0),0)/1000.0)<cur.ended_at::timestamptz)
        AND u.vm_owner_user_id IS NOT DISTINCT FROM cur.owner_user_id
        AND COALESCE(NULLIF(u.usage_account_id,''),
          'openai:'||COALESCE(NULLIF(u.final_account_id,''),u.account_id))=cur.credential_key;
    current_value := to_jsonb(cur);
    FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
      desired := jsonb_set(desired,ARRAY[field],to_jsonb(GREATEST(
        COALESCE((desired->>field)::numeric,0),COALESCE((current_value->>field)::numeric,0))));
    END LOOP;
    desired := jsonb_set(desired,'{requests}',to_jsonb(GREATEST((desired->>'requests')::numeric,
      (desired->>'success_requests')::numeric+(desired->>'error_requests')::numeric)));
    changed:=FALSE;
    FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
      changed:=changed OR (desired->>field)::numeric>(current_value->>field)::numeric;
    END LOOP;
    IF NOT changed THEN CONTINUE; END IF;
    PERFORM vm2_audit_lifecycle(cur,'retained_log_reconciliation');
    FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
      difference := (desired->>field)::numeric-(current_value->>field)::numeric;
      IF difference<=0 THEN CONTINUE; END IF;
      -- Transfer, do not add the recovered amount a second time to lifecycle summaries.
      FOR donor IN SELECT * FROM credential_lifecycles prior_row
        WHERE prior_row.slot_id=cur.slot_id AND prior_row.provider=cur.provider AND prior_row.status='active'
          AND prior_row.lifecycle_id<>cur.lifecycle_id
          AND prior_row.owner_user_id IS NOT DISTINCT FROM cur.owner_user_id
          AND prior_row.load_source IN ('traffic_auto_open','backfill')
          AND prior_row.loaded_at<=cur.loaded_at AND prior_row.last_used_at>=cur.loaded_at
          AND prior_row.credential_key IN (cur.credential_key,'openai:slot:'||cur.slot_id)
        ORDER BY prior_row.loaded_at DESC,prior_row.lifecycle_id
      LOOP
        taken := LEAST(difference,COALESCE((to_jsonb(donor)->>field)::numeric,0));
        IF taken>0 THEN
          PERFORM vm2_audit_lifecycle(donor,'retained_log_transfer');
          EXECUTE format('UPDATE credential_lifecycles SET %I=%I-$1 WHERE lifecycle_id=$2',field,field)
            USING taken,donor.lifecycle_id;
          difference := difference-taken;
        END IF;
        EXIT WHEN difference<=0;
      END LOOP;
      EXECUTE format('UPDATE credential_lifecycles SET %I=$1,usage_source=''retained_logs'' WHERE lifecycle_id=$2',field)
        USING (desired->>field)::numeric,cur.lifecycle_id;
    END LOOP;
    UPDATE credential_lifecycles SET first_used_at=LEAST(first_used_at,first_at),
      last_used_at=GREATEST(last_used_at,last_at) WHERE lifecycle_id=cur.lifecycle_id;
  END LOOP;
  -- Preserve every original row/event. Older active rows become historical, never deleted.
  FOR cur IN SELECT DISTINCT ON (slot_id) * FROM credential_lifecycles
    WHERE provider='openai' AND status='active'
    ORDER BY slot_id,loaded_at DESC,created_at DESC,lifecycle_id DESC
  LOOP
    FOR donor IN SELECT * FROM credential_lifecycles
      WHERE provider='openai' AND slot_id=cur.slot_id AND status='active'
        AND lifecycle_id<>cur.lifecycle_id
    LOOP
      PERFORM vm2_audit_lifecycle(donor,'duplicate_active_closed');
      UPDATE credential_lifecycles SET status='migrated',ended_at=cur.loaded_at,
        active_since=NULL,end_reason='duplicate_active_reconciled' WHERE lifecycle_id=donor.lifecycle_id;
    END LOOP;
  END LOOP;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS idx_codex_one_active_lifecycle
  ON credential_lifecycles(slot_id) WHERE provider='openai' AND status='active';

-- All structural and request writers share a transaction-scoped slot lock.
-- Reimporting the same identity retains its cumulative counters; stale write-behind
-- snapshots cannot resurrect a superseded lifecycle after another gateway swaps it.
CREATE OR REPLACE FUNCTION vm2_codex_lifecycle_structure() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
DECLARE previous credential_lifecycles; persisted credential_lifecycles; orphan credential_lifecycles;
  field TEXT; merged JSONB; canonical_id TEXT;
BEGIN
  IF NEW.provider<>'openai' THEN RETURN NEW; END IF;
  PERFORM vm2_lifecycle_lock(NEW.slot_id);
  SELECT * INTO persisted FROM credential_lifecycles WHERE lifecycle_id=NEW.lifecycle_id;
  IF FOUND THEN
    IF persisted.accounting_successor_id IS NOT NULL THEN
      canonical_id:=vm2_canonical_lifecycle(persisted.lifecycle_id);
      -- A still-current generation may receive a terminal event from an older
      -- tracker for this very same identity; never terminate a switched account.
      IF NEW.status<>'active' AND NEW.updated_at>=persisted.updated_at THEN
        UPDATE credential_lifecycles SET status=NEW.status,ended_at=NEW.ended_at,
          end_reason=NEW.end_reason,active_since=NULL,updated_at=NEW.updated_at
        WHERE lifecycle_id=canonical_id AND status='active' AND created_at<=NEW.updated_at;
      END IF;
      NEW.status:=persisted.status; NEW.ended_at:=persisted.ended_at;
      NEW.end_reason:=persisted.end_reason; NEW.loaded_at:=persisted.loaded_at;
      NEW.active_since:=NULL;
      RETURN NEW;
    END IF;
    IF persisted.status<>'active' AND NEW.status='active' THEN
      NEW.status:=persisted.status; NEW.ended_at:=persisted.ended_at;
      NEW.end_reason:=persisted.end_reason; NEW.active_since:=NULL;
    END IF;
    NEW.loaded_at:=persisted.loaded_at;
    RETURN NEW;
  END IF;
  IF NEW.status<>'active' THEN RETURN NEW; END IF;
  SELECT * INTO previous FROM credential_lifecycles
    WHERE slot_id=NEW.slot_id AND provider='openai' AND status='active' FOR UPDATE;
  IF previous.lifecycle_id IS NOT NULL THEN
    IF (previous.created_at,previous.lifecycle_id)>(NEW.created_at,NEW.lifecycle_id) THEN
      NEW.status:='swapped'; NEW.ended_at:=previous.loaded_at; NEW.active_since:=NULL;
      NEW.end_reason:='superseded_import'; RETURN NEW;
    END IF;
    PERFORM vm2_audit_lifecycle(previous,'credential_transition');
    IF previous.credential_key=NEW.credential_key
       AND previous.owner_user_id IS NOT DISTINCT FROM NEW.owner_user_id THEN
      merged:=to_jsonb(NEW);
      FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
        merged:=jsonb_set(merged,ARRAY[field],to_jsonb(
          COALESCE((merged->>field)::numeric,0)+COALESCE((to_jsonb(previous)->>field)::numeric,0)));
      END LOOP;
      NEW:=jsonb_populate_record(NEW,merged);
      NEW.loaded_at:=LEAST(NEW.loaded_at,previous.loaded_at);
      NEW.first_used_at:=LEAST(NEW.first_used_at,previous.first_used_at);
      NEW.last_used_at:=GREATEST(NEW.last_used_at,previous.last_used_at);
      NEW.usage_source:=COALESCE(previous.usage_source,NEW.usage_source);
      FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
        EXECUTE format('UPDATE credential_lifecycles SET %I=0 WHERE lifecycle_id=$1',field)
          USING previous.lifecycle_id;
      END LOOP;
    END IF;
  END IF;
  -- Traffic can finish before the importing tracker's write-behind flush. Adopt
  -- only exact-identity orphan buckets with no intervening account generation.
  FOR orphan IN SELECT * FROM credential_lifecycles prior_row
    WHERE prior_row.provider='openai' AND prior_row.slot_id=NEW.slot_id AND prior_row.status='migrated'
      AND prior_row.end_reason='late_or_unattributed_usage' AND prior_row.accounting_successor_id IS NULL
      AND prior_row.credential_key=NEW.credential_key
      AND prior_row.owner_user_id IS NOT DISTINCT FROM NEW.owner_user_id AND prior_row.created_at<=NEW.created_at
      AND NOT EXISTS(SELECT FROM credential_lifecycles middle
        WHERE middle.provider='openai' AND middle.slot_id=NEW.slot_id
          AND middle.created_at>prior_row.created_at AND middle.created_at<NEW.created_at
          AND (middle.credential_key<>NEW.credential_key OR middle.owner_user_id IS DISTINCT FROM NEW.owner_user_id))
  LOOP
    PERFORM vm2_audit_lifecycle(orphan,'pre_import_traffic_adopted');
    merged:=to_jsonb(NEW);
    FOREACH field IN ARRAY vm2_codex_usage_columns() LOOP
      merged:=jsonb_set(merged,ARRAY[field],to_jsonb(
        COALESCE((merged->>field)::numeric,0)+COALESCE((to_jsonb(orphan)->>field)::numeric,0)));
      EXECUTE format('UPDATE credential_lifecycles SET %I=0 WHERE lifecycle_id=$1',field)
        USING orphan.lifecycle_id;
    END LOOP;
    NEW:=jsonb_populate_record(NEW,merged);
    NEW.loaded_at:=LEAST(NEW.loaded_at,orphan.loaded_at);
    NEW.first_used_at:=LEAST(NEW.first_used_at,orphan.first_used_at);
    NEW.last_used_at:=GREATEST(NEW.last_used_at,orphan.last_used_at);
    UPDATE credential_lifecycles SET accounting_successor_id=NEW.lifecycle_id,
      end_reason='same_credential_reimported',ended_at=NEW.created_at
      WHERE lifecycle_id=orphan.lifecycle_id;
  END LOOP;
  UPDATE credential_lifecycles SET status='swapped',ended_at=NEW.created_at,
    active_since=NULL,end_reason=CASE WHEN previous.credential_key=NEW.credential_key
      AND previous.owner_user_id IS NOT DISTINCT FROM NEW.owner_user_id
      THEN 'same_credential_reimported' ELSE 'account_swapped' END,
    accounting_successor_id=CASE WHEN previous.credential_key=NEW.credential_key
      AND previous.owner_user_id IS NOT DISTINCT FROM NEW.owner_user_id
      THEN NEW.lifecycle_id ELSE NULL END
    WHERE lifecycle_id=previous.lifecycle_id;
  RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS codex_lifecycle_structure ON credential_lifecycles;
CREATE TRIGGER codex_lifecycle_structure BEFORE INSERT OR UPDATE OF status ON credential_lifecycles
  FOR EACH ROW EXECUTE FUNCTION vm2_codex_lifecycle_structure();

CREATE OR REPLACE FUNCTION vm2_resolve_codex_lifecycle(p_slot TEXT,p_key TEXT,p_owner TEXT,p_at TEXT,p_completed TEXT DEFAULT NULL)
RETURNS TEXT LANGUAGE plpgsql AS $$
DECLARE found_id TEXT; current_row credential_lifecycles; next_at TEXT;
BEGIN
  PERFORM vm2_lifecycle_lock(p_slot);
  SELECT lifecycle_id INTO found_id FROM credential_lifecycles
    WHERE provider='openai' AND slot_id=p_slot
      AND owner_user_id IS NOT DISTINCT FROM p_owner
      AND loaded_at<=p_at
      AND (credential_key=p_key OR (p_key='openai:slot:'||p_slot AND (ended_at IS NULL OR ended_at>p_at)))
      AND accounting_successor_id IS NULL
      AND (ended_at IS NULL OR ended_at>p_at)
    ORDER BY loaded_at DESC,created_at DESC,lifecycle_id DESC LIMIT 1;
  IF FOUND THEN RETURN found_id; END IF;
  -- Total duration includes scheduler queueing. If selection happened after the
  -- reconstructed start, an exact identity imported during that request is valid.
  IF p_completed IS NOT NULL THEN
    SELECT lifecycle_id INTO found_id FROM credential_lifecycles
      WHERE provider='openai' AND slot_id=p_slot AND credential_key=p_key
        AND owner_user_id IS NOT DISTINCT FROM p_owner AND accounting_successor_id IS NULL
        AND loaded_at>p_at AND loaded_at<=p_completed
        AND (ended_at IS NULL OR ended_at>p_completed)
      ORDER BY loaded_at DESC,created_at DESC,lifecycle_id DESC LIMIT 1;
    IF FOUND THEN RETURN found_id; END IF;
  END IF;
  SELECT * INTO current_row FROM credential_lifecycles
    WHERE provider='openai' AND slot_id=p_slot AND status='active';
  IF current_row.credential_key='openai:slot:'||p_slot
    AND current_row.load_source IN ('traffic_auto_open','backfill') AND p_key<>current_row.credential_key
    AND current_row.loaded_at<=p_at THEN
    -- The first identified traffic replaces a telemetry-only placeholder, not an
    -- imported account. Unattributable placeholder balances remain historical.
    UPDATE credential_lifecycles SET status='migrated',ended_at=p_at,
      active_since=NULL,end_reason='traffic_identity_resolved' WHERE lifecycle_id=current_row.lifecycle_id;
    current_row:=NULL;
  END IF;
  found_id:=gen_random_uuid()::text;
  -- Unknown/late credentials must never displace a currently imported account.
  SELECT MIN(loaded_at) INTO next_at FROM credential_lifecycles
    WHERE provider='openai' AND slot_id=p_slot AND loaded_at>p_at;
  INSERT INTO credential_lifecycles(lifecycle_id,credential_key,provider,slot_id,owner_user_id,
    status,load_source,loaded_at,created_at,updated_at,ended_at,end_reason)
  VALUES(found_id,p_key,'openai',p_slot,p_owner,
    CASE WHEN current_row.lifecycle_id IS NULL AND next_at IS NULL THEN 'active' ELSE 'migrated' END,
    'traffic_auto_open',p_at,p_at,p_at,
    next_at,
    CASE WHEN current_row.lifecycle_id IS NULL AND next_at IS NULL THEN NULL ELSE 'late_or_unattributed_usage' END);
  RETURN found_id;
END $$;

-- Baseline retained completed events: migration runs with all writers drained.
INSERT INTO codex_lifecycle_accounted_events(event_id)
SELECT DISTINCT 'request:'||COALESCE(NULLIF(request_id,''),id) FROM usage_logs
WHERE (usage_account_id LIKE 'openai:%' OR via LIKE 'codex%')
ON CONFLICT DO NOTHING;

-- Backstop sideband's bounded in-memory queue: once a completed usage row commits,
-- its lifecycle counters commit too. Both paths claim the same durable event key.
-- Statement transition tables let us lock every affected slot in sorted order.
CREATE OR REPLACE FUNCTION vm2_account_inserted_codex_usage() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
DECLARE u usage_logs; slot TEXT; key TEXT; event_key TEXT; target TEXT;
  at_start TEXT; code INTEGER; success BOOLEAN;
BEGIN
  FOR slot IN SELECT DISTINCT vm_id FROM inserted_usage
    WHERE vm_id IS NOT NULL AND BTRIM(vm_id)<>''
      AND (usage_account_id LIKE 'openai:%' OR via LIKE 'codex%') ORDER BY vm_id
  LOOP PERFORM vm2_lifecycle_lock(slot); END LOOP;
  FOR u IN SELECT * FROM inserted_usage
    WHERE vm_id IS NOT NULL AND BTRIM(vm_id)<>''
      AND (usage_account_id LIKE 'openai:%' OR via LIKE 'codex%')
    ORDER BY vm_id,created_at,id
  LOOP
    event_key:='request:'||COALESCE(NULLIF(BTRIM(u.request_id),''),NULLIF(BTRIM(u.id),''));
    IF event_key IS NULL THEN RAISE EXCEPTION 'Codex usage requires an event identity'; END IF;
    INSERT INTO codex_lifecycle_accounted_events(event_id) VALUES(event_key) ON CONFLICT DO NOTHING;
    IF NOT FOUND THEN CONTINUE; END IF;
    key:=COALESCE(NULLIF(BTRIM(u.usage_account_id),''),NULLIF(BTRIM(u.final_account_id),''),NULLIF(BTRIM(u.account_id),''));
    IF key IS NULL OR key=u.vm_id THEN key:='openai:slot:'||u.vm_id;
    ELSIF key NOT LIKE 'openai:%' THEN
      key:=CASE WHEN POSITION('@' IN key)>0 THEN 'openai:email:'||LOWER(key) ELSE 'openai:'||key END;
    END IF;
    at_start:=to_char((u.created_at::timestamptz-make_interval(secs=>GREATEST(COALESCE(u.duration_ms,0),0)/1000.0)) AT TIME ZONE 'UTC',
      'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"');
    target:=vm2_resolve_codex_lifecycle(u.vm_id,key,NULLIF(BTRIM(u.vm_owner_user_id),''),at_start,u.created_at);
    code:=COALESCE(NULLIF(u.upstream_status,0),u.status,0);
    success:=COALESCE(u.status,0) BETWEEN 200 AND 299 AND COALESCE(BTRIM(u.error_code),'')='';
    UPDATE credential_lifecycles SET
      requests=requests+1,success_requests=success_requests+success::int,
      error_requests=error_requests+(NOT success)::int,
      status_429_count=status_429_count+(code=429)::int,
      status_401_count=status_401_count+(code=401)::int,
      status_403_count=status_403_count+(code=403)::int,
      status_5xx_count=status_5xx_count+(code BETWEEN 500 AND 599)::int,
      status_529_count=status_529_count+(code=529)::int,
      input_tokens=input_tokens+GREATEST(COALESCE(u.input_tokens,0),0),
      output_tokens=output_tokens+GREATEST(COALESCE(u.output_tokens,0),0),
      cache_read_tokens=cache_read_tokens+GREATEST(COALESCE(u.cache_read_tokens,0),0),
      cache_creation_tokens=cache_creation_tokens+GREATEST(COALESCE(u.cache_creation_tokens,u.cache_creation_5m_tokens+u.cache_creation_1h_tokens,0),0),
      total_cost=total_cost+CASE WHEN u.total_cost>0 AND u.total_cost<'Infinity'::float8 THEN u.total_cost ELSE 0 END,
      actual_cost=actual_cost+CASE WHEN u.actual_cost>0 AND u.actual_cost<'Infinity'::float8 THEN u.actual_cost ELSE 0 END,
      duration_ms_sum=duration_ms_sum+GREATEST(COALESCE(u.duration_ms,0),0),
      ttft_ms_sum=ttft_ms_sum+GREATEST(COALESCE(u.first_token_ms,0),0),
      ttft_count=ttft_count+CASE WHEN u.first_token_ms>=0 THEN 1 ELSE 0 END,
      first_used_at=LEAST(first_used_at,u.created_at),last_used_at=GREATEST(last_used_at,u.created_at),
      updated_at=GREATEST(updated_at,u.created_at)
    WHERE lifecycle_id=target;
  END LOOP;
  RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS codex_usage_accounting ON usage_logs;
CREATE TRIGGER codex_usage_accounting AFTER INSERT ON usage_logs
  REFERENCING NEW TABLE AS inserted_usage FOR EACH STATEMENT
  EXECUTE FUNCTION vm2_account_inserted_codex_usage();
