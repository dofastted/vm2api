use super::*;

/// Strict mock of `kin-codex-kernel 0.5.9`:
/// - Enforces exact CLI syntax: `<config.json>` | `--shared <shared.json>` | `--version`.
///   Any `--config` flag, unknown flag, or wrong arity prints `usage:` to stderr and exits `2`.
/// - Enforces `SharedConfig`, `SingleAccountConfig`, `AccountEnv`, and `AccountDelete` schemas.
/// - Records every invocation's argv JSON line to `argv_log`.
pub(super) fn write_strict_mock_kernel(bin_path: &Path, argv_log: &Path) {
    if let Some(parent) = bin_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let log_str = argv_log
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\'', "\\'");
    let script = format!(
        r#"#!/usr/bin/env python3
import http.server
import json
import os
import signal
import socket
import socketserver
import sys
import threading

ARGV_LOG = '{log_str}'
args = sys.argv[1:]
with open(ARGV_LOG, 'a', encoding='utf-8') as f:
    f.write(json.dumps(args) + '\n')

def usage_exit():
    sys.stderr.write('usage: kin-codex-kernel <config.json> | --shared <shared.json> | --version\n')
    sys.stderr.flush()
    sys.exit(2)

if args == ['--version']:
    sys.stdout.write('kin-codex-kernel 0.5.9 (mock)\n')
    sys.exit(0)
elif len(args) == 2 and args[0] == '--shared' and not args[1].startswith('-'):
    mode = 'shared'
    cfg_path = args[1]
elif len(args) == 1 and not args[0].startswith('-'):
    mode = 'per-slot'
    cfg_path = args[0]
else:
    usage_exit()

with open(cfg_path, 'r', encoding='utf-8') as f:
    cfg = json.load(f)

def fail_cfg(msg):
    sys.stderr.write(f'config error: {{msg}}\n')
    sys.stderr.flush()
    sys.exit(1)

if mode == 'shared':
    sock_path = cfg.get('socket_path')
    token = cfg.get('internal_token')
    max_accounts = cfg.get('max_accounts', 1024)
    if not isinstance(sock_path, str) or not sock_path.strip():
        fail_cfg('missing socket_path')
    if not isinstance(token, str) or not token.strip():
        fail_cfg('missing internal_token')
    if not isinstance(max_accounts, int) or max_accounts <= 0:
        fail_cfg('invalid max_accounts')
else:
    for req in ('vm_id', 'device_id', 'socket_path', 'credential_path', 'internal_token'):
        val = cfg.get(req)
        if not isinstance(val, str) or not val.strip():
            fail_cfg(f'missing or empty {{req}}')
    if 'proxy_url' in cfg and not isinstance(cfg['proxy_url'], str):
        fail_cfg('proxy_url must be string, not null')
    if 'proxy_required' in cfg and not isinstance(cfg['proxy_required'], bool):
        fail_cfg('proxy_required must be bool')
    if cfg.get('proxy_required') and not cfg.get('proxy_url', '').strip():
        fail_cfg('proxy required')
    sock_path = cfg['socket_path']
    token = cfg['internal_token']

if os.path.exists(sock_path):
    os.unlink(sock_path)

state_lock = threading.Lock()
registry_state = 'empty'
registry_rev = 1
accounts = {{}}
tombstones = {{}}
ENV_KEYS = ('ref', 'env_generation', 'enabled', 'credential_path', 'device_id', 'telemetry_runtime',
            'proxy_url', 'proxy_required', 'proxy_max_ws_connections', 'max_request_bytes', 'max_concurrency', 'ws_warm_limit', 'ws_warm_target')

def same_content(a, b):
    return all(a.get(k) == b.get(k) for k in ENV_KEYS)

def validate_account_env(item):
    if not isinstance(item, dict):
        return 'account entry must be object'
    if ('ws_warm_target' in item) != os.path.exists(ARGV_LOG + '.warm'):
        return 'target must match negotiated capability'
    for req in ('ref', 'credential_path', 'device_id'):
        val = item.get(req)
        if not isinstance(val, str) or not val.strip():
            return f'missing field `{{req}}`'
    gen = item.get('env_generation')
    if not isinstance(gen, int) or gen < 1:
        return 'env_generation must be at least 1'
    exp = item.get('expected_env_generation', 0)
    if not isinstance(exp, int) or exp < 0:
        return 'invalid expected_env_generation'
    mc = item.get('max_concurrency')
    if not isinstance(mc, int) or mc < 1:
        return 'missing or invalid max_concurrency'
    if 'proxy_url' in item and not isinstance(item['proxy_url'], str):
        return 'proxy_url must be string'
    if 'proxy_required' in item and not isinstance(item['proxy_required'], bool):
        return 'proxy_required must be bool'
    if item.get('proxy_required') and not item.get('proxy_url', '').strip():
        return 'proxy required'
    return None

def read_cred(path):
    try:
        with open(path, 'r', encoding='utf-8') as f:
            return json.load(f)
    except (OSError, ValueError):
        return None

def write_cred(path, doc):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + '.tmp'
    with open(tmp, 'w', encoding='utf-8') as f:
        json.dump(doc, f)
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)

class UnixHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    allow_reuse_address = True

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, format, *args):
        return

    def send_json(self, code, payload, sent=None):
        raw = json.dumps(payload).encode('utf-8')
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        if sent is not None:
            self.send_header('x-kin-upstream-sent', sent)
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(raw)

    def send_err(self, status, code, message='', sent='0'):
        # 0.5.9 error envelope: `{{"error":{{"code","message","type"}}}}` + `x-kin-upstream-sent`.
        self.send_json(status, {{'error': {{'code': code, 'message': message or code, 'type': 'kin_error'}}}}, sent)

    def check_auth(self):
        kin_tok = self.headers.get('X-Kin-Internal-Token', '')
        int_tok = self.headers.get('X-Internal-Token', '')
        if kin_tok != token and int_tok != token:
            self.send_err(401, 'unauthorized')
            return False
        return True

    def read_json_body(self):
        length = int(self.headers.get('Content-Length', '0') or '0')
        if length <= 0:
            return None
        try:
            return json.loads(self.rfile.read(length).decode('utf-8'))
        except ValueError:
            return None

    def account_route(self, path):
        rest = path[len('/internal/v1/accounts/'):]
        parts = rest.split('/')
        return parts[0], '/'.join(parts[1:])

    def managed(self, ref):
        # `registry.managed`: not ready -> 503, unknown/tombstone -> 404.
        if registry_state != 'ready':
            self.send_err(503, 'registry_not_ready')
            return None
        acct = accounts.get(ref)
        if acct is None:
            self.send_err(404, 'account_unknown', f'unknown account {{ref}}')
            return None
        return acct

    def do_GET(self):
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path == '/internal/v1/ws/warm-settings':
            if os.path.exists(ARGV_LOG + '.fail'):
                self.send_json(403, {{'error': token}})
            else:
                self.send_json(200, cfg['ws_limits'])
            return
        if path == '/test-stream':
            self.send_response(200)
            self.send_header('Content-Length', '10')
            self.end_headers()
            self.wfile.write(b'first')
            self.connection.settimeout(10)
            if self.rfile.read(1) == b'+':
                self.wfile.write(b'final')
            return
        if path == '/internal/health':
            if mode == 'shared':
                with state_lock:
                    rs = registry_state
                    cnt = len(accounts)
                self.send_json(200, {{
                    'ok': True,
                    'abi': 2,
                    'pid': os.getpid(),
                    'version': '0.5.9',
                    'registry_state': rs,
                    'accounts': {{'total': cnt, 'ready': cnt, 'failing': 0}},
                }})
            else:
                self.send_json(200, {{
                    'ok': True,
                    'abi': 1,
                    'pid': os.getpid(),
                    'vm_id': cfg['vm_id'],
                    'device_id': cfg['device_id'],
                    'version': '0.5.9',
                }})
            return
        if path == '/internal/v1/describe':
            if mode == 'shared':
                self.send_json(200, {{
                    'abi': 2,
                    'kernel': 'kin-codex-kernel',
                    'kernel_version': '0.5.9',
                    'capabilities': ['multi_account', 'uds_packed_v1', 'account_ops', 'ws_warm_reload'] + (['ws_account_warm_v1'] if os.path.exists(ARGV_LOG + '.warm') else []),
                }})
            else:
                self.send_json(200, {{
                    'abi': 1,
                    'kernel': 'kin-codex-kernel',
                    'kernel_version': '0.5.9',
                    'capabilities': ['responses', 'uds_packed_v1'],
                }})
            return
        if path == '/internal/v1/accounts' and mode == 'shared':
            with state_lock:
                # Idle tombstones are not listed (`versioned_list` + `draining(gate)?`).
                rows = [
                    {{'ref': k, 'env_generation': v['env_generation'], 'state': 'ready',
                      'ws_warm_limit': v.get('ws_warm_limit'),
                      'ws_warm_target': None if os.path.exists(ARGV_LOG + '.drop') else v.get('ws_warm_target'),
                      'ws_warm_effective': min(v.get('ws_warm_target', 0), v.get('ws_warm_limit') or 128, cfg['ws_limits'].get('warm_account_limit') or 128),
                      'max_request_bytes': v.get('max_request_bytes')}}
                    for k, v in accounts.items()
                ]
                self.send_json(200, {{
                    'registry_revision': f'{{registry_rev:016x}}',
                    'registry_state': registry_state,
                    'accounts': rows,
                }})
            return
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, sub = self.account_route(path)
            if sub == 'health':
                with state_lock:
                    acct = self.managed(ref)
                    if acct is None:
                        return
                    doc = read_cred(acct['credential_path'])
                    gen = None if doc is None else doc.get('kin_credential_generation', 0)
                    self.send_json(200, {{
                        'ok': True,
                        'ref': ref,
                        'env_generation': acct['env_generation'],
                        'credential_generation': gen,
                        'state': 'ready',
                    }})
                return
        self.send_err(404, 'not_found')

    def do_POST(self):
        global registry_state, registry_rev
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path == '/internal/v1/accounts/reconcile' and mode == 'shared':
            body = self.read_json_body()
            if not isinstance(body, dict) or not isinstance(body.get('accounts'), list):
                self.send_err(400, 'invalid_request', 'accounts required')
                return
            for item in body['accounts']:
                err = validate_account_env(item)
                if err:
                    self.send_err(400, 'invalid_request', err)
                    return
            with state_lock:
                exp = body.get('expected_registry_revision')
                cur_rev = f'{{registry_rev:016x}}'
                if exp is not None and exp != cur_rev:
                    self.send_err(409, 'generation_conflict')
                    return
                listed = {{item['ref'] for item in body['accounts']}}
                for k, v in list(accounts.items()):
                    if k not in listed:
                        tombstones[k] = v['env_generation']
                accounts.clear()
                for item in body['accounts']:
                    accounts[item['ref']] = item
                    tombstones.pop(item['ref'], None)
                registry_state = 'ready'
                registry_rev += 1
                self.send_json(200, {{
                    'ok': True,
                    'registry_state': 'ready',
                    'accounts': len(accounts),
                }})
            return
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, sub = self.account_route(path)
            if sub == 'ops/refresh':
                body = self.read_json_body()
                # `OperationRequest`: env_generation is required, no default.
                if not isinstance(body, dict) or not isinstance(body.get('env_generation'), int):
                    self.send_err(400, 'invalid_request', 'missing field `env_generation`')
                    return
                with state_lock:
                    acct = self.managed(ref)
                    if acct is None:
                        return
                    if acct.get('enabled') is False:
                        self.send_err(409, 'account_disabled')
                        return
                    if body['env_generation'] != acct['env_generation']:
                        self.send_err(409, 'account_generation_mismatch')
                        return
                    doc = read_cred(acct['credential_path'])
                    first = (doc or {{}}).get('accounts', [{{}}])[0] if doc else {{}}
                    if not first.get('refresh_token'):
                        self.send_err(401, 'reauth_required', 'no refresh token', sent='0')
                        return
                    gen = int(doc.get('kin_credential_generation', 0)) + 1
                    first['access_token'] = 'mock-rotated-' + str(gen)
                    first['expires_at'] = 1900000000000
                    write_cred(acct['credential_path'], {{'accounts': [first], 'kin_credential_generation': gen}})
                    self.send_json(200, {{'ok': True, 'ref': ref, 'expires_at': 1900000000000, 'credential_generation': gen}})
                return
        self.send_err(404, 'not_found')

    def do_PUT(self):
        global registry_rev
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path == '/internal/v1/ws/warm-settings':
            body = self.read_json_body()
            if sorted(body) != ['sticky_ttl_ms','warm_account_limit','warm_target']:
                return self.send_err(400, 'invalid_request')
            with open(ARGV_LOG + '.puts', 'a') as f:
                f.write(str(body['warm_target']) + '\n')
            if not os.path.exists(ARGV_LOG + '.stale'):
                cfg['ws_limits'].update(body)
            return self.send_json(200, body)
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, sub = self.account_route(path)
            body = self.read_json_body()
            if sub == 'credential':
                if not isinstance(body, dict) or not isinstance(body.get('env_generation'), int) \
                        or not isinstance(body.get('credential'), dict):
                    self.send_err(400, 'invalid_request', 'CredentialPut requires env_generation and credential')
                    return
                expected = body.get('expected_credential_generation', 0)
                cred = body['credential']
                if not isinstance(cred.get('access_token'), str) or not cred['access_token'].strip():
                    self.send_err(400, 'invalid_request', 'credential needs an access_token')
                    return
                if 'expires_at' in cred and cred['expires_at'] is not None and not isinstance(cred['expires_at'], int):
                    self.send_err(400, 'invalid_request', 'expires_at must be integer milliseconds')
                    return
                with state_lock:
                    acct = self.managed(ref)
                    if acct is None:
                        return
                    if body['env_generation'] != acct['env_generation']:
                        self.send_err(409, 'account_generation_mismatch')
                        return
                    doc = read_cred(acct['credential_path'])
                    current = 0 if doc is None else int(doc.get('kin_credential_generation', 0))
                    if expected != current:
                        self.send_err(409, 'generation_conflict')
                        return
                    write_cred(acct['credential_path'], {{'accounts': [cred], 'kin_credential_generation': current + 1}})
                    self.send_json(200, {{'ok': True, 'ref': ref, 'credential_generation': current + 1}})
                return
            if sub:
                self.send_err(404, 'not_found')
                return
            err = validate_account_env(body)
            if err:
                self.send_err(400, 'invalid_request', err)
                return
            with state_lock:
                if registry_state != 'ready':
                    self.send_err(503, 'registry_not_ready')
                    return
                gen = body['env_generation']
                existing = accounts.get(ref)
                if existing is not None:
                    cur = existing['env_generation']
                    if gen < cur:
                        self.send_err(409, 'stale_generation')
                        return
                    if gen == cur:
                        if same_content(body, existing):
                            self.send_json(200, {{'ok': True, 'ref': ref, 'env_generation': cur}})
                        else:
                            self.send_err(409, 'generation_conflict')
                        return
                    if body.get('expected_env_generation', 0) != cur:
                        self.send_err(409, 'generation_conflict')
                        return
                elif ref in tombstones and gen <= tombstones[ref]:
                    self.send_err(409, 'stale_generation')
                    return
                accounts[ref] = body
                tombstones.pop(ref, None)
                registry_rev += 1
                status = 200 if existing else 201
                self.send_json(status, {{
                    'ok': True,
                    'ref': ref,
                    'env_generation': gen,
                }})
            return
        self.send_err(404, 'not_found')

    def do_DELETE(self):
        global registry_rev
        if not self.check_auth():
            return
        path = self.path.split('?', 1)[0]
        if path.startswith('/internal/v1/accounts/') and mode == 'shared':
            ref, _ = self.account_route(path)
            body = self.read_json_body()
            if not isinstance(body, dict) or not isinstance(body.get('env_generation'), int):
                self.send_err(400, 'invalid_request', 'missing field `env_generation`')
                return
            gen = body['env_generation']
            with state_lock:
                if registry_state != 'ready':
                    self.send_err(503, 'registry_not_ready')
                    return
                live = accounts.get(ref)
                if live is not None:
                    if gen < live['env_generation']:
                        self.send_err(409, 'stale_generation')
                        return
                    tomb = gen
                elif ref in tombstones:
                    if gen < tombstones[ref]:
                        self.send_err(409, 'stale_generation')
                        return
                    tomb = max(gen, tombstones[ref])
                else:
                    tomb = gen
                accounts.pop(ref, None)
                tombstones[ref] = tomb
                registry_rev += 1
                self.send_json(200, {{
                    'ok': True,
                    'ref': ref,
                    'tombstone_generation': tomb,
                    'inflight': 0,
                }})
            return
        self.send_err(404, 'not_found')

server = UnixHTTPServer(sock_path, Handler)

def stop_handler(_signum, _frame):
    threading.Thread(target=server.shutdown, daemon=True).start()

signal.signal(signal.SIGTERM, stop_handler)
signal.signal(signal.SIGINT, stop_handler)
try:
    server.serve_forever()
finally:
    server.server_close()
    if os.path.exists(sock_path):
        try:
            os.unlink(sock_path)
        except OSError:
            pass
"#
    );
    fs::write(bin_path, script).unwrap();
    fs::set_permissions(bin_path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn read_recorded_argvs(argv_log: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(argv_log)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Vec<String>>(l).unwrap())
        .collect()
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn short_test_root(tag: &str) -> TempDirGuard {
    let dir = PathBuf::from("/tmp").join(format!(
        "kck-{tag}-{}",
        &Uuid::new_v4().simple().to_string()[..8]
    ));
    fs::create_dir_all(&dir).unwrap();
    TempDirGuard(dir)
}

#[tokio::test]
async fn shared_start_uses_strict_cli_args_and_reconciles_account_env() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("shared");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let mut supervisor = CodexKernelSupervisor::new(root.clone());
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin);

    let handle = supervisor
        .ensure_shared_codex_kernel(&json!({}))
        .await
        .expect("shared kernel must start without --config flag");
    assert_eq!(handle.mode, CodexKernelMode::Shared);
    assert_eq!(handle.abi_version, 2);

    let argvs = read_recorded_argvs(&argv_log);
    let expected_cfg = supervisor
        .shared_paths()
        .cfg_path
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        argvs,
        vec![vec!["--shared".to_owned(), expected_cfg.clone()]],
        "shared start must invoke `kin-codex-kernel --shared <cfg_path>` with no `--config`"
    );

    let cfg_raw: Value = serde_json::from_str(&fs::read_to_string(&expected_cfg).unwrap()).unwrap();
    assert_eq!(
        cfg_raw.get("socket_path").and_then(Value::as_str),
        Some(
            supervisor
                .shared_paths()
                .sock_path
                .to_string_lossy()
                .as_ref()
        )
    );
    assert!(
        cfg_raw
            .get("internal_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(
        cfg_raw.get("max_accounts").and_then(Value::as_u64),
        Some(DEFAULT_SHARED_MAX_ACCOUNTS as u64)
    );
    assert_eq!(
        cfg_raw.get("breaker_cooldown_ms").and_then(Value::as_u64),
        Some(DEFAULT_BREAKER_COOLDOWN_MS)
    );
    assert_eq!(cfg_raw["ws_limits"]["read_idle_ms"], 1_200_000);

    let info = supervisor.shared_kernel_info();
    assert_eq!(info.get("version").and_then(Value::as_str), Some("0.5.9"));

    let vms = vec![
        json!({"id": "vm-01", "enabled": true}),
        json!({"id": "vm-codex-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}}),
    ];
    let routing = json!({});
    let outcome = supervisor
        .reconcile_shared_codex_accounts_verified(&vms, &routing, 2)
        .await;
    assert!(
        outcome.ok,
        "verified reconcile must succeed against strict AccountEnv schema: {outcome:?}"
    );
    assert_eq!(outcome.registered, 2);
    assert!(outcome.missing.is_empty());

    let upserted_gen = supervisor
        .upsert_shared_codex_account(&vms[0], &routing)
        .await
        .expect("PUT upsert must succeed after reconcile");
    assert!(upserted_gen >= 2);

    supervisor
        .remove_shared_codex_account("vm-codex-01")
        .await
        .expect("DELETE account with env_generation body must succeed");

    supervisor.stop_shared_codex_kernel().await;
}

/// `codex.ws_limits` / `codex.ingress_limits` must reach the config file the shared kernel is
/// started with, not only the per-slot one.
#[tokio::test]
async fn shared_start_writes_routing_limits_over_the_defaults() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("limits");
    let root = root_guard.0.clone();
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.join("argv.log"));

    let mut supervisor = CodexKernelSupervisor::new(root);
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin);
    supervisor
        .ensure_shared_codex_kernel(&json!({
            "codex": {
                "ws_limits": {"read_idle_ms": 900_000, "warm_target": 50, "proxy_connections": 7},
                "ingress_limits": {"requests": 256}
            }
        }))
        .await
        .unwrap();

    let cfg: Value =
        serde_json::from_str(&fs::read_to_string(supervisor.shared_paths().cfg_path).unwrap())
            .unwrap();
    assert_eq!(cfg["ws_limits"]["warm_target"], 0);
    assert_eq!(cfg["ws_limits"]["proxy_connections"], 7);
    assert_eq!(cfg["ws_limits"]["sticky_ttl_ms"], 3_600_000);
    supervisor
        .ensure_shared_codex_kernel(&json!({"codex":{"ws_limits":{"warm_target":0}}}))
        .await
        .unwrap();
    let adopted: Value =
        serde_json::from_slice(&fs::read(supervisor.shared_paths().cfg_path).unwrap()).unwrap();
    assert_eq!(adopted["ws_limits"]["warm_target"], 0);
    assert_eq!(cfg["ws_limits"]["read_idle_ms"], 900_000);
    assert_eq!(cfg["ws_limits"]["idle_ttl_ms"], 240_000);
    assert_eq!(cfg["ingress_limits"]["requests"], 256);

    supervisor.stop_shared_codex_kernel().await;
}

#[tokio::test]
async fn per_slot_start_uses_strict_cli_args_and_single_account_config() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("slot");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let mut supervisor = CodexKernelSupervisor::new(root.clone());
    supervisor.mode = CodexKernelMode::PerSlot;
    supervisor.bin_override = Some(bin);

    let vm = json!({
        "id": "vm-slot-1",
        "runtime": {
            "identity_collected_at": "2026-12-16T00:00:00Z",
            "guest_platform": "linux",
            "guest_os_version": "24.04",
            "guest_arch": "x86_64"
        }
    });
    let routing = json!({
        "codex": {
            "upstream_transport": "http",
            "analytics": { "enabled": true }
        }
    });

    let handle = supervisor
        .ensure_per_slot_codex_kernel(&vm, &routing)
        .await
        .expect("per-slot kernel must start without --config flag");
    assert_eq!(handle.mode, CodexKernelMode::PerSlot);
    assert_eq!(handle.abi_version, 1);

    let paths = supervisor.per_slot_paths("vm-slot-1");
    let expected_cfg = paths.cfg_path.to_string_lossy().into_owned();
    let argvs = read_recorded_argvs(&argv_log);
    assert_eq!(
        argvs,
        vec![vec![expected_cfg.clone()]],
        "per-slot start must invoke `kin-codex-kernel <cfg_path>` with no `--config`"
    );
    assert_eq!(paths.token_path, paths.run_dir.join("internal.token"));
    assert_eq!(
        paths.installation_id_path,
        paths.run_dir.join("codex-installation-id")
    );

    let cfg_raw: Value = serde_json::from_str(&fs::read_to_string(&expected_cfg).unwrap()).unwrap();
    assert_eq!(
        cfg_raw.get("vm_id").and_then(Value::as_str),
        Some("vm-slot-1")
    );
    assert!(
        cfg_raw
            .get("device_id")
            .and_then(Value::as_str)
            .is_some_and(looks_like_uuid)
    );
    assert_eq!(
        cfg_raw.get("credential_path").and_then(Value::as_str),
        Some(paths.cred_path.to_string_lossy().as_ref())
    );
    assert_eq!(cfg_raw.get("proxy_url").and_then(Value::as_str), Some(""));
    assert_eq!(
        cfg_raw.get("proxy_required").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        cfg_raw.get("upstream_transport").and_then(Value::as_str),
        Some("http")
    );
    assert_eq!(
        cfg_raw.get("analytics").and_then(Value::as_bool),
        Some(true)
    );
    assert!(cfg_raw.get("cred_file").is_none());

    supervisor
        .stop_per_slot_codex_kernel("vm-slot-1")
        .await
        .unwrap();
}

#[tokio::test]
async fn probe_uses_strict_cli_args_and_detects_abi2() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("probe");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let supervisor = CodexKernelSupervisor::new(root);
    let probe = supervisor.probe_codex_kernel(&bin).await;
    assert!(
        probe.ok && probe.shared_abi2,
        "probe_codex_kernel must pass strict CLI parsing and report ABI 2: {probe:?}"
    );
    assert_eq!(probe.abi_version, 2);
    assert_eq!(probe.version.as_deref(), Some("0.5.9"));

    let argvs = read_recorded_argvs(&argv_log);
    assert_eq!(argvs.len(), 1);
    assert_eq!(
        argvs[0].len(),
        2,
        "probe must pass exactly 2 args [`--shared`, `<probe.json>`], got {:?}",
        argvs[0]
    );
    assert_eq!(argvs[0][0], "--shared");
    assert!(
        argvs[0][1].ends_with("/probe.json"),
        "second arg must be probe.json path, got {:?}",
        argvs[0][1]
    );
}

#[tokio::test]
async fn upsert_on_empty_shared_registry_reconciles_cleanly() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("upsert");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let mut supervisor = CodexKernelSupervisor::new(root);
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin);

    let vm = json!({"id": "vm-fresh-01"});
    let routing = json!({});
    let handle = supervisor
        .ensure_codex_kernel(&vm, &routing)
        .await
        .expect("ensure_codex_kernel on fresh empty shared daemon must reconcile and succeed");
    assert_eq!(handle.mode, CodexKernelMode::Shared);
    assert_eq!(handle.account_ref, "vm-fresh-01");
    assert_eq!(handle.env_generation, 1);

    supervisor.stop_shared_codex_kernel().await;
}

fn test_credential(token: &str) -> Map<String, Value> {
    json!({
        "access_token": token,
        "refresh_token": format!("rt-{token}"),
        "id_token": "",
        "chatgpt_account_id": "acct-1",
        "email": "slot@example.invalid",
        "expires_at": 1_900_000_000u64,
        "bogus": "dropped",
    })
    .as_object()
    .cloned()
    .unwrap()
}

#[tokio::test]
async fn offline_node_local_egress_rejects_shared_start_and_credential_import() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root = short_test_root("offline");
    let bin = root.0.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.0.join("argv.log"));
    let mut supervisor = CodexKernelSupervisor::new(root.0.clone());
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin);
    let vm = json!({"id":"vm-offline", "node_id":"offline", "proxy":{"id":"px-local-offline"}});
    let routing = json!({});
    let start =
        crate::cp_wire::slotexec::ensure_codex_via_supervisor(&supervisor, &vm, &routing).await;
    let import = supervisor
        .push_shared_credential(&vm, &routing, &test_credential(&Uuid::new_v4().to_string()))
        .await;
    let registered = supervisor.live_shared_generation("vm-offline").await;
    supervisor.stop_shared_codex_kernel().await;

    assert_eq!(start["ok"], false);
    assert_eq!(start["code"], "node_egress_unavailable");
    assert_eq!(start["error"], "节点 SOCKS5 出口不可用，请检查节点连接");
    let error = import.unwrap_err();
    assert_eq!(error.status, 503);
    assert_eq!(error.code, "node_egress_unavailable");
    assert_eq!(error.message, "节点 SOCKS5 出口不可用，请检查节点连接");
    assert_eq!(supervisor.stats.shared_starts.load(Ordering::Relaxed), 0);
    assert!(registered.is_none());
    assert!(!supervisor.per_slot_paths("vm-offline").cred_path.exists());
}

/// Package import (`writeCodexPackageCredential`): shared mode hands the credential to the
/// kernel, which writes the file; per-slot mode leaves the write to the commit.
#[tokio::test]
async fn package_import_credential_goes_through_the_shared_kernel() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("pkg");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);
    let routing = json!({});
    let vm =
        json!({"id": "vm-pkg-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}});

    let mut per_slot = CodexKernelSupervisor::new(root.clone());
    per_slot.mode = CodexKernelMode::PerSlot;
    assert!(
        !per_slot
            .import_package_credential(&vm, &routing, &test_credential("at-pkg"))
            .await
            .unwrap(),
        "per-slot mode: the commit writes the file"
    );
    let cred_path = per_slot.per_slot_paths("vm-pkg-01").cred_path;
    assert!(!cred_path.exists(), "per-slot mode does not touch the file");

    // Shared mode without a kernel binary (`bin_missing`): Node's per-slot fallback.
    let mut no_bin = CodexKernelSupervisor::new(root.clone());
    no_bin.mode = CodexKernelMode::Shared;
    no_bin.bin_override = Some(root.join("missing").join(CODEX_KERNEL_BIN));
    assert!(
        !no_bin
            .import_package_credential(&vm, &routing, &test_credential("at-pkg"))
            .await
            .unwrap(),
        "bin_missing: the commit writes the file"
    );

    let mut supervisor = CodexKernelSupervisor::new(root.clone());
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin.clone());
    assert!(
        supervisor
            .import_package_credential(&vm, &routing, &test_credential("at-pkg"))
            .await
            .expect("shared import"),
        "shared mode: the kernel committed the credential"
    );
    let doc: Value = serde_json::from_str(&fs::read_to_string(&cred_path).unwrap()).unwrap();
    assert_eq!(doc["kin_credential_generation"], json!(1));
    assert_eq!(doc["accounts"][0]["access_token"], json!("at-pkg"));

    // A credential the kernel refuses is an error, never a silent direct write.
    let mut bad = test_credential("x");
    bad.remove("access_token");
    let err = supervisor
        .import_package_credential(&vm, &routing, &bad)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_request");
    supervisor.stop_shared_codex_kernel().await;

    // An ABI 2 binary whose shared kernel cannot be brought up is not Node's per-slot
    // fallback (only `bin_missing` / `abi2_unsupported` are): an error, no direct write.
    supervisor.shutting_down.store(true, Ordering::Relaxed);
    let other =
        json!({"id": "vm-pkg-02", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}});
    let err = supervisor
        .import_package_credential(&other, &routing, &test_credential("at-down"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "codex_kernel_unavailable");
    assert!(!supervisor.per_slot_paths("vm-pkg-02").cred_path.exists());
}

/// The shared-mode account protocol against the 0.5.9 contract: unknown account is registered
/// before the credential import, `CredentialPut` carries the CAS generation from health, the
/// refresh carries `OperationRequest.env_generation`, and DELETE → re-PUT of the same ref
/// (stop → start) clears the tombstone, also from a fresh supervisor (gateway restart).
#[tokio::test]
async fn shared_credential_refresh_and_tombstone_roundtrip_follow_059_contract() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("proto");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let mut supervisor = CodexKernelSupervisor::new(root.clone());
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin.clone());
    let routing = json!({});
    let vm =
        json!({"id": "vm-proto-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:1080"}});

    // Account not registered yet (empty registry): push registers it, then imports.
    let ack = supervisor
        .push_shared_credential(&vm, &routing, &test_credential("at-1"))
        .await
        .expect("first credential import");
    assert_eq!(ack.credential_generation, 1);
    let cred_path = supervisor.per_slot_paths("vm-proto-01").cred_path;
    let doc: Value = serde_json::from_str(&fs::read_to_string(&cred_path).unwrap()).unwrap();
    assert_eq!(doc["kin_credential_generation"], json!(1));
    let first = &doc["accounts"][0];
    assert_eq!(first["access_token"], json!("at-1"));
    assert_eq!(
        first["expires_at"],
        json!(1_900_000_000_000u64),
        "seconds normalized to ms"
    );
    assert!(first.get("bogus").is_none() && first.get("id_token").is_none());

    // Second import uses the current CAS generation.
    let ack2 = supervisor
        .push_shared_credential(&vm, &routing, &test_credential("at-2"))
        .await
        .expect("second credential import");
    assert_eq!(ack2.credential_generation, 2);

    // A credential without access token is refused before reaching the kernel.
    let mut bad = test_credential("x");
    bad.remove("access_token");
    let err = supervisor
        .push_shared_credential(&vm, &routing, &bad)
        .await
        .unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (400, "invalid_request"));

    // Forced refresh: `OperationRequest { env_generation }` is accepted.
    let refreshed = supervisor
        .refresh_shared_account(&vm, &routing)
        .await
        .expect("refresh with env_generation");
    assert_eq!(refreshed.credential_generation, 3);
    assert_eq!(refreshed.expires_at, Some(1_900_000_000_000));

    // A drifted cached generation (another writer bumped the env) is retried once.
    let live = supervisor
        .live_shared_generation("vm-proto-01")
        .await
        .unwrap();
    supervisor
        .account_generations
        .lock()
        .insert("vm-proto-01".into(), live + 5);
    let drift = json!({"id": "vm-proto-01", "enabled": true, "max_concurrency": 2,
        "proxy": {"url": "socks5h://127.0.0.1:1080"}});
    let regen = supervisor
        .upsert_shared_codex_account(&drift, &routing)
        .await
        .expect("upsert recovers from a stale cached generation");
    assert!(regen > live);

    // stop → start: DELETE leaves a tombstone; the same ref must register again.
    supervisor
        .stop_codex_kernel_and_wait("vm-proto-01")
        .await
        .expect("remove + stop");
    assert!(
        supervisor
            .live_shared_generation("vm-proto-01")
            .await
            .is_none()
    );
    let floor = *supervisor
        .generation_floors
        .lock()
        .get("vm-proto-01")
        .unwrap();
    assert!(floor >= regen);
    let again = supervisor
        .upsert_shared_codex_account(&vm, &routing)
        .await
        .expect("re-register after tombstone");
    assert!(again > floor);

    // Gateway restart: a fresh supervisor adopts the daemon with no floor in memory.
    supervisor
        .remove_shared_codex_account("vm-proto-01")
        .await
        .unwrap();
    let mut restarted = CodexKernelSupervisor::new(root.clone());
    restarted.mode = CodexKernelMode::Shared;
    restarted.bin_override = Some(bin);
    let after_restart = restarted
        .upsert_shared_codex_account(&vm, &routing)
        .await
        .expect("re-register over an unknown tombstone from a fresh supervisor");
    assert!(after_restart > again);
    assert!(
        restarted
            .live_shared_generation("vm-proto-01")
            .await
            .is_some()
    );

    supervisor.stop_shared_codex_kernel().await;
    restarted.stop_shared_codex_kernel().await;
}

/// A refresh without refresh token surfaces the kernel's `reauth_required` instead of retrying.
#[tokio::test]
async fn shared_refresh_does_not_retry_terminal_errors() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("reauth");
    let root = root_guard.0.clone();
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.join("argv.log"));
    let mut supervisor = CodexKernelSupervisor::new(root);
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin);
    let routing = json!({});
    let vm = json!({"id": "vm-reauth-01"});
    let mut cred = test_credential("at-1");
    cred.remove("refresh_token");
    supervisor
        .push_shared_credential(&vm, &routing, &cred)
        .await
        .unwrap();
    let err = supervisor
        .refresh_shared_account(&vm, &routing)
        .await
        .unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (401, "reauth_required"));
    supervisor.stop_shared_codex_kernel().await;
}

/// The 503 path reconciles every local Codex slot, not only the one being upserted.
#[tokio::test]
async fn upsert_on_empty_registry_keeps_other_local_codex_slots() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("full");
    let root = root_guard.0.clone();
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.join("argv.log"));
    for (id, status) in [("vm-a", "running"), ("vm-b", "stopped")] {
        // Slot records are flat `vms/<id>.json` files (`vm_file::scan_vm_records`).
        let dir = root.join("vms");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{id}.json")),
            json!({"id": id, "platform": "openai", "codex": {}, "status": status}).to_string(),
        )
        .unwrap();
    }
    let mut supervisor = CodexKernelSupervisor::new(root);
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin);
    supervisor
        .upsert_shared_codex_account(&json!({"id": "vm-new"}), &json!({}))
        .await
        .unwrap();
    let mut refs: Vec<String> = supervisor
        .list_shared_accounts()
        .await
        .unwrap()
        .iter()
        .filter_map(|a| a.get("ref").and_then(Value::as_str).map(str::to_owned))
        .collect();
    refs.sort();
    assert_eq!(refs, vec!["vm-a".to_owned(), "vm-new".to_owned()]);
    supervisor.stop_shared_codex_kernel().await;
}

struct WarmHooks(std::sync::Arc<CodexKernelSupervisor>);

#[async_trait::async_trait]
impl vm2_panel::routing::RoutingHooks for WarmHooks {
    async fn capacity_slots(&self, routing: &Value, vendor: &str, _: bool) -> Value {
        assert_eq!(vendor, "openai");
        let receipt = self.ws_warm_reload(routing).await;
        json!({"ws_warm_status":receipt["status"]})
    }
    async fn ws_warm_reload(&self, routing: &Value) -> Value {
        self.0.reload_shared_warm_settings(routing).await
    }
}

fn warm_panel(sup: std::sync::Arc<CodexKernelSupervisor>) -> vm2_panel::routing::RoutingRuntime {
    let path = sup.project_root.join("routing.json");
    fs::write(&path, r#"{"codex":{"ws_limits":{"warm_target":30}}}"#).unwrap();
    vm2_panel::routing::RoutingRuntime::load(path, std::sync::Arc::new(WarmHooks(sup))).unwrap()
}

#[test]
fn warm_targets_follow_independent_accounts_even_with_legacy_30() {
    let root = short_test_root("targets");
    let sup = CodexKernelSupervisor::new(root.0.clone());
    let routing = json!({"codex":{"ws_limits":{"warm_target":30}}});
    let spec = |id: &str, plan: &str, policy: Value, r: &Value| {
        sup.build_shared_account_spec(
            &json!({"id":id,"codex":{"plan_type":plan},"policy":policy}),
            r,
        )
        .unwrap()
    };
    let mut sum = 0;
    for (plan, expected) in [("plus", 2), ("prolite", 5), ("pro", 10), ("promax", 15)] {
        let env = spec(plan, plan, json!({}), &routing);
        assert_eq!(env["ws_warm_target"], expected);
        sum += env["ws_warm_target"].as_u64().unwrap();
    }
    assert_eq!(sum, 32);
    let targets = ["a", "b"].map(|id| {
        spec(id, "plus", json!({}), &routing)["ws_warm_target"]
            .as_u64()
            .unwrap()
    });
    assert_eq!(targets.iter().sum::<u64>(), 4);
    for n in [0, 17, 128] {
        let env = spec(
            "a",
            "pro",
            json!({"wsWarmTarget":n,"maxConcurrency":5}),
            &routing,
        );
        assert_eq!(env["ws_warm_target"], n);
        assert_eq!(env["ws_warm_limit"], 5);
    }
    for r in [
        json!({"codex":{"upstream_transport":"http"}}),
        json!({"vendors":{"openai":{"scheduler":{"websocket_enabled":false}}}}),
    ] {
        assert_eq!(
            spec("a", "pro", json!({"wsWarmTarget":17}), &r)["ws_warm_target"],
            0
        );
    }
}

async fn warm_sequence(panel: &vm2_panel::routing::RoutingRuntime) {
    for target in [10, 50, 50, 10, 0] {
        let saved = panel
            .put(json!({"codex":{"quota":{"max_sessions":target}}}))
            .await
            .unwrap();
        let ack = &saved["ws_warm_reload"];
        assert_eq!(ack["status"], "applied", "{ack}");
        assert_eq!(ack["effective"]["warm_account_limit"], target);
        println!("{ack}");
    }
}

async fn account_sequence(sup: &CodexKernelSupervisor, panel: &vm2_panel::routing::RoutingRuntime) {
    let mut table = panel.view().await["data"]["capacity_defaults"].clone();
    for target in [15, 0, 10] {
        table["openai_pro"]["ws_warm_target"] = json!(target);
        let saved = panel.put(json!({"capacity_action":"save","capacity_vendor":"openai","capacity_defaults":table})).await.unwrap();
        assert_eq!(saved["capacity_stats"]["ws_warm_status"], "applied");
        assert_eq!(saved["capacity_defaults"], table);
        let rows = sup.list_shared_accounts().await.unwrap();
        let account = rows.iter().find(|a| a["ref"] == "fixture").unwrap();
        assert_eq!(account["ws_warm_target"], target);
        assert_eq!(account["ws_warm_effective"], target.min(5));
        println!(
            "account target={} effective={}",
            target, account["ws_warm_effective"]
        );
    }
}

#[tokio::test]
#[ignore = "requires an isolated, already running mock-upstream ABI2 daemon"]
async fn warm_reload_external_daemon() {
    let dir = PathBuf::from(std::env::var_os("KIN_WARM_TEST_RUN_DIR").unwrap());
    assert!(dir.is_absolute() && dir.join(".warm-test-only").is_file());
    let mut sup = CodexKernelSupervisor::new(dir.clone());
    sup.mode = CodexKernelMode::Shared;
    sup.routing_file = Some(dir.join("routing.json"));
    sup.shared_run_dir = Some(dir);
    let sup = std::sync::Arc::new(sup);
    let panel = warm_panel(sup.clone());
    warm_sequence(&panel).await;
    account_sequence(&sup, &panel).await;
}

#[tokio::test]
async fn warm_reload_panel_preserves_stream_and_verifies_readback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _gate = TEST_FORK_LISTENER_GATE.read().await;
    let root = short_test_root("warm");
    let mut supervisor = CodexKernelSupervisor::new(root.0.clone());
    supervisor.use_shared_refresh_fixture(root.0.join("run"));
    supervisor.routing_file = Some(root.0.join("routing.json"));
    let sup = std::sync::Arc::new(supervisor);
    let panel = warm_panel(sup.clone());
    let patch = |n| json!({"codex":{"quota":{"max_sessions":n}}});
    assert_eq!(
        panel.put(patch(10)).await.unwrap()["ws_warm_reload"]["status"],
        "not_running"
    );
    assert!(!sup.shared_paths().sock_path.exists());
    let active = sup.ensure_shared_codex_kernel(&patch(10)).await.unwrap();
    assert_eq!(
        panel.put(patch(10)).await.unwrap()["ws_warm_reload"]["status"],
        "unsupported"
    );
    let flag = |name| root.0.join(format!("kernel-argv.log.{name}"));
    let vm = json!({"id":"fixture","platform":"openai","status":"running","codex":{"plan_type":"pro"},"policy":{"maxConcurrency":5}});
    fs::create_dir_all(root.0.join("vms")).unwrap();
    let file = root.0.join("vms/fixture.json");
    fs::write(&file, vm.to_string()).unwrap();
    assert!(
        sup.reconcile_shared_codex_accounts(std::slice::from_ref(&vm), &panel.current())
            .await
            .ok
    );
    assert!(sup.list_shared_accounts().await.unwrap()[0]["ws_warm_target"].is_null());
    fs::write(flag("warm"), "").unwrap();
    let mut stream = tokio::net::UnixStream::connect(&active.socket_path)
        .await
        .unwrap();
    stream
        .write_all(
            format!(
                "GET /test-stream HTTP/1.1\r\nHost: local\r\nX-Kin-Internal-Token: {}\r\n\r\n",
                active.token.unwrap()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    while !response.ends_with(b"first") {
        response.push(stream.read_u8().await.unwrap());
        assert!(response.len() < 1024);
    }
    warm_sequence(&panel).await;
    account_sequence(&sup, &panel).await;
    for target in [Some(0), Some(12), None] {
        let mut edited = vm.clone();
        edited["policy"]["wsWarmTarget"] = json!(target);
        fs::write(&file, edited.to_string()).unwrap();
        assert_eq!(
            sup.reload_account_warm(&panel.current(), "fixture").await["status"],
            "applied"
        );
        assert_eq!(
            sup.list_shared_accounts().await.unwrap()[0]["ws_warm_target"],
            target.unwrap_or(10)
        );
    }
    fs::write(flag("drop"), "").unwrap();
    assert_eq!(
        panel.put(json!({"ws_warm_sync":true})).await.unwrap()["ws_warm_reload"]["status"],
        "failed"
    );
    fs::remove_file(flag("drop")).unwrap();
    assert_eq!(fs::read_to_string(flag("puts")).unwrap(), "0\n0\n0\n");
    stream.write_all(b"+").await.unwrap();
    let mut tail = [0; 5];
    stream.read_exact(&mut tail).await.unwrap();
    assert_eq!(&tail, b"final");
    for fault in ["fail", "stale"] {
        fs::write(flag(fault), "").unwrap();
        let saved = panel.put(patch(50)).await.unwrap();
        assert_eq!(saved["ws_warm_reload"]["status"], "failed");
        assert_eq!(saved["codex"]["ws_limits"]["warm_target"], 0);
        fs::remove_file(flag(fault)).unwrap();
    }
    let (first, last) = tokio::join!(biased; panel.put(patch(10)), panel.put(patch(50)));
    assert_eq!(
        first.unwrap()["ws_warm_reload"]["effective"]["warm_account_limit"],
        10
    );
    assert_eq!(
        last.unwrap()["ws_warm_reload"]["effective"]["warm_account_limit"],
        50
    );
    // Simulate a delayed callback and adoption by a fresh gateway with a stale snapshot.
    let before = fs::read(flag("puts")).unwrap();
    // Losing the configured file must not let the delayed callback restore 10.
    let path = sup.routing_file.as_ref().unwrap();
    let saved = fs::read(path).unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(
        sup.reload_shared_warm_settings(&patch(10)).await["status"],
        "failed"
    );
    fs::write(path, b"{").unwrap();
    assert_eq!(
        sup.reload_shared_warm_settings(&patch(10)).await["status"],
        "failed"
    );
    fs::write(path, saved).unwrap();
    assert_eq!(
        sup.reload_shared_warm_settings(&patch(10)).await["effective"]["warm_account_limit"],
        50
    );
    let mut peer = CodexKernelSupervisor::new(root.0.clone());
    peer.mode = CodexKernelMode::Shared;
    peer.shared_run_dir = sup.shared_run_dir.clone();
    peer.routing_file = sup.routing_file.clone();
    peer.bin_override = sup.bin_override.clone();
    assert_eq!(
        peer.ensure_shared_codex_kernel(&patch(10))
            .await
            .unwrap()
            .pid,
        active.pid
    );
    assert_eq!(fs::read(flag("puts")).unwrap(), before);
    let sync = panel.put(json!({"ws_warm_sync":true})).await.unwrap();
    assert_eq!(
        sync["ws_warm_reload"]["effective"]["warm_account_limit"],
        50
    );
    for enabled in [false, true] {
        let saved = panel.put(json!({"vendors":{"openai":{"session":{"enabled":enabled,"session_ttl_seconds":7200}}}})).await.unwrap();
        let live = &saved["ws_warm_reload"]["effective"];
        assert_eq!(live["sticky_ttl_ms"], if enabled { 7_200_000 } else { 0 });
        assert_eq!(live["warm_target"], 0);
    }
    let cap = panel
        .put(json!({"codex":{"quota":{"max_sessions":3}}}))
        .await
        .unwrap();
    assert_eq!(cap["ws_warm_reload"]["effective"]["warm_account_limit"], 3);
    for enabled in [false, true] {
        let saved = panel
            .put(json!({"vendors":{"openai":{"scheduler":{"websocket_enabled":enabled}}}}))
            .await
            .unwrap();
        assert_eq!(saved["ws_warm_reload"]["status"], "applied");
        assert_eq!(
            sup.list_shared_accounts().await.unwrap()[0]["ws_warm_target"],
            if enabled { 10 } else { 0 }
        );
    }
    let http = panel
        .put(json!({"codex":{"upstream_transport":"http"}}))
        .await
        .unwrap();
    assert_eq!(http["ws_warm_reload"]["effective"]["warm_target"], 0);
    assert_eq!(http["codex"]["ws_limits"]["warm_target"], 0);
    assert_eq!(
        sup.list_shared_accounts().await.unwrap()[0]["ws_warm_target"],
        0
    );
    fs::remove_file(flag("warm")).unwrap();
    assert_eq!(
        panel.put(json!({"ws_warm_sync":true})).await.unwrap()["ws_warm_reload"]["status"],
        "unsupported"
    );
    assert!(sup.list_shared_accounts().await.unwrap()[0]["ws_warm_target"].is_null());
    assert_eq!(sup.stats.reconcile_runs.load(Ordering::Relaxed), 1);
    sup.stop_shared_codex_kernel().await;
    // Restart with an old scan after a plan change. The saved account and routing win.
    fs::write(flag("warm"), "").unwrap();
    let mut changed = vm.clone();
    changed["codex"]["plan_type"] = json!("promax");
    fs::write(&file, changed.to_string()).unwrap();
    let off = panel
        .put(json!({"codex":{"upstream_transport":"prefer_websocket"}}))
        .await
        .unwrap();
    assert_eq!(off["ws_warm_reload"]["status"], "not_running");
    let stale = json!({"codex":{"upstream_transport":"http"}});
    assert!(
        sup.reconcile_shared_codex_accounts(std::slice::from_ref(&vm), &stale)
            .await
            .ok
    );
    let rows = sup.list_shared_accounts().await.unwrap();
    assert_eq!(rows[0]["ws_warm_target"], 15);
    assert_eq!(rows[0]["ws_warm_effective"], 3);
    changed["policy"]["wsWarmTarget"] = json!(0);
    fs::write(&file, changed.to_string()).unwrap();
    sup.upsert_shared_codex_account(&vm, &stale).await.unwrap();
    assert_eq!(
        sup.list_shared_accounts().await.unwrap()[0]["ws_warm_target"],
        0
    );
    sup.stop_shared_codex_kernel().await;
}

#[tokio::test]
async fn shared_request_limit_reload_updates_only_live_local_codex_accounts() {
    let _guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("limit");
    let root = &root_guard.0;
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.join("argv.log"));
    let mut sup = CodexKernelSupervisor::new(root.clone());
    sup.mode = CodexKernelMode::Shared;
    sup.bin_override = Some(bin);
    let dir = root.join("vms");
    fs::create_dir_all(&dir).unwrap();
    let vm = |id: &str| json!({"id": id, "status":"running", "platform":"openai", "codex":{}});
    let mut live = vm("vm-a");
    live["policy"] = json!({"maxSessions":1,"sessionsOverride":true});
    let mut down = vm("vm-b");
    down["codex"]["plan_type"] = json!("pro");
    down["status"] = json!("stopped");
    let mut remote = vm("vm-c");
    remote["node_id"] = json!("remote");
    for row in [live.clone(), down.clone(), remote, vm("vm-new")] {
        let id = row["id"].as_str().unwrap();
        fs::write(dir.join(format!("{id}.json")), row.to_string()).unwrap();
    }
    let routing = |mib| json!({"failover":{"max_request_mib":mib}});
    sup.reload_shared_request_limit(&routing(64)).await;
    assert!(!sup.shared_paths().sock_path.exists());
    let initial = [live, down, vm("vm-c"), vm("vm-missing")];
    assert!(
        sup.reconcile_shared_codex_accounts_verified(&initial, &routing(32), 2)
            .await
            .ok
    );
    let registered = sup.list_shared_accounts().await.unwrap();
    let limit =
        |id: &str| registered.iter().find(|a| a["ref"] == id).unwrap()["ws_warm_limit"].clone();
    assert_eq!(limit("vm-a"), 1);
    assert_eq!(limit("vm-b"), 30);
    let mut updated = initial[0].clone();
    updated["policy"] =
        json!({"sessionsOverride":false,"maxSessions":1,"maxConcurrency":5,"maxPrimarySessions":2});
    fs::write(dir.join("vm-a.json"), updated.to_string()).unwrap();
    for mib in [64, 16] {
        sup.reload_shared_request_limit(&routing(mib)).await;
        let accounts = sup.list_shared_accounts().await.unwrap();
        assert_eq!(accounts.len(), 4);
        for account in &accounts {
            let id = account["ref"].as_str().unwrap();
            assert_ne!(id, "vm-new");
            let expected = if id == "vm-a" { mib } else { 32 };
            if id == "vm-a" {
                assert_eq!(account["ws_warm_limit"], 2);
            } else if id == "vm-b" {
                assert_eq!(account["ws_warm_limit"], 30);
            }
            assert_eq!(
                account["max_request_bytes"],
                json!(expected * 1024 * 1024),
                "{id}"
            );
        }
    }
    sup.stop_shared_codex_kernel().await;
}

#[test]
fn credential_payload_keeps_contract_fields_and_ms_expiry() {
    let mut acc = test_credential("at");
    acc.insert("expires_at".into(), json!("2030-01-01T00:00:00Z"));
    let out = credential_put_payload(&acc);
    assert_eq!(out["expires_at"], json!(1_893_456_000_000u64));
    assert!(!out.contains_key("bogus") && !out.contains_key("id_token"));
    acc.insert("expires_at".into(), json!(1_893_456_000_000u64));
    assert_eq!(
        credential_put_payload(&acc)["expires_at"],
        json!(1_893_456_000_000u64)
    );
    acc.insert("expires_at".into(), Value::Null);
    assert!(!credential_put_payload(&acc).contains_key("expires_at"));
}

#[test]
fn slot_proxy_follows_resolve_slot_proxy() {
    let bound = json!({"proxy": {"url": "socks5h://u:p@h:1"}});
    assert_eq!(
        resolve_slot_proxy(&bound),
        ("socks5h://u:p@h:1".into(), true)
    );
    assert_eq!(resolve_slot_proxy(&json!({})), (String::new(), false));
    let env = |k: &str| (k == "ALL_PROXY").then(|| "socks5://10.0.0.1:7".to_owned());
    assert_eq!(local_egress_proxy_url_from(env), "socks5h://10.0.0.1:7");
    assert_eq!(local_egress_proxy_url_from(|_| None), "");
}

/// Local OAuth token endpoint for the real-kernel refresh (`test_endpoints` +
/// `oauth_token_url`): never reaches auth.openai.com. Answers every POST with a rotated
/// token pair and counts the calls.
async fn spawn_token_stub() -> (String, Arc<AtomicU64>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&calls);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                let _ = sock.read(&mut buf).await;
                // The kernel reads the new expiry from the access token's JWT `exp`
                // (`RefreshAck.expires_at`), so the stub hands out a JWT.
                let exp = now_ms() / 1000 + 3600;
                let b64 = |raw: &str| {
                    use base64::Engine as _;
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes())
                };
                let jwt = format!(
                    "{}.{}.sig",
                    b64(r#"{"alg":"none"}"#),
                    b64(&json!({"exp": exp, "n": n}).to_string())
                );
                let body = json!({
                    "access_token": jwt,
                    "refresh_token": format!("rt-rotated-{n}"),
                    "expires_in": 3600,
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/oauth/token"), calls)
}

#[tokio::test]
#[ignore = "requires KIN_CODEX_REAL_KERNEL_TEST_BIN pointing to a real kin-codex-kernel 0.5.9+ binary"]
async fn real_kin_codex_kernel_binary_end_to_end_smoke() {
    let bin = PathBuf::from(
        std::env::var("KIN_CODEX_REAL_KERNEL_TEST_BIN")
            .expect("KIN_CODEX_REAL_KERNEL_TEST_BIN must be set"),
    );
    assert!(
        is_executable_file(&bin),
        "binary not executable: {}",
        bin.display()
    );

    let root_guard = short_test_root("real");
    let root = root_guard.0.clone();
    let (token_url, token_calls) = spawn_token_stub().await;
    let mut supervisor = CodexKernelSupervisor::new(root.clone());
    supervisor.mode = CodexKernelMode::Shared;
    supervisor.bin_override = Some(bin.clone());
    supervisor.oauth_token_url = Some(token_url.clone());

    // 1. Probe real binary
    let probe = supervisor.probe_codex_kernel(&bin).await;
    assert!(
        probe.ok && probe.shared_abi2,
        "real probe failed: {probe:?}"
    );
    assert_eq!(probe.abi_version, 2);
    eprintln!(
        "[e2e] probe ok version={:?} abi={}",
        probe.version, probe.abi_version
    );

    // 2. Shared start + verified reconcile + PUT upsert
    let shared_handle = supervisor
        .ensure_shared_codex_kernel(&json!({}))
        .await
        .expect("real shared start failed");
    assert_eq!(shared_handle.abi_version, 2);
    eprintln!("[e2e] ensure_shared ok pid={:?}", shared_handle.pid);

    let vms = vec![
        json!({"id": "vm-01", "enabled": true}),
        json!({"id": "vm-codex-01", "enabled": true, "proxy": {"url": "socks5h://127.0.0.1:9"}}),
    ];
    let routing = json!({});
    let rec = supervisor
        .reconcile_shared_codex_accounts_verified(&vms, &routing, 2)
        .await;
    assert!(rec.ok, "real reconcile failed: {rec:?}");
    assert_eq!(rec.registered, 2);
    eprintln!("[e2e] reconcile ok registered={}", rec.registered);

    let gen_after_put = supervisor
        .upsert_shared_codex_account(&vms[0], &routing)
        .await
        .expect("real PUT upsert failed");
    assert!(gen_after_put >= 1);
    eprintln!("[e2e] upsert ok env_generation={gen_after_put}");

    // 3. Credential import (`CredentialPut`) → `CredentialAck`, twice (CAS generation).
    let ack1 = supervisor
        .push_shared_credential(&vms[0], &routing, &test_credential("at-real-1"))
        .await
        .expect("real CredentialPut #1 failed");
    assert_eq!(ack1.credential_generation, 1);
    let ack2 = supervisor
        .push_shared_credential(&vms[0], &routing, &test_credential("at-real-2"))
        .await
        .expect("real CredentialPut #2 failed");
    assert_eq!(ack2.credential_generation, 2);
    eprintln!(
        "[e2e] push_shared_credential ok generations={} -> {}",
        ack1.credential_generation, ack2.credential_generation
    );
    let health = supervisor.account_health("vm-01").await;
    assert_eq!(
        health
            .json
            .as_ref()
            .and_then(|j| j.get("credential_generation")),
        Some(&json!(2)),
        "health after import: {}",
        health.raw
    );

    // 4. Forced refresh (`OperationRequest { env_generation }`) against the local stub.
    let refreshed = supervisor
        .refresh_shared_account(&vms[0], &routing)
        .await
        .expect("real ops/refresh failed");
    assert_eq!(refreshed.credential_generation, 3);
    assert!(refreshed.expires_at.is_some_and(|ms| ms > now_ms()));
    assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    let cred_doc: Value = serde_json::from_str(
        &fs::read_to_string(supervisor.per_slot_paths("vm-01").cred_path).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cred_doc["accounts"][0]["refresh_token"],
        json!("rt-rotated-1")
    );
    // The gateway reads the refreshed access token back from this file (single writer):
    // it must be the new token whose JWT `exp` is the ack's `expires_at`.
    let access = cred_doc["accounts"][0]["access_token"].as_str().unwrap();
    let claims: Value = {
        use base64::Engine as _;
        let payload = access
            .split('.')
            .nth(1)
            .expect("refreshed access token is a JWT");
        serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        claims.get("exp").and_then(Value::as_u64).map(|s| s * 1000),
        refreshed.expires_at,
        "read-back access token is not the refreshed one"
    );
    eprintln!(
        "[e2e] refresh_shared_account ok credential_generation={} expires_at={:?}",
        refreshed.credential_generation, refreshed.expires_at
    );

    // 5. remove → same ref re-registers (tombstone), then from a fresh supervisor too.
    supervisor
        .stop_codex_kernel_and_wait("vm-codex-01")
        .await
        .expect("real DELETE account failed");
    let floor = *supervisor
        .generation_floors
        .lock()
        .get("vm-codex-01")
        .unwrap();
    let regen = supervisor
        .upsert_shared_codex_account(&vms[1], &routing)
        .await
        .expect("real re-PUT after tombstone failed");
    assert!(regen > floor);
    supervisor
        .remove_shared_codex_account("vm-codex-01")
        .await
        .unwrap();
    let mut restarted = CodexKernelSupervisor::new(root.clone());
    restarted.mode = CodexKernelMode::Shared;
    restarted.bin_override = Some(bin.clone());
    restarted.oauth_token_url = Some(token_url);
    let regen2 = restarted
        .upsert_shared_codex_account(&vms[1], &routing)
        .await
        .expect("real re-PUT over tombstone from a fresh supervisor failed");
    assert!(regen2 > regen);
    eprintln!("[e2e] remove + re-upsert ok floor={floor} regen={regen} after_restart={regen2}");

    supervisor.stop_shared_codex_kernel().await;
    eprintln!("[e2e] stop ok");

    // 3. Per-slot ABI 1 start + stop
    let ps_handle = supervisor
        .ensure_per_slot_codex_kernel(&json!({"id": "vm-perslot-01"}), &routing)
        .await
        .expect("real per-slot start failed");
    assert_eq!(ps_handle.mode, CodexKernelMode::PerSlot);
    assert_eq!(ps_handle.abi_version, 1);
    supervisor
        .stop_per_slot_codex_kernel("vm-perslot-01")
        .await
        .expect("real per-slot stop failed");
}

#[test]
fn build_shared_account_spec_normalizes_socks5_proxy_urls_and_local_egress() {
    let root_guard = short_test_root("spec-proxy");
    let supervisor = CodexKernelSupervisor::new(root_guard.0.clone());
    let routing = json!({});

    let cases = [
        (
            "vm-node-external",
            json!({"id":"vm-node-external", "node_id":"offline", "proxy":{"url":"socks5://127.0.0.1:1080"}}),
            "socks5h://127.0.0.1:1080",
            true,
        ),
        (
            "vm-socks5-url",
            json!({
                "id": "vm-socks5-url",
                "proxy": { "url": "socks5://alice:s3cr%40t@proxy.example.com:1080" }
            }),
            "socks5h://alice:s3cr%40t@proxy.example.com:1080",
            true,
        ),
        (
            "vm-socks5-host-port",
            json!({
                "id": "vm-socks5-host-port",
                "proxy": {
                    "host": "2001:DB8::1",
                    "port": 1080,
                    "scheme": "SOCKS5",
                    "username": "u1",
                    "password": "p@1"
                }
            }),
            "socks5h://u1:p%401@[2001:db8::1]:1080",
            true,
        ),
        (
            "vm-http-url",
            json!({
                "id": "vm-http-url",
                "proxy": { "url": "http://10.0.0.2:8080" }
            }),
            "http://10.0.0.2:8080",
            true,
        ),
        (
            "vm-local-egress",
            json!({
                "id": "vm-local-egress",
                "proxy": { "id": "px-local", "host": "local", "port": 0 }
            }),
            "",
            false,
        ),
    ];

    for (_name, vm, expected_url, expected_required) in cases {
        let spec = supervisor.build_shared_account_spec(&vm, &routing).unwrap();
        assert_eq!(
            spec.get("proxy_url").and_then(Value::as_str),
            Some(expected_url),
            "unexpected proxy_url for {vm}"
        );
        assert_eq!(
            spec.get("proxy_required").and_then(Value::as_bool),
            Some(expected_required),
            "unexpected proxy_required for {vm}"
        );
    }
}

#[test]
fn build_shared_account_spec_does_not_disable_invalid_bound_proxy() {
    let root_guard = short_test_root("spec-invalid-proxy");
    let supervisor = CodexKernelSupervisor::new(root_guard.0.clone());
    let raw_url = "socks5://proxy.example.com:65536";
    let vm = json!({
        "id": "vm-invalid-bound-proxy",
        "proxy": { "id": "px-invalid", "url": raw_url }
    });
    let spec = supervisor
        .build_shared_account_spec(&vm, &json!({}))
        .unwrap();
    assert_eq!(spec["proxy_required"], true);
    assert_eq!(spec["proxy_url"], raw_url);
}

#[tokio::test]
async fn per_slot_start_normalizes_socks5_proxy_url_in_codex_kernel_json() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("slot-proxy");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let mut supervisor = CodexKernelSupervisor::new(root);
    supervisor.mode = CodexKernelMode::PerSlot;
    supervisor.bin_override = Some(bin);

    let vm = json!({
        "id": "vm-slot-socks5",
        "proxy": { "url": "socks5://user:p%40ss@127.0.0.1:1080" }
    });
    let routing = json!({});

    let _handle = supervisor
        .ensure_per_slot_codex_kernel(&vm, &routing)
        .await
        .expect("per-slot kernel with socks5 proxy must start");
    let cfg_raw: Value = serde_json::from_str(
        &fs::read_to_string(&supervisor.per_slot_paths("vm-slot-socks5").cfg_path).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cfg_raw.get("proxy_url").and_then(Value::as_str),
        Some("socks5h://user:p%40ss@127.0.0.1:1080")
    );
    assert_eq!(
        cfg_raw.get("proxy_required").and_then(Value::as_bool),
        Some(true)
    );

    supervisor
        .stop_per_slot_codex_kernel("vm-slot-socks5")
        .await
        .unwrap();
}

/// A real `SlotLifecycle` over `root` whose runtime drives `sup`.
mod codex_lifecycle {
    use super::*;
    use vm2_slot::jscompat_local::json::{JsObject, JsValue};
    use vm2_slot::json_bridge::to_serde;
    use vm2_slot::lifecycle::create::CreateEnv;
    use vm2_slot::lifecycle::remove::IdentitySource;
    use vm2_slot::lifecycle::{
        Boot, BoxFut, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink,
        PanelPort, Reloaded, SchedulerPort, SlotLifecycle, SlotRuntime, StepError, VmPgMirror,
        WatchdogPort,
    };
    use vm2_slot::machine_spec::{MachineRandom, SystemRandom};
    use vm2_slot::trash::SlotTrash;
    use vm2_slot::util::SystemClock;
    use vm2_slot::vm_file::VmStore;

    pub(super) struct E2eEnv;
    impl CreateEnv for E2eEnv {
        fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn local_crag_supported(&self) -> bool {
            false
        }
        fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
            Ok(())
        }
        fn computer_pack(
            &self,
            _probe: &JsObject,
            _live: &[JsObject],
        ) -> Result<JsObject, (String, String)> {
            Ok(JsObject::new())
        }
        fn ensure_slot(
            &self,
            id: &str,
            display_name: Option<&str>,
            created_at: &str,
        ) -> Option<(String, f64)> {
            self.ensure_slot_for_provider(id, "anthropic", display_name, created_at)
        }
        fn ensure_slot_for_provider(
            &self,
            _id: &str,
            provider: &str,
            _display_name: Option<&str>,
            _created_at: &str,
        ) -> Option<(String, f64)> {
            Some((
                if provider == "openai" {
                    "vm-c-01".into()
                } else {
                    "vm-a-01".into()
                },
                1.0,
            ))
        }
        fn picked_proxy_state(
            &self,
            proxy_id: &str,
            _owner: Option<&str>,
            _role: &str,
        ) -> Option<bool> {
            Some(proxy_id == "px-e2e")
        }
        fn random(&self) -> &dyn MachineRandom {
            &SystemRandom
        }
    }

    /// Runs with the slot id inside `power_on`, right before the runtime start.
    pub(super) type BeforeStart = Box<dyn Fn(&str) + Send + Sync>;

    struct SupRuntime {
        sup: Arc<CodexKernelSupervisor>,
        routing: Value,
        before_start: Option<BeforeStart>,
    }
    impl SlotRuntime for SupRuntime {
        fn start_ready<'a>(
            &'a self,
            vm: &'a JsObject,
            _opts: vm2_slot::lifecycle::StartOpts,
        ) -> BoxFut<'a, Boot> {
            let v = to_serde(&JsValue::Object(vm.clone()));
            Box::pin(async move {
                match self.sup.ensure_codex_kernel(&v, &self.routing).await {
                    Ok(_) => {
                        let mut rt = JsObject::new();
                        rt.set("type", "host");
                        rt.set("stopped", false);
                        Boot {
                            ok: true,
                            runtime: Some(rt),
                            ..Boot::default()
                        }
                    }
                    Err(e) => Boot {
                        ok: false,
                        code: Some("codex_kernel_start_failed".into()),
                        error: Some(e),
                        ..Boot::default()
                    },
                }
            })
        }
        fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            Box::pin(async move {
                match self.sup.stop_codex_kernel_and_wait(&id).await {
                    Ok(()) => {
                        let mut rt = JsObject::new();
                        rt.set("type", "host");
                        rt.set("stopped", true);
                        Halt {
                            ok: true,
                            action: "stopped".into(),
                            runtime: Some(rt),
                            ..Halt::default()
                        }
                    }
                    Err(e) => Halt {
                        ok: false,
                        error: Some(e),
                        ..Halt::default()
                    },
                }
            })
        }
        fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
            let v = to_serde(&JsValue::Object(vm.clone()));
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            Box::pin(async move {
                if let Err(e) = self.sup.stop_codex_kernel_and_wait(&id).await {
                    return Reloaded {
                        ok: false,
                        code: Some("codex_kernel_reload_failed".into()),
                        error: Some(e),
                        ..Reloaded::default()
                    };
                }
                match self.sup.ensure_codex_kernel(&v, &self.routing).await {
                    Ok(_) => Reloaded {
                        ok: true,
                        action: "reloaded".into(),
                        ..Reloaded::default()
                    },
                    Err(e) => Reloaded {
                        ok: false,
                        code: Some("codex_kernel_start_failed".into()),
                        error: Some(e),
                        ..Reloaded::default()
                    },
                }
            })
        }
        fn destroy<'a>(&'a self, vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            Box::pin(async move {
                match self.sup.stop_codex_kernel_and_wait(&id).await {
                    Ok(()) => Destroy {
                        ok: true,
                        action: "absent".into(),
                        ..Destroy::default()
                    },
                    Err(e) => Destroy {
                        ok: false,
                        http_status: Some(500),
                        code: Some("codex_kernel_stop_failed".into()),
                        error: Some(e),
                        ..Destroy::default()
                    },
                }
            })
        }
        fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
            Box::pin(async {
                Diagnosis {
                    ok: true,
                    ..Diagnosis::default()
                }
            })
        }
        fn seed_fresh_home<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
        fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
            Ok(())
        }
        fn fill_timezone<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()> {
            if let Some(hook) = &self.before_start {
                hook(vm_id);
            }
            Box::pin(async {})
        }
        fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct E2eExit(Arc<VmStore>);
    impl ExitPort for E2eExit {
        fn boot(
            &self,
            _vm_id: &str,
            _kind: vm2_slot::exit_control::BootKind,
            _owner: Option<&str>,
        ) -> Result<Option<vm2_slot::exit_control::ExitAudit>, vm2_slot::exit_control::ControlError>
        {
            Ok(None)
        }
        fn check_boot(
            &self,
            _vm_id: &str,
            _owner: Option<&str>,
        ) -> Result<(), vm2_slot::exit_control::ControlError> {
            Ok(())
        }
        fn create_exit(
            &self,
            vm_id: &str,
            _owner: Option<&str>,
        ) -> Result<Option<vm2_slot::exit_control::ExitAudit>, vm2_slot::exit_control::ControlError>
        {
            self.create_bind(vm_id, "px-e2e")
        }
        fn create_bind(
            &self,
            vm_id: &str,
            proxy_id: &str,
        ) -> Result<Option<vm2_slot::exit_control::ExitAudit>, vm2_slot::exit_control::ControlError>
        {
            let pid = proxy_id.to_owned();
            if let Ok(Some(mut r)) = self.0.read(vm_id) {
                let mut p = JsObject::new();
                p.set("id", pid.as_str());
                p.set("url", "socks5://127.0.0.1:1080");
                r.set("proxy", p);
                let _ = self.0.write_exit(vm_id, &r);
            }
            Ok(None)
        }
        fn slot_deleted(&self, _vm_id: &str) {}
        fn release_create(&self, _vm_id: &str) {}
    }

    struct Noop;
    impl VmPgMirror for Noop {
        fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }
    impl LifecycleSink for Noop {
        fn record_event(&self, _event: JsObject) {}
        fn credential_state_change(&self, _event: JsObject) {}
        fn credential_ended(&self, _event: JsObject) {}
    }
    impl SchedulerPort for Noop {
        fn unrest_node(&self, _node_key: &str) {}
        fn notify_capacity(&self, _key: &str) {}
        fn delete_sticky(&self, _node_type: &str, _node_id: &str) {}
        fn mark_slot_inactive(&self, _vm_id: &str, _provider: &str) {}
        fn reset_session_state(
            &self,
            _vm_id: &str,
            _account_id: Option<&str>,
            _epoch: Option<f64>,
        ) {
        }
    }
    impl WatchdogPort for Noop {
        fn hold(&self, _vm_id: &str, _tag: &str) {}
        fn release(&self, _vm_id: &str, _tag: &str) {}
        fn reset(&self, _vm_id: &str) -> bool {
            false
        }
        fn release_install_hold(&self, _vm_id: &str) {}
    }
    impl CredentialPort for Noop {
        fn has_schedulable_credential(&self, _vm: &JsObject) -> bool {
            false
        }
        fn invalidate_live_cache(&self) {}
    }
    impl PanelPort for Noop {
        fn supplier_tag_remove(&self, _vm_id: &str) {}
        fn test_schedule_remove(&self, _vm_id: &str) {}
        fn active_cleared(&self) {}
    }
    impl IdentitySource for Noop {
        fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
            Ok(JsObject::new())
        }
        fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
            JsObject::new()
        }
        fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
            fp.clone()
        }
        fn rotate_machine_profile(
            &self,
            _prev: &JsObject,
            _nonce: &str,
            _tz: &JsValue,
            _loc: Option<&JsValue>,
        ) -> JsObject {
            JsObject::new()
        }
        fn nonce_hex(&self) -> String {
            "deadbeef01234567".into()
        }
    }

    pub(super) fn build(root: &Path, sup: Arc<CodexKernelSupervisor>) -> Arc<SlotLifecycle> {
        build_with(root, sup, None)
    }

    pub(super) fn build_with(
        root: &Path,
        sup: Arc<CodexKernelSupervisor>,
        before_start: Option<BeforeStart>,
    ) -> Arc<SlotLifecycle> {
        let clock = Arc::new(SystemClock);
        let root_str = root.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let noop = Arc::new(Noop);
        SlotLifecycle::new(Deps {
            project_root: root_str,
            store: store.clone(),
            trash: Arc::new(SlotTrash::new(
                root.to_string_lossy().to_string(),
                clock.clone(),
            )),
            runtime: Arc::new(SupRuntime {
                sup,
                routing: json!({}),
                before_start,
            }),
            exit: Arc::new(E2eExit(store.clone())),
            mirror: noop.clone(),
            events: noop.clone(),
            scheduler: noop.clone(),
            watchdog: noop.clone(),
            credentials: noop.clone(),
            panel: noop.clone(),
            identity: noop,
            clock,
            env: vm2_slot::env::SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        })
    }
}

/// End-to-end pure Rust control plane Codex closure:
/// create Codex host slot (`SlotLifecycle::create` + `BodyFactory`) -> panel projection
/// (`summarize_vm_with_routing`) -> shared `CodexKernelSupervisor` registration + `CredentialPut`
/// + `account_health` + `ops/refresh` -> `stop` + `delete` (no `CodexUnsupported` / `invalid_runtime_type`).
#[tokio::test]
async fn codex_pure_rust_create_project_register_refresh_delete_closure() {
    use codex_lifecycle::E2eEnv;
    use vm2_slot::jscompat_local::json::{JsObject, JsValue};
    use vm2_slot::json_bridge::to_serde;
    use vm2_slot::lifecycle::SlotCmd;
    use vm2_slot::lifecycle::create::{BodyFactory, Caller, CreateDefaults, CreateSpec};

    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("cp-e2e");
    let root = root_guard.0.clone();
    fs::create_dir_all(root.join("vms")).unwrap();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let mut sup_inner = CodexKernelSupervisor::new(root.clone());
    sup_inner.mode = CodexKernelMode::Shared;
    sup_inner.bin_override = Some(bin);
    let sup = Arc::new(sup_inner);

    let lc = codex_lifecycle::build(&root, Arc::clone(&sup));
    let store = Arc::clone(&lc.deps.store);

    // 1. Create Codex slot via pure-Rust BodyFactory + SlotLifecycle::create.
    let mut body = JsObject::new();
    body.set("platform", "openai");
    body.set("proxy_id", "px-e2e");
    body.set("max_concurrency", 3.0);
    body.set("max_sessions", 6.0);
    let factory = BodyFactory {
        body,
        routing: JsValue::Object(JsObject::new()),
        caller: Caller {
            role: "admin".into(),
            ..Default::default()
        },
        env: &E2eEnv,
        now_ms: now_ms() as i64,
        defaults: CreateDefaults::default(),
    };
    let done = lc
        .create(CreateSpec::default(), &factory)
        .await
        .expect("create codex slot");
    let vm_obj = done.vm.expect("vm created");
    let vm_val = to_serde(&JsValue::Object(vm_obj));
    let vm_id = vm_val["id"].as_str().unwrap().to_owned();
    assert_eq!(vm_val["status"], json!("running"));
    assert_eq!(vm_val["slot_code"], json!("vm-c-01"));

    // 2. Project slot summary through vm2-panel `summarize_vm_with_routing`.
    let summary = vm2_panel::handlers::slots::summary::summarize_vm_with_routing(
        &vm_val,
        now_ms() as f64,
        Some(&json!({})),
    );
    assert_eq!(summary["platform"], json!("openai"));
    assert_eq!(summary["family"], json!("codex"));
    assert_eq!(summary["codex_kernel"], json!(true));
    assert_eq!(summary["runtime_type"], json!("host"));
    assert_eq!(summary["slot_code"], json!("vm-c-01"));

    // 3. Verify the slot was registered in the shared 0.5.9 daemon and push + refresh credentials.
    let health0 = sup.account_health(&vm_id).await;
    assert!(health0.ok, "shared daemon account health: {}", health0.raw);
    let ack = sup
        .push_shared_credential(&vm_val, &json!({}), &test_credential("at-cp-1"))
        .await
        .expect("push credential to shared daemon");
    assert_eq!(ack.credential_generation, 1);
    assert!(crate::cp_wire::slotexec::has_schedulable_credential(
        &root, &vm_val
    ));
    let refreshed = sup
        .refresh_shared_account(&vm_val, &json!({}))
        .await
        .expect("refresh via shared daemon");
    assert_eq!(refreshed.credential_generation, 2);

    // 4. Reload (re-upsert) -> Stop (remove from shared daemon) -> Delete cleanly.
    lc.execute(&vm_id, SlotCmd::Reload)
        .await
        .expect("reload codex slot");
    lc.execute(
        &vm_id,
        SlotCmd::Stop {
            actor: "admin".into(),
        },
    )
    .await
    .expect("stop codex slot");
    let del = lc
        .execute(
            &vm_id,
            SlotCmd::Delete {
                force: false,
                actor: "admin".into(),
            },
        )
        .await
        .expect("delete codex slot");
    assert_eq!(del.status, 200);
    assert!(!store.exists(&vm_id));
    sup.stop_shared_codex_kernel().await;
}

#[tokio::test]
async fn shared_spec_and_per_slot_config_resolve_client_environment_from_computer_profile() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("profile-identity");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let install_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let comp_dir = root.join("data").join("computers").join("vm-prof-01");
    fs::create_dir_all(&comp_dir).unwrap();
    fs::write(
        comp_dir.join("computer-profile.json"),
        json!({
            "schema_version": 2,
            "provider": "codex",
            "platform": "linux",
            "env_id": "vm-prof-01",
            "device": {
                "installation_id": install_id,
                "os_id": "fedora",
                "os_version": "41",
                "os_release": { "id": "fedora", "version_id": "41" },
                "machine": "x86_64",
                "term": "xterm-256color"
            },
            "codex": {
                "client_environment": {
                    "term_program": "WezTerm"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut supervisor = CodexKernelSupervisor::new(root.clone());
    let vm = json!({
        "id": "vm-prof-01",
        "proxy": { "id": "px-local", "kind": "local" }
    });
    let routing = json!({});

    // Shared AccountEnv picks up installation_id + telemetry_runtime from computer-profile.json.
    let spec = supervisor.build_shared_account_spec(&vm, &routing).unwrap();
    assert_eq!(spec["device_id"], install_id);
    assert_eq!(
        spec["telemetry_runtime"],
        json!({
            "runtime_os": "linux",
            "runtime_os_version": "41",
            "runtime_arch": "x86_64"
        })
    );

    // Per-slot codex-kernel.json also includes client_environment with codex override.
    supervisor.mode = CodexKernelMode::PerSlot;
    supervisor.bin_override = Some(bin);
    let _handle = supervisor
        .ensure_per_slot_codex_kernel(&vm, &routing)
        .await
        .expect("per-slot kernel with computer profile must start");
    let cfg_raw: Value = serde_json::from_str(
        &fs::read_to_string(&supervisor.per_slot_paths("vm-prof-01").cfg_path).unwrap(),
    )
    .unwrap();
    assert_eq!(cfg_raw["device_id"], install_id);
    assert_eq!(
        cfg_raw["client_environment"],
        json!({
            "os_release": { "id": "fedora", "version_id": "41" },
            "machine": "x86_64",
            "term": "xterm-256color",
            "term_program": "WezTerm"
        })
    );
    assert_eq!(
        cfg_raw["telemetry_runtime"],
        json!({
            "runtime_os": "linux",
            "runtime_os_version": "41",
            "runtime_arch": "x86_64"
        })
    );
    supervisor
        .stop_per_slot_codex_kernel("vm-prof-01")
        .await
        .unwrap();
}

#[test]
fn shared_warm_limits_follow_openai_policy() {
    let limits = |r: &Value| {
        build_shared_kernel_config_doc_with_routing(
            Path::new("test.sock"),
            "test",
            None,
            Some(r),
        )["ws_limits"]
            .clone()
    };
    let defaults = limits(&json!({}));
    assert_eq!(defaults["warm_target"], 0);
    assert_eq!(defaults["warm_account_limit"], 0);
    assert_eq!(defaults["sticky_ttl_ms"], 3_600_000);
    let mut r = json!({
        "codex":{"quota":{"max_sessions":8.0,"daily_session_limit":1},"ws_limits":{"warm_target":0}},
        "vendors":{"openai":{"scheduler":{"max_primary_sessions":6,"account_max_concurrency":4},
            "session":{"enabled":true,"session_ttl_seconds":86400}}}
    });
    let ws = limits(&r);
    assert_eq!(ws["sticky_ttl_ms"], 86_400_000);
    assert_eq!(ws["warm_target"], 0);
    assert_eq!(ws["warm_account_limit"], 4);
    r["vendors"]["openai"]["scheduler"]["account_max_concurrency"] = Value::Null;
    assert_eq!(limits(&r)["warm_account_limit"], 6);
    r["vendors"]["openai"]["scheduler"]["max_primary_sessions"] = Value::Null;
    assert_eq!(limits(&r)["warm_account_limit"], 8);
    r["vendors"]["openai"]["session"]["enabled"] = json!(false);
    r["codex"]["ws_limits"]["warm_target"] = json!(50);
    r["codex"]["upstream_transport"] = json!("http");
    let ws = limits(&r);
    assert_eq!(ws["sticky_ttl_ms"], 0);
    assert_eq!(ws["warm_target"], 0);
}

#[test]
fn shared_and_per_slot_kernel_config_emit_ws_and_ingress_limits() {
    let cfg = build_shared_kernel_config_doc_with_routing(
        Path::new("/tmp/codex.sock"),
        "tok-1",
        None,
        None,
    );
    assert_eq!(cfg["ws_limits"]["warm_target"], 0); // No implicit legacy default, even on probe.
    assert_eq!(cfg["ws_limits"]["fallback_after_ms"], 800);
    assert_eq!(cfg["ws_limits"]["proxy_retries_per_second"], 8);
    assert_eq!(cfg["ws_limits"]["read_idle_ms"], 1_200_000);
    assert_eq!(cfg["ws_limits"]["max_age_ms"], 3_300_000);
    assert_eq!(cfg["ws_limits"]["idle_ttl_ms"], 240_000);
    assert_eq!(cfg["ingress_limits"]["requests"], 128);
    assert_eq!(cfg["ingress_limits"]["body_mib"], 256);
    assert_eq!(cfg["ingress_limits"]["images"], 4);

    let routing = json!({
        "codex": {
            "ws_limits": {"fallback_after_ms": 650, "proxy_retries_per_second": 12},
            "ingress_limits": {"requests": 256, "images": 8}
        }
    });
    let ws = default_codex_ws_limits_json(Some(&routing));
    assert_eq!(ws["fallback_after_ms"], 650);
    assert_eq!(ws["proxy_retries_per_second"], 12);
    assert_eq!(ws["idle_ttl_ms"], 240_000);
    let ing = default_codex_ingress_limits_json(Some(&routing));
    assert_eq!(ing["requests"], 256);
    assert_eq!(ing["body_mib"], 256);
    assert_eq!(ing["images"], 8);
}

#[cfg(unix)]
#[tokio::test]
async fn promoted_stream_finishes_after_old_gateway_and_kernel_exit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root = short_test_root("stream-bg");
    let bin = root.0.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.0.join("argv.log"));
    let routing_file = root.0.join("routing.json");
    fs::write(&routing_file, b"{}").unwrap();
    let supervisor = |listen_port| {
        let mut sup = CodexKernelSupervisor::for_gateway(&crate::config::GatewayConfig {
            project_root: root.0.clone(),
            routing_file: routing_file.clone(),
            bluegreen_enabled: true,
            listen_port,
            ..Default::default()
        });
        sup.mode = CodexKernelMode::Shared;
        sup.bin_override = Some(bin.clone());
        sup
    };
    let old = supervisor(8788);
    let new = supervisor(8789);
    let original = old.ensure_shared_codex_kernel(&json!({})).await.unwrap();
    let slots = [json!({"id":"vm-bg", "enabled":true})];
    let ready = new
        .reconcile_shared_codex_accounts_verified(&slots, &json!({}), 1)
        .await;
    assert!(ready.ok, "{ready:?}");
    let active = new.ensure_shared_codex_kernel(&json!({})).await.unwrap();
    assert_ne!(active.pid, original.pid);
    let mut stream = tokio::net::UnixStream::connect(&active.socket_path)
        .await
        .unwrap();
    let request = format!(
        "GET /test-stream HTTP/1.1\r\nHost: local\r\nX-Kin-Internal-Token: {}\r\n\r\n",
        active.token.unwrap()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !response.ends_with(b"first") {
            response.push(stream.read_u8().await.unwrap());
            assert!(response.len() < 1024);
        }
    })
    .await
    .unwrap();
    old.shutdown_after_handover().await;
    drop(old);
    assert!(
        tokio::net::UnixStream::connect(original.socket_path)
            .await
            .is_err()
    );
    stream.write_all(b"+").await.unwrap();
    let mut tail = [0; 5];
    stream.read_exact(&mut tail).await.unwrap();
    assert_eq!(&tail, b"final");
    new.stop_all_codex_kernels().await;
}

#[cfg(unix)]
#[tokio::test]
async fn draining_owner_preserves_adopted_kernel_and_early_hup_allows_later_recovery() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root = short_test_root("shared-bg");
    let bin = root.0.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &root.0.join("argv.log"));
    let supervisor = || {
        let mut sup = CodexKernelSupervisor::new(root.0.clone());
        sup.mode = CodexKernelMode::Shared;
        sup.bin_override = Some(bin.clone());
        sup
    };
    let old = supervisor();
    let new = supervisor();
    let original = old.ensure_shared_codex_kernel(&json!({})).await.unwrap();
    let key = socket_stat_key(&original.socket_path).unwrap();
    let slots = [json!({"id": "vm-bg", "enabled": true})];
    let routing = json!({});
    let adopted = new
        .reconcile_shared_codex_accounts_verified(&slots, &routing, 1)
        .await;
    assert!(adopted.ok, "{adopted:?}");
    assert_eq!(
        new.ensure_shared_codex_kernel(&json!({}))
            .await
            .unwrap()
            .pid,
        original.pid
    );

    for inflight in [0, 1] {
        let early = new
            .recycle_stale_codex_kernels(true, inflight, &slots, &routing)
            .await;
        assert_eq!(early.deferred, ["shared"]);
        assert_eq!(early.to_handover_value()["verified"], false);
    }
    old.shutdown_after_handover().await;
    assert_eq!(socket_stat_key(&original.socket_path), Some(key));
    assert!(new.account_health("vm-bg").await.ok);
    assert_eq!(
        new.ensure_shared_codex_kernel(&json!({}))
            .await
            .unwrap()
            .pid,
        original.pid
    );

    // Simulate the old container finally exiting after the early notification.
    old.stop_shared_codex_kernel().await;
    let recovered = new
        .recycle_stale_codex_kernels(true, 0, &slots, &routing)
        .await;
    assert!(
        recovered.is_verified_complete() && recovered.recycled_shared,
        "{recovered:?}"
    );
    assert!(new.account_health("vm-bg").await.ok);
    new.stop_all_codex_kernels().await;
}

#[cfg(unix)]
#[tokio::test]
async fn real_kin_codex_kernel_blue_green_handover_takeover() {
    let bin = std::env::var("KIN_CODEX_REAL_KERNEL_TEST_BIN")
        .ok()
        .map(PathBuf::from)
        .filter(|p| is_executable_file(p));
    let Some(bin) = bin else {
        eprintln!(
            "skipping real_kin_codex_kernel_blue_green_handover_takeover: KIN_CODEX_REAL_KERNEL_TEST_BIN unset"
        );
        return;
    };

    let root_guard = short_test_root("bg-real");
    let root = root_guard.0.clone();
    let paths = SharedCodexKernelPaths::for_project(&root);
    fs::create_dir_all(&paths.run_dir).unwrap();

    // 1. Process A (old color, e.g. Node blue) runs a real `kin-codex-kernel --shared` holding
    //    `codex-shared-kernel.sock` AND `codex-shared-kernel.sock.lock` with its own token.
    let old_token = "old-blue-token-0123456789abcdef0123456789abcdef";
    let old_cfg_path = paths.run_dir.join("old-blue-shared.json");
    let old_cfg = json!({
        "socket_path": paths.sock_path.to_string_lossy(),
        "internal_token": old_token,
        "max_accounts": 1024,
        "breaker_cooldown_ms": 30000,
        "test_endpoints": false,
    });
    fs::write(&old_cfg_path, serde_json::to_vec_pretty(&old_cfg).unwrap()).unwrap();
    let mut old_child = Command::new(&bin)
        .arg("--shared")
        .arg(&old_cfg_path)
        .env_clear()
        .envs(codex_kernel_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn old color real kin-codex-kernel");

    // Wait until Process A's shared kernel is listening & healthy.
    let mut old_ready = false;
    for _ in 0..60 {
        if paths.sock_path.exists() {
            let h = codex_uds_json_request(
                &paths.sock_path,
                Method::GET,
                "/internal/health",
                Some(old_token),
                None,
                Duration::from_millis(1_000),
            )
            .await;
            if h.ok {
                old_ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        old_ready,
        "Process A real kin-codex-kernel must start cleanly"
    );

    // 2. Process B (new color Rust green) starts as Standby -> SIGUSR2 promotes while Process A
    //    is STILL alive with a different token -> Process B must fail closed without unlinking
    //    Process A's live socket!
    let mut sup_b = CodexKernelSupervisor::new(root.clone());
    sup_b.mode = CodexKernelMode::Shared;
    sup_b.bin_override = Some(bin.clone());
    let vms = vec![
        json!({"id": "vm-bg-01", "enabled": true}),
        json!({"id": "vm-bg-02", "enabled": true}),
    ];
    let routing = json!({});

    let overlap_res = sup_b
        .reconcile_shared_codex_accounts_verified(&vms, &routing, 1)
        .await;
    assert!(
        !overlap_res.ok,
        "SIGUSR2 overlap while Process A holds socket with old token must fail closed"
    );
    sup_b
        .startup_reconcile_incomplete
        .store(true, Ordering::Release);
    assert!(
        paths.sock_path.exists(),
        "Process B must NEVER unlink Process A's live shared socket"
    );
    let old_still_ok = codex_uds_json_request(
        &paths.sock_path,
        Method::GET,
        "/internal/health",
        Some(old_token),
        None,
        Duration::from_millis(1_000),
    )
    .await;
    assert!(
        old_still_ok.ok,
        "Process A's shared kernel must remain healthy during SIGUSR2 overlap"
    );

    // 3. Process A exits cleanly (SIGTERM -> wait), releasing `codex-shared-kernel.sock.lock`.
    let _ = send_signal(old_child.id(), libc::SIGTERM);
    let _ = old_child.wait();

    // 4. SIGHUP exclusive pass fires on Process B (`recycle_stale_codex_kernels`):
    //    Process B MUST cleanly spawn real `kin-codex-kernel --shared` without colliding on
    //    `.sock.lock`, pass `/internal/health` + `/internal/v1/describe`, and register all slots!
    let recycle = sup_b
        .recycle_stale_codex_kernels(true, 0, &vms, &routing)
        .await;
    assert!(
        recycle.failed.is_empty(),
        "SIGHUP handover recovery must succeed with zero failures: {recycle:?}, log={:?}",
        fs::read_to_string(&paths.log_path).ok()
    );
    assert!(
        recycle.recycled_shared,
        "SIGHUP handover recovery must start and verify shared daemon: {recycle:?}"
    );
    let log_text = fs::read_to_string(&paths.log_path).unwrap_or_default();
    assert!(
        !log_text.contains("kernel socket is owned by another process"),
        "real kin-codex-kernel must NEVER hit lock collision with supervisor: {log_text}"
    );

    // 5. Verify both Codex slots are registered and pass health checks on Process B's daemon.
    for id in ["vm-bg-01", "vm-bg-02"] {
        let h = sup_b.account_health(id).await;
        assert!(
            h.ok,
            "registered slot {id} must be healthy after blue->green handover: {}",
            h.raw
        );
    }

    sup_b.stop_all_codex_kernels().await;
}

#[cfg(unix)]
#[tokio::test]
async fn p2_2_premature_exit_classifies_error_without_leaking_raw_kernel_log() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("redact");
    let root = root_guard.0.clone();
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(
        &bin,
        "#!/bin/sh\necho 'kernel socket is owned by another process: Bearer sk-secret-raw-log-token-9999 /etc/shadow' >&2\nexit 1\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut sup = CodexKernelSupervisor::new(root);
    sup.mode = CodexKernelMode::Shared;
    sup.bin_override = Some(bin);

    let err = sup
        .ensure_shared_codex_kernel(&json!({}))
        .await
        .unwrap_err();
    assert!(
        err.contains("socket_owned_by_another_process"),
        "expected classified reason code in error: {err}"
    );
    assert!(
        !err.contains("sk-secret-raw-log-token-9999") && !err.contains("/etc/shadow"),
        "P2-2: raw kernel log output must NEVER escape into returned error: {err}"
    );

    let last_err = sup.shared_kernel_info()["last_error"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    assert!(last_err.contains("socket_owned_by_another_process"));
    assert!(
        !last_err.contains("sk-secret-raw-log-token-9999") && !last_err.contains("/etc/shadow"),
        "P2-2: raw kernel log output must NEVER escape into shared_kernel_info.last_error: {last_err}"
    );

    assert_eq!(
        classify_kernel_premature_exit(Some("socket is listening on path")),
        "socket_already_listening"
    );
    assert_eq!(
        classify_kernel_premature_exit(Some("secret=abcd1234 unexpected crash")),
        "exited_prematurely"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn p2_2_real_kin_codex_kernel_overlap_retry_recovers_while_old_exits_mid_retry() {
    let bin = std::env::var("KIN_CODEX_REAL_KERNEL_TEST_BIN")
        .ok()
        .map(PathBuf::from)
        .filter(|p| is_executable_file(p));
    let Some(bin) = bin else {
        eprintln!(
            "skipping p2_2_real_kin_codex_kernel_overlap_retry_recovers_while_old_exits_mid_retry: KIN_CODEX_REAL_KERNEL_TEST_BIN unset"
        );
        return;
    };

    let root_guard = short_test_root("bg-retry");
    let root = root_guard.0.clone();
    let paths = SharedCodexKernelPaths::for_project(&root);
    fs::create_dir_all(&paths.run_dir).unwrap();

    // 1. Spawn real Process A (`kin-codex-kernel --shared`) with old color's token.
    let old_token = "old-overlap-token-0123456789abcdef0123456789abcdef";
    let old_cfg_path = paths.run_dir.join("old-overlap-shared.json");
    let old_cfg = json!({
        "socket_path": paths.sock_path.to_string_lossy(),
        "internal_token": old_token,
        "max_accounts": 1024,
        "breaker_cooldown_ms": 30000,
        "test_endpoints": false,
    });
    fs::write(&old_cfg_path, serde_json::to_vec_pretty(&old_cfg).unwrap()).unwrap();
    let mut old_child = Command::new(&bin)
        .arg("--shared")
        .arg(&old_cfg_path)
        .env_clear()
        .envs(codex_kernel_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn old color real kin-codex-kernel");

    let mut old_ready = false;
    for _ in 0..60 {
        if paths.sock_path.exists() {
            let h = codex_uds_json_request(
                &paths.sock_path,
                Method::GET,
                "/internal/health",
                Some(old_token),
                None,
                Duration::from_millis(1_000),
            )
            .await;
            if h.ok {
                old_ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        old_ready,
        "Process A real kin-codex-kernel must start cleanly"
    );

    // 2. Start Process B's SIGHUP exclusive recovery WHILE Process A is STILL ALIVE!
    //    Schedule Process A to terminate mid-retry (1650ms, after the first 3-attempt
    //    `reconcile_shared_codex_accounts_verified` fails with active-peer overlap and enters
    //    `recycle_stale_codex_kernels`'s transient peer-exit retry loop).
    let mut sup_b = CodexKernelSupervisor::new(root.clone());
    sup_b.mode = CodexKernelMode::Shared;
    sup_b.bin_override = Some(bin.clone());
    sup_b
        .startup_reconcile_incomplete
        .store(true, Ordering::Release);
    let vms = vec![
        json!({"id": "vm-retry-01", "enabled": true}),
        json!({"id": "vm-retry-02", "enabled": true}),
    ];
    let routing = json!({});

    let killer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1_650)).await;
        let _ = send_signal(old_child.id(), libc::SIGTERM);
        let _ = tokio::task::spawn_blocking(move || old_child.wait()).await;
    });

    let recycle = sup_b
        .recycle_stale_codex_kernels(true, 0, &vms, &routing)
        .await;
    let _ = killer.await;

    assert!(
        recycle.failed.is_empty(),
        "SIGHUP overlap-retry must recover cleanly once old peer exits mid-retry: {recycle:?}"
    );
    assert!(
        recycle.recycled_shared,
        "SIGHUP overlap-retry must start and verify shared daemon: {recycle:?}"
    );
    assert!(
        sup_b.stats.reconcile_runs.load(Ordering::Relaxed) >= 4,
        "expected outer overlap retry loop to execute after initial 3-attempt failure, got {} runs",
        sup_b.stats.reconcile_runs.load(Ordering::Relaxed)
    );
    for id in ["vm-retry-01", "vm-retry-02"] {
        let h = sup_b.account_health(id).await;
        assert!(
            h.ok,
            "slot {id} must be healthy after overlap-retry recovery: {}",
            h.raw
        );
    }

    sup_b.stop_all_codex_kernels().await;
}

/// Kills the per-slot kernels of a supervisor, so a failed assertion leaves no mock process behind.
struct KillPerSlot(Arc<CodexKernelSupervisor>);

impl Drop for KillPerSlot {
    fn drop(&mut self) {
        for managed in self.0.per_slot.lock().values_mut() {
            if let Some(child) = managed.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn per_slot_supervisor(root: &Path, bin: &Path) -> Arc<CodexKernelSupervisor> {
    let mut sup = CodexKernelSupervisor::new(root.to_path_buf());
    sup.mode = CodexKernelMode::PerSlot;
    sup.bin_override = Some(bin.to_path_buf());
    Arc::new(sup)
}

fn write_slot(root: &Path, record: Value) {
    let id = record["id"].as_str().unwrap();
    fs::create_dir_all(root.join("vms").join(id)).unwrap();
    fs::write(
        root.join("vms").join(format!("{id}.json")),
        record.to_string(),
    )
    .unwrap();
}

/// #4891: after a restart only the running local host slots get their kernel back.
#[tokio::test]
async fn startup_recovery_starts_only_running_host_slots_and_isolates_failures() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("recover");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);

    let slot = |id: &str, status: &str, runtime: &str| json!({"id": id, "platform": "openai", "status": status, "runtime": {"type": runtime}});
    write_slot(&root, slot("vm-bad", "running", "host"));
    write_slot(&root, slot("vm-docker", "running", "docker"));
    write_slot(&root, slot("vm-down", "running", "host"));
    write_slot(&root, slot("vm-live", "running", "host"));
    write_slot(&root, slot("vm-stopped", "stopped", "host"));
    let mut remote = slot("vm-remote", "running", "host");
    remote["node_id"] = json!("node-1");
    write_slot(&root, remote);
    // `vm-bad` cannot create its run directory.
    fs::write(root.join("vms/vm-bad/run"), "").unwrap();

    let sup = per_slot_supervisor(&root, &bin);
    let _kill = KillPerSlot(Arc::clone(&sup));
    // The previous process left a dead socket behind.
    let down = sup.per_slot_paths("vm-down");
    fs::create_dir_all(&down.run_dir).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&down.sock_path).unwrap());
    // Another process already serves `vm-live`.
    let other = per_slot_supervisor(&root, &bin);
    let _kill_other = KillPerSlot(Arc::clone(&other));
    let live = other
        .ensure_per_slot_codex_kernel(&json!({"id": "vm-live"}), &json!({}))
        .await
        .unwrap();
    let live_key = socket_stat_key(&live.socket_path);

    let lc = codex_lifecycle::build(&root, Arc::clone(&sup));
    let out = recover_per_slot_codex_kernels(&sup, &lc).await;

    assert_eq!(out.started, ["vm-down"], "{out:?}");
    assert_eq!(out.deferred, ["vm-live"], "{out:?}");
    assert_eq!(out.failed, ["vm-bad"], "{out:?}");
    assert!(sup.diagnose_kernel("vm-down").await.healthy);
    assert_eq!(socket_stat_key(&live.socket_path), live_key);
    let cfg = |id: &str| vec![sup.per_slot_paths(id).cfg_path.display().to_string()];
    assert_eq!(
        read_recorded_argvs(&argv_log),
        [cfg("vm-live"), cfg("vm-down")]
    );
}

/// #4891 blue/green: a notification that arrives while the draining peer still serves the slot
/// must neither start a second kernel nor finish the exclusive pass.
#[tokio::test]
async fn exclusive_pass_recovers_per_slot_kernel_once_after_the_peer_exits() {
    use crate::handover::{GatewayRole, HandoverCoordinator};

    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("bg-slot");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);
    write_slot(
        &root,
        json!({"id": "vm-bg", "platform": "openai", "status": "running", "runtime": {"type": "host"}}),
    );

    let old = per_slot_supervisor(&root, &bin);
    let _kill_old = KillPerSlot(Arc::clone(&old));
    let served = old
        .ensure_per_slot_codex_kernel(&json!({"id": "vm-bg"}), &json!({}))
        .await
        .unwrap();
    let old_key = socket_stat_key(&served.socket_path);

    let new = per_slot_supervisor(&root, &bin);
    let _kill_new = KillPerSlot(Arc::clone(&new));
    let lc = codex_lifecycle::build(&root, Arc::clone(&new));
    let coord =
        HandoverCoordinator::with_options(GatewayRole::Leader, None, root.join("data"), true, 100);
    let outcomes = Mutex::new(Vec::new());
    let notify = || {
        coord.run_exclusive_pass(
            Vec::new(),
            async {
                let out =
                    recycle_and_recover_codex_kernels(&new, &lc, true, 0, &[], &json!({})).await;
                let value = out.to_handover_value();
                outcomes.lock().push(value.clone());
                value
            },
            async { Vec::new() },
            None,
        )
    };

    // The peer drains (it publishes its load) and its kernel is healthy.
    assert!(!coord.peer_may_be_draining());
    coord.start_load_writer(None);
    assert!(coord.peer_may_be_draining());
    notify().await;
    assert_eq!(outcomes.lock()[0]["deferred"], json!(["vm-bg"]));
    assert_eq!(socket_stat_key(&served.socket_path), old_key);
    assert_eq!(read_recorded_argvs(&argv_log).len(), 1);

    old.shutdown_after_handover().await;
    coord.stop_load_writer(true);
    assert!(!coord.peer_may_be_draining());
    notify().await;
    assert_eq!(outcomes.lock()[1]["verified"], true);
    assert!(new.diagnose_kernel("vm-bg").await.healthy);

    // A late duplicate notification finds the pass complete.
    notify().await;
    assert_eq!(outcomes.lock().len(), 2);
    assert_eq!(read_recorded_argvs(&argv_log).len(), 2);
}

/// #4891: a process that binds the slot's socket between the recovery's check and the start keeps
/// it, even when it does not answer; a dead socket left in the same window is replaced.
#[tokio::test]
async fn recovery_leaves_a_socket_bound_right_before_the_start_alone() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root_guard = short_test_root("late-bind");
    let root = root_guard.0.clone();
    let argv_log = root.join("argv.log");
    let bin = root.join("bin").join(CODEX_KERNEL_BIN);
    write_strict_mock_kernel(&bin, &argv_log);
    let sup = per_slot_supervisor(&root, &bin);
    let _kill = KillPerSlot(Arc::clone(&sup));
    for id in ["vm-dead", "vm-late"] {
        write_slot(
            &root,
            json!({"id": id, "platform": "openai", "status": "running", "runtime": {"type": "host"}}),
        );
        fs::create_dir_all(sup.per_slot_paths(id).run_dir).unwrap();
    }

    let late = Arc::new(Mutex::new(None));
    let (paths_of, held) = (Arc::clone(&sup), Arc::clone(&late));
    let bind = move |id: &str| {
        let sock = paths_of.per_slot_paths(id).sock_path;
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        if id == "vm-late" {
            *held.lock() = Some((listener, socket_stat_key(&sock)));
        }
    };
    let lc = codex_lifecycle::build_with(&root, Arc::clone(&sup), Some(Box::new(bind)));
    let out = recover_per_slot_codex_kernels(&sup, &lc).await;

    assert_eq!(out.deferred, ["vm-late"], "{out:?}");
    assert_eq!(out.started, ["vm-dead"], "{out:?}");
    let late_key = late.lock().as_ref().unwrap().1;
    assert!(late_key.is_some());
    assert_eq!(
        socket_stat_key(&sup.per_slot_paths("vm-late").sock_path),
        late_key
    );
    assert_eq!(
        read_recorded_argvs(&argv_log),
        [vec![
            sup.per_slot_paths("vm-dead").cfg_path.display().to_string()
        ]]
    );
}

/// #4891: a leader that boots next to a peer's load file starts nothing while the file keeps
/// changing, and recovers without any notification once it stops, whatever the file says.
#[tokio::test]
async fn startup_recovery_resumes_once_the_peer_load_file_stops_changing() {
    use crate::foreign_load::{ReaderTimings, foreign_load_path};
    use crate::handover::{GatewayRole, HandoverCoordinator};

    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let timings = ReaderTimings {
        interval: Duration::from_millis(20),
        stale: Duration::from_secs(1),
        gone: Duration::from_secs(1),
    };
    let future = |n: u64| json!({"at": now_ms() + 86_400_000 + n, "load": {}}).to_string();
    for (tag, body, refreshes, role, recovers) in [
        ("future", future(0), 30, GatewayRole::Leader, true),
        ("corrupt", "{".to_owned(), 0, GatewayRole::Leader, true),
        ("demoted", "{".to_owned(), 0, GatewayRole::Draining, false),
    ] {
        let root_guard = short_test_root(tag);
        let root = root_guard.0.clone();
        let argv_log = root.join("argv.log");
        let bin = root.join("bin").join(CODEX_KERNEL_BIN);
        write_strict_mock_kernel(&bin, &argv_log);
        write_slot(
            &root,
            json!({"id": "vm-1", "platform": "openai", "status": "running", "runtime": {"type": "host"}}),
        );
        let data = root.join("data");
        let load_file = foreign_load_path(&data);
        fs::create_dir_all(load_file.parent().unwrap()).unwrap();
        fs::write(&load_file, body).unwrap();

        let sup = per_slot_supervisor(&root, &bin);
        let _kill = KillPerSlot(Arc::clone(&sup));
        let lc = codex_lifecycle::build(&root, Arc::clone(&sup));
        let coord = Arc::new(HandoverCoordinator::with_options(
            GatewayRole::Leader,
            None,
            data,
            true,
            100,
        ));
        let recovery = tokio::spawn(startup_per_slot_recovery(
            Arc::clone(&sup),
            lc,
            Arc::clone(&coord),
            timings,
        ));
        // Longer than `stale + gone`.
        for n in 1..=refreshes {
            tokio::time::sleep(Duration::from_millis(100)).await;
            fs::write(&load_file, future(n)).unwrap();
        }
        assert!(!argv_log.exists(), "{tag}: started next to a live peer");
        coord.set_role(role);
        tokio::time::timeout(Duration::from_secs(30), recovery)
            .await
            .unwrap_or_else(|_| panic!("{tag}: still waiting"))
            .unwrap();
        assert_eq!(sup.diagnose_kernel("vm-1").await.healthy, recovers, "{tag}");
        assert_eq!(argv_log.exists(), recovers, "{tag}");
    }
}

#[tokio::test]
async fn slow_per_slot_kernels_stop_together() {
    let _spawn_guard = TEST_FORK_LISTENER_GATE.read().await;
    let root = short_test_root("slow-stop");
    let sup = per_slot_supervisor(&root.0, Path::new("/nonexistent"));
    let _kill = KillPerSlot(Arc::clone(&sup));
    for id in ["vm-a", "vm-b", "vm-c"] {
        sup.own_stubborn_per_slot_kernel(id);
    }
    let started = Instant::now();
    sup.stop_all_codex_kernels().await;
    let took = started.elapsed();
    assert!(sup.per_slot.lock().is_empty());
    let one = Duration::from_millis(PER_SLOT_STOP_TERM_MS);
    assert!(
        took >= one && took < one * 2,
        "one kernel takes {one:?}, three took {took:?}"
    );
}
