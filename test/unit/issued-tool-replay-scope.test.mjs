import assert from 'node:assert/strict'
import test from 'node:test'
import { createIssuedToolReplay } from '../../src/lib/protocol/issued-tool-replay.mjs'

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
