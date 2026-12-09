import assert from 'node:assert/strict'
import test from 'node:test'
import { backfillRetiredFor } from '../../src/lib/vm/retired-for-backfill.mjs'

function pool(proxies) {
  const byId = new Map(proxies.map((p) => [p.id, { bound_vm_ids: [], retired_for: null, ...p }]))
  const marked = []
  let flushes = 0
  return {
    marked,
    flushes: () => flushes,
    getById: (id) => byId.get(id) || null,
    markRetired: (id, entry) => {
      marked.push([id, entry])
      const p = byId.get(id)
      p.retired_for = [...(p.retired_for || []), entry]
      return { ok: true }
    },
    flushConfirmed: async () => {
      flushes++
      return { ok: true }
    },
  }
}

const entries = [
  {
    proxy_id: 'px-free',
    provider: 'claude',
    email: 'A@x.com',
    account_uuid: 'u1',
    slot_id: 'cf-1',
    at: '2026-11-26T08:44:37.426Z',
  },
  { proxy_id: 'px-bound', email: 'b@x.com' },
  { proxy_id: 'px-local', email: 'c@x.com' },
  { proxy_id: 'px-listed', email: 'D@x.com' },
  { proxy_id: 'px-none' },
  { proxy_id: 'px-gone', email: 'e@x.com' },
]
const proxies = () => [
  { id: 'px-free' },
  { id: 'px-bound', bound_vm_ids: ['cf-live'] },
  { id: 'px-local' },
  { id: 'px-listed', retired_for: [{ provider: 'anthropic', email: 'd@x.com' }] },
  { id: 'px-none' },
]

test('dry run reports what it would mark and writes nothing', async () => {
  const p = pool(proxies())
  const r = await backfillRetiredFor({ proxyPool: p, isLocal: (id) => id === 'px-local', entries })
  assert.equal(r.dry_run, true)
  assert.deepEqual(r.counts, { would_mark: 1, bound: 1, local_egress: 1, exists: 1, no_account: 1, proxy_not_found: 1 })
  assert.deepEqual(p.marked, [])
  assert.equal(p.flushes(), 0)
})

test('the write marks only free exits, as anthropic and lower-case, and confirms the flush', async () => {
  const p = pool(proxies())
  const r = await backfillRetiredFor({ proxyPool: p, isLocal: (id) => id === 'px-local', entries, dryRun: false })
  assert.equal(r.counts.marked, 1)
  assert.deepEqual(p.marked, [
    [
      'px-free',
      { provider: 'anthropic', email: 'a@x.com', account_uuid: 'u1', slot_id: 'cf-1', at: '2026-11-26T08:44:37.426Z' },
    ],
  ])
  assert.equal(p.flushes(), 1)
  const again = await backfillRetiredFor({ proxyPool: p, entries: entries.slice(0, 1), dryRun: false })
  assert.deepEqual(again.counts, { exists: 1 }, 'a second run changes nothing')
})
