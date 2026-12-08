/**
 * Long-session + multi-protocol: same x-session-id stays on the terminally
 * successful pool account while every HTTP attempt carries native history.
 */
import test from 'node:test'
import assert from 'node:assert/strict'
import pg from 'pg'
import { startGateway, api, takeTrace } from '../harness.mjs'

const MODEL = 'claude-haiku-4-5-20251001'
// Short single-turn probes intentionally reserve no scheduler seat.
const conversationTurn = (label) =>
  `Please continue our ongoing conversation using the same account and retain our previous context: ${label}`
const SID = 'conv-long-sim-001'

// Cache-breakpoint injection promotes the last (and second-to-last user) turn's
// bare-string content into a [{ type:'text', text, cache_control }] block so the
// marker has somewhere to live. History stays native and in order — this reads
// the text back out regardless of which shape a given turn ended up in.
const msgText = (m) => {
  const c = m?.content
  if (typeof c === 'string') return c
  if (Array.isArray(c)) return c.map((b) => (typeof b === 'string' ? b : (b?.text ?? ''))).join('')
  return ''
}

test('same x-session-id keeps native full history without CLI resume', async () => {
  const gw = await startGateway({ mockText: 'ack' })
  try {
    const h = { 'x-session-id': SID, 'x-kin-forward': 'cli' }

    const t1 = await api(gw, 'POST', '/v1/messages', {
      headers: h,
      body: { model: MODEL, max_tokens: 16, messages: [{ role: 'user', content: 'turn-one-hello' }] },
    })
    assert.equal(t1.status, 200, t1.text)
    const tr1 = takeTrace(gw)
    assert.ok(tr1, 'trace1')
    assert.equal(tr1.argv, undefined)
    assert.ok(msgText(tr1.body.messages[0]).endsWith('turn-one-hello'))

    const t2 = await api(gw, 'POST', '/v1/messages', {
      headers: h,
      body: {
        model: MODEL,
        max_tokens: 16,
        messages: [
          { role: 'user', content: 'turn-one-hello' },
          { role: 'assistant', content: 'ack' },
          { role: 'user', content: 'turn-two-followup' },
        ],
      },
    })
    assert.equal(t2.status, 200, t2.text)
    const tr2 = takeTrace(gw)
    assert.ok(tr2, 'trace2')
    assert.equal(tr2.argv, undefined)
    assert.equal(tr2.body.messages.length, 3)
    assert.ok(msgText(tr2.body.messages[0]).endsWith('turn-one-hello'))
    assert.ok(msgText(tr2.body.messages[2]).endsWith('turn-two-followup'))
  } finally {
    await gw.stop()
  }
})

test('one sticky session holds across three protocols and stream', async () => {
  const gw = await startGateway({ mockText: 'ack' })
  try {
    const h = { 'x-session-id': 'conv-multi-proto-1', 'x-kin-forward': 'cli' }

    const a = await api(gw, 'POST', '/v1/messages', {
      headers: h,
      body: { model: MODEL, max_tokens: 16, messages: [{ role: 'user', content: conversationTurn('p-anthropic') }] },
    })
    assert.equal(a.status, 200, a.text)
    assert.equal(takeTrace(gw).argv, undefined)

    const b = await api(gw, 'POST', '/v1/chat/completions', {
      headers: h,
      body: { model: MODEL, messages: [{ role: 'user', content: conversationTurn('p-openai-chat') }] },
    })
    assert.equal(b.status, 200, b.text)
    assert.match(JSON.stringify(b.json), /ack/)
    const trChat = takeTrace(gw)
    assert.equal(trChat.argv, undefined)
    assert.match(JSON.stringify(trChat.body.messages), /p-openai-chat/)

    const c = await api(gw, 'POST', '/v1/responses', {
      headers: h,
      body: { model: MODEL, input: conversationTurn('p-openai-responses') },
    })
    assert.equal(c.status, 200, c.text)
    const trResp = takeTrace(gw)
    assert.equal(trResp.argv, undefined)
    assert.match(JSON.stringify(trResp.body.messages), /p-openai-responses/)

    const res = await fetch(gw.baseUrl + '/v1/messages', {
      method: 'POST',
      headers: {
        'x-kin-forward': 'cli',
        authorization: `Bearer ${gw.apiKey}`,
        'content-type': 'application/json',
        'x-session-id': 'conv-multi-proto-1',
      },
      body: JSON.stringify({
        model: MODEL,
        stream: true,
        max_tokens: 16,
        messages: [{ role: 'user', content: conversationTurn('p-stream') }],
      }),
    })
    assert.equal(res.status, 200)
    const sse = await res.text()
    assert.match(sse, /event:/)
    assert.match(sse, /data:/)
    const trSse = takeTrace(gw)
    assert.equal(trSse.argv, undefined)
    assert.match(JSON.stringify(trSse.body.messages), /p-stream/)

    const snap = await api(gw, 'GET', '/admin/routing')
    assert.equal(snap.status, 200, snap.text)
    const sessions = snap.json?.sticky?.sessions || {}
    const hit = sessions['claude:conv-multi-proto-1']
    assert.ok(hit, `missing sticky bind: ${JSON.stringify(snap.json?.sticky)}`)
    assert.equal(hit.model_family, 'claude')
    assert.ok(hit.hits >= 4, `hits=${hit.hits}`)
    assert.equal(hit.vm_id, 'vm-sim-01')
    assert.equal(JSON.parse(trSse.metadata.user_id).account_uuid, 'acct-seed')
  } finally {
    await gw.stop()
  }
})

test('different x-session-id creates independent sticky bindings', async () => {
  const gw = await startGateway({ mockText: 'ack' })
  try {
    await api(gw, 'POST', '/v1/messages', {
      headers: { 'x-kin-forward': 'cli', 'x-session-id': 'conv-A' },
      body: { model: MODEL, max_tokens: 8, messages: [{ role: 'user', content: conversationTurn('only-A') }] },
    })
    takeTrace(gw)
    await api(gw, 'POST', '/v1/messages', {
      headers: { 'x-kin-forward': 'cli', 'x-session-id': 'conv-B' },
      body: { model: MODEL, max_tokens: 8, messages: [{ role: 'user', content: conversationTurn('only-B') }] },
    })
    const trB = takeTrace(gw)
    assert.ok(trB)
    assert.equal(trB.argv, undefined)
    assert.ok(msgText(trB.body.messages[0]).endsWith('only-B'))
    const snap = await api(gw, 'GET', '/admin/routing')
    assert.ok(snap.json.sticky.sessions['claude:conv-A'])
    assert.ok(snap.json.sticky.sessions['claude:conv-B'])
  } finally {
    await gw.stop()
  }
})

test('sticky bindings persist in PostgreSQL after a long sequential session', async () => {
  const gw = await startGateway({ mockText: 'n' })
  try {
    const h = { 'x-session-id': 'conv-long-n', 'x-kin-forward': 'cli' }
    for (let i = 0; i < 6; i++) {
      const r = await api(gw, 'POST', '/v1/messages', {
        headers: h,
        body: { model: MODEL, max_tokens: 8, messages: [{ role: 'user', content: conversationTurn(`n-${i}`) }] },
      })
      assert.equal(r.status, 200, r.text)
      const tr = takeTrace(gw)
      assert.equal(tr.argv, undefined)
      assert.ok(msgText(tr.body.messages[0]).endsWith(`n-${i}`))
    }
    const client = new pg.Client({ connectionString: gw.pgUrl })
    await client.connect()
    try {
      const deadline = Date.now() + 5000
      let row
      do {
        const result = await client.query(
          "SELECT node_id, hits FROM scheduler_sticky_bindings WHERE scope_kind = 'session' AND model_family = 'claude' AND identity_id = $1",
          ['conv-long-n'],
        )
        row = result.rows[0]
        if (Number(row?.hits) >= 6) break
        await new Promise((r) => setTimeout(r, 50))
      } while (Date.now() < deadline)
      assert.equal(row?.node_id, 'vm-sim-01')
      assert.ok(Number(row.hits) >= 6, `hits=${row.hits}`)
    } finally {
      await client.end()
    }
  } finally {
    await gw.stop()
  }
})
