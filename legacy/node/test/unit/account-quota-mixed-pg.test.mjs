import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import pg from 'pg'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'

test('PG quota batch keeps a newer probe and accepts only the fresh header', {
  skip: !process.env.TEST_PG_URL,
}, async (t) => {
  const pool = new pg.Pool({ connectionString: process.env.TEST_PG_URL, max: 1 })
  t.after(() => pool.end())
  const init = readFileSync(new URL('../../../../migrations/001_init.sql', import.meta.url), 'utf8')
  const columns = init.split('CREATE TABLE IF NOT EXISTS accounts (')[1].split(');')[0]
  await pool.query(`CREATE TEMP TABLE accounts (${columns})`)
  const old = '2026-12-22T05:40:09.496Z'
  const probe = '2026-12-22T06:49:48.776Z'
  const fresh = '2026-12-22T06:52:16.000Z'
  const write = (at, five) =>
    AccountQuota.prototype._applyQuotaBatchToPg.call(
      {},
      pool,
      [
        {
          account_id: 'test',
          updated_at: at,
          unified: {
            last_probe: { at, ok: true },
            official: { updated_at: at, '5h': { utilization: at === probe ? 0.3 : 0.1 } },
            headers: { sampled_at: five, '5h': { sampled_at: five }, '7d': { sampled_at: at } },
          },
        },
      ],
      [{ accountId: 'test', updatedAt: at }],
      [],
    )
  await write(probe, probe)
  await write(old, fresh)
  const {
    rows: [row],
  } = await pool.query('SELECT extra, updated_at FROM accounts')
  const { unified } = JSON.parse(row.extra)
  assert.equal(unified.last_probe.at, probe)
  assert.equal(unified.official['5h'].utilization, 0.3)
  assert.equal(unified.headers['5h'].sampled_at, fresh)
  assert.equal(unified.headers['7d'].sampled_at, probe)
  assert.equal(row.updated_at, probe)
})
