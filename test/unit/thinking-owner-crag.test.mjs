import test from 'node:test'
import assert from 'node:assert/strict'
import { DatabaseSync } from 'node:sqlite'
import {
  ThinkingOwnerStore,
  dropForeignThinkingForCrag,
  thinkingSignatureKey,
} from '../../src/lib/pool/thinking-owner.mjs'

const OWN = 'sig-own-account-0123456789abcdef'
const OTHER = 'sig-other-account-0123456789abcd'
const UNKNOWN = 'sig-never-recorded-0123456789abcd'

function seeded() {
  const store = new ThinkingOwnerStore({ db: new DatabaseSync(':memory:') })
  store.record([thinkingSignatureKey({ type: 'thinking', signature: OWN })], 'acct-a')
  store.record([thinkingSignatureKey({ type: 'thinking', signature: OTHER })], 'acct-b')
  return store
}

test('closed history: foreign and unknown blocks go, own stays, thinking stays on', () => {
  const body = {
    thinking: { type: 'adaptive' },
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'text', text: 'one' },
        ],
      },
      { role: 'user', content: 'b' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'y', signature: OWN },
          { type: 'redacted_thinking', data: UNKNOWN },
          { type: 'text', text: 'two' },
        ],
      },
      { role: 'user', content: 'c' },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded())
  assert.equal(res.kept, 1)
  assert.equal(res.dropped, 2)
  assert.equal(res.openLoop, false)
  assert.deepEqual(res.body.thinking, { type: 'adaptive' })
  assert.deepEqual(res.body.messages[1].content, [{ type: 'text', text: 'one' }])
  assert.deepEqual(
    res.body.messages[3].content.map((b) => b.type),
    ['thinking', 'text'],
  )
  assert.equal(res.body.messages[3].content[0].signature, OWN)
  // input untouched
  assert.equal(body.messages[1].content.length, 2)
})

test('foreign_only: unrecorded blocks stay, only another account goes', () => {
  const body = {
    thinking: { type: 'adaptive' },
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'text', text: 'one' },
        ],
      },
      { role: 'user', content: 'b' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'y', signature: OWN },
          { type: 'redacted_thinking', data: UNKNOWN },
          { type: 'text', text: 'two' },
        ],
      },
      { role: 'user', content: 'c' },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded(), { mode: 'foreign_only' })
  // Same body as the 'all' mode above: there the unrecorded block is dropped too
  // (kept 1 / dropped 2); here it is kept, so only acct-b's block goes.
  assert.equal(res.kept, 1)
  assert.equal(res.unknownKept, 1)
  assert.equal(res.dropped, 1)
  assert.equal(res.openLoop, false)
  assert.deepEqual(res.body.messages[1].content, [{ type: 'text', text: 'one' }])
  assert.deepEqual(
    res.body.messages[3].content.map((b) => b.type),
    ['thinking', 'redacted_thinking', 'text'],
  )
  assert.equal(res.body.messages[3].content[1].data, UNKNOWN)
})

test('foreign_only: an all-unrecorded history comes back untouched', () => {
  const body = {
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: UNKNOWN },
          { type: 'text', text: 'one' },
        ],
      },
      { role: 'user', content: 'b' },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded(), { mode: 'foreign_only' })
  assert.equal(res.dropped, 0)
  assert.equal(res.unknownKept, 1)
  assert.equal(res.body, body)
})

test('all own: same body object back', () => {
  const body = {
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'y', signature: OWN },
          { type: 'text', text: 't' },
        ],
      },
      { role: 'user', content: 'b' },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded())
  assert.equal(res.body, body)
  assert.equal(res.dropped, 0)
})

test('thinking-only foreign turn is dropped', () => {
  const body = {
    messages: [
      { role: 'user', content: 'a' },
      { role: 'assistant', content: [{ type: 'thinking', thinking: 'x', signature: UNKNOWN }] },
      { role: 'user', content: 'b' },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded())
  assert.equal(res.droppedTurns, 1)
  assert.deepEqual(
    res.body.messages.map((m) => m.role),
    ['user'],
  )
  assert.equal(res.body.messages[0].content, 'a\nb')
})

test('open tool loop touched: loop thinking wiped and thinking turned off', () => {
  const body = {
    thinking: { type: 'adaptive' },
    context_management: { edits: [{ type: 'clear_thinking_20251015' }] },
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'old', signature: OWN },
          { type: 'text', text: 'ok' },
        ],
      },
      { role: 'user', content: 'do it' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'tool_use', id: 't1', name: 'Read', input: {} },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'r' }] },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'y', signature: OWN },
          { type: 'tool_use', id: 't2', name: 'Read', input: {} },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't2', content: 'r' }] },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded())
  assert.equal(res.openLoop, true)
  assert.equal(res.thinkingOff, true)
  assert.equal(res.body.thinking, undefined)
  assert.equal(res.body.context_management.edits, undefined)
  assert.equal(res.body.messages[1].content[0].signature, OWN)
  assert.equal(res.body.messages[3].content[0].type, 'tool_use')
  assert.equal(res.body.messages[5].content[0].type, 'tool_use')
  assert.deepEqual(body.thinking, { type: 'adaptive' })
})

test('prefill with a foreign block is left alone', () => {
  const body = {
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'text', text: 't' },
        ],
      },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded())
  assert.equal(res.bailed, 'prefill')
  assert.equal(res.body, body)
})

test('no database: unchanged', () => {
  const body = {
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'text', text: 't' },
        ],
      },
      { role: 'user', content: 'b' },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', { ownersOf: () => null })
  assert.equal(res.bailed, 'no_db')
  assert.equal(res.body, body)
})

test('purifyPrefill: true drops foreign trailing assistant prefill thinking while still bailing no_db when owners is null', () => {
  const prefillBody = {
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'text', text: 't' },
        ],
      },
    ],
  }
  const purified = dropForeignThinkingForCrag(prefillBody, 'acct-a', seeded(), {
    mode: 'all',
    purifyPrefill: true,
  })
  assert.equal(purified.bailed, null)
  assert.equal(purified.dropped, 1)
  assert.equal(purified.knownForeign, 1)
  assert.deepEqual(purified.body.messages[1].content, [{ type: 'text', text: 't' }])

  // Even with purifyPrefill: true, unreachable DB must still bail 'no_db' (never silently forge empty Map)
  const noDb = dropForeignThinkingForCrag(
    prefillBody,
    'acct-a',
    { ownersOf: () => null },
    {
      mode: 'all',
      purifyPrefill: true,
    },
  )
  assert.equal(noDb.bailed, 'no_db')
  assert.equal(noDb.body, prefillBody)
})

test('a tool_result turn that also carries text keeps the loop open', () => {
  const body = {
    thinking: { type: 'adaptive' },
    messages: [
      { role: 'user', content: 'do it' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'tool_use', id: 't1', name: 'Bash', input: {} },
        ],
      },
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: 't1', content: 'ok' },
          { type: 'text', text: '<system-reminder>todo reminder</system-reminder>' },
        ],
      },
    ],
  }
  const res = dropForeignThinkingForCrag(body, 'acct-a', seeded())
  assert.equal(res.openLoop, true)
  assert.equal(res.thinkingOff, true)
  assert.equal(res.body.thinking, undefined)
  assert.deepEqual(
    res.body.messages[1].content.map((b) => b.type),
    ['tool_use'],
  )
})

test('a loop wipe counts every block once', () => {
  const loopBody = (inLoop) => ({
    thinking: { type: 'adaptive' },
    messages: [
      { role: 'user', content: 'a' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'old', signature: OWN },
          { type: 'text', text: 'ok' },
        ],
      },
      { role: 'user', content: 'do it' },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: OTHER },
          { type: 'tool_use', id: 't1', name: 'Read', input: {} },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'r' }] },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'y', signature: inLoop },
          { type: 'tool_use', id: 't2', name: 'Read', input: {} },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't2', content: 'r' }] },
    ],
  })
  // The loop's own block is wiped with the foreign one: only the block outside the loop stays kept.
  const all = dropForeignThinkingForCrag(loopBody(OWN), 'acct-a', seeded())
  assert.equal(all.openLoop, true)
  assert.equal(all.kept, 1)
  assert.equal(all.dropped, 2)
  // foreign_only keeps an unrecorded block, until the loop wipe removes it too.
  const foreignOnly = dropForeignThinkingForCrag(loopBody(UNKNOWN), 'acct-a', seeded(), { mode: 'foreign_only' })
  assert.equal(foreignOnly.openLoop, true)
  assert.equal(foreignOnly.kept, 1)
  assert.equal(foreignOnly.unknownKept, 0)
  assert.equal(foreignOnly.dropped, 2)
})

test('without a user turn free of tool_result only the last assistant turn is the open loop', () => {
  const midLoop = (first, last) => ({
    thinking: { type: 'adaptive' },
    messages: [
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't0', content: 'r' }] },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'x', signature: first },
          { type: 'tool_use', id: 't1', name: 'Read', input: {} },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'r' }] },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'y', signature: last },
          { type: 'tool_use', id: 't2', name: 'Read', input: {} },
        ],
      },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't2', content: 'r' }] },
    ],
  })
  // A foreign block before the last assistant turn goes alone; thinking stays on.
  const earlier = dropForeignThinkingForCrag(midLoop(OTHER, OWN), 'acct-a', seeded())
  assert.equal(earlier.openLoop, false)
  assert.equal(earlier.thinkingOff, false)
  assert.deepEqual(earlier.body.thinking, { type: 'adaptive' })
  assert.deepEqual(
    earlier.body.messages[1].content.map((b) => b.type),
    ['tool_use'],
  )
  assert.equal(earlier.body.messages[3].content[0].signature, OWN)
  assert.equal(earlier.kept, 1)
  assert.equal(earlier.dropped, 1)
  // A foreign block in the last assistant turn wipes that turn only, not the whole history.
  const latest = dropForeignThinkingForCrag(midLoop(OWN, OTHER), 'acct-a', seeded())
  assert.equal(latest.openLoop, true)
  assert.equal(latest.thinkingOff, true)
  assert.equal(latest.body.thinking, undefined)
  assert.equal(latest.body.messages[1].content[0].signature, OWN)
  assert.deepEqual(
    latest.body.messages[3].content.map((b) => b.type),
    ['tool_use'],
  )
  assert.equal(latest.kept, 1)
  assert.equal(latest.dropped, 1)
})
