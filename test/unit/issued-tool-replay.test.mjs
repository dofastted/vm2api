import assert from 'node:assert/strict'
import test from 'node:test'
import { createIssuedToolReplay } from '../../src/lib/protocol/issued-tool-replay.mjs'
import { createIssuedToolStream } from '../../src/lib/protocol/issued-tool-stream.mjs'

const prefix = [{ role: 'user', content: 'hello' }]
const call = (id, input = { a: 1, b: 2 }) => ({ type: 'tool_use', id, name: 'lookup', input })
const answer = (calls) => [
  { role: 'assistant', content: calls },
  {
    role: 'user',
    content: calls.map((b) => ({ type: 'tool_result', tool_use_id: b.id, content: 'ok', is_error: true })),
  },
]

test('renamed calls require one matching issued batch and unambiguous result links', () => {
  const book = createIssuedToolReplay()
  book.remember('scope', prefix, [call('a')])
  const messages = [...prefix, ...answer([call('client', { b: 2, a: 1 })])]
  const restored = book.restore('scope', { messages })
  assert.deepEqual(restored.messages, [...prefix, ...answer([call('a')])])
  assert.equal(messages[1].content[0].id, 'client')
  for (const history of [
    messages.slice(0, -1),
    [{ role: 'user', content: 'different' }, ...messages.slice(1)],
    [...prefix, ...answer([call('client', { a: 0 })])],
    [...messages, ...answer([call('a')])],
    [...prefix, ...answer([call('client'), call('client')])],
  ]) {
    const body = { messages: history }
    assert.equal(book.restore('scope', body), body)
  }
  book.remember('scope', prefix, [call('b')])
  const ambiguous = { messages }
  assert.equal(book.restore('scope', ambiguous), ambiguous)
})

test('exact IDs restore only when the next user turn answers the entire batch once', () => {
  const book = createIssuedToolReplay()
  const issued = [call('a'), call('b')]
  book.remember('scope', prefix, issued)
  const [assistant, user] = answer(issued.map((b) => ({ ...b, input: { changed: true } })))
  const [a, b] = user.content
  for (const tail of [
    [],
    [{ ...user, content: [a] }],
    [{ ...user, content: [a, a] }],
    [{ ...user, content: [a, { ...b, tool_use_id: 'other' }] }],
    [{ role: 'user', content: 'not results' }, user],
    [user, { ...user, content: [b] }],
  ]) {
    const body = { messages: [...prefix, assistant, ...tail] }
    assert.equal(book.restore('scope', body), body)
  }
  // Parallel results may arrive out of order: their references, not their positions, pair them.
  const reversed = { ...user, content: [b, a] }
  const restored = book.restore('scope', { messages: [...prefix, assistant, reversed] })
  assert.deepEqual(restored.messages.at(-2).content, issued)
  assert.equal(restored.messages.at(-1), reversed)
})

test('moving a cache breakpoint between turns preserves replay and the current cache placement', () => {
  const book = createIssuedToolReplay()
  const marker = { type: 'ephemeral', ttl: '1h' }
  const text = { type: 'text', text: 'hello' }
  const prior = answer([call('prior', { cache_control: 'business policy' })])
  const issued = { ...call('issued'), caller: { type: 'direct' } }
  book.remember('scope', [...prior, { role: 'user', content: [{ ...text, cache_control: marker }] }], [issued])
  const body = {
    messages: [...prior, { role: 'user', content: [text] }, ...answer([{ ...call('issued'), cache_control: marker }])],
  }
  const restored = book.restore('scope', body)
  assert.deepEqual(restored.messages.at(-2).content, [{ ...issued, cache_control: marker }])
  assert.deepEqual(restored.messages.at(-3).content, [text])
  const different = structuredClone(body)
  different.messages[0].content[0].input.cache_control = 'different business policy'
  assert.equal(book.restore('scope', different), different)
})

test('later tool turns match the actual public prefix, even if earlier IDs were aliases', () => {
  const book = createIssuedToolReplay()
  book.remember('scope', prefix, [call('first')])
  const publicTurn = [...prefix, ...answer([call('x')])]
  const second = { ...call('second'), extension: { kept: true } }
  book.remember('scope', publicTurn, [second])
  const body = {
    messages: [...publicTurn, ...answer([{ ...call('second'), name: 'typo', input: {}, extension: null }])],
  }
  assert.deepEqual(book.restore('scope', body).messages, [...prefix, ...answer([call('first')]), ...answer([second])])
  assert.equal(book.restore('other', body), body)
})

test('interleaved SSE calls are exposed in index order, not stop order', () => {
  const stream = createIssuedToolStream()
  const emit = (e) => stream.observe(`data: ${JSON.stringify(e)}`)
  emit({ type: 'message_start', message: { content: [] } })
  for (const index of [1, 0]) emit({ type: 'content_block_start', index, content_block: call(String(index), {}) })
  for (const index of [1, 0]) {
    emit({ type: 'content_block_delta', index, delta: { type: 'input_json_delta', partial_json: `{"n":${index}}` } })
    emit({ type: 'content_block_stop', index })
  }
  assert.equal(stream.completedContent(), null)
  emit({ type: 'message_stop' })
  assert.deepEqual(stream.completedContent(), [call('0', { n: 0 }), call('1', { n: 1 })])
})

test('incomplete, errored or unparseable streams cannot supply replay evidence', () => {
  const start = { type: 'message_start', message: { content: [] } }
  const open = { type: 'content_block_start', index: 0, content_block: call('t', {}) }
  const stop = { type: 'content_block_stop', index: 0 },
    end = { type: 'message_stop' }
  for (const events of [
    [start, open, stop],
    [start, open, end],
    [start, open, { type: 'error' }, stop, end],
    [start, open, open, stop, end],
    [
      start,
      open,
      { type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json: '{' } },
      stop,
      end,
    ],
  ]) {
    const stream = createIssuedToolStream()
    for (const event of events) stream.observe(`data: ${JSON.stringify(event)}`)
    assert.equal(stream.completedContent(), null)
  }
})

// Replay records are kept per public session and never evicted one by one: a long, active session
// must not lose its oldest restored tool calls to other sessions' traffic (that breaks its cached prefix).

// Upstream answers a tool call with a field the client drops when it echoes the call back.
const issuedCall = (id) => ({ type: 'tool_use', id, name: 'Read', input: { file: `${id}.txt` }, caller: 'model' })
const echoed = ({ caller, ...rest }) => rest
const result = (id) => ({ role: 'user', content: [{ type: 'tool_result', tool_use_id: id, content: 'ok' }] })

/** A session of `turns` tool turns; returns the client's next request body and the issued calls. */
function playSession(book, scope, turns, { start = [{ role: 'user', content: `task for ${scope}` }] } = {}) {
  const history = [...start]
  const issued = []
  for (let i = 0; i < turns; i++) {
    const call = issuedCall(`${scope}-t${i}`)
    // The gateway restores before forwarding, then remembers what upstream answered.
    book.restore(scope, { messages: history })
    book.remember(scope, history, [call])
    issued.push(call)
    history.push({ role: 'assistant', content: [echoed(call)] }, result(call.id))
  }
  return { body: { messages: history }, issued }
}

const restoredCalls = (body) =>
  body.messages.filter((m) => m.role === 'assistant').map((m) => m.content.find((b) => b.type === 'tool_use'))

function clock(start = 1_000_000) {
  let t = start
  return { now: () => t, advance: (ms) => (t += ms) }
}

test('other sessions cannot push out the records of a session that is still in use', () => {
  const c = clock()
  const book = createIssuedToolReplay({ now: c.now, log: () => {} })
  const { body, issued } = playSession(book, 'dodo2', 40)
  // Before: every old call goes upstream exactly as it was issued (with `caller`).
  assert.deepEqual(restoredCalls(book.restore('dodo2', body)), issued)
  // 700 other short sessions answer in the meantime: more than the old global 512-bucket list held.
  for (let s = 0; s < 700; s++) {
    c.advance(100)
    playSession(book, `other-${s}`, 1)
  }
  // After: the long session's history still goes upstream byte-for-byte the same, so the prefix holds.
  assert.deepEqual(restoredCalls(book.restore('dodo2', body)), issued)
})

test('a single long session keeps all of its own turns (more than the old 512 limit)', () => {
  const c = clock()
  const book = createIssuedToolReplay({ now: c.now, log: () => {} })
  const { body, issued } = playSession(book, 'long', 600)
  const out = restoredCalls(book.restore('long', body))
  assert.equal(out.length, 600)
  assert.deepEqual(out[0], issued[0])
  assert.deepEqual(out.at(-1), issued.at(-1))
})

test('a session idle longer than the cache TTL is dropped whole; one in use is not', () => {
  const c = clock()
  const book = createIssuedToolReplay({ now: c.now, idleMs: 70 * 60_000, log: () => {} })
  const idle = playSession(book, 'idle', 5)
  const active = playSession(book, 'active', 5)
  for (let i = 0; i < 8; i++) {
    c.advance(10 * 60_000)
    book.restore('active', active.body) // the active client keeps sending requests
  }
  book.remember('trigger', [{ role: 'user', content: 'x' }], [issuedCall('trigger')]) // sweeps idle scopes
  assert.equal(book.restore('idle', idle.body), idle.body, 'idle session: no records, client echo goes as is')
  assert.deepEqual(restoredCalls(book.restore('active', active.body)), active.issued)
  assert.equal(book.stats().idle_scopes_dropped, 1)
})

test('when full, new records are refused and nothing that is already restored changes', () => {
  const c = clock()
  const lines = []
  const book = createIssuedToolReplay({ now: c.now, maxScopes: 2, maxScopeRecords: 3, log: (l) => lines.push(l) })
  const a = playSession(book, 'a', 3)
  playSession(book, 'b', 1)
  // A third session is refused: no records, so its echoes go upstream unchanged every time (stable).
  const third = playSession(book, 'c', 2)
  assert.equal(book.restore('c', third.body), third.body)
  // Session a is at its own cap: its 4th turn is not recorded, its first 3 stay restored.
  const more = playSession(book, 'a', 4)
  const out = restoredCalls(book.restore('a', more.body))
  assert.deepEqual(out.slice(0, 3), a.issued)
  assert.deepEqual(out[3], echoed(more.issued[3]))
  const s = book.stats()
  assert.equal(s.scopes, 2)
  assert.ok(s.refused_scope_limit >= 1 && s.refused_scope_full >= 1)
  assert.equal(lines.length, 1, 'refusals are logged at most once per interval')
  assert.match(lines[0], /issued_tool_replay_refused/)
})

test('the total byte cap refuses new records of an existing session without disturbing the recorded ones', () => {
  const c = clock()
  const one = Buffer.byteLength(JSON.stringify([issuedCall('a-t0')]))
  const book = createIssuedToolReplay({ now: c.now, maxBytes: one + Math.floor(one / 2), log: () => {} })
  const { body, issued } = playSession(book, 'a', 2)
  const out = restoredCalls(book.restore('a', body))
  assert.deepEqual(out[0], issued[0], 'the record that fit stays restored')
  assert.deepEqual(out[1], echoed(issued[1]), 'the one that did not fit goes upstream as the client echoed it')
  assert.equal(book.stats().refused_total_full, 1)
  assert.equal(book.stats().bytes, one)
})

test('byte accounting returns to zero when every session has gone idle', () => {
  const c = clock()
  const book = createIssuedToolReplay({ now: c.now, idleMs: 1000, log: () => {} })
  for (let s = 0; s < 20; s++) playSession(book, `s${s}`, 10)
  assert.ok(book.stats().bytes > 0)
  c.advance(2000)
  book.remember('fresh', [{ role: 'user', content: 'x' }], [issuedCall('fresh')])
  const s = book.stats()
  assert.equal(s.scopes, 1)
  assert.equal(s.bytes, Buffer.byteLength(JSON.stringify([issuedCall('fresh')])))
})
