import test, { afterEach } from 'node:test'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { UsageLogsView } from '../../src/lib/db/repos/usage-logs-view.mjs'

const storeDatabases = new Map()

const stores = []

afterEach(async () => {
  for (const store of stores.splice(0)) await store.close()
  for (const fixture of storeDatabases.values()) await fixture.close()
  storeDatabases.clear()
})

async function makeLogStore(options) {
  let fixture = storeDatabases.get(options.dataDir)
  if (!fixture) {
    fixture = await openTestDatabase({ prefix: 'request_log' })
    storeDatabases.set(options.dataDir, fixture)
  }
  const store = new RequestLogStore({ cache: {}, ...options, db: fixture.db })
  stores.push(store)
  return store
}

async function tmpStore(mode = 'normal') {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-rlog-'))
  return await makeLogStore({ dataDir: dir, mode })
}

test('translation rejection persists only the reason across normal-mode panel store reopen', async () => {
  const store = await tmpStore()
  const ctx = store.start(
    { method: 'POST', headers: {}, socket: {} },
    { protocol: 'anthropic.messages', pathName: '/v1/messages' },
  )
  store.finish(ctx, {
    status: 503,
    error_code: 'translation_invalid',
    error_details: { reason: 'translation_number_bound', prompt: 'not for logs' },
    attempt_count: 0,
  })
  const reopened = await makeLogStore({ dataDir: store.dataDir, mode: 'normal' })
  const row = reopened.getDebug(ctx.request_id)
  assert.deepEqual(row.error_details, { reason: 'translation_number_bound' })
  assert.equal(row.error_code, 'translation_invalid')
  assert.equal(Number(row.attempt_count || 0), 0)
  assert.equal(reopened.listDebug({ limit: 5 }).length, 0)
  assert.equal(new UsageLogsView(reopened.db).listBatch({}).logs[0].errorDetails.reason, 'translation_number_bound')
})
