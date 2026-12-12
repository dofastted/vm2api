import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { materializeRemoteImageSources } from '../../src/lib/protocol/images.mjs'
import { fetchRemoteImageAsBase64 } from '../../src/lib/protocol/remote-image-materialize.mjs'

const PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
  'base64',
)

test('materializeRemoteImageSources fetches url images to base64', async () => {
  const fetchRemoteImage = async (url, options) => {
    assert.match(url, /^https:\/\/example.com\/a.png$/)
    assert.deepEqual(options, { maxBytes: 8 * 1024 * 1024, timeoutMs: 20_000 })
    return { mimeType: 'image/png', data: PNG.toString('base64') }
  }
  const out = await materializeRemoteImageSources(
    {
      model: 'claude-opus-4-6',
      messages: [
        {
          role: 'user',
          content: [
            { type: 'text', text: '这是什么?' },
            { type: 'image', source: { type: 'url', url: 'https://example.com/a.png' } },
          ],
        },
      ],
    },
    { fetchRemoteImage },
  )
  assert.equal(out.messages[0].content[1].source.type, 'base64')
  assert.equal(out.messages[0].content[1].source.media_type, 'image/png')
  assert.equal(out.messages[0].content[1].source.data, PNG.toString('base64'))
})

test('materializeRemoteImageSources keeps url when fetch fails', async () => {
  const out = await materializeRemoteImageSources(
    {
      messages: [
        {
          role: 'user',
          content: [{ type: 'image', source: { type: 'url', url: 'https://example.com/missing.png' } }],
        },
      ],
    },
    {
      fetchRemoteImage: async () => {
        throw new Error('download failed')
      },
    },
  )
  assert.equal(out.messages[0].content[0].source.type, 'url')
})

test('materializeRemoteImageSources blocks a redirect to metadata before the second request', async () => {
  const body = {
    messages: [
      {
        role: 'user',
        content: [{ type: 'image', source: { type: 'url', url: 'https://images.example/start.png' } }],
      },
    ],
  }
  let requestCalls = 0
  const out = await materializeRemoteImageSources(body, {
    fetchRemoteImage: (url, options) =>
      fetchRemoteImageAsBase64(url, {
        ...options,
        lookup: async () => [{ address: '93.184.216.34', family: 4 }],
        requestImpl: (_requestOptions, callback) => {
          requestCalls++
          const req = new EventEmitter()
          req.destroy = () => {}
          req.end = () => {
            const res = new EventEmitter()
            res.statusCode = 302
            res.headers = { location: 'http://169.254.169.254/latest/meta-data/' }
            res.destroy = () => {}
            callback(res)
          }
          return req
        },
      }),
  })
  assert.equal(requestCalls, 1)
  assert.equal(out, body)
})

test('materializeRemoteImageSources reuses local tool history and still finds nested remote images', async () => {
  const local = { type: 'image', source: { type: 'base64', media_type: 'image/png', data: PNG.toString('base64') } }
  const remote = { type: 'image_url', image_url: 'https://example.com/nested.png' }
  const tool = { type: 'tool_result', tool_use_id: 'toolu_example', content: [local] }
  const body = { messages: [{ role: 'user', content: [tool] }] }
  let calls = 0
  const fetchRemoteImage = async (url) => {
    assert.equal(url, remote.image_url)
    calls++
    return { mimeType: 'image/png', data: PNG.toString('base64') }
  }
  assert.equal(await materializeRemoteImageSources(body, { fetchRemoteImage }), body)
  assert.equal(calls, 0)
  const mixed = { messages: [{ role: 'user', content: [{ ...tool, content: [local, remote] }] }] }
  const output = await materializeRemoteImageSources(mixed, { fetchRemoteImage })
  assert.equal(calls, 1)
  assert.deepEqual(output.messages[0].content[0].content, [local, local])
  assert.equal(mixed.messages[0].content[0].content[1], remote)
})
