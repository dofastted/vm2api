import assert from 'node:assert/strict'
import test from 'node:test'
import { createSlotIdentityRegistry } from '../../src/lib/vm/slot-code.mjs'

test('slot identity lookups remember misses, so repeated lookups of an absent id skip the database', () => {
  const rows = [{ slot_id: 'gemini:gemini-1', raw_id: 'gemini-1', slot_code: 'G0001', active: true, updated_at: 't' }]
  const calls = { get: 0, raw: 0 }
  const repo = {
    list: () => rows,
    get: (id) => {
      calls.get += 1
      return rows.find((r) => r.slot_id === id) || null
    },
    getByRawId: (id) => {
      calls.raw += 1
      return rows.find((r) => r.raw_id === id) || null
    },
  }
  const settings = { get: (_k, d = null) => d, set() {} }
  const reg = createSlotIdentityRegistry({ db: null, pgPool: null, slotIdentitiesRepo: repo, settingsRepo: settings })

  for (let i = 0; i < 5; i += 1) {
    assert.equal(reg.resolveSlotIdentity('gemini-1')?.slot_code, 'G0001')
    assert.equal(reg.getBySlotId('nope'), null)
    assert.equal(reg.getByRawId('nope'), null)
  }
  assert.equal(calls.get, 2, 'one database miss for "gemini-1" as a slot id and one for "nope"')
  assert.equal(calls.raw, 1, 'one database miss for "nope" as a raw id')

  rows.push({ slot_id: 'nope', raw_id: 'nope-raw', slot_code: 'A0002', active: true, updated_at: 't' })
  reg.reload()
  assert.equal(reg.getBySlotId('nope')?.slot_code, 'A0002', 'reload forgets misses')
})
