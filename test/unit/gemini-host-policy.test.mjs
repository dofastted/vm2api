import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

test('gemini_host_inference parse_usage_json, USAGE_ARGS, and is_auth_required_stderr handle real agy /usage payloads', () => {
  const scriptsDir = fileURLToPath(new URL('../../scripts', import.meta.url))
  const py = `
import json, sys
sys.path.insert(0, sys.argv[1])
import gemini_host_inference as mod

# 1. USAGE_ARGS contract: headless /usage JSON, never --disable-slash-commands or stream-json stdin
assert mod.USAGE_ARGS == ("-p", "/usage", "--output-format", "json", "--print-timeout", "12s"), mod.USAGE_ARGS
assert "--disable-slash-commands" not in mod.USAGE_ARGS
assert "--input-format" not in mod.USAGE_ARGS

# 2. Real agy 1.5.20/1.5.21 /usage --output-format json sample (with leading/trailing noise)
sample = {
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\\tWeekly Limit Remaining\\t98%\\t2026-12-08T06:24:40Z\\nGemini Models\\tFive Hour Limit Remaining\\t98%\\t2026-12-02T07:24:40Z\\n",
  "duration_seconds": 0,
  "num_turns": 0,
  "usage": {"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0, "cache_read_tokens": 0, "total_tokens": 0},
  "command": {
    "name": "usage",
    "data": {
      "description": "Within each group, models share a weekly limit and a 5-hour limit.",
      "groups": [
        {
          "name": "Gemini Models",
          "description": "Models within this group: Gemini 4 Hydrogen",
          "buckets": [
            {
              "id": "gemini-weekly",
              "name": "Weekly Limit Remaining",
              "description": "refreshes in 5 days",
              "window": "weekly",
              "remaining_fraction": 0.9764115810394287,
              "reset_time": "2026-12-08T06:24:40Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "refreshes in 23 minutes",
              "window": "5h",
              "remaining_fraction": 1.25,
              "reset_time": "2026-12-02T07:24:40Z"
            }
          ]
        },
        {
          "name": "Claude and GPT models",
          "description": "Models within this group: Claude Opus 5.5",
          "buckets": [
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "description": "",
              "window": "5h",
              "remaining_fraction": 1.0,
              "reset_time": "1970-01-01T00:00:00Z"
            }
          ]
        }
      ]
    }
  }
}
noisy_stdout = "debug line before\\n" + json.dumps(sample) + "\\ntrailing non-json note\\n"
parsed = mod.parse_usage_json(noisy_stdout, "")
assert parsed["ok"] is True, parsed
assert len(parsed["quota_groups"]) == 3
assert parsed["quota_groups"][0]["id"] == "gemini-weekly"
assert parsed["quota_groups"][0]["window"] == "weekly"
assert parsed["quota_groups"][0]["group"] == "Gemini Models"
assert abs(parsed["quota_groups"][0]["remaining_fraction"] - 0.9764115810394287) < 1e-9
assert parsed["quota_groups"][0]["reset_at"] == "2026-12-08T06:24:40Z"
assert parsed["quota_groups"][1]["window"] == "5h"
assert parsed["quota_groups"][1]["remaining_fraction"] == 1.0  # clamped
assert parsed["quota_groups"][2]["id"] == "3p-5h"
assert parsed["quota_groups"][2]["reset_at"] is None, parsed["quota_groups"][2]
assert parsed["groups"][0]["description"] == "Models within this group: Gemini 4 Hydrogen"

# 3. Auth-required stderr detection
assert mod.is_auth_required_stderr("Authentication required. Please visit the URL to log in:") is True
assert mod.is_auth_required_stderr(b"Waiting for authentication (timeout 60s)...") is True
assert mod.is_auth_required_stderr("normal info log") is False

auth_err = mod.parse_usage_json("", "Authentication required. Please visit the URL to log in:\\nhttps://accounts.google.com/...")
assert auth_err["ok"] is False
assert auth_err["error"]["code"] == "gemini_oauth_required"

# 4. Invalid/non-usage/failed payloads return structured errors without throwing
bad_cmd = mod.parse_usage_json(json.dumps({"status": "SUCCESS", "command": {"name": "help", "data": {}}}))
assert bad_cmd["ok"] is False and bad_cmd["error"]["code"] == "gemini_inference_invalid_output"

err_status = mod.parse_usage_json(json.dumps({"status": "ERROR", "error": "RESOURCE_EXHAUSTED"}))
assert err_status["ok"] is False and err_status["error"]["code"] == "gemini_quota_exhausted"

garbage = mod.parse_usage_json("not json at all", "")
assert garbage["ok"] is False and garbage["error"]["code"] == "gemini_inference_invalid_output"
print("PY_USAGE_OK")
`
  const out = execFileSync('python3', ['-B', '-c', py, scriptsDir], { encoding: 'utf8' })
  assert.match(out, /PY_USAGE_OK/)
})

test('Gemini native side requests follow kernel capabilities independently at startup and on policy PUT', async () => {
  const { execFileSync } = await import('node:child_process')
  execFileSync('python3', [
    '-c',
    `
import importlib.util
from types import SimpleNamespace
from unittest.mock import Mock
spec = importlib.util.spec_from_file_location('gemini_host', 'scripts/gemini-host.py')
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
key = 'attach_native_side_requests'
native = 'native_side_requests_v1'
intercept = 'side_request_intercept_v1'
assert mod.normalize_runtime_policy({})[key] is True
assert mod.normalize_runtime_policy({key: 'true'}, base={key: False})[key] is False
request = Mock(return_value=(200, {}))
mod.native_module = lambda: SimpleNamespace(worker_json_request=request)
worker = SimpleNamespace(is_alive=lambda: True, socket_path='test', native_token='test',
                         host=SimpleNamespace(capabilities=[native, intercept]))
for caps in ([], [intercept], [native], [native, intercept]):
    worker._last_health = {'capabilities': caps}
    for policy in ({}, {key: False}, {key: True}):
        cfg = mod.normalize_runtime_policy(policy)
        mod.strip_unsupported_kernel_policy(cfg, '0.6.32', capabilities=caps)
        request.reset_mock()
        assert mod.NativeSession.apply_policy(worker, policy)
        request.assert_called_once()
        assert request.call_args.args[2:4] == ('PUT', '/internal/v1/policy')
        for payload in (cfg, request.call_args.args[4]):
            if native in caps:
                assert payload[key] is policy.get(key, True)
            else:
                assert key not in payload
            assert ('intercept_side_requests' in payload) == (intercept in caps)
            assert ('side_request_block_list' in payload) == (intercept in caps)
`,
  ])
})
