import assert from 'node:assert/strict'
import test from 'node:test'
import { canonicalSlotId, createSlotIdentityRegistry } from '../../src/lib/vm/slot-code.mjs'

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

// An in-memory stand-in for the slot_identities table: just enough of the repo for lookups and ensureSlot.
function memoryRegistry() {
  const rows = []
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
    getByCode: () => null,
    maxSeqByProvider: () => ({}),
    upsert: (row) => {
      const at = rows.findIndex((r) => r.slot_id === row.slot_id)
      if (at >= 0) rows[at] = row
      else rows.push(row)
      return row
    },
  }
  const settings = { get: (_k, d = null) => d, set() {} }
  const reg = createSlotIdentityRegistry({
    db: { isTransaction: true },
    pgPool: null,
    slotIdentitiesRepo: repo,
    settingsRepo: settings,
  })
  return { reg, rows, calls }
}

test('a row this process writes is visible at once, even right after a remembered miss', () => {
  const { reg, calls } = memoryRegistry()
  const slotId = canonicalSlotId('gemini-9', 'gemini')
  assert.equal(reg.getBySlotId(slotId), null)
  assert.equal(reg.getByRawId('gemini-9'), null)
  const before = { get: calls.get, raw: calls.raw }
  assert.equal(reg.getBySlotId(slotId), null, 'the miss is remembered')
  assert.equal(reg.getByRawId('gemini-9'), null, 'the miss is remembered')
  assert.deepEqual({ get: calls.get, raw: calls.raw }, before, 'remembered misses do not reach the database')

  const created = reg.ensureSlot({ rawId: 'gemini-9', provider: 'gemini' })
  assert.equal(created.slot_id, slotId)
  assert.equal(reg.getBySlotId(slotId)?.slot_id, slotId, 'a write clears the slot-id miss')
  assert.equal(reg.getByRawId('gemini-9')?.slot_id, slotId, 'a write clears the raw-id miss')
})

test('a remembered miss expires after 30 seconds, so a row another controller wrote shows up', (t) => {
  let now = 1_000_000
  t.mock.method(Date, 'now', () => now)
  const { reg, rows, calls } = memoryRegistry()
  assert.equal(reg.getBySlotId('late'), null)
  assert.equal(calls.get, 1)

  rows.push({ slot_id: 'late', raw_id: 'late-raw', slot_code: 'A0007', active: true, updated_at: 't' })
  now += 29_999
  assert.equal(reg.getBySlotId('late'), null, 'still remembered just inside the window')
  assert.equal(calls.get, 1)

  now += 2
  assert.equal(reg.getBySlotId('late')?.slot_code, 'A0007', 'forgotten once the window has passed')
  assert.equal(calls.get, 2)
})

test('remembered misses are bounded: past 20000 ids the memory is dropped instead of growing', () => {
  const { reg, calls } = memoryRegistry()
  for (let i = 0; i < 20_001; i += 1) reg.getBySlotId(`miss-${i}`)
  assert.equal(calls.get, 20_001)
  reg.getBySlotId('miss-0')
  assert.equal(calls.get, 20_002, 'the earliest miss was dropped with the rest, so it goes to the database again')
  reg.getBySlotId('miss-20000')
  assert.equal(calls.get, 20_002, 'the miss recorded after the drop is still remembered')
})
