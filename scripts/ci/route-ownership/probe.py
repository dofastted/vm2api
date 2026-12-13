#!/usr/bin/env python3
"""Probe every route in contracts/routes.json against a running kin-gateway whose Node fallback is
node-stub.py. A response carrying `x-served-by: node-stub` was forwarded to Node; anything else was
answered by Rust. Compares the measured owner with the owner recorded in the manifest.

  probe.py --mode default|all --key <raw api key> [--base http://127.0.0.1:18787] [--check | --update]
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
SEGMENTS = {'id', 'cid', 'runId', 'model', 'keyId', 'sessionId', 'hash'}


# Paths nobody registered: the gateway must forward them to Node and count each one as unregistered.
UNREGISTERED_PROBES = [('POST', '/api/__unregistered_probe__'), ('DELETE', '/api/panel/__unregistered_probe__/x'), ('PUT', '/v1/__unregistered_probe__')]


def substitute(path):
    path = path.replace('/**', '/assets/probe1.js').replace('{model}', 'gemini-2.5-pro')
    return '/'.join('probe1' if s.startswith(':') and s[1:] in SEGMENTS else s for s in path.split('/'))


def probe_one(base, key, method, path):
    conn = http.client.HTTPConnection(base.hostname, base.port, timeout=6)
    body = b'{}' if method in ('POST', 'PUT', 'PATCH') else None
    headers = {'Authorization': 'Bearer ' + key, 'x-api-key': key}
    if body:
        headers['Content-Type'] = 'application/json'
    try:
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        resp.read()
        return 'node' if resp.getheader('x-served-by') == 'node-stub' else 'rust'
    except Exception as exc:  # noqa: BLE001 - a probe that cannot connect is a failure to report
        return 'error:' + type(exc).__name__


def route_owner(base, key, route):
    method = 'GET' if route['method'] == 'WS' else route['method']
    paths = [route['path']] + route['aliases']
    owners = [probe_one(base, key, method, substitute('/' if p == '*' else p)) for p in paths]
    if any(o.startswith('error') for o in owners):
        return 'error'
    return owners[0] if len(set(owners)) == 1 else 'mixed'


def forwarded_counters(base, token):
    conn = http.client.HTTPConnection(base.hostname, base.port, timeout=6)
    conn.request('GET', '/internal/v1/gateway/routes', headers={'x-kin-internal-token': token})
    resp = conn.getresponse()
    body = resp.read()
    if resp.status != 200:
        raise SystemExit(f'/internal/v1/gateway/routes answered {resp.status}: {body[:200]!r}')
    return json.loads(body)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--manifest', default=str(ROOT / 'contracts' / 'routes.json'))
    ap.add_argument('--mode', required=True, choices=['default', 'all'])
    ap.add_argument('--key', required=True)
    ap.add_argument('--base', default='http://127.0.0.1:18787')
    ap.add_argument('--internal-token', help='x-kin-internal-token; enables the manifest-coverage check')
    ap.add_argument('--check', action='store_true')
    ap.add_argument('--update', action='store_true')
    args = ap.parse_args()
    base = urllib.parse.urlparse(args.base)
    manifest = json.load(open(args.manifest, encoding='utf-8'))
    field = 'owner_' + args.mode
    with cf.ThreadPoolExecutor(8) as ex:
        measured = list(ex.map(lambda r: route_owner(base, args.key, r), manifest['routes']))
    by_group = collections.defaultdict(collections.Counter)
    drift = []
    for r, m in zip(manifest['routes'], measured):
        by_group[r['group']][m] += 1
        if m != r[field]:
            drift.append((r['method'], r['path'], r[field], m))
    for g, c in by_group.items():
        print(f'{g:13s}', dict(c))
    print(f'routes={len(measured)} drift={len(drift)} field={field}')
    for d in drift:
        print('  DRIFT', *d)
    coverage_ok = True
    if args.internal_token:
        # Every manifest route above was forwarded or answered natively; none may have been unregistered.
        before = forwarded_counters(base, args.internal_token)['forwarded']['unregistered']
        for method, path in UNREGISTERED_PROBES:
            probe_one(base, args.key, method, path)
        snap = forwarded_counters(base, args.internal_token)
        got = snap['forwarded']['unregistered']
        expected_samples = {f'{m} {p}' for m, p in UNREGISTERED_PROBES}
        coverage_ok = before == 0 and got == len(UNREGISTERED_PROBES) and set(snap['unregistered_samples']) == expected_samples
        print(f"coverage: unregistered before probes={before}, after={got} (expected 0 -> {len(UNREGISTERED_PROBES)}), forwarded={snap['forwarded']}")
        if not coverage_ok:
            print('  COVERAGE FAIL unregistered samples:', snap['unregistered_samples'])
    if args.update:
        for r, m in zip(manifest['routes'], measured):
            r[field] = m
        with open(args.manifest, 'w', encoding='utf-8') as fh:
            json.dump(manifest, fh, ensure_ascii=False, indent=1)
            fh.write('\n')
        print('manifest updated (status/owner_target are not recomputed; review the diff)')
    return 1 if (args.check and (drift or not coverage_ok)) else 0


if __name__ == '__main__':
    sys.exit(main())
