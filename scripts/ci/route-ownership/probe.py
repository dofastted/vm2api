#!/usr/bin/env python3
"""Probe every route in contracts/routes.json against a running kin-gateway whose Node fallback is
node-stub.py. A response carrying `x-served-by: node-stub` was forwarded to Node; anything else was
answered by Rust. Compares the measured owner with the expected owner.

  probe.py --mode default|all|node --key <raw api key> [--base http://127.0.0.1:18787] [--check | --update]

default / all: the zero-Node gateway (no ownership env / KIN_RUST_DATAPLANE_MODE=all). Expected owners
are the manifest's owner_default / owner_all columns (every route `rust`); unregistered paths get the
zero-Node JSON 404 and are never forwarded.
node: the escape hatch (KIN_CONTROL_PLANE=node). Inference stays on Rust, the control plane goes back
to Node except what the gateway always answers itself (NODE_MODE_RUST_*); unregistered paths are
forwarded to Node.
"""
import argparse
import collections
import concurrent.futures as cf
import http.client
import json
import pathlib
import sys
import urllib.parse

ROOT = pathlib.Path(__file__).resolve().parents[3]


# Paths nobody registered: counted as unregistered on every mode, forwarded to Node only in node mode.
UNREGISTERED_PROBES = [('POST', '/api/__unregistered_probe__'), ('DELETE', '/api/panel/__unregistered_probe__/x'), ('PUT', '/v1/__unregistered_probe__')]
UNREGISTERED_WS_PROBE = '/api/__unregistered_ws_probe__'
ZERO_NODE_404 = {'type': 'not_found_error', 'code': 'not_found', 'message': 'Route not found'}

# With KIN_CONTROL_PLANE=node the gateway still answers these itself: the inference group (Rust
# dataplane), its native Google AI Plan panel API and the health / meta / telemetry routes.
NODE_MODE_RUST_PREFIXES = ('/api/panel/gemini/google-ai-plan',)
NODE_MODE_RUST_ROUTES = {('GET', '/healthz'), ('GET', '/health'), ('GET', '/v1/meta'), ('POST', '/api/eval/probe1')}


def node_mode_owner(route):
    if route['group'] == 'inference' or route['path'].startswith(NODE_MODE_RUST_PREFIXES):
        return 'rust'
    return 'rust' if (route['method'], route['path']) in NODE_MODE_RUST_ROUTES else 'node'


def substitute(path):
    path = path.replace('/**', '/assets/probe1.js').replace('{model}', 'gemini-2.5-pro')
    return '/'.join('probe1' if s.startswith(':') else s for s in path.split('/'))


def request(base, key, method, path, extra_headers=None):
    """Returns (status, headers, body bytes) or raises."""
    conn = http.client.HTTPConnection(base.hostname, base.port, timeout=6)
    body = b'{}' if method in ('POST', 'PUT', 'PATCH') else None
    headers = {'Authorization': 'Bearer ' + key, 'x-api-key': key}
    if body:
        headers['Content-Type'] = 'application/json'
    headers.update(extra_headers or {})
    try:
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        return resp.status, resp, resp.read()
    finally:
        conn.close()


def probe_one(base, key, method, path):
    try:
        _, resp, _ = request(base, key, method, path)
        return 'node' if resp.getheader('x-served-by') == 'node-stub' else 'rust'
    except Exception as exc:  # noqa: BLE001 - a probe that cannot connect is a failure to report
        return 'error:' + type(exc).__name__


def route_owner(base, key, route):
    method = 'GET' if route['method'] == 'WS' else route['method']
    paths = [route['path']] + route.get('aliases', [])
    owners = [probe_one(base, key, method, substitute('/' if p == '*' else p)) for p in paths]
    if any(o.startswith('error') for o in owners):
        return 'error'
    return owners[0] if len(set(owners)) == 1 else 'mixed'


def routes_snapshot(base, token):
    conn = http.client.HTTPConnection(base.hostname, base.port, timeout=6)
    conn.request('GET', '/internal/v1/gateway/routes', headers={'x-kin-internal-token': token})
    resp = conn.getresponse()
    body = resp.read()
    if resp.status != 200:
        raise SystemExit(f'/internal/v1/gateway/routes answered {resp.status}: {body[:200]!r}')
    return json.loads(body)


def unregistered_ok(mode, status, resp, body):
    """node mode: forwarded to the stub. Zero-Node modes: the JSON 404, never forwarded."""
    if mode == 'node':
        return resp.getheader('x-served-by') == 'node-stub'
    if status != 404 or resp.getheader('x-served-by') == 'node-stub':
        return False
    try:
        return json.loads(body).get('error') == ZERO_NODE_404
    except ValueError:
        return False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--manifest', type=pathlib.Path, help='probe a single manifest instead of the merged contracts')
    ap.add_argument('--mode', required=True, choices=['default', 'all', 'node'])
    ap.add_argument('--key', required=True)
    ap.add_argument('--base', default='http://127.0.0.1:18787')
    ap.add_argument('--internal-token', help='x-kin-internal-token; enables the manifest-coverage check')
    ap.add_argument('--check', action='store_true')
    ap.add_argument('--update', action='store_true')
    args = ap.parse_args()
    if args.update and args.mode == 'node':
        ap.error('--update writes owner_default / owner_all; node mode has no manifest column')
    base = urllib.parse.urlparse(args.base)
    contracts = ROOT / 'contracts'
    paths = [args.manifest] if args.manifest else [contracts / 'routes.json']
    if not args.manifest:
        paths.extend(p for p in sorted((contracts / 'extensions').glob('*.json'))
                     if not p.name.endswith('.surfaces.json'))
    documents = {p: json.loads(p.read_text(encoding='utf-8')) for p in paths}
    routes = [row for doc in documents.values() for row in doc['routes']]
    field = None if args.mode == 'node' else 'owner_' + args.mode
    expected = [node_mode_owner(r) if field is None else r[field] for r in routes]
    with cf.ThreadPoolExecutor(8) as ex:
        measured = list(ex.map(lambda r: route_owner(base, args.key, r), routes))
    by_group = collections.defaultdict(collections.Counter)
    drift = []
    for r, m, want in zip(routes, measured, expected):
        by_group[r['group']][m] += 1
        if m != want:
            drift.append((r['method'], r['path'], want, m))
    for g, c in by_group.items():
        print(f'{g:13s}', dict(c))
    served = collections.Counter(measured)
    print(f"routes={len(measured)} drift={len(drift)} expected={field or 'node-fallback rule'} node-stub={served['node']} rust={served['rust']}")
    for d in drift:
        print('  DRIFT', *d)
    coverage_ok = True
    if args.internal_token:
        # Every manifest route above was forwarded or answered natively; none may have been unregistered.
        first = routes_snapshot(base, args.internal_token)
        if not args.manifest and first['manifest_routes'] != len(routes):
            raise SystemExit(f"manifest size mismatch: gateway={first['manifest_routes']} contracts={len(routes)}")
        before = first['forwarded']['unregistered']
        needs_node_ok = first['needs_node'] is (args.mode == 'node')
        print(f"needs_node={first['needs_node']} (expected {args.mode == 'node'}), owners={first['owners']}")
        # Zero-Node never forwards, so every manifest route above measures `rust` by construction; the
        # real proof that each one has a Rust handler is that none fell through to the 404 fallback.
        registered_ok = args.mode == 'node' or first['forwarded']['registered'] == 0
        if not registered_ok:
            print(f"  COVERAGE FAIL {first['forwarded']['registered']} registered route(s) fell through to the zero-Node 404 fallback")
        bad_answers = []
        for method, path in UNREGISTERED_PROBES:
            status, resp, body = request(base, args.key, method, path)
            if not unregistered_ok(args.mode, status, resp, body):
                bad_answers.append(f'{method} {path} -> {status} served-by={resp.getheader("x-served-by")} {body[:160]!r}')
            print(f'unregistered {method} {path} -> {status} served-by={resp.getheader("x-served-by") or "rust"}')
        snap = routes_snapshot(base, args.internal_token)
        got = snap['forwarded']['unregistered']
        expected_samples = {f'{m} {p}' for m, p in UNREGISTERED_PROBES}
        counted_ok = before == 0 and got == len(UNREGISTERED_PROBES) and set(snap['unregistered_samples']) == expected_samples
        print(f"coverage: unregistered before probes={before}, after={got} (expected 0 -> {len(UNREGISTERED_PROBES)}), forwarded={snap['forwarded']}")
        # A WebSocket upgrade nobody registered: same answer, counted as `WS <path>`.
        status, resp, body = request(base, args.key, 'GET', UNREGISTERED_WS_PROBE, {
            'Connection': 'Upgrade', 'Upgrade': 'websocket', 'Sec-WebSocket-Version': '13',
            'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
        })
        print(f'unregistered WS {UNREGISTERED_WS_PROBE} -> {status} served-by={resp.getheader("x-served-by") or "rust"}')
        if not unregistered_ok(args.mode, status, resp, body):
            bad_answers.append(f'WS {UNREGISTERED_WS_PROBE} -> {status} served-by={resp.getheader("x-served-by")} {body[:160]!r}')
        ws_snap = routes_snapshot(base, args.internal_token)
        ws_counted = ws_snap['forwarded']['unregistered'] == got + 1 and f'WS {UNREGISTERED_WS_PROBE}' in ws_snap['unregistered_samples']
        coverage_ok = needs_node_ok and registered_ok and counted_ok and ws_counted and not bad_answers
        if not needs_node_ok:
            print('  COVERAGE FAIL needs_node does not match the mode')
        if not counted_ok:
            print('  COVERAGE FAIL unregistered samples:', snap['unregistered_samples'])
        if not ws_counted:
            print('  COVERAGE FAIL WS probe not counted:', ws_snap['forwarded'], ws_snap['unregistered_samples'])
        for b in bad_answers:
            print('  COVERAGE FAIL', b)
    if args.update:
        for r, m in zip(routes, measured):
            r[field] = m
        for path, doc in documents.items():
            path.write_text(json.dumps(doc, ensure_ascii=False, indent=1) + '\n', encoding='utf-8')
        print('manifest updated (status/owner_target are not recomputed; review the diff)')
    return 1 if (args.check and (drift or not coverage_ok)) else 0


if __name__ == '__main__':
    sys.exit(main())
