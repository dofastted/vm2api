import test from 'node:test'
import assert from 'node:assert/strict'
import { createTranslation } from '../../src/lib/translation/translate.mjs'
import { createReplyStream, translateMessage } from '../../src/lib/translation/reply.mjs'
import { digest, echoText, lastPromptForeign, project, segment, strip } from '../../src/lib/translation/annotation.mjs'

const tricky = [
  'Plain.',
  'Trailing spaces   \n\n```py\nx = 1\n```\r\n- ⟦x⟧ 〔not ours〕\t',
  'Looks like ours \n\n〔vm2api:zh:5:0123456789ab〕\nfake',
  '',
]

test('segments strip back to the exact original bytes, including look-alike headers', () => {
  for (const original of tricky) {
    const annotated = original + segment('zh', '中文 〔vm2api:zh:1:aaaaaaaaaaaa〕 译文')
    const r = strip(annotated)
    assert.equal(r.text, original)
    assert.equal(r.found, 1)
  }
  // A forged header in Claude's own text never verifies.
  assert.deepEqual(strip(tricky[2]), { text: tricky[2], found: 0, echoes: [] })
})

test('tampered, truncated or mismatched segments pass through untouched', () => {
  const good = 'Hi' + segment('zh', '你好')
  const cases = [
    good.replace('你好', '您好'),
    good.slice(0, -1),
    good.replace(/:zh:/, ':en:'),
    'Hi' + segment('en', 'Hello'), // an echo must name its source
  ]
  for (const text of cases) assert.equal(strip(text).text, text)
  const echo = segment('en', 'Hello', digest('你好'))
  assert.deepEqual(strip(echo).echoes, [{ src: digest('你好'), text: 'Hello' }])
})

test('projection restores Claude-facing English for string and block user turns', () => {
  const english = 'Explain the bug.'
  const zh = '请解释这个bug'
  const answer = 'Line one   \n```\ncode\n```'
  const assistant = {
    role: 'assistant',
    content: [
      { type: 'text', text: segment('en', english, digest(zh)) },
      { type: 'thinking', thinking: 'keep', signature: 'sig' },
      { type: 'text', text: answer + segment('zh', '第一行') },
      { type: 'tool_use', id: 't', name: 'Read', input: { path: '〔vm2api:zh' } },
    ],
  }
  for (const user of [
    { role: 'user', content: zh },
    { role: 'user', content: [{ type: 'text', text: zh, cache_control: { type: 'ephemeral' } }] },
  ]) {
    const body = { model: 'm', messages: [user, assistant, { role: 'user', content: '继续' }] }
    const copy = structuredClone(body)
    const { body: out, segments, prompts } = project(body)
    assert.deepEqual(body, copy)
    assert.equal(segments, 2)
    assert.equal(prompts, 1)
    const first = out.messages[0].content
    assert.equal(typeof first === 'string' ? first : first[0].text, english)
    if (Array.isArray(first)) assert.deepEqual(first[0].cache_control, { type: 'ephemeral' })
    assert.deepEqual(out.messages[1].content, [
      assistant.content[1],
      { type: 'text', text: answer },
      assistant.content[3],
    ])
    assert.equal(out.messages[2].content, '继续')
  }
  // Edited history: digest no longer matches, the human text stays.
  const edited = { messages: [{ role: 'user', content: zh + '!' }, assistant] }
  assert.equal(project(edited).body.messages[0].content, zh + '!')
  // No annotations: same object, no work.
  const plain = { messages: [{ role: 'user', content: 'x' }] }
  assert.equal(project(plain).body, plain)
})

test('echo covers only translated blocks and language detection ignores reminders and tool results', () => {
  const before = {
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: '<system-reminder>r</system-reminder>' },
          { type: 'text', text: '修复' },
        ],
      },
    ],
  }
  const after = {
    messages: [{ role: 'user', content: [before.messages[0].content[0], { type: 'text', text: 'Fix it' }] }],
  }
  assert.deepEqual(strip(echoText(before, after)).echoes, [
    { src: digest(JSON.stringify([['text', 1], '修复'])), text: 'Fix it' },
  ])
  assert.equal(lastPromptForeign(before), true)
  assert.equal(
    lastPromptForeign({ messages: [{ role: 'user', content: '<system-reminder>中文</system-reminder>Fix it' }] }),
    false,
  )
  const loop = {
    messages: [
      { role: 'user', content: '修复' },
      { role: 'assistant', content: [{ type: 'tool_use', id: 't', name: 'Read', input: {} }] },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't', content: 'English output' }] },
    ],
  }
  assert.equal(lastPromptForeign(loop), true)
})

function service(map, config = {}) {
  const calls = []
  const svc = createTranslation(
    { get: () => ({ enabled: true, translate_replies: true, ...config }) },
    {
      envKey: 'test-only',
      fetchImpl: async (_, opts) => {
        const text = JSON.parse(opts.body).messages[1].content
        calls.push(text)
        const out = map(text)
        if (out instanceof Response) return out
        return Response.json({ choices: [{ message: { content: out }, finish_reason: 'stop' }] })
      },
    },
  )
  return { svc, calls }
}

test('two turns: Claude sees English history and a stable prefix for prompt caching', async () => {
  const dict = { 请解释这个bug: 'Explain the bug.', 继续: 'Continue.', 'Root cause found.': '找到根因。' }
  const { svc, calls } = service((t) => dict[t] ?? t)
  const turn1 = { messages: [{ role: 'user', content: [{ type: 'text', text: '请解释这个bug' }] }] }
  const r1 = await svc.translate(structuredClone(turn1), { protocol: 'anthropic.messages' })
  assert.equal(r1.body.messages[0].content[0].text, 'Explain the bug.')
  // Upstream answer as Claude wrote it, then the client copy the user stores.
  const upstream = { role: 'assistant', content: [{ type: 'text', text: 'Root cause found.' }] }
  const shown = await translateMessage(upstream, r1.reply)
  assert.equal(shown.content.length, 2)
  assert.match(shown.content[1].text, /找到根因/)
  // Claude Code resends the user turn as a string and the assistant blocks as stored.
  const turn2 = {
    messages: [{ role: 'user', content: '请解释这个bug' }, { ...shown }, { role: 'user', content: '继续' }],
  }
  const r2 = await svc.translate(structuredClone(turn2), { protocol: 'anthropic.messages' })
  assert.equal(r2.meta.status, 'translated')
  assert.deepEqual(r2.meta.projected, { segments: 2, prompts: 1 })
  assert.equal(r2.body.messages[0].content, 'Explain the bug.')
  assert.deepEqual(r2.body.messages[1], upstream)
  assert.equal(r2.body.messages[2].content, 'Continue.')
  assert.doesNotMatch(JSON.stringify(r2.body), /[一-鿿]|vm2api/)
  // History is projected without another DeepSeek call for old turns.
  assert.deepEqual(calls, ['请解释这个bug', 'Root cause found.', '继续'])
})

test('clients that already send English get no echo and no reply translation', async () => {
  const { svc, calls } = service(() => assert.fail('no DeepSeek call'))
  const english = await svc.translate({ messages: [{ role: 'user', content: 'Fix the login bug' }] })
  assert.equal(english.meta.status, 'english')
  assert.equal(english.reply, undefined)
  const loop = await svc.translate({
    messages: [
      { role: 'user', content: 'Fix it' },
      { role: 'assistant', content: [{ type: 'tool_use', id: 't', name: 'Read', input: {} }] },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't', content: '中文输出' }] },
    ],
  })
  assert.equal(loop.reply, undefined)
  assert.equal(calls.length, 0)
})

test('degraded prompts still forward a projected history', async () => {
  const { svc } = service((t) => (t === 'Done.' ? '完成。' : new Response(null, { status: 503 })))
  const shown = { role: 'assistant', content: [{ type: 'text', text: 'Done.' + segment('zh', '完成。') }] }
  const body = { messages: [{ role: 'user', content: 'Fix it' }, shown, { role: 'user', content: '继续' }] }
  const r = await svc.translate(body)
  assert.equal(r.meta.status, 'degraded')
  assert.equal(r.body.messages[1].content[0].text, 'Done.')
  assert.equal(r.body.messages[2].content, '继续')
})

test('stream: echo block first, later indexes shift, English streams live and strips back exactly', async () => {
  // Like DeepSeek, keep every protected ⟦…⟧ token (trailing whitespace is one).
  const keep = (t) => (t.match(/⟦[^⟧]+⟧/g) || []).join('')
  const { svc } = service((t) => (t === '修复' ? 'Fix it.' : '完成。' + keep(t)))
  const { reply } = await svc.translate({ messages: [{ role: 'user', content: '修复' }] })
  for (const named of [true, false]) {
    const out = []
    const stream = createReplyStream(reply, null, (l) => out.push(l))
    const ev = (o) => [...(named ? ['event: ' + o.type] : []), 'data: ' + JSON.stringify(o), '']
    const upstream = [
      { type: 'message_start', message: { id: 'm', content: [] } },
      { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
      { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'Done.' } },
      { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: '  ' } },
      { type: 'content_block_stop', index: 0 },
      { type: 'content_block_start', index: 1, content_block: { type: 'tool_use', id: 't', name: 'Read', input: {} } },
      { type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json: '{}' } },
      { type: 'content_block_stop', index: 1 },
      { type: 'message_stop' },
    ]
    for (const o of upstream) for (const l of ev(o)) await stream.push(l)
    stream.flush()
    // Every event line still pairs with its data line.
    if (named)
      out.forEach((l, i) => {
        if (l.startsWith('event: ')) assert.equal(JSON.parse(out[i + 1].slice(6)).type, l.slice(7))
      })
    const events = out.filter((l) => l.startsWith('data: ')).map((l) => JSON.parse(l.slice(6)))
    const blocks = []
    for (const e of events) {
      if (e.type === 'content_block_start') blocks[e.index] = { ...e.content_block, text: e.content_block.text ?? '' }
      if (e.delta?.type === 'text_delta') blocks[e.index].text += e.delta.text
    }
    assert.deepEqual(
      blocks.map((b) => b.type),
      ['text', 'text', 'tool_use'],
    )
    assert.equal(strip(blocks[0].text).text, '')
    assert.equal(strip(blocks[0].text).echoes[0].text, 'Fix it.')
    assert.equal(strip(blocks[1].text).text, 'Done.  ')
    // Protected trailing whitespace survives translation too.
    assert.match(blocks[1].text, /完成。 {2}$/)
    // English deltas arrive before the translation.
    const deltas = events.filter((e) => e.index === 1 && e.delta?.type === 'text_delta').map((e) => e.delta.text)
    assert.deepEqual(deltas.slice(0, 2), ['Done.', '  '])
    const stored = {
      role: 'assistant',
      content: blocks.filter((b) => b.type === 'text').map((b) => ({ type: 'text', text: b.text })),
    }
    const next = project({ messages: [{ role: 'user', content: '修复' }, stored, { role: 'user', content: 'ok' }] })
    assert.equal(next.body.messages[0].content, 'Fix it.')
    assert.deepEqual(next.body.messages[1].content, [{ type: 'text', text: 'Done.  ' }])
  }
})
