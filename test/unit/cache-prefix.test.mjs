import test from 'node:test'
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import {
  cachePrefixSessionCountsForTest,
  clearCachePrefixSessions,
  confirmCachePrefix,
  describeCacheContinuity,
  DROPPED_IMAGE_TEXT,
  messageImageCount,
  firstHistoryDiff,
  peekCachePrefix,
  prepareCachePrefix,
} from '../../src/lib/protocol/cache-prefix.mjs'
import { VerifiedQuotaReads, estimateRequestRisk } from '../../src/lib/pool/quota-request-risk.mjs'

function track(key, value, now) {
  const { body: _sent, ...prefix } = prepareCachePrefix(key, value, now)
  return prefix
}

const body = (system, ...texts) => ({
  tools: [{ name: 'Read' }],
  system: [{ type: 'text', text: system }],
  messages: texts.map((text, i) => ({ role: i % 2 ? 'assistant' : 'user', content: text })),
})

test('a growing conversation keeps its prefix', () => {
  clearCachePrefixSessions()
  assert.deepEqual(track('s', body('p', 'u1'), 0), { turn: 1, break: null })
  assert.deepEqual(track('s', body('p', 'u1', 'a1', 'u2'), 1), { turn: 2, break: null })
})

test('moving cache markers is not a history break', () => {
  clearCachePrefixSessions()
  const first = {
    messages: [
      { role: 'user', content: [{ type: 'text', text: 'u1', cache_control: { type: 'ephemeral', ttl: '1h' } }] },
    ],
  }
  const second = {
    messages: [
      { role: 'user', content: [{ type: 'text', text: 'u1' }] },
      { role: 'assistant', content: [{ type: 'text', text: 'a1' }] },
      { role: 'user', content: [{ type: 'text', text: 'u2', cache_control: { type: 'ephemeral', ttl: '1h' } }] },
    ],
  }
  track('s', first, 0)
  assert.equal(track('s', second, 1).break, null)
})

test('the first changed section is reported', () => {
  clearCachePrefixSessions()
  track('s', body('p', 'u1', 'a1', 'u2'), 0)
  const system = track('s', body('p2', 'u1', 'a1', 'u2', 'a2', 'u3'), 1).break
  assert.equal(system.section, 'system')
  assert.equal(system.kind, 'text')
  const edited = track('s', body('p2', 'u1', 'edited', 'u2', 'a2', 'u3'), 2).break
  assert.equal(edited.section, 'messages')
  assert.equal(edited.index, 1)
  assert.equal(edited.kind, 'text')
  assert.equal(edited.diff.reason, 'part')
  assert.equal(edited.diff.fields.change, 'length')
  const shorter = track('s', body('p2', 'u1'), 3).break
  assert.equal(shorter.section, 'messages')
  assert.equal(shorter.index, 1)
  assert.equal(shorter.kind, 'structure')
  assert.equal(shorter.diff.reason, 'missing')
})

test('an idle session past the longest TTL starts over', () => {
  clearCachePrefixSessions()
  track('s', body('p', 'u1'), 0)
  assert.deepEqual(track('s', body('other', 'u1'), 60 * 60_000), { turn: 1, break: null })
})

test('idle snapshots are dropped on the next write, not kept until the size limit', () => {
  clearCachePrefixSessions()
  track('old', body('p', 'u1'), 0)
  track('recent', body('p', 'u1'), 30 * 60_000)
  track('new', body('p', 'u1'), 60 * 60_000 + 1)
  // `old` is past the longest cache TTL; its image floor lasts a day.
  assert.deepEqual(cachePrefixSessionCountsForTest(), { sessions: 2, images: 3 })
  track('later', body('p', 'u1'), 24 * 60 * 60_000 + 1)
  assert.deepEqual(cachePrefixSessionCountsForTest(), { sessions: 1, images: 3 })
  track('next day', body('p', 'u1'), 25 * 60 * 60_000 + 1)
  assert.deepEqual(cachePrefixSessionCountsForTest(), { sessions: 1, images: 2 })
})

test('a session written again is not swept by its first write time', () => {
  clearCachePrefixSessions()
  track('a', body('p', 'u1'), 0)
  track('b', body('p', 'u1'), 10 * 60_000)
  track('a', body('p', 'u1', 'a1', 'u2'), 50 * 60_000)
  track('c', body('p', 'u1'), 70 * 60_000)
  assert.equal(cachePrefixSessionCountsForTest().sessions, 2)
  assert.deepEqual(track('a', body('p', 'u1', 'a1', 'u2', 'a2', 'u3'), 71 * 60_000), { turn: 3, break: null })
})

test('inbound to outbound image edits are classified without storing bytes', () => {
  const inbound = {
    messages: [
      {
        role: 'user',
        content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'aaa'.repeat(40) } }],
      },
    ],
  }
  const outbound = {
    messages: [
      {
        role: 'user',
        content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'bbb'.repeat(40) } }],
      },
    ],
  }
  const imageDiff = firstHistoryDiff(inbound, outbound)
  assert.equal(imageDiff.section, 'messages')
  assert.equal(imageDiff.index, 0)
  assert.equal(imageDiff.kind, 'image')
  assert.equal(JSON.stringify(imageDiff).includes('aaa'), false)
  assert.equal(JSON.stringify(imageDiff).includes('bbb'), false)
  const summary = JSON.stringify(
    describeCacheContinuity({
      inbound,
      outbound,
      layer: 'node_object',
      ttl: '1h',
      sessionId: 'sess',
      vmId: 'vm-01',
      accountId: 'acc',
      requestId: 'req',
    }),
  )
  assert.equal(summary.includes('aaa'), false)
  assert.equal(summary.includes('bbb'), false)
  const described = describeCacheContinuity({
    inbound,
    outbound,
    layer: 'node_object',
    ttl: '1h',
    sessionId: 'sess',
    vmId: 'vm-01',
    accountId: 'acc',
    requestId: 'req',
  })
  assert.equal(described.layer, 'node_object')
  assert.equal(described.wire_observed, false)
  assert.equal(described.ttl, '1h')
  assert.equal(described.session_id, 'sess')
  assert.equal(described.vm_id, 'vm-01')
  assert.equal(described.account_id, 'acc')
})

test('structure names the changed tool_result field and does not keep its text', () => {
  clearCachePrefixSessions()
  const tool = (content) => ({
    messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content }] }],
  })
  track('s', tool('file contents alpha'), 0)
  const broke = track('s', tool('file contents beta and more'), 1).break
  assert.equal(broke.kind, 'structure')
  assert.equal(broke.diff.reason, 'part')
  assert.equal(broke.diff.type, 'tool_result')
  assert.equal(broke.diff.fields.changed[0].key, 'content')
  assert.equal(broke.diff.fields.changed[0].change, 'length')
  const encoded = JSON.stringify(broke)
  assert.equal(encoded.includes('alpha'), false)
  assert.equal(encoded.includes('beta'), false)
})

test('an official token counter inside a tool result is labeled without rewriting it', () => {
  clearCachePrefixSessions()
  const tool = (n) => ({
    messages: [
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: 't1', content: `note <total_tokens>${n} tokens left</total_tokens>` },
        ],
      },
    ],
  })
  track('s', tool(100), 0)
  const broke = track('s', tool(90), 1).break
  assert.equal(broke.diff.fields.change, 'counter_only')
  assert.equal(JSON.stringify(broke).includes('tokens left'), false)
})

test('extra message fields and key order are not called a block-shape change', () => {
  clearCachePrefixSessions()
  track('s', { messages: [{ role: 'user', content: 'u1' }] }, 0)
  const extra = track('s', { messages: [{ role: 'user', content: 'u1', extra: 1 }] }, 1).break
  assert.equal(extra.kind, 'structure')
  assert.equal(extra.diff.reason, 'message_fields')
  assert.deepEqual(extra.diff.added, ['extra'])
  const ordered = {
    messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'same' }] }],
  }
  const reordered = {
    messages: [{ role: 'user', content: [{ content: 'same', tool_use_id: 't1', type: 'tool_result' }] }],
  }
  clearCachePrefixSessions()
  track('s', ordered, 0)
  const order = track('s', reordered, 1).break
  assert.equal(order.diff.fields.key_order, true)
})

test('a counter nested in tool_result.content[] is counter_only', () => {
  clearCachePrefixSessions()
  const tool = (n) => ({
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: 't1',
            content: [{ type: 'text', text: `<total_tokens>${n} tokens left</total_tokens>` }],
          },
        ],
      },
    ],
  })
  track('s', tool(100), 0)
  const broke = track('s', tool(90), 1).break
  assert.equal(broke.diff.fields.change, 'counter_only')
  assert.equal(broke.diff.fields.changed, undefined)
  assert.equal(JSON.stringify(broke).includes('tokens left'), false)
})

test('a tools difference does not hide a message difference', () => {
  const inbound = {
    tools: [{ name: 'Read', input_schema: { type: 'object' } }],
    messages: [{ role: 'user', content: 'u1' }],
  }
  const outbound = {
    tools: [{ name: 'Read', input_schema: { type: 'object', required: ['path'] } }],
    messages: [{ role: 'user', content: 'u1 changed' }],
  }
  const diff = firstHistoryDiff(inbound, outbound)
  assert.equal(diff.section, 'tools')
  assert.deepEqual(
    diff.sections.map((item) => item.section),
    ['tools', 'messages'],
  )
  assert.equal(diff.sections[1].index, 0)
  assert.equal(diff.sections[1].diff.reason, 'part')
  assert.equal(JSON.stringify(diff).includes('u1 changed'), false)
})

test('a sampled counter plus an unsampled tool body change is not counter_only', () => {
  clearCachePrefixSessions()
  const tool = (n, tail) => ({
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: 't1',
            content: [
              { type: 'text', text: `<total_tokens>${n} tokens left</total_tokens>` },
              { type: 'text', text: 'b' },
              { type: 'text', text: 'c' },
              { type: 'text', text: 'd' },
              { type: 'text', text: 'e' },
              { type: 'text', text: 'f' },
              { type: 'text', text: tail },
            ],
          },
        ],
      },
    ],
  })
  track('s', tool(100, 'alpha'), 0)
  const broke = track('s', tool(90, 'beta changed'), 1).break
  const encoded = JSON.stringify(broke)
  assert.notEqual(broke.diff.fields.change, 'counter_only')
  assert.equal(encoded.includes('"change":"unknown"'), true)
  assert.equal(encoded.includes('"capped":true'), true)
  assert.equal(JSON.stringify(broke).includes('beta'), false)
})

test('a depth-capped object difference stays unknown instead of disappearing', () => {
  clearCachePrefixSessions()
  const tool = (note) => ({
    messages: [
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: 't1',
            content: [{ type: 'text', text: 'same', source: { meta: { note } } }],
          },
        ],
      },
    ],
  })
  track('s', tool('alpha'), 0)
  const broke = track('s', tool('beta'), 1).break
  assert.notEqual(broke.diff.fields.change, 'counter_only')
  assert.equal(JSON.stringify(broke).includes('"change":"unknown"'), true)
  assert.equal(JSON.stringify(broke).includes('"capped":true'), true)
  assert.equal(JSON.stringify(broke).includes('alpha'), false)
  assert.equal(JSON.stringify(broke).includes('beta'), false)
})

const MARK = { type: 'ephemeral', ttl: '1h' }

function markTail(message) {
  const content = message.content.slice()
  content[content.length - 1] = { ...content[content.length - 1], cache_control: { ...MARK } }
  return { ...message, content }
}

// Node's cli-hop layout: two system markers plus the last two user turns.
function marked(messages) {
  const users = messages.flatMap((message, i) => (message.role === 'user' ? [i] : [])).slice(-2)
  return {
    system: [
      { type: 'text', text: 'identity', cache_control: { ...MARK } },
      { type: 'text', text: 'prompt', cache_control: { ...MARK } },
    ],
    tools: [{ name: 'shot' }],
    messages: messages.map((message, i) => (users.includes(i) ? markTail(message) : message)),
  }
}

const png = (n) => ({ type: 'image', source: { type: 'base64', media_type: 'image/png', data: `png-${n}` } })

// oh-my-pi's Anthropic wire: an image-only result is labeled while the image is
// there and becomes DROPPED_IMAGE_TEXT once its image budget drops it.
function ompResult(n, kept, tag = 't') {
  const imageOnly = n % 3 === 0
  let content
  if (imageOnly)
    content = kept
      ? [{ type: 'text', text: '(see attached image)' }, png(n)]
      : [{ type: 'text', text: DROPPED_IMAGE_TEXT }]
  else content = kept ? [{ type: 'text', text: `shot ${n}` }, png(n)] : [{ type: 'text', text: `shot ${n}` }]
  return { role: 'user', content: [{ type: 'tool_result', tool_use_id: `${tag}${n}`, content }] }
}

function ompBody(shots, budget, tag = 't') {
  const messages = [{ role: 'user', content: [{ type: 'text', text: 'take screenshots' }] }]
  for (let n = 1; n <= shots; n++) {
    messages.push({ role: 'assistant', content: [{ type: 'tool_use', id: `${tag}${n}`, name: 'shot', input: {} }] })
    messages.push(ompResult(n, n > shots - budget, tag))
  }
  return marked(messages)
}

const sentImages = (body) => body.messages.reduce((sum, message) => sum + messageImageCount(message), 0)

test('caller message cache policy preserves image blocks and multiple markers during history edits', () => {
  clearCachePrefixSessions()
  const options = { preserveMessageCache: true }
  const first = {
    messages: Array.from({ length: 9 }, (_, i) => ({
      role: i % 2 ? 'assistant' : 'user',
      content: [{ type: 'text', text: `m${i}` }, ...(i % 2 ? [] : [png(i)])],
    })),
  }
  first.messages[2].content[0].cache_control = { ...MARK }
  first.messages[2].content[1].cache_control = { ...MARK }
  first.messages[8].content[0].cache_control = { type: 'ephemeral' }
  assert.equal(prepareCachePrefix('caller-images', first, 0, options).body, first)
  confirmCachePrefix('caller-images', 0)
  const next = structuredClone(first)
  next.messages[0].content.pop()
  const prepared = prepareCachePrefix('caller-images', next, 1, options)
  assert.equal(prepared.body, next)
  assert.equal(prepared.break.index, 0)
  assert.equal(prepared.image_floor, undefined)
  assert.equal(prepared.anchor, undefined)
  confirmCachePrefix('caller-images', 1)
  // Quota diagnostics must compare the same untrimmed history the caller sent.
  assert.equal(peekCachePrefix('caller-images', next, 2).break, null)
  assert.equal(peekCachePrefix('caller-images', next, 2).confirmed, true)
})

test('caller message cache policy bypasses an existing image floor across accounts', () => {
  clearCachePrefixSessions()
  const options = { imageKey: 'shared-images' }
  for (let shots = 1; shots <= 8; shots++) prepareCachePrefix('gateway-images', ompBody(shots, 4), shots, options)
  assert.ok(prepareCachePrefix('gateway-images', ompBody(8, 4), 9, options).image_floor > 0)
  const inbound = ompBody(9, 4)
  const prepared = prepareCachePrefix('caller-images', inbound, 10, { ...options, preserveMessageCache: true })
  assert.equal(prepared.body, inbound)
  assert.equal(prepared.image_floor, undefined)
  assert.equal(peekCachePrefix('caller-images', inbound, 11).break, null)
  // Switching back to generated markers can optimize future client drops.
  assert.ok(prepareCachePrefix('gateway-images', ompBody(10, 4), 12, options).image_floor > 0)
})

test('oh-my-pi dropping its oldest image breaks the prefix once per half budget, not every turn', () => {
  clearCachePrefixSessions()
  const budget = 4
  const breaks = []
  for (let shots = 1; shots <= 24; shots++) {
    const inbound = ompBody(shots, budget)
    const peeked = peekCachePrefix('omp', inbound, shots)
    const { body: sent, ...prefix } = prepareCachePrefix('omp', inbound, shots)
    assert.equal(peeked.break === null, prefix.break === null, `peek and send disagree at ${shots}`)
    assert.equal(messageImageCount(sent.messages.at(-1)), 1, 'the newest screenshot is always sent')
    assert.ok(sentImages(sent) <= budget)
    if (shots >= budget) assert.ok(sentImages(sent) >= budget / 2)
    if (!prefix.break) continue
    breaks.push(shots)
    assert.ok(prefix.anchor < prefix.break.index, 'the read marker sits in front of the break')
    const markers = describeCacheContinuity({ outbound: sent }).markers
    assert.equal(markers.length, 4)
    assert.ok(markers.every((marker) => marker.ttl === '1h'))
    // The write marker sits right in front of the oldest image still sent, where the next drop lands.
    const oldest = sent.messages.findIndex((message, i) => i >= prefix.break.index && messageImageCount(message))
    assert.equal(prefix.checkpoint, oldest - 2)
    assert.deepEqual(
      markers.filter((marker) => marker.section === 'messages').map((marker) => marker.index),
      [prefix.anchor, prefix.checkpoint],
    )
  }
  // Without the floor every turn from the fifth would break: 20 rewrites.
  assert.deepEqual(breaks, [5, 8, 11, 14, 17, 20, 23])
})

test('a client that never drops an image is sent unchanged', () => {
  clearCachePrefixSessions()
  for (let shots = 1; shots <= 6; shots++) {
    const inbound = ompBody(shots, Number.POSITIVE_INFINITY)
    const { body: sent, ...prefix } = prepareCachePrefix('keep', inbound, shots)
    assert.equal(sent, inbound)
    assert.equal(prefix.break, null)
    assert.equal(prefix.image_floor, undefined)
  }
})

test('a rewind to a same-length history drops the image floor and keeps every new image', () => {
  clearCachePrefixSessions()
  for (let shots = 1; shots <= 8; shots++) prepareCachePrefix('rewind', ompBody(shots, 4), shots)
  assert.ok(prepareCachePrefix('rewind', ompBody(8, 4), 9).image_floor > 0, 'the floor is active before the rewind')
  // Same first prompt, then different turns: same length, every image present.
  const replaced = ompBody(8, Number.POSITIVE_INFINITY, 'r')
  const { body: sent, ...prefix } = prepareCachePrefix('rewind', replaced, 10)
  assert.equal(prefix.image_floor, undefined)
  assert.equal(sentImages(sent), 8)
  assert.equal(sentImages(prepareCachePrefix('rewind', ompBody(9, Number.POSITIVE_INFINITY, 'r'), 11).body), 9)
})

test('a history edit behind both message markers anchors the last user turn before it', () => {
  clearCachePrefixSessions()
  const texts = (edited) =>
    Array.from({ length: 10 }, (_, i) => ({
      role: i % 2 ? 'assistant' : 'user',
      content: [{ type: 'text', text: i === 3 && edited ? 'edited' : `m${i}` }],
    }))
  prepareCachePrefix('edit', marked(texts(false)), 0)
  const { body: sent, ...prefix } = prepareCachePrefix('edit', marked(texts(true)), 1)
  assert.equal(prefix.break.index, 3)
  assert.equal(prefix.anchor, 2)
  const markers = describeCacheContinuity({ outbound: sent }).markers.filter((marker) => marker.section === 'messages')
  assert.deepEqual(
    markers.map((marker) => [marker.index, marker.ttl]),
    [
      [2, '1h'],
      [8, '1h'],
    ],
  )
})

// One tool turn per `t`; a screenshot every `every` turns; omp keeps the newest `budget`.
function sparseBody(turns, every, budget) {
  const shots = Array.from({ length: Math.floor(turns / every) }, (_, i) => (i + 1) * every)
  const kept = new Set(shots.slice(-budget))
  const messages = [{ role: 'user', content: [{ type: 'text', text: 'drive the browser' }] }]
  for (let t = 1; t <= turns; t++) {
    messages.push({ role: 'assistant', content: [{ type: 'tool_use', id: `t${t}`, name: 'act', input: {} }] })
    if (t % every)
      messages.push({ role: 'user', content: [{ type: 'tool_result', tool_use_id: `t${t}`, content: `ok ${t}` }] })
    else messages.push(ompResult(t, kept.has(t)))
  }
  return marked(messages)
}

// Upstream prompt cache: an entry per (marker position, exact prefix). A request
// reads the newest entry at a marker or within 20 blocks before one, writes an
// entry at every marker, pays creation from the read point to its last marker,
// and full input for everything after it. Text weighs 400 tokens a message, an
// image 1500. Billed against plain input: 1h creation 2×, uncached input 1×.
function upstreamCache() {
  const entries = new Set()
  const strip = (value) => JSON.stringify(value, (key, nested) => (key === 'cache_control' ? undefined : nested))
  return (body) => {
    const { messages } = body
    const prefix = []
    let hash = ''
    for (const message of messages) {
      hash = createHash('sha256').update(hash).update(strip(message)).digest('hex')
      prefix.push(hash)
    }
    const blocks = messages.map((message) => (Array.isArray(message.content) ? message.content.length : 1))
    const tokens = messages.map((message) => 400 + 1500 * messageImageCount(message))
    const markers = messages.flatMap((message, i) =>
      Array.isArray(message.content) && message.content.some((block) => block.cache_control) ? [i] : [],
    )
    let read = -1
    for (const marker of markers) {
      for (let i = marker, budget = 20; i >= 0 && budget > 0; budget -= blocks[i], i--) {
        if (!entries.has(`${i}:${prefix[i]}`)) continue
        read = Math.max(read, i)
        break
      }
    }
    for (const marker of markers) entries.add(`${marker}:${prefix[marker]}`)
    const last = Math.max(...markers)
    const sum = (from, to) => tokens.slice(from, to).reduce((total, n) => total + n, 0)
    return 2 * sum(read + 1, last + 1) + sum(Math.max(read, last) + 1, messages.length)
  }
}

function cacheCost(turns, every, budget) {
  clearCachePrefixSessions()
  const direct = upstreamCache()
  const gateway = upstreamCache()
  const cost = { direct: 0, gateway: 0, ideal: 0 }
  for (let t = 1; t <= turns; t++) {
    const inbound = sparseBody(t, every, budget)
    cost.direct += direct(inbound)
    const { body: sent } = prepareCachePrefix('cost', inbound, t)
    confirmCachePrefix('cost', t)
    cost.gateway += gateway(sent)
    // Each turn's new messages written to cache once.
    cost.ideal += 2 * (800 + (t % every ? 0 : 1500))
  }
  return cost
}

test('screenshots past the client image budget no longer rewrite the history behind them', () => {
  for (const every of [1, 3, 8, 20]) {
    const cost = cacheCost(240, every, 5)
    // The checkpoint write is what keeps this bound: without it, 4.5–15× ideal.
    // The client alone drops its oldest image far back on every new screenshot.
    assert.ok(cost.direct > 5 * cost.ideal, `every ${every}: direct ${cost.direct} ideal ${cost.ideal}`)
    assert.ok(cost.gateway < 3 * cost.ideal, `every ${every}: gateway ${cost.gateway} ideal ${cost.ideal}`)
  }
})

test('an entry written with an omitted ttl is not read back after five minutes', () => {
  const minute = 60_000
  // Message 2 carries an explicit 1h marker; 4 and the tail the omitted 5m default.
  const marker = (i, length) =>
    i === 2 ? { type: 'ephemeral', ttl: '1h' } : i === 4 || i === length - 1 ? { type: 'ephemeral' } : null
  const history = (length, edits = {}) => ({
    messages: Array.from({ length }, (_, i) => ({
      role: i % 2 ? 'assistant' : 'user',
      content: [
        { type: 'text', text: edits[i] ?? `m${i}`, ...(marker(i, length) ? { cache_control: marker(i, length) } : {}) },
      ],
    })),
  })
  // The edit at 6 leaves the entries at 2 (1h) and 4 (5m) in front of it.
  const anchorAfter = (gap) => {
    clearCachePrefixSessions()
    prepareCachePrefix('ttl', history(7), 0)
    confirmCachePrefix('ttl', 0)
    return prepareCachePrefix('ttl', history(9, { 6: 'x' }), gap).anchor
  }
  assert.equal(anchorAfter(4 * minute), 4)
  assert.equal(anchorAfter(6 * minute), 2)
})

test('the image floor follows the caller session to another account', () => {
  clearCachePrefixSessions()
  for (let turns = 1; turns <= 120; turns++)
    prepareCachePrefix('acct-a:s', sparseBody(turns, 8, 5), turns, { imageKey: 'caller' })
  const floor = prepareCachePrefix('acct-a:s', sparseBody(121, 8, 5), 121, { imageKey: 'caller' }).image_floor
  assert.ok(floor > 0)
  const switched = prepareCachePrefix('acct-b:s', sparseBody(122, 8, 5), 122, { imageKey: 'caller' })
  assert.equal(switched.image_floor, floor)
  assert.ok(switched.body.messages.slice(0, floor).every((message) => messageImageCount(message) === 0))
  // The client's next drop sits below the floor: no second rewrite on the new account.
  prepareCachePrefix('acct-b:s', sparseBody(123, 8, 5), 123, { imageKey: 'caller' })
  assert.equal(prepareCachePrefix('acct-b:s', sparseBody(128, 8, 5), 124, { imageKey: 'caller' }).break, null)
})

test('an anchor reads the newest entry an earlier turn wrote, not an unwritten user turn', () => {
  clearCachePrefixSessions()
  const history = (length, edits = {}) =>
    Array.from({ length }, (_, i) => ({
      role: i % 2 ? 'assistant' : 'user',
      content: [{ type: 'text', text: edits[i] ?? `m${i}` }],
    }))
  prepareCachePrefix('w', marked(history(10)), 0)
  confirmCachePrefix('w', 0)
  // An edit at 2 rewrites from 0; this turn writes its anchor (0) and tail (8).
  assert.equal(prepareCachePrefix('w', marked(history(10, { 2: 'x' })), 1).anchor, 0)
  confirmCachePrefix('w', 1)
  // User turns 4 and 6 were never a tail; 0 is the newest live entry before 7.
  const { anchor } = prepareCachePrefix('w', marked(history(12, { 2: 'x', 7: 'y' })), 2)
  assert.equal(anchor, 0)
})

test('persona Environment injection does not break the prefix when each turn ends with a caller reminder', async () => {
  const { applyCrsUnofficialPersona } = await import('../../src/lib/identity/crs-persona.mjs')
  const { prepareCliHopBody } = await import('../../src/lib/protocol/outbound-attempt.mjs')
  clearCachePrefixSessions()
  const model = 'claude-opus-5-5'
  const history = []
  for (let turn = 0; turn < 3; turn++) {
    // Claude Code resends its own trailing role=system reminder, never the gateway's Environment.
    history.push({ role: 'user', content: [{ type: 'text', text: `question ${turn}` }] })
    history.push({
      role: 'system',
      content: [{ type: 'text', text: `<total_tokens>${1000 - turn} tokens left</total_tokens>` }],
    })
    const rendered = applyCrsUnofficialPersona(
      { model, system: 'caller rules', messages: structuredClone(history) },
      { forceConfigured: true, mode: 'official_full', model },
    )
    const wire = prepareCliHopBody(rendered, { stream: true, personaPreset: 'official_full' })
    const { break: br } = prepareCachePrefix('acct:persona-env', wire, turn)
    assert.equal(br, null, `turn ${turn} broke at messages[${br?.index}] ${br?.diff?.reason}`)
    confirmCachePrefix('acct:persona-env', turn)
    history.push({ role: 'assistant', content: [{ type: 'text', text: `answer ${turn}` }] })
  }
})

test('the continuity diagnostic reuses the request body digests (#1497)', async () => {
  const { createRequestBodyContext, requestBodyContextStats, resetRequestBodyContextStats } = await import(
    '../../src/lib/protocol/request-body-context.mjs'
  )
  const inbound = body('you are a cli', 'turn one', 'answer one', 'turn two')
  // The outbound body shares the untouched messages and rewrites the system
  // block, which is what the gateway's persona injection does.
  const outbound = { ...inbound, system: [{ type: 'text', text: 'you are claude code' }] }

  const misses = () => requestBodyContextStats.valueDigestMisses + requestBodyContextStats.messageIdentityMisses
  // Without a context `snapshotBody` hashes directly and the counters never see
  // it, so the only meaningful probe is whether the work routes through the
  // context and whether a second pass over the same bodies is free.
  const ctx = createRequestBodyContext(inbound)
  resetRequestBodyContextStats()
  firstHistoryDiff(inbound, outbound, { ctx })
  const cold = misses()
  resetRequestBodyContextStats()
  firstHistoryDiff(inbound, outbound, { ctx })
  const warm = misses()
  assert.ok(cold > 0, 'the diagnostic must hash through the request context')
  // Not zero: the context memoizes the tools/system digests and each message's
  // identity, while `messageRecord`'s part and valueStamp digests are rebuilt.
  assert.ok(warm < cold, `a second pass must reuse the warmed digests, saw ${warm} of ${cold}`)
  resetRequestBodyContextStats()
})

test('passing a body context never changes the reported break (#1497)', async () => {
  const { createRequestBodyContext } = await import('../../src/lib/protocol/request-body-context.mjs')
  const base = body('you are a cli', 'turn one', 'answer one', 'turn two')
  const shapes = {
    identical: { ...base },
    system: { ...base, system: [{ type: 'text', text: 'rewritten' }] },
    tools: { ...base, tools: [{ name: 'Read' }, { name: 'Write' }] },
    'message text': { ...base, messages: base.messages.map((m, i) => (i ? m : { ...m, content: 'edited' })) },
    'message count': { ...base, messages: base.messages.slice(0, 2) },
    'message structure': {
      ...base,
      messages: base.messages.map((m, i) => (i ? m : { ...m, content: [{ type: 'text', text: 'turn one' }] })),
    },
    'tools and system': { ...base, tools: [{ name: 'Bash' }], system: [{ type: 'text', text: 'rewritten' }] },
  }
  for (const [label, outbound] of Object.entries(shapes)) {
    const ctx = createRequestBodyContext(base)
    assert.deepEqual(firstHistoryDiff(base, outbound, { ctx }), firstHistoryDiff(base, outbound), label)
  }
})

test('a candidate without this session is answered without snapshotting the body (#1496)', () => {
  clearCachePrefixSessions()
  // Scheduling asks this for every candidate account. Only the one holding the
  // session has a previous turn to compare against; for the rest the snapshot is
  // built and then dropped, so the cost scaled with candidates x body size.
  let reads = 0
  const counted = {
    model: 'claude-sonnet-5-5',
    get tools() {
      reads++
      return [{ name: 'Read' }]
    },
    get system() {
      reads++
      return [{ type: 'text', text: 'you are a cli' }]
    },
    get messages() {
      reads++
      return [{ role: 'user', content: 'x'.repeat(4096) }]
    },
  }
  const cold = peekCachePrefix('no-such-account:sess-1', counted, 1)
  assert.deepEqual(cold, { turn: 1, break: null, confirmed: false, intercept: null })
  assert.equal(reads, 0, 'nothing may read the body when there is no previous turn to compare')

  // The account that does hold the session still gets the real comparison.
  const warm = body('you are a cli', 'first')
  prepareCachePrefix('holder:sess-1', warm, 1)
  confirmCachePrefix('holder:sess-1', 1)
  const second = peekCachePrefix('holder:sess-1', body('you are a cli', 'first', 'reply', 'again'), 2)
  assert.equal(second.turn, 2)
  assert.equal(second.confirmed, true)
  assert.equal(second.break, null)
})

test('sanitizer-prefix-cache executes every vector and all 7 scenarios in test/fixtures/sanitizer-prefix-cache-golden.json', async () => {
  const fs = await import('node:fs')
  const path = await import('node:path')
  const { fileURLToPath } = await import('node:url')
  const {
    SANITIZER_DIGEST_ALGO,
    buildSegmentRecord,
    clearSanitizerPrefixCache,
    computePolicyDigest,
    computeSegmentDigest,
    confirmSanitizerPrefix,
    getSanitizerPrefixCacheStats,
    materializeCachedSegment,
    peekSanitizerPrefix,
    prepareSanitizerPrefix,
    stripVolatileCacheControl,
  } = await import('../../src/lib/protocol/sanitizer-prefix-cache.mjs')

  const here = path.dirname(fileURLToPath(import.meta.url))
  const golden = JSON.parse(fs.readFileSync(path.join(here, '../fixtures/sanitizer-prefix-cache-golden.json'), 'utf8'))
  assert.equal(golden.version, 1)
  assert.equal(golden.digest_algo, SANITIZER_DIGEST_ALGO)
  assert.equal(golden.scenarios.length, 7)

  // 1. Digest vectors + cache_control stripping immunity
  const digestById = new Map()
  for (const vec of golden.digest_vectors) {
    const snap = structuredClone(vec.input)
    const got = computeSegmentDigest(vec.input)
    assert.equal(got, vec.expected_digest, `digest vector mismatch: ${vec.id}`)
    assert.deepEqual(vec.input, snap, `computeSegmentDigest mutated input: ${vec.id}`)
    digestById.set(vec.id, got)
    if (vec.equals_vector) {
      assert.equal(got, digestById.get(vec.equals_vector), `equals_vector mismatch: ${vec.id}`)
    }
  }
  const noCcObj = { role: 'user', content: [{ type: 'text', text: 'clean' }] }
  assert.equal(stripVolatileCacheControl(noCcObj), noCcObj, 'COW: no cache_control returns exact reference')

  // 2. Policy digest vectors (canonical key order invariance)
  const policyById = new Map()
  for (const vec of golden.policy_digest_vectors) {
    const got = computePolicyDigest(vec.input)
    assert.equal(got, vec.expected_digest, `policy vector mismatch: ${vec.id}`)
    policyById.set(vec.id, got)
    if (vec.equals_vector) {
      assert.equal(got, policyById.get(vec.equals_vector), `policy equals_vector mismatch: ${vec.id}`)
    }
  }

  // Deterministic rule runner matching golden fixture spec (string-level find/replace + codemode budget state)
  const applyGoldenRules = (value, rules, state) => {
    const applied = new Set()
    const visit = (node) => {
      if (typeof node === 'string') {
        let cur = node
        for (const r of rules || []) {
          if (!cur.includes(r.find)) continue
          if (r.requires_codemode_budget) {
            if (!state || !(state.codemodeRemaining > 0)) continue
            state.codemodeRemaining = Math.max(0, state.codemodeRemaining - (r.consume_budget || 0))
          }
          const next = cur.replaceAll(r.find, r.replace)
          if (next !== cur) {
            cur = next
            if (r.rule_id) applied.add(r.rule_id)
          }
        }
        return cur
      }
      if (Array.isArray(node)) {
        let changed = false
        const out = node.map((item) => {
          const n = visit(item)
          if (n !== item) changed = true
          return n
        })
        return changed ? out : node
      }
      if (node && typeof node === 'object') {
        let changed = false
        const out = {}
        for (const [k, v] of Object.entries(node)) {
          if (k === 'cache_control') {
            out[k] = v
            continue
          }
          const n = visit(v)
          if (n !== v) changed = true
          out[k] = n
        }
        return changed ? out : node
      }
      return node
    }
    const sanitized = visit(value)
    return { sanitized, changed: sanitized !== value, rulesApplied: [...applied] }
  }

  // 3. Execute all 7 scenarios step-by-step and assert exact outputs, hit sources, modes, state, and stats
  for (const scenario of golden.scenarios) {
    if (scenario.reset_cache) clearSanitizerPrefixCache()
    for (const step of scenario.steps) {
      const label = `${scenario.id}::${step.step_id}`
      const exp = step.expected
      const policyDigest = computePolicyDigest(step.policy)
      const systemDigest = step.input.system !== undefined ? computeSegmentDigest(step.input.system) : null
      const toolsDigest = step.input.tools !== undefined ? computeSegmentDigest(step.input.tools) : null
      const turnDigests = (step.input.turns || []).map((t) => computeSegmentDigest(t))

      assert.equal(policyDigest, exp.policy_digest, `${label}: policy_digest`)
      assert.equal(systemDigest, exp.system_digest, `${label}: system_digest`)
      assert.equal(toolsDigest, exp.tools_digest, `${label}: tools_digest`)
      assert.deepEqual(turnDigests, exp.turn_digests, `${label}: turn_digests`)

      const prep = prepareSanitizerPrefix(step.namespace, step.session_key, {
        systemDigest,
        toolsDigest,
        turnDigests,
        policyDigest,
        initialState: step.initial_state ?? null,
        now: step.now_ms,
        limits: step.limits ?? null,
      })
      assert.ok(prep, `${label}: prepareSanitizerPrefix returned null`)
      assert.equal(prep.systemHit ? prep.systemHitSource : false, exp.system_hit, `${label}: system_hit`)
      assert.equal(prep.toolsHit ? prep.toolsHitSource : false, exp.tools_hit, `${label}: tools_hit`)

      const runningState = step.initial_state ? { ...step.initial_state } : null
      const output = {}

      if (step.input.system !== undefined) {
        if (prep.systemHit) {
          output.system = materializeCachedSegment(prep.systemHit, step.input.system)
          if (runningState && prep.systemHit.stateAfter) Object.assign(runningState, prep.systemHit.stateAfter)
          prep.commitBuilder.setSystem(prep.systemHit)
        } else {
          const stateIn = runningState ? { ...runningState } : null
          const res = applyGoldenRules(step.input.system, step.rules, runningState)
          output.system = res.sanitized
          const stateAfter = runningState ? { ...runningState } : null
          const rec = buildSegmentRecord({
            rawDigest: systemDigest,
            rawValue: step.input.system,
            sanitizedValue: res.sanitized,
            changed: res.changed,
            stateIn,
            stateAfter,
            rulesApplied: res.rulesApplied,
            maxEntryBytes: prep.commitBuilder.maxEntryBytes,
          })
          prep.commitBuilder.setSystem(rec)
        }
      }

      if (step.input.tools !== undefined) {
        if (prep.toolsHit) {
          output.tools = materializeCachedSegment(prep.toolsHit, step.input.tools)
          prep.commitBuilder.setTools(prep.toolsHit)
        } else {
          const res = applyGoldenRules(step.input.tools, step.rules, null)
          output.tools = res.sanitized
          const rec = buildSegmentRecord({
            rawDigest: toolsDigest,
            rawValue: step.input.tools,
            sanitizedValue: res.sanitized,
            changed: res.changed,
            rulesApplied: res.rulesApplied,
            maxEntryBytes: prep.commitBuilder.maxEntryBytes,
          })
          prep.commitBuilder.setTools(rec)
        }
      }

      const resolved = prep.resolveTurnPrefix(runningState, turnDigests)
      assert.equal(resolved.matchedTurnCount, exp.matched_turn_count, `${label}: matched_turn_count`)
      assert.equal(turnDigests.length - resolved.matchedTurnCount, exp.turns_scanned, `${label}: turns_scanned`)
      assert.deepEqual(resolved.stateBeforeTail, exp.state_before_tail, `${label}: state_before_tail`)

      const tailState = resolved.stateBeforeTail ? { ...resolved.stateBeforeTail } : null
      const outTurns = []
      for (let i = 0; i < resolved.matchedTurnCount; i += 1) {
        const rec = resolved.matchedTurns[i]
        outTurns.push(materializeCachedSegment(rec, step.input.turns[i]))
        prep.commitBuilder.addTurn(rec)
      }
      for (let i = resolved.matchedTurnCount; i < step.input.turns.length; i += 1) {
        const stateIn = tailState ? { ...tailState } : null
        const res = applyGoldenRules(step.input.turns[i], step.rules, tailState)
        outTurns.push(res.sanitized)
        const stateAfter = tailState ? { ...tailState } : null
        const rec = buildSegmentRecord({
          rawDigest: turnDigests[i],
          rawValue: step.input.turns[i],
          sanitizedValue: res.sanitized,
          changed: res.changed,
          stateIn,
          stateAfter,
          rulesApplied: res.rulesApplied,
          maxEntryBytes: prep.commitBuilder.maxEntryBytes,
        })
        prep.commitBuilder.addTurn(rec)
      }
      prep.commitBuilder.recordTurnMetrics(
        resolved.matchedTurnCount,
        step.input.turns.length - resolved.matchedTurnCount,
      )
      output.turns = outTurns
      assert.deepEqual(tailState, exp.final_state, `${label}: final_state`)
      assert.deepEqual(output, exp.expected_output, `${label}: expected_output`)

      const commitHandle = prep.commitBuilder.build()
      const committed = step.confirm ? confirmSanitizerPrefix(commitHandle, step.now_ms, step.limits ?? null) : false
      assert.equal(committed, exp.committed, `${label}: committed`)

      const peeked = peekSanitizerPrefix(step.namespace, step.session_key, step.now_ms, {
        idleMs: step.limits?.idleMs,
      })
      assert.ok(peeked, `${label}: expected confirmed session snapshot`)
      assert.equal(peeked.system ? peeked.system.mode : null, exp.stored_modes.system, `${label}: stored system mode`)
      assert.equal(peeked.tools ? peeked.tools.mode : null, exp.stored_modes.tools, `${label}: stored tools mode`)
      assert.deepEqual(
        peeked.turns.map((t) => t.mode),
        exp.stored_modes.turns,
        `${label}: stored turn modes`,
      )
      // Verify zero-image hoarding: passthrough turns never copy image bytes into stored record
      for (const tRec of peeked.turns) {
        if (tRec.mode === 'passthrough') {
          assert.equal(Object.hasOwn(tRec, 'sanitized'), false, `${label}: passthrough must not store payload bytes`)
        }
      }
      assert.deepEqual(getSanitizerPrefixCacheStats(), exp.expected_stats, `${label}: expected_stats`)
    }
  }
  clearSanitizerPrefixCache()
})

const readOrderingBody = {
  model: 'claude-opus-test',
  messages: [
    { role: 'user', content: 'a'.repeat(1500) },
    { role: 'assistant', content: 'tail' },
  ],
}
const readOrderingQuota = { large_cold_uncached_tokens: 100 }
const readOrderingHit = { input_tokens: 2, cache_read_input_tokens: 500, cache_creation_input_tokens: 4 }
const readOrderingMiss = { input_tokens: 500, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }

function readOrderingRisk(verifiedReads, request, now, { accountId = 'acct', readScope = request.readScope } = {}) {
  return estimateRequestRisk(readOrderingBody, {
    accountId,
    sessionId: 'quota-ordering-new-outbound-session',
    threshold: 100,
    now,
    quotaRequest: { ...request, readScope, verifiedReads },
  })
}

test('verified-read: a miss that started later keeps an older, later-finishing hit from restoring stale evidence', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 1000 }
  verifiedReads.remember(request, 'acct', readOrderingHit, readOrderingQuota, 1050)
  assert.equal(readOrderingRisk(verifiedReads, request, 1100).coldReason, 'verified_cache_read')

  const newerMiss = { ...request, startedAt: 2100 }
  const olderHit = { ...request, startedAt: 2000 }
  verifiedReads.begin(newerMiss)
  verifiedReads.begin(olderHit)
  verifiedReads.remember(newerMiss, 'acct', readOrderingMiss, readOrderingQuota, 2150)
  verifiedReads.finish(newerMiss)
  assert.equal(readOrderingRisk(verifiedReads, request, 2200).largeCold, true)
  verifiedReads.remember(olderHit, 'acct', readOrderingHit, readOrderingQuota, 2250)
  verifiedReads.finish(olderHit)
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2300).largeCold,
    true,
    'an older hit must not undo the newer miss',
  )

  const laterHit = { ...request, startedAt: 2400 }
  verifiedReads.begin(laterHit)
  verifiedReads.remember(laterHit, 'acct', readOrderingHit, readOrderingQuota, 2450)
  verifiedReads.finish(laterHit)
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2500).coldReason,
    'verified_cache_read',
    'a newer hit restores it',
  )
})

test('verified-read: a miss wins a startedAt tie in either completion order', () => {
  for (const completions of [
    [readOrderingMiss, readOrderingHit],
    [readOrderingHit, readOrderingMiss],
  ]) {
    const verifiedReads = new VerifiedQuotaReads()
    const missRequest = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 2000 }
    const hitRequest = { ...missRequest }
    verifiedReads.begin(missRequest)
    verifiedReads.begin(hitRequest)
    const completionRequests = completions.map((usage) => (usage === readOrderingMiss ? missRequest : hitRequest))
    verifiedReads.remember(completionRequests[0], 'acct', completions[0], readOrderingQuota, 2100)
    verifiedReads.finish(completionRequests[0])
    verifiedReads.remember(completionRequests[1], 'acct', completions[1], readOrderingQuota, 2200)
    verifiedReads.finish(completionRequests[1])
    const request = missRequest
    assert.equal(verifiedReads.uncachedTokens({ ...request, body: readOrderingBody }, 'acct', 2300), null)
    const laterHit = { ...request, startedAt: 2400 }
    verifiedReads.begin(laterHit)
    verifiedReads.remember(laterHit, 'acct', readOrderingHit, readOrderingQuota, 2450)
    verifiedReads.finish(laterHit)
    assert.notEqual(verifiedReads.uncachedTokens({ ...request, body: readOrderingBody }, 'acct', 2500), null)
  }
})

test('verified-read: miss watermarks stay scoped to caller and account, and a request past its lifetime stays dead', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 2000 }
  verifiedReads.remember(request, 'acct', readOrderingMiss, readOrderingQuota, 2050)
  verifiedReads.remember(
    { ...request, startedAt: 1000, readScope: 'other-scope' },
    'acct',
    readOrderingHit,
    readOrderingQuota,
    2100,
  )
  verifiedReads.remember({ ...request, startedAt: 1000 }, 'other-acct', readOrderingHit, readOrderingQuota, 2100)
  assert.equal(readOrderingRisk(verifiedReads, request, 2150).largeCold, true)
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2150, { readScope: 'other-scope' }).coldReason,
    'verified_cache_read',
  )
  assert.equal(
    readOrderingRisk(verifiedReads, request, 2150, { accountId: 'other-acct' }).coldReason,
    'verified_cache_read',
  )

  // A late hit dispatched at 1900 is past its own five-minute lifetime by 302000 and must not be stored;
  // a hit dispatched after the miss is usable again, and expires five minutes after its own dispatch.
  verifiedReads.remember({ ...request, startedAt: 1900 }, 'acct', readOrderingHit, readOrderingQuota, 302000)
  assert.equal(readOrderingRisk(verifiedReads, request, 302000).largeCold, true)
  verifiedReads.remember({ ...request, startedAt: 302100 }, 'acct', readOrderingHit, readOrderingQuota, 302150)
  assert.equal(readOrderingRisk(verifiedReads, request, 302200).coldReason, 'verified_cache_read')
  assert.equal(readOrderingRisk(verifiedReads, request, 602100).largeCold, true)
})

test('verified-read: a hit that completes after its own five-minute lifetime is dropped, not cached forever', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const request = { body: readOrderingBody, readScope: 'caller-scope', startedAt: 1000 }
  // No miss watermark exists here, so this reaches the lifetime check itself (a non-positive ttl would mean
  // "never expires" to the LRU).
  verifiedReads.remember(request, 'acct', readOrderingHit, readOrderingQuota, 301500)
  assert.equal(verifiedReads.uncachedTokens(request, 'acct', 301600), null)
  assert.equal(verifiedReads.uncachedTokens(request, 'acct', 1_000_000), null)
})

test('verified-read: miss flood retains only relevant watermarks and does not reject unrelated in-flight hits', () => {
  const verifiedReads = new VerifiedQuotaReads()
  const warm = { body: readOrderingBody, readScope: 'warm-scope', startedAt: 1000 }
  verifiedReads.remember(warm, 'acct', readOrderingHit, readOrderingQuota, 1050)

  const staleHit = { body: readOrderingBody, readScope: 'flood-0', startedAt: 1500 }
  const firstMiss = { ...staleHit, startedAt: 2000 }
  const unrelatedHit = { body: readOrderingBody, readScope: 'unrelated-scope', startedAt: 1800 }
  verifiedReads.begin(staleHit)
  verifiedReads.begin(firstMiss)
  verifiedReads.begin(unrelatedHit)
  verifiedReads.remember(firstMiss, 'acct', readOrderingMiss, readOrderingQuota, 2050)
  verifiedReads.finish(firstMiss)

  for (let i = 1; i < 9000; i++) {
    const miss = { ...firstMiss, readScope: `flood-${i}` }
    verifiedReads.begin(miss)
    verifiedReads.remember(miss, 'acct', readOrderingMiss, readOrderingQuota, 2050)
    verifiedReads.finish(miss)
  }

  assert.equal(readOrderingRisk(verifiedReads, warm, 2100).coldReason, 'verified_cache_read', 'warm evidence survives')
  verifiedReads.remember(staleHit, 'acct', readOrderingHit, readOrderingQuota, 2200)
  verifiedReads.finish(staleHit)
  assert.equal(readOrderingRisk(verifiedReads, staleHit, 2300).largeCold, true, 'the related stale hit is rejected')

  verifiedReads.remember(unrelatedHit, 'acct', readOrderingHit, readOrderingQuota, 2200)
  verifiedReads.finish(unrelatedHit)
  assert.equal(
    readOrderingRisk(verifiedReads, unrelatedHit, 2300).coldReason,
    'verified_cache_read',
    'an unrelated valid in-flight hit remains usable',
  )
})
