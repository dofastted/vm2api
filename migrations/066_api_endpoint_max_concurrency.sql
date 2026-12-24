-- 066_api_endpoint_max_concurrency - Per-channel cap on concurrent requests, also used as the
-- online-session cap. The API accepts 1..1024; 20 is the limit that used to be hard-coded.
-- 065 is taken by a live-only migration outside this repository.

ALTER TABLE api_endpoints
  ADD COLUMN IF NOT EXISTS max_concurrency INTEGER NOT NULL DEFAULT 20;
