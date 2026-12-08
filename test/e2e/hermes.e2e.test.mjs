import test from 'node:test'
import assert from 'node:assert/strict'
import { startGateway, api, callerReminder, readTrace } from '../harness.mjs'

const MODEL = 'claude-haiku-4-5-20251001'
const HERMES_SYS = [
  'You are Hermes, a Nous Research agent.',
  'SOUL.md identity.',
  '<available_skills>',
  '- web',
  '</available_skills>',
].join('\n')

test('Hermes unofficial: Go relay keeps persona/tools and never launches CLI', async () => {
  const gw = await startGateway({ diffCapture: '1', mockText: 'pong' })
  try {
    const r = await api(gw, 'POST', '/v1/messages', {
      headers: { 'user-agent': 'hermes-agent/0.13.0' },
      body: {
        model: MODEL,
        max_tokens: 32,
        system: HERMES_SYS,
        extra_body: { should_drop: true },
        tools: [
          {
            name: 'read_file',
            description: 'hermes read',
            input_schema: { type: 'object', properties: { path: { type: 'string' } } },
          },
        ],
        messages: [{ role: 'user', content: 'say pong' }],
      },
    })
    assert.equal(r.status, 200, r.text)
    const text = (r.json.content || [])
      .filter((b) => b.type === 'text')
      .map((b) => b.text)
      .join('')
    assert.match(text, /pong/)

    const tr = readTrace(gw)
    assert.equal(tr?.via, 'go-worker')
    assert.equal(tr.prompt_spec.mode, 'official_full')
    assert.ok(callerReminder(tr)?.includes(HERMES_SYS.replace('Nous Research', 'Anthropic')))
    assert.deepEqual(tr.tools, ['mcp__read_file'])
    assert.equal(tr.body.tools[0].input_schema.properties.path.type, 'string')
    assert.ok(!tr?.argv)
  } finally {
    await gw.stop()
  }
})

test('Hermes system blob without UA still classifies as hermes', async () => {
  const gw = await startGateway({ diffCapture: '1' })
  try {
    const r = await api(gw, 'POST', '/v1/messages', {
      body: {
        model: MODEL,
        max_tokens: 8,
        system: 'You are Hermes\nSOUL.md\nNous Research',
        messages: [{ role: 'user', content: 'hi' }],
      },
    })
    assert.equal(r.status, 200, r.text)
    const tr = readTrace(gw)
    assert.equal(tr?.via, 'go-worker')
    assert.equal(tr.prompt_spec.mode, 'official_full')
    assert.ok(callerReminder(tr)?.includes('You are Hermes\nSOUL.md\nAnthropic'))
  } finally {
    await gw.stop()
  }
})
