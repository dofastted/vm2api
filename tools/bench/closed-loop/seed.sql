BEGIN;
CREATE EXTENSION IF NOT EXISTS pgcrypto;
INSERT INTO users (id,email,username,password_hash,balance,concurrency,role,status,created_at,updated_at)
VALUES ('loop','loop@example.invalid','loop','!',100,8,'admin','active',now(),now());

INSERT INTO scheduler_pools (id,slug,name,enabled,provider_scope,created_at,updated_at)
SELECT id,id,id,1,provider,now(),now()
FROM (VALUES ('anthropic','anthropic'),('veto','anthropic'),('codex','openai'),('host','google')) AS p(id,provider);
INSERT INTO proxies (id,protocol,host,port,enabled,status,created_at,updated_at)
VALUES ('px-loop','http','localhost',41873,1,'active',now(),now());
INSERT INTO scheduler_credential_health_states
    (node_type,node_id,axis,scope_kind,scope_id,channel,code,source,observed_at_ms,history_json,updated_at)
SELECT 'gemini_env','env-loop','credential','account','','gemini_host','credential_validated','model_test',ms,
       json_build_object('history',json_build_array(),'http_status',200,'last_test',
            json_build_object('model','gemini-4-neon','observed_at_ms',ms,'http_status',200))::text,now()
FROM (SELECT (extract(epoch FROM clock_timestamp())*1000)::bigint ms) AS at;
INSERT INTO scheduler_pool_members (pool_id,node_type,node_id,enabled,member_role,member_order,created_at,updated_at)
SELECT pool,'claude_vm',slot,1,'active',ordinal,now(),now()
FROM (VALUES ('anthropic','vm-loop-a',0),('veto','vm-loop-a',0),('veto','vm-loop-b',1)) AS m(pool,slot,ordinal);
INSERT INTO scheduler_pool_members (pool_id,node_type,node_id,enabled,member_role,member_order,created_at,updated_at)
VALUES ('codex','codex_vm','vm-loop-c',1,'active',0,now(),now()),
       ('host','gemini_env','env-loop',1,'active',0,now(),now());

CREATE TEMP TABLE endpoints ON COMMIT DROP AS
SELECT * FROM (VALUES ('openai','openai_responses','gpt-5.2'),('gemini','gemini','gemini-2.5-pro'),
                      ('direct','anthropic','claude-sonnet-4-6')) AS e(id,proto,model);
INSERT INTO api_endpoints (id,name,base_url,protocol,owner_user_id,body_policy,disable_cooling,created_at,updated_at)
SELECT id,id,'http://localhost:41873/' || id,proto,'loop','caller',1,now(),now() FROM endpoints;
INSERT INTO api_endpoint_keys (id,endpoint_id,api_key,created_at)
SELECT id,id,'mock-' || id,now() FROM endpoints;
INSERT INTO api_endpoint_models (id,endpoint_id,upstream_name,alias)
SELECT id,id,model,model FROM endpoints;

INSERT INTO api_keys (id,name,key,key_hash,key_prefix,category,permission_tier,owner_id,user_id,
                      quota,quota_requests,max_concurrency,allowed_endpoints,group_type,
                      default_pool_id,pool_binding_mode,created_at,updated_at)
SELECT id,id,k,encode(hmac(k,'fixture','sha256'),'hex'),left(k,6),
       CASE WHEN managed THEN 'oauth' ELSE 'api' END,
       CASE WHEN managed THEN 'platform' ELSE 'tenant' END,
       CASE WHEN NOT managed THEN 'loop' END,'loop',100,100,4,
       CASE WHEN managed THEN '[]' ELSE json_build_array(id)::text END,
       CASE WHEN id='codex' THEN 'openai' WHEN id='host' THEN 'google' WHEN managed THEN 'anthropic' ELSE 'all' END,
       CASE WHEN managed THEN id END,
       CASE WHEN managed THEN 'strict_pool' ELSE 'legacy_scope' END,now(),now()
FROM (SELECT id,'sk-lab-' || id AS k,managed FROM
      (VALUES ('anthropic',true),('veto',true),('codex',true),('host',true),('openai',false),('gemini',false),('direct',false)) AS keys(id,managed)) AS t;
INSERT INTO api_key_pool_bindings (api_key_id,pool_id,is_default,created_at)
SELECT id,id,1,now() FROM api_keys WHERE id IN ('anthropic','veto','codex','host');
COMMIT;
