-- Only for the dedicated empty CLI Replay test DB. Capacity assumes gateway5.
-- All endpoints share a tenant and each has five slots in the Redis board.
SET search_path = public;
BEGIN;
DO $guard$
BEGIN
    IF current_database() <> 'scaleup' OR EXISTS (SELECT FROM users)
       OR EXISTS (SELECT FROM api_keys) OR EXISTS (SELECT FROM api_endpoints)
       OR EXISTS (SELECT FROM settings WHERE key = 'risk_audit_policy') THEN
        RAISE EXCEPTION 'requires an empty scaleup replay database';
    END IF;
END
$guard$;
CREATE EXTENSION IF NOT EXISTS pgcrypto;

INSERT INTO users (id,email,username,password_hash,balance,concurrency,created_at,updated_at)
VALUES ('lab1','lab1@example.invalid','lab1','!',1000000,2048,now(),now());

-- Each profile offers 100 RPM. OMP and Pi use the same Chat pool.
CREATE TEMP TABLE replay_routes ON COMMIT DROP AS
SELECT proto, model, proto || '-' || lpad(i::text,3,'0') AS ep
FROM (VALUES ('anthropic','claude-sonnet-4-6',80),
             ('openai_responses','gpt-5.2',80),
             ('gemini','gemini-2.5-pro',80),
             ('openai_chat','gpt-4o',160)) AS r(proto,model,accounts)
CROSS JOIN LATERAL generate_series(1,accounts) AS g(i);

INSERT INTO api_endpoints (id,name,base_url,protocol,owner_user_id,body_policy,disable_cooling,created_at,updated_at)
SELECT ep,ep,'http://127.0.0.1:41704/' || ep,proto,'lab1','caller',1,now(),now()
FROM replay_routes;
INSERT INTO api_endpoint_keys (id,endpoint_id,api_key,created_at)
SELECT ep,ep,'mock-' || ep,now() FROM replay_routes;
INSERT INTO api_endpoint_models (id,endpoint_id,upstream_name,alias)
SELECT ep,ep,model,model FROM replay_routes;

-- Raise shared in-flight limits without changing the hard request quota.
INSERT INTO api_keys (id,name,key,key_hash,key_prefix,category,permission_tier,owner_id,user_id,
                      quota_requests,rpm,max_concurrency,allowed_endpoints,created_at,updated_at)
SELECT 'lab1','lab1',k,encode(hmac(k,'lab-only-hash','sha256'),'hex'),left(k,6),'api','tenant',
       'lab1','lab1',100000,20000,2048,
       (SELECT json_agg(ep ORDER BY ep)::text FROM replay_routes),now(),now()
FROM (VALUES ('sk-lab-only-user-1')) AS t(k);

-- The subject limiter is process-local. Both gateways receive half the requests.
INSERT INTO settings (key,value,updated_at)
VALUES ('risk_audit_policy','{"hard_rules_enabled":true,"hard_rules":{"concurrency_enabled":true,"rpm_enabled":true,"max_concurrency":1024,"max_rpm":1200}}',now());
COMMIT;
