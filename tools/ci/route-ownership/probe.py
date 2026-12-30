#!/usr/bin/env python3
"""Probe every route in contracts/routes.json (plus contracts/extensions/*.json) against a running
kin-gateway and check that each one has a Rust handler: no probe may fail to connect, and none may fall
through to the JSON 404 fallback (`forwarded.registered` stays 0). Unregistered HTTP and WebSocket paths
must get that 404 and be counted.

  probe.py --key <raw api key> --internal-token <token> [--base http://127.0.0.1:18787]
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


# Paths nobody registered: answered 404 and counted as unregistered.
UNREGISTERED_PROBES = [('POST', '/api/__unregistered_probe__'), ('DELETE', '/api/panel/__unregistered_probe__/x'), ('PUT', '/v1/__unregistered_probe__')]
REQUIRED_REGISTERED_PROBES = [
    ('GET', '/api/panel/siwc/terms'),
    ('POST', '/api/panel/siwc/terms/accept'),
    ('POST', '/api/panel/siwc/terms/withdraw'),
]
UNREGISTERED_WS_PROBE = '/api/__unregistered_ws_probe__'
NOT_FOUND = {'type': 'not_found_error', 'code': 'not_found', 'message': 'Route not found'}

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
        request(base, key, method, path)
        return None
    except Exception as exc:  # noqa: BLE001 - a probe that cannot connect is a failure to report
        return f'{method} {path}: {type(exc).__name__}'


def probe_route(base, key, route):
    """Probes the path and every alias; returns the failures."""
    method = 'GET' if route['method'] == 'WS' else route['method']
    paths = [route['path']] + route.get('aliases', [])
    failed = [probe_one(base, key, method, substitute('/' if p == '*' else p)) for p in paths]
    return [f for f in failed if f]


def routes_snapshot(base, token):
    conn = http.client.HTTPConnection(base.hostname, base.port, timeout=6)
    conn.request('GET', '/internal/v1/gateway/routes', headers={'x-kin-internal-token': token})
    resp = conn.getresponse()
    body = resp.read()
    if resp.status != 200:
        raise SystemExit(f'/internal/v1/gateway/routes answered {resp.status}: {body[:200]!r}')
    return json.loads(body)


def unregistered_ok(status, body):
    """The JSON 404 of the fallback."""
    if status != 404:
        return False
    try:
        return json.loads(body).get('error') == NOT_FOUND
    except ValueError:
        return False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--manifest', type=pathlib.Path, help='probe a single manifest instead of the merged contracts')
    ap.add_argument('--key', required=True)
    ap.add_argument('--base', default='http://127.0.0.1:18787')
    ap.add_argument('--internal-token', required=True, help='x-kin-internal-token for /internal/v1/gateway/routes')
    args = ap.parse_args()
    base = urllib.parse.urlparse(args.base)
    contracts = ROOT / 'contracts'
    paths = [args.manifest] if args.manifest else [contracts / 'routes.json']
    if not args.manifest:
        paths.extend(p for p in sorted((contracts / 'extensions').glob('*.json'))
                     if not p.name.endswith('.surfaces.json'))
    routes = [row for p in paths for row in json.loads(p.read_text(encoding='utf-8'))['routes']]
    with cf.ThreadPoolExecutor(8) as ex:
        results = list(ex.map(lambda r: probe_route(base, args.key, r), routes))
    errors = [f for failed in results for f in failed]
    for g, n in collections.Counter(r['group'] for r in routes).items():
        print(f'{g:13s} {n}')
    failures = [f'probe failed: {e}' for e in errors]

    # Taken after every manifest route was probed and before the unregistered probes below. A request
    # that fell through to the 404 fallback is counted `registered` when the manifest lists it, so zero
    # is the proof that every listed route has a Rust handler.
    first = routes_snapshot(base, args.internal_token)
    registered = first['forwarded']['registered']
    before = first['forwarded']['unregistered']
    print(f"routes={len(routes)} errors={len(errors)} manifest_routes={first['manifest_routes']} "
          f"needs_node={first['needs_node']} registered={registered}")
    if not args.manifest and first['manifest_routes'] != len(routes):
        failures.append(f"manifest size mismatch: gateway={first['manifest_routes']} contracts={len(routes)}")
    if first['needs_node'] is not False:
        failures.append(f"needs_node={first['needs_node']}, expected False")
    if registered != 0:
        failures.append(f'{registered} registered route(s) fell through to the 404 fallback')

    required_before = first['forwarded']['unregistered']
    for method, path in REQUIRED_REGISTERED_PROBES:
        status, _, body = request(base, args.key, method, path)
        print(f'required {method} {path} -> {status}')
        if unregistered_ok(status, body):
            failures.append(f'{method} {path} fell through to the unregistered 404 fallback')
    required_after = routes_snapshot(base, args.internal_token)
    if required_after['forwarded']['unregistered'] != required_before:
        failures.append(
            'required SIWC route probe changed the unregistered counter: '
            f'{required_before} -> {required_after["forwarded"]["unregistered"]}'
        )

    for method, path in UNREGISTERED_PROBES:
        status, _, body = request(base, args.key, method, path)
        print(f'unregistered {method} {path} -> {status}')
        if not unregistered_ok(status, body):
            failures.append(f'{method} {path} -> {status} {body[:160]!r}')
    snap = routes_snapshot(base, args.internal_token)
    got = snap['forwarded']['unregistered']
    expected_samples = {f'{m} {p}' for m, p in UNREGISTERED_PROBES}
    print(f'unregistered before probes={before}, after={got} (expected 0 -> {len(UNREGISTERED_PROBES)})')
    if not (before == 0 and got == len(UNREGISTERED_PROBES) and set(snap['unregistered_samples']) == expected_samples):
        failures.append(f"unregistered samples: {snap['unregistered_samples']}")

    # A WebSocket upgrade nobody registered: same answer, counted as `WS <path>`.
    status, _, body = request(base, args.key, 'GET', UNREGISTERED_WS_PROBE, {
        'Connection': 'Upgrade', 'Upgrade': 'websocket', 'Sec-WebSocket-Version': '13',
        'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
    })
    print(f'unregistered WS {UNREGISTERED_WS_PROBE} -> {status}')
    if not unregistered_ok(status, body):
        failures.append(f'WS {UNREGISTERED_WS_PROBE} -> {status} {body[:160]!r}')
    ws_snap = routes_snapshot(base, args.internal_token)
    if not (ws_snap['forwarded']['unregistered'] == got + 1
            and f'WS {UNREGISTERED_WS_PROBE}' in ws_snap['unregistered_samples']):
        failures.append(f"WS probe not counted: {ws_snap['forwarded']} {ws_snap['unregistered_samples']}")

    for f in failures:
        print('  COVERAGE FAIL', f)
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
