import test from 'node:test'
import assert from 'node:assert/strict'
import { removeVmFromDbConfirmed, resetVmDbSyncState, setVmDbSyncPgPool } from '../../src/lib/vm/vm-db-sync.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

/** Insert a row filling every NOT NULL column without a default; `values` override. */
async function insert(pg, table, values) {
  const { rows } = await pg.query(
    `SELECT column_name, data_type FROM information_schema.columns
     WHERE table_schema = current_schema() AND table_name = $1 AND is_nullable = 'NO' AND column_default IS NULL`,
    [table],
  )
  const row = {}
  for (const c of rows) row[c.column_name] = /int|numeric|double|real/.test(c.data_type) ? 0 : 'x'
  Object.assign(row, values)
  const cols = Object.keys(row)
  await pg.query(
    `INSERT INTO ${table} (${cols.map((c) => `"${c}"`).join(',')}) VALUES (${cols.map((_, i) => `$${i + 1}`).join(',')})`,
    cols.map((c) => row[c]),
  )
}

const count = async (pg, sql, params) => Number((await pg.query(sql, params)).rows[0].n)

test('removing a slot from the DB takes its scheduler/runtime rows with it, and only its own', async (t) => {
  if (!getTestPgUrl()) return t.skip('VM2API_TEST_PG_URL not set')
  const tdb = await openTestDatabase({ prefix: 'vm_rows', global: true })
  resetVmDbSyncState()
  setVmDbSyncPgPool(tdb.pgPool)
  t.after(async () => {
    setVmDbSyncPgPool(null)
    resetVmDbSyncState()
    await tdb.close()
  })
  const pg = tdb.pgPool

  // Migration 031 is applied.
  assert.equal(
    await count(
      pg,
      `SELECT count(*) n FROM information_schema.columns
       WHERE table_schema = current_schema() AND table_name = 'proxies' AND column_name = 'retired_for'`,
    ),
    1,
  )

  await insert(pg, 'vm_pools', { id: 'pool-a', created_at: 'now', updated_at: 'now' })
  await insert(pg, 'scheduler_pools', { id: 'sp-a', slug: 'sp-a', name: 'sp-a', created_at: 'now', updated_at: 'now' })
  const before = await count(pg, 'SELECT config_version n FROM scheduler_pools WHERE id = $1', ['sp-a'])
  for (const vm of ['cf-dead', 'cf-live']) {
    await insert(pg, 'vms', { id: vm, vm_json: '{}' })
    await insert(pg, 'vm_pool_members', { pool_id: 'pool-a', vm_id: vm, created_at: 'now' })
    await insert(pg, 'account_runtime', { account_id: `acc-${vm}`, vm_id: vm, updated_at: 'now' })
    await insert(pg, 'sticky_sessions', { key: `s-${vm}`, vm_id: vm })
    await insert(pg, 'scheduler_pool_members', {
      pool_id: 'sp-a',
      node_type: 'claude_vm',
      node_id: vm,
      created_at: 'now',
      updated_at: 'now',
    })
    await insert(pg, 'scheduler_node_penalties', { node_type: 'claude_vm', node_id: vm })
  }
  // Same id under another node type (a Gemini environment) is not this slot.
  await insert(pg, 'scheduler_node_penalties', { node_type: 'gemini_env', node_id: 'cf-dead' })

  assert.deepEqual(await removeVmFromDbConfirmed('cf-dead'), { ok: true })
  for (const [table, col] of [
    ['vms', 'id'],
    ['vm_pool_members', 'vm_id'],
    ['account_runtime', 'vm_id'],
    ['sticky_sessions', 'vm_id'],
    ['scheduler_pool_members', 'node_id'],
  ]) {
    assert.equal(await count(pg, `SELECT count(*) n FROM ${table} WHERE ${col} = $1`, ['cf-dead']), 0, table)
    assert.equal(await count(pg, `SELECT count(*) n FROM ${table} WHERE ${col} = $1`, ['cf-live']), 1, table)
  }
  assert.equal(
    await count(pg, 'SELECT count(*) n FROM scheduler_node_penalties WHERE node_id = $1', ['cf-dead']),
    1,
    'other node types are kept',
  )
  assert.equal(await count(pg, 'SELECT config_version n FROM scheduler_pools WHERE id = $1', ['sp-a']), before + 1)

  // Idempotent: a second pass (after the scheduler sync) changes nothing and bumps no version.
  assert.deepEqual(await removeVmFromDbConfirmed('cf-dead'), { ok: true })
  assert.equal(await count(pg, 'SELECT config_version n FROM scheduler_pools WHERE id = $1', ['sp-a']), before + 1)
})
