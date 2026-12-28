"""Linux, websockets 13: run inside an isolated network namespace with only lo up.
Arguments: shared kernel binary, gateway-bin library test executable.
"""
import asyncio
import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import sys
import tempfile
import time

import websockets


async def run(root, binary, tests):
    assert [name for _, name in socket.if_nameindex()] == ['lo']
    print('kernel sha256:', hashlib.sha256(binary.read_bytes()).hexdigest(), flush=True)
    token = secrets.token_hex(32)
    sock = root / 'codex-shared-kernel.sock'
    (root / 'codex-shared-kernel.token').write_text(token)
    (root / '.warm-test-only').touch()
    release = asyncio.Event()
    created = asyncio.Event()
    handshakes = creates = 0

    async def upstream(ws):
        nonlocal handshakes, creates
        handshakes += 1
        async for msg in ws:
            assert json.loads(msg)['type'] == 'response.create'
            creates += 1
            await ws.send('{"type":"response.created","response":{"id":"r"}}')
            await ws.send('{"type":"response.output_text.delta","delta":"first"}')
            created.set()
            await release.wait()
            await ws.send('{"type":"response.completed","response":{"id":"r","status":"completed","output":[]}}')

    async def call(path, payload=None):
        reader, writer = await asyncio.open_unix_connection(sock)
        data = json.dumps(payload).encode() if payload is not None else b''
        method = 'POST' if data else 'GET'
        writer.write((f'{method} /internal/v1/{path} HTTP/1.1\r\nHost: localhost\r\n'
                      f'X-Kin-Internal-Token: {token}\r\nConnection: close\r\n'
                      f'Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n').encode() + data)
        await writer.drain()
        response = await reader.read()
        writer.close()
        header, body = response.split(b'\r\n\r\n', 1)
        assert b' 200 ' in header, (path, header.splitlines()[0])
        if b'transfer-encoding: chunked' in header.lower():
            parts = []
            while True:
                line, body = body.split(b'\r\n', 1)
                size = int(line, 16)
                if not size:
                    break
                parts.append(body[:size])
                body = body[size + 2:]
            body = b''.join(parts)
        return body if path == 'codex/responses' else json.loads(body)

    async with websockets.serve(upstream, '127.0.0.1', 0, close_timeout=1) as server:
        port = server.sockets[0].getsockname()[1]
        config = root / 'shared.json'
        config.write_text(json.dumps(dict(socket_path=str(sock), internal_token=token, ws_limits=dict(warm_target=30),
            test_endpoints=True, chatgpt_base_url=f'http://127.0.0.1:{port}/backend-api/codex')))
        daemon = await asyncio.create_subprocess_exec(binary, '--shared', config,
            stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
        try:
            while not sock.exists():
                assert daemon.returncode is None
                await asyncio.sleep(.02)
            ino = sock.stat().st_ino
            def encode(obj):
                return base64.urlsafe_b64encode(json.dumps(obj).encode()).decode().rstrip('=')
            access = encode({'alg': 'none'}) + '.' + encode({'exp': int(time.time()) + 3600, 'sub': 'fixture'}) + '.sig'
            cred = root / 'vms/fixture/codex-credentials.json'
            cred.parent.mkdir(parents=True)
            device = '0f3c2b1a-1111-4222-8333-444455556666'
            (root / 'vms/fixture.json').write_text(json.dumps(dict(id='fixture', platform='openai',
                status='running', device_id=device, codex=dict(plan_type='pro'), policy=dict(maxConcurrency=5))))
            cred.write_text(json.dumps(dict(kin_credential_generation=1, accounts=[dict(
                access_token=access, refresh_token='fixture', chatgpt_account_id='fixture')])))
            before = await call('accounts?env_only=1')
            account = dict(ref='fixture', env_generation=1)
            accounts = [dict(account, credential_path=str(cred), max_concurrency=14, device_id=device)]
            plans = {'plus': 'plus', 'second': 'plus', 'lite': 'prolite', 'pro': 'pro', 'ultra': 'promax'}
            for name, plan in plans.items():
                (root / f'vms/{name}.json').write_text(json.dumps(dict(id=name, platform='openai',
                    status='running', device_id=device, codex=dict(plan_type=plan))))
                accounts.append(dict(ref=name, env_generation=1, credential_path=str(root / f'vms/{name}/codex-credentials.json'),
                                     max_concurrency=80, device_id=device))
            await call('accounts/reconcile', dict(expected_registry_revision=before['registry_revision'],
                accounts=accounts))
            turn = asyncio.create_task(call('codex/responses', dict(account=account, request_id='turn',
                stream=True, session=dict(session_id='fixture'), body=dict(model='gpt-5.5', input=[], stream=True),
                options=dict(upstream_transport='prefer_websocket'))))
            await asyncio.wait([turn, asyncio.create_task(created.wait())], timeout=4, return_when=asyncio.FIRST_COMPLETED)
            if turn.done():
                await turn
            assert created.is_set() and not turn.done()
            await asyncio.sleep(.2)
            gateway = await asyncio.create_subprocess_exec(tests, 'warm_reload_external_daemon', '--ignored', '--nocapture',
                env=dict(os.environ, KIN_WARM_TEST_RUN_DIR=str(root)), stdout=asyncio.subprocess.PIPE)
            output, _ = await gateway.communicate()
            print(output.decode())
            assert gateway.returncode == 0 and b'1 passed' in output and not turn.done()
            assert (await call('ws/warm-settings'))['warm_target'] == 0
            release.set()
            stream = await turn
            assert b'first' in stream and b'response.completed' in stream
            await asyncio.sleep(.2)
            live = await call('ws/warm-settings')
            after = await call('accounts?env_only=1')
            assert live['warm_target'] == 0 and sock.stat().st_ino == ino and daemon.returncode is None
            rows = {row['ref']: row for row in after['accounts']}
            row = rows['fixture']
            assert creates == 1 and row['env_generation'] > 1
            assert row['ws_warm_target'] == 10 and row['ws_warm_effective'] == 5
            for field in ['ws_warm_target', 'ws_warm_effective']:
                targets = [rows[k][field] for k in plans]
                assert targets == [2, 2, 5, 10, 15], targets
                print(field, targets, 'two Plus', sum(targets[:2]), 'four tiers', sum(targets[1:]))
            print('same PID', daemon.pid, 'handshakes', handshakes, 'creates', creates, 'completed; after stream', live)
        finally:
            release.set()
            if daemon.returncode is None:
                daemon.terminate()
            await daemon.wait()


if __name__ == '__main__':
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        asyncio.run(asyncio.wait_for(run(Path(tmp), *(Path(p).resolve() for p in sys.argv[1:])), 30))
