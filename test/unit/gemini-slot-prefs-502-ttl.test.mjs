import assert from 'node:assert/strict'
import test from 'node:test'
import {
  createGeminiSlotPrefs,
  mergeGeminiSlotPrefsIntoEnvs,
  syncGeminiSlotPrefsFromRegistry,
} from '../../src/lib/gemini/slot-prefs.mjs'

function makePrefs(start = Date.parse('2026-11-28T06:24:57.670Z')) {
  const clock = { t: start }
  const prefs = createGeminiSlotPrefs({ now: () => clock.t })
  return { prefs, clock }
}

const TEN_MIN = 10 * 60 * 1000

test('transient upstream_502/proxy_502/quota_exhausted_paused marks are rejected and never park healthy accounts (#2049)', () => {
  const { prefs } = makePrefs()
  for (const reason of ['upstream_502', 'proxy_502', 'quota_exhausted_paused']) {
    prefs.markUnschedulable('gem-1', reason, 'transient failure', { upstream_status: 502 })
    const after = prefs.resolved('gem-1')
    assert.equal(after.unschedulable, null, `${reason} must never persist into slot_prefs.unschedulable`)
    assert.equal(after.unschedulable_reason, null)
    assert.equal(after.schedulable, true)
    assert.equal(prefs.get('gem-1').unschedulable, null)
  }
})

test('proxy_502 also expires', () => {
  const { prefs, clock } = makePrefs()
  prefs.markUnschedulable('gem-2', 'proxy_502', 'socks5 reset', { upstream_status: 502 })
  clock.t += TEN_MIN
  assert.equal(prefs.resolved('gem-2').unschedulable, null)
})

test('deterministic faults never expire by time', () => {
  const { prefs, clock } = makePrefs()
  for (const reason of ['reauth_required', 'verification_required', 'location_unsupported', 'ineligible']) {
    prefs.markUnschedulable(`gem-${reason}`, reason, 'x')
  }
  clock.t += 30 * 24 * 60 * 60 * 1000
  for (const reason of ['reauth_required', 'verification_required', 'location_unsupported', 'ineligible']) {
    assert.equal(prefs.resolved(`gem-${reason}`).unschedulable?.reason, reason)
  }
})

test('repeated 502s never park into slot_prefs and Gemini weight defaults to 10 with 1..100 validation', () => {
  const { prefs } = makePrefs()
  prefs.markUnschedulable('gem-3', 'upstream_502', 'first')
  prefs.markUnschedulable('gem-3', 'upstream_502', 'second')
  assert.equal(prefs.resolved('gem-3').unschedulable, null)
  assert.equal(prefs.resolved('gem-3').weight, 10)
  prefs.patch('gem-3', { weight: 35 })
  assert.equal(prefs.resolved('gem-3').weight, 35)
  assert.throws(() => prefs.patch('gem-3', { weight: 0 }))
  assert.throws(() => prefs.patch('gem-3', { weight: 101 }))
  prefs.patch('gem-3', { weight: null })
  assert.equal(prefs.resolved('gem-3').weight, 10)
})

test('an expired mark is dropped from the persisted entry so it stops reappearing', () => {
  const { prefs, clock } = makePrefs()
  prefs.markUnschedulable('gem-4', 'upstream_502', 'x')
  prefs.patch('gem-4', { schedule_level: 3 })
  clock.t += TEN_MIN
  assert.equal(prefs.all()['gem-4']?.unschedulable, undefined)
  assert.equal(prefs.all()['gem-4']?.schedule_level, 3)
})

test('an operator toggle-off (schedulable:false) is unaffected by the 502 expiry', () => {
  const { prefs, clock } = makePrefs()
  prefs.patch('gem-5', { schedulable: false })
  prefs.markUnschedulable('gem-5', 'upstream_502', 'x')
  clock.t += TEN_MIN
  const r = prefs.resolved('gem-5')
  assert.equal(r.unschedulable, null)
  assert.equal(r.schedulable, false, 'manual off stays off')
})

test('a legacy 502 mark persisted before this change is auto-pruned immediately on read', () => {
  const at = '2026-11-28T06:24:57.670Z'
  const store = { 'gem-6': { unschedulable: { reason: 'upstream_502', at, detail: 'old' } } }
  const clock = { t: Date.parse(at) + 1000 }
  const settingsRepo = {
    get: () => store,
    set: (_k, v) => {
      for (const k of Object.keys(store)) delete store[k]
      Object.assign(store, v)
    },
  }
  const prefs = createGeminiSlotPrefs({ settingsRepo, now: () => clock.t })
  assert.equal(prefs.resolved('gem-6').unschedulable, null)
  assert.equal(store['gem-6'], undefined, 'legacy transient 502 entry must be pruned from persisted store')
})

test('manual clearUnschedulable still works before expiry', () => {
  const { prefs } = makePrefs()
  prefs.markUnschedulable('gem-7', 'upstream_502', 'x')
  prefs.clearUnschedulable('gem-7')
  assert.equal(prefs.resolved('gem-7').unschedulable, null)
})

test('slot_code and slot_seq persist in gemini_slot_prefs, sync idempotently, and are honored on rebuild', async (t) => {
  const fs = await import('node:fs')
  const os = await import('node:os')
  const path = await import('node:path')
  const { createDatabase } = await import('../../src/lib/db/database.mjs')
  const { createSlotIdentityRegistry } = await import('../../src/lib/vm/slot-code.mjs')

  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gem-slot-prefs-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))

  let writes = 0
  const backed = {}
  const settingsRepo = {
    get: () => ({ ...backed }),
    set: (_k, v) => {
      writes += 1
      for (const k of Object.keys(backed)) delete backed[k]
      Object.assign(backed, v)
    },
  }
  const prefs = createGeminiSlotPrefs({ settingsRepo })
  prefs.patch('gemini-bbbbbbbbbbbbbbbbbbbbbbbb', { slot_code: 'g-03', slot_seq: 3 })
  assert.equal(prefs.get('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').slot_code, 'g-03')
  assert.equal(prefs.get('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').slot_seq, 3)
  assert.equal(prefs.resolved('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').slot_code, 'g-03')
  assert.equal(prefs.resolved('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').slot_seq, 3)

  // Rebuild slot_identities from scratch: Pass 1 must preserve g-03 for env B and assign g-04 to env A.
  const db = createDatabase({ dbPath: path.join(root, 'rebuild.sqlite') })
  t.after(() => db.close())
  const slotRegistry = createSlotIdentityRegistry({ db })
  const hostEnvs = [
    { id: 'gemini-aaaaaaaaaaaaaaaaaaaaaaaa', name: 'Env A', slot: 1 },
    { id: 'gemini-bbbbbbbbbbbbbbbbbbbbbbbb', name: 'Env B', slot: 2 },
  ]
  const enriched = mergeGeminiSlotPrefsIntoEnvs(hostEnvs, prefs)
  assert.equal(enriched[1].slot_code, 'g-03')
  assert.equal(enriched[1].slot_seq, 3)

  slotRegistry.backfillSlots({ geminiEnvs: enriched })
  assert.equal(slotRegistry.resolveSlotIdentity('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').slot_code, 'g-03')
  assert.equal(slotRegistry.resolveSlotIdentity('gemini-bbbbbbbbbbbbbbbbbbbbbbbb').slot_seq, 3)
  assert.equal(slotRegistry.resolveSlotIdentity('gemini-aaaaaaaaaaaaaaaaaaaaaaaa').slot_code, 'g-04')
  assert.equal(slotRegistry.resolveSlotIdentity('gemini-aaaaaaaaaaaaaaaaaaaaaaaa').slot_seq, 4)

  writes = 0
  const sync1 = syncGeminiSlotPrefsFromRegistry(enriched, slotRegistry, prefs)
  assert.deepEqual(sync1, { checked: 2, updated: 1 })
  assert.equal(writes, 1)
  assert.equal(prefs.get('gemini-aaaaaaaaaaaaaaaaaaaaaaaa').slot_code, 'g-04')
  assert.equal(prefs.get('gemini-aaaaaaaaaaaaaaaaaaaaaaaa').slot_seq, 4)

  // Second sync is 100% idempotent (0 writes).
  writes = 0
  const sync2 = syncGeminiSlotPrefsFromRegistry(enriched, slotRegistry, prefs)
  assert.deepEqual(sync2, { checked: 2, updated: 0 })
  assert.equal(writes, 0)
})
