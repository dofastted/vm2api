"""uv run --no-project --python 3.13 --with-requirements scripts/codex-video-mcp.py python -m unittest discover -s test/unit -p test_codex_video_mcp.py"""

import asyncio
import importlib.util
import json
import os
import tomllib
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import AsyncMock, patch

import av
import httpx
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.types import ElicitResult

SCRIPT = Path(__file__).resolve().parents[2] / 'scripts/codex-video-mcp.py'
spec = importlib.util.spec_from_file_location('video', SCRIPT)
assert spec and spec.loader
video = importlib.util.module_from_spec(spec)
spec.loader.exec_module(video)
REF = 'sediment://file_test'
CONFIG = {
    'model': 'gpt-6.3-astra',
    'model_providers': {'vm2api': {'base_url': 'https://gateway.test/v1', 'env_key': 'VM2API_KEY'}},
}


def sample(path):
    with av.open(str(path), 'w') as movie:
        stream = movie.add_stream('mpeg4' if path.suffix == '.mp4' else 'libvpx-vp9', rate=2)
        stream.cctx.width = stream.cctx.height = 32
        frame = av.VideoFrame(32, 32, 'yuv420p')
        for plane in frame.planes:
            plane.update(bytes(plane.buffer_size))
        movie.mux(stream.encode(frame))
        movie.mux(stream.encode())


class VideoTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.clip = self.root / 'a clip.mp4'
        sample(self.clip)
        self.selection = video.Selection(self.clip)
        self.addCleanup(os.close, self.selection.directory)
        with patch.dict(os.environ, VM2API_KEY='secret-test-key'):
            self.gateway = video.Gateway(CONFIG)

    async def test_untrusted_paths_and_media_are_rejected_before_create(self):
        directory = self.root / 'authorized'
        directory.mkdir()
        (directory / 'outside').symlink_to(self.root)
        (directory / 'link.mp4').symlink_to(self.clip)
        (directory / 'fake.mp4').write_bytes(b'\x00\x00\x00\x1cftypmp42' + bytes(500))
        (directory / 'empty.webm').touch()
        os.mkfifo(directory / 'pipe.mp4')
        with (directory / 'big.mp4').open('wb') as output:
            output.truncate(video.LIMIT + 1)
        grant = video.Selection(directory)
        self.addCleanup(os.close, grant.directory)
        for path in (
            str(self.clip),
            '../a clip.mp4',
            'outside/a clip.mp4',
            'link.mp4',
            'empty.webm',
            'big.mp4',
            'pipe.mp4',
            'other.txt',
            'https://example.org/clip.mp4',
        ):
            with self.subTest(path=path), self.assertRaises(video.VideoError):
                grant.open(path)
        with (directory / 'fake.mp4').open('rb') as fake, self.assertRaises(video.VideoError):
            await video.validate(fake, 'mp4')
        self.clip.write_bytes(b'changed')
        with self.assertRaises(video.VideoError):
            self.selection.open(str(self.clip))

    async def test_stdio_decline_and_missing_path(self):
        docs = (SCRIPT.parents[1] / 'docs/codex-video-mcp.md').read_text()
        start = docs.index('[mcp_servers.vm2api_video]\n')
        snippet = docs[start : docs.index('```', start)]
        config = tomllib.loads(snippet)['mcp_servers']['vm2api_video']
        self.assertCountEqual(config['omit_tools_from'], ['deferred', 'code_mode'])
        (self.root / 'config.toml').write_text(
            'model="gpt-6.3-astra"\n[model_providers.vm2api]\n'
            'base_url="https://gateway.test/v1"\nenv_key="VM2API_KEY"\n' + snippet
        )
        params = StdioServerParameters(
            command=video.sys.executable,
            args=[str(SCRIPT), str(self.root)],
            env={'CODEX_HOME': str(self.root), 'VM2API_KEY': 'secret-test-key'},
        )
        prompts = []

        beats = []

        async def progress(value, total, message):
            beats.append((value, message))

        async def decline(context, params) -> ElicitResult:
            prompts.append(params.message)
            await asyncio.sleep(video.HEARTBEAT + 0.5)
            return ElicitResult(action='decline')

        async with (
            stdio_client(params) as pipes,
            ClientSession(*pipes, elicitation_callback=decline) as client,
        ):
            await client.initialize()
            metadata, view = (await client.list_tools()).tools
            self.assertEqual([metadata.name, view.name], ['get_metadata', 'video_view'])
            self.assertEqual(metadata.inputSchema['required'], ['path'])
            self.assertEqual(view.inputSchema['required'], ['source_ref'])
            self.assertCountEqual(
                view.inputSchema['properties'],
                ['source_ref', 'start', 'end', 'fps', 'resolution', 'modalities', 'cursor'],
            )
            for tool in (metadata, view):
                self.assertTrue(tool.description)
                for parameter in tool.inputSchema['properties'].values():
                    self.assertTrue(parameter.get('description'))
            missing = await client.call_tool('get_metadata', {'path': ''})
            self.assertTrue(missing.isError)
            assert missing.content[0].type == 'text'
            self.assertIn('绝对路径', missing.content[0].text)
            refused = await client.call_tool(
                'get_metadata', {'path': str(self.clip)}, progress_callback=progress
            )
            self.assertEqual(beats, [(1, '正在处理视频')])
            self.assertTrue(refused.isError)
            assert refused.content[0].type == 'text'
            self.assertIn('未授权', refused.content[0].text)
            self.assertEqual(len(prompts), 1)
            self.assertIn(str(self.clip), prompts[0])

    async def test_upload_follows_the_calling_codex_session(self):
        created = []

        async def serve(reader, writer):
            head = (await reader.readuntil(b'\r\n\r\n')).decode().lower()
            size = int(head.split('content-length:')[1].split('\r\n')[0])
            created.append(json.loads(await reader.readexactly(size)))
            writer.write(b'HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n')
            await writer.drain()
            writer.close()

        gateway = await asyncio.start_server(serve, '127.0.0.1', 0)
        self.addCleanup(gateway.close)
        port = gateway.sockets[0].getsockname()[1]
        (self.root / 'config.toml').write_text(
            'model="gpt-6.3-astra"\n[model_providers.vm2api]\n'
            f'base_url="http://127.0.0.1:{port}/v1"\nenv_key="VM2API_KEY"\n'
        )
        params = StdioServerParameters(
            command=video.sys.executable,
            args=[str(SCRIPT), str(self.clip)],
            env={'CODEX_HOME': str(self.root), 'VM2API_KEY': 'secret-test-key'},
        )
        async with stdio_client(params) as pipes, ClientSession(*pipes) as client:
            await client.initialize()
            # A child thread shares the session of its root conversation.
            for meta in ({'sessionId': 'root', 'threadId': 'child'}, {'threadId': 'only'}, None):
                refused = await client.call_tool('get_metadata', {'path': str(self.clip)}, meta=meta)
                self.assertTrue(refused.isError)
        self.assertEqual([body.get('codex_thread_id') for body in created], ['root', 'only', None])
        self.assertNotIn('codex_thread_id', created[2])

    async def test_real_webm_and_isolated_upload(self):
        webm = self.root / 'clip.webm'
        sample(webm)
        with webm.open('rb') as file:
            identity = video.fingerprint(webm.stat())
            await video.validate(file, 'webm')
            captured = []

            def put(request):
                captured.append(request)
                return httpx.Response(307, headers={'location': 'https://other.test'})

            created = {
                'upload_url': 'https://files.oaiusercontent.com/video?sig=private',
                'upload_headers': {
                    'AUTHORIZATION': 'secret',
                    'Cookie': 'session',
                    'Host': 'other.test',
                    'X-Ms-Version': '2024-01-01',
                },
            }
            with patch.object(httpx.AsyncClient, '_transport_for_url', return_value=httpx.MockTransport(put)):
                with self.assertRaisesRegex(video.VideoError, '307'):
                    await video.upload(created, file, 'webm', identity)
                for url in (
                    'http://files.oaiusercontent.com/?sig=1',
                    'https://files.oaiusercontent.com.evil/?sig=1',
                    'https://files.oaiusercontent.com@other.test/?sig=1',
                    'https://localhost/?sig=1',
                ):
                    with self.assertRaises(video.VideoError):
                        await video.upload({'upload_url': url}, file, 'webm', identity)
            self.assertEqual(len(captured), 1)
            request = captured[0]
            self.assertEqual(request.content, webm.read_bytes())
            self.assertEqual(request.headers['host'], 'files.oaiusercontent.com')
            self.assertNotIn('authorization', request.headers)
            self.assertNotIn('cookie', request.headers)
            self.assertEqual(request.headers['x-ms-version'], '2024-01-01')

    async def test_dropped_uploads_and_gateway_connections_are_resent(self):
        outcomes = [httpx.WriteError('dropped'), 503, httpx.ReadTimeout('quiet'), 201]
        bodies, messages = [], []

        def put(request):
            bodies.append(request.content)
            outcome = outcomes.pop(0)
            if isinstance(outcome, Exception):
                raise outcome
            return httpx.Response(outcome)

        created = {'upload_url': 'https://files.oaiusercontent.com/v?sig=x'}
        identity = video.fingerprint(self.clip.stat())
        with (
            self.clip.open('rb') as file,
            patch.object(httpx.AsyncClient, '_transport_for_url', return_value=httpx.MockTransport(put)),
            patch.object(asyncio, 'sleep', new_callable=AsyncMock),
        ):
            await video.upload(created, file, 'mp4', identity, messages.append)
            self.assertEqual(bodies, [self.clip.read_bytes()] * 4)
            self.assertEqual(messages.count('上传中断，正在重传'), 3)
            outcomes[:] = [403]
            with self.assertRaisesRegex(video.VideoError, '403'):
                await video.upload(created, file, 'mp4', identity)
        self.assertEqual(len(bodies), 5)

        replies = [httpx.RemoteProtocolError('dropped'), httpx.Response(503), httpx.Response(200, json={})]

        def respond(request):
            reply = replies.pop(0)
            if isinstance(reply, Exception):
                raise reply
            return reply

        with (
            patch.object(httpx.AsyncClient, '_transport_for_url', return_value=httpx.MockTransport(respond)),
            patch.object(asyncio, 'sleep', new_callable=AsyncMock),
        ):
            self.assertEqual(await self.gateway.post('files', {}), {})
        self.assertEqual(replies, [])

    async def test_existing_reference_is_checked_by_gateway_without_local_upload(self):
        calls = []

        def respond(request):
            self.assertEqual(request.url.path, '/v1/openai/backend-api/ps/mcp')
            rpc = json.loads(request.content)
            calls.append(rpc['method'])
            if rpc['method'] == 'tools/call':
                self.assertEqual(rpc['params']['arguments'], {'source_ref': REF, 'modalities': []})
                return httpx.Response(404, text='https://private.test/?sig=private')
            return httpx.Response(200, json={'jsonrpc': '2.0', 'id': rpc['id'], 'result': {}})

        with (
            patch.object(httpx.AsyncClient, '_transport_for_url', return_value=httpx.MockTransport(respond)),
            self.assertRaisesRegex(video.VideoError, '原 Key') as error,
        ):
            await self.gateway.call('video_view', {'source_ref': REF, 'modalities': []})
        self.assertNotIn('private', str(error.exception))
        self.assertEqual(calls, ['initialize', 'tools/list', 'tools/call'])

    async def test_ph24_handshake_retries_and_paged_media(self):
        calls = []
        metadata = {'source_ref': REF, 'has_audio': True, 'duration_seconds': 28.062}

        def respond(request):
            if request.method == 'PUT':
                calls.append('put')
                self.assertEqual(request.content, self.clip.read_bytes())
                self.assertNotIn('authorization', request.headers)
                self.assertEqual(request.headers['x-ms-blob-type'], 'BlockBlob')
                self.assertEqual(request.headers['content-type'], 'video/mp4')
                self.assertEqual(request.headers['x-ms-version'], '2020-04-08')
                return httpx.Response(201)
            self.assertEqual(request.headers['authorization'], 'Bearer secret-test-key')
            self.assertEqual(request.url.host, 'gateway.test')
            payload = json.loads(request.content)
            route = request.url.path.removeprefix('/v1/openai/backend-api/')
            if route == 'files':
                calls.append('create')
                self.assertEqual(payload['file_size'], self.clip.stat().st_size)
                self.assertNotIn(self.clip.name, str(payload))
                return httpx.Response(
                    200,
                    json={'file_id': 'file_test', 'upload_url': 'https://files.oaiusercontent.com/v?sig=x'},
                )
            if route == 'files/file_test/uploaded':
                calls.append('confirm')
                if calls.count('confirm') == 1:
                    return httpx.Response(200, json={'status': 'retry'})
                return httpx.Response(200, json={'status': 'success', 'download_url': 'https://signed.test'})
            self.assertEqual(route, 'ps/mcp')
            method = payload['method']
            calls.append(method)
            result = {}
            if method == 'tools/call':
                args = payload['params']['arguments']
                if 'path' in args:
                    self.assertEqual(
                        args['path'], {'file_id': 'file_test', 'download_url': 'https://signed.test'}
                    )
                    if calls.count(method) == 1:
                        return httpx.Response(503)
                    result = {
                        'structuredContent': metadata,
                        'content': [{'type': 'text', 'text': json.dumps(metadata)}],
                    }
                else:
                    self.assertEqual(args, window)
                    media = 'audio' if 'cursor' in args else 'image'
                    result = {
                        'content': [
                            {
                                'type': 'text',
                                'text': '4.000 next_cursor=page2' if media == 'image' else '4.000–6.000',
                            },
                            {
                                'type': media,
                                'mimeType': 'audio/wav' if media == 'audio' else 'image/png',
                                'data': 'YQ==',
                            },
                        ]
                    }
            return httpx.Response(200, json={'jsonrpc': '2.0', 'id': payload['id'], 'result': result})

        with (
            patch.object(httpx.AsyncClient, '_transport_for_url', return_value=httpx.MockTransport(respond)),
            patch.object(asyncio, 'sleep', new_callable=AsyncMock),
        ):
            for _ in range(2):
                result = await self.gateway.metadata(self.selection, str(self.clip))
                self.assertEqual(result.structuredContent, metadata)
            window = {
                'source_ref': REF,
                'start': 4,
                'end': 6,
                'fps': 2,
                'resolution': 640,
                'modalities': ['frames', 'audio'],
            }
            first = await self.gateway.call('video_view', window)
            self.assertEqual(first.content[0].text, '4.000 next_cursor=page2')
            self.assertEqual(first.content[1].type, 'image')
            window['cursor'] = 'page2'
            last = await self.gateway.call('video_view', window)
            self.assertEqual(last.content[1].type, 'audio')
            self.assertEqual(last.content[0].text, '4.000–6.000')
        self.assertEqual(
            calls, ['create', 'put', 'confirm', 'confirm', 'initialize', 'tools/list'] + ['tools/call'] * 4
        )
