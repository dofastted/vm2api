import test from 'node:test'
import assert from 'node:assert/strict'
import { validTimezone } from '../../src/lib/core/timezone.mjs'
import { GeminiOwnersRepo } from '../../src/lib/db/repos/gemini-owners-repo.mjs'

function fakeDb() {
  const rows = new Map()
  const calls = { list: 0, get: 0 }
  const db = {
    calls,
    rows,
    prepare(sql) {
      if (/^\s*SELECT .* WHERE env_id = \?/.test(sql)) {
        return {
          get: (id) => {
            calls.get++
            return rows.has(id) ? { env_id: id, owner_user_id: rows.get(id) } : undefined
          },
        }
      }
      if (/WHERE owner_user_id = \?/.test(sql)) {
        return { all: (o) => [...rows].filter(([, v]) => v === o).map(([env_id]) => ({ env_id })) }
      }
      if (/^\s*SELECT/.test(sql)) {
        return {
          all: () => {
            calls.list++
            return [...rows].map(([env_id, owner_user_id]) => ({ env_id, owner_user_id }))
          },
        }
      }
      if (/^\s*INSERT/.test(sql)) {
        return {
          run: (id, owner) => {
            const changed = rows.get(id) !== owner
            rows.set(id, owner)
            return { changes: changed ? 1 : 0 }
          },
        }
      }
      if (/^\s*DELETE/.test(sql)) {
        return { run: (id) => ({ changes: rows.delete(id) ? 1 : 0 }) }
      }
      throw new Error(`unexpected sql ${sql}`)
    },
  }
  return db
}

test('validTimezone keeps its results and memoizes them', () => {
  assert.equal(validTimezone('america/los_angeles'), 'America/Los_Angeles')
  assert.equal(validTimezone('America/Los_Angeles'), 'America/Los_Angeles')
  assert.equal(validTimezone('america/los_angeles'), 'America/Los_Angeles')
  assert.equal(validTimezone('Not/AZone'), '')
  assert.equal(validTimezone('Not/AZone'), '')
  assert.equal(validTimezone('+08:00'), '')
  assert.equal(validTimezone(''), '')
  assert.equal(validTimezone(null), '')
  assert.equal(validTimezone('UTC'), 'UTC')
})

test('getOwner answers a burst of lookups from one owner snapshot', () => {
  const db = fakeDb()
  db.rows.set('env-a', 'u1')
  const repo = new GeminiOwnersRepo(db)
  let now = 1_000
  repo._now = () => now
  for (let i = 0; i < 50; i++) {
    assert.equal(repo.getOwner('env-a'), 'u1')
    assert.equal(repo.getOwner('env-b'), null)
  }
  assert.equal(db.calls.list, 1)
  assert.equal(db.calls.get, 0)
  // Another controller's write shows up once the snapshot is a second old.
  db.rows.set('env-b', 'u2')
  now += 999
  assert.equal(repo.getOwner('env-b'), null)
  now += 1
  assert.equal(repo.getOwner('env-b'), 'u2')
  assert.equal(db.calls.list, 2)
  // A clock step backwards reloads instead of trusting the snapshot forever.
  now -= 10_000
  repo.getOwner('env-a')
  assert.equal(db.calls.list, 3)
})

test('own writes are visible immediately', () => {
  const db = fakeDb()
  const repo = new GeminiOwnersRepo(db)
  repo._now = () => 5_000
  assert.equal(repo.getOwner('env-a'), null)
  repo.setOwner('env-a', 'u1')
  assert.equal(repo.getOwner('env-a'), 'u1')
  repo.setOwner('env-a', 'u2')
  assert.equal(repo.getOwner('env-a'), 'u2')
  repo.setOwner('env-a', '')
  assert.equal(repo.getOwner('env-a'), null)
  repo.setOwner('env-a', 'u3')
  assert.equal(repo.getOwner('env-a'), 'u3')
  repo.remove('env-a')
  assert.equal(repo.getOwner('env-a'), null)
})

test('async writes drop the snapshot too', async () => {
  const db = fakeDb()
  const queries = []
  const pgPool = {
    async query(sql, params) {
      queries.push(sql)
      if (/^INSERT/.test(sql.trim())) {
        db.rows.set(params[0], params[1])
        return { rowCount: 1 }
      }
      if (/^DELETE/.test(sql.trim())) return { rowCount: db.rows.delete(params[0]) ? 1 : 0 }
      return { rows: [] }
    },
  }
  const repo = new GeminiOwnersRepo(db, { pgPool })
  repo._resolvePgPool = () => pgPool
  repo._now = () => 9_000
  assert.equal(repo.getOwner('env-a'), null)
  await repo.setOwnerAsync('env-a', 'u1')
  assert.equal(repo.getOwner('env-a'), 'u1')
  await repo.setOwnerAsync('env-a', '')
  assert.equal(repo.getOwner('env-a'), null)
  db.rows.set('env-a', 'u9')
  await repo.removeAsync('env-a')
  assert.equal(repo.getOwner('env-a'), null)
  assert.ok(queries.length >= 3)
})

test('a lookup that lands while an async write is in flight does not outlive the commit', async () => {
  const db = fakeDb()
  let release = null
  const pgPool = {
    async query(sql, params) {
      if (/^INSERT/.test(sql.trim())) {
        await new Promise((resolve) => {
          release = resolve
        })
        db.rows.set(params[0], params[1])
        return { rowCount: 1 }
      }
      if (/^DELETE/.test(sql.trim())) {
        await new Promise((resolve) => {
          release = resolve
        })
        return { rowCount: db.rows.delete(params[0]) ? 1 : 0 }
      }
      return { rows: [] }
    },
  }
  const repo = new GeminiOwnersRepo(db, { pgPool })
  repo._resolvePgPool = () => pgPool
  repo._now = () => 20_000

  const insert = repo.setOwnerAsync('env-a', 'u1')
  assert.equal(repo.getOwner('env-a'), null, 'before the commit the old owner is still served')
  release()
  await insert
  assert.equal(repo.getOwner('env-a'), 'u1', 'the snapshot loaded during the write must be dropped at commit')

  const removal = repo.removeAsync('env-a')
  assert.equal(repo.getOwner('env-a'), 'u1')
  release()
  await removal
  assert.equal(repo.getOwner('env-a'), null)

  db.rows.set('env-a', 'u2')
  const clear = repo.setOwnerAsync('env-a', '')
  assert.equal(repo.getOwner('env-a'), null, 'snapshot from before the write still applies until commit')
  repo._ownerSnapshotAt = 0
  assert.equal(repo.getOwner('env-a'), 'u2')
  release()
  await clear
  assert.equal(repo.getOwner('env-a'), null)
})
