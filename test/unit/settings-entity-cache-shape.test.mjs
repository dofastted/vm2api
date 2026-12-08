import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { EntityCache } from '../../src/lib/cache/entity-cache.mjs'
import { getCacheRuntime } from '../../src/lib/cache/index.mjs'
import { loadDistillRulesFromSettings, loadDistillRulesFromSettingsSync } from '../../src/lib/core/distill-detect.mjs'
import { closeDatabaseAsync, getDb, openDatabaseAsync } from '../../src/lib/db/database.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'
import { readCachedSettingAsync, readCachedSettingSync } from '../../src/lib/protocol/unified-pre-dispatch.mjs'
import { getTestPgUrl, withPgTestSchema } from '../lib/pg-test-db.mjs'
function makeFakePgDb(rowsMap) {
  return {
    engine: 'postgres',
    prepare(sql) {
      return {
        get(key) {
          if (sql.includes('SELECT value FROM settings')) {
            return rowsMap.has(key) ? { value: JSON.stringify(rowsMap.get(key)) } : undefined
          }
          return undefined
        },
        run() {
          return { changes: 1 }
        },
        all() {
          return []
        },
      }
    },
    pgPool: {
      async query(_sql, params) {
        const key = params?.[0]
        if (rowsMap.has(key)) {
          return { rows: [{ value: JSON.stringify(rowsMap.get(key)) }] }
        }
        return { rows: [] }
      },
    },
  }
}

test('readCachedSettingAsync writes { found, value } shape compatible with SettingsRepo on PG EntityCache', async () => {
  const client = new MultiTierCacheClient({ enabled: true })
  const entity = new EntityCache(client)
  const jevCfg = { enabled: true, base_url: 'https://api.typesafe.ai', api_keys: ['k1'], model: 'jev-latest' }
  const db = makeFakePgDb(new Map([['jev_intercept', jevCfg]]))

  // 1. Proxy path populates EntityCache under key "setting:jev_intercept"
  const loaded = await readCachedSettingAsync('jev_intercept', null, { db, cache: { client, entity } })
  assert.deepEqual(loaded, jevCfg)

  // 2. Verify raw cached entry has { found: true, value } (matches SettingsRepo.get expectation)
  const cachedEntry = entity.getSettingSync('jev_intercept', () => ({ found: false, value: null }))
  assert.equal(cachedEntry?.found, true)
  assert.deepEqual(cachedEntry?.value, jevCfg)

  // 3. Missing key stores { found: false, value: null } and returns fallback
  const missing = await readCachedSettingAsync('nonexistent_setting', 'FALLBACK', { db, cache: { client, entity } })
  assert.equal(missing, 'FALLBACK')
  const missingEntry = entity.getSettingSync('nonexistent_setting', () => ({ found: true, value: 'BAD' }))
  assert.equal(missingEntry?.found, false)
  assert.equal(missingEntry?.value, null)

  // 4. Sync reader also writes { found: true, value }
  const db2 = makeFakePgDb(new Map([['risk_audit_policy', { ban_steps: [10, 10, 0] }]]))
  const syncVal = readCachedSettingSync('risk_audit_policy', null, { db: db2, cache: { client, entity } })
  assert.deepEqual(syncVal, { ban_steps: [10, 10, 0] })
  const syncEntry = entity.getSettingSync('risk_audit_policy', () => ({ found: false, value: null }))
  assert.equal(syncEntry?.found, true)
  assert.deepEqual(syncEntry?.value, { ban_steps: [10, 10, 0] })
})

test('loadDistillRulesFromSettings writes { found, value } shape compatible with SettingsRepo', async () => {
  const client = new MultiTierCacheClient({ enabled: true })
  const entity = new EntityCache(client)
  const customDistill = { enabled: false, rules: [] }
  const db = makeFakePgDb(new Map([['distill_rules', customDistill]]))

  const rules = await loadDistillRulesFromSettings(db, { client, entity })
  assert.equal(rules.enabled, false)

  const cachedEntry = entity.getSettingSync('distill_rules', () => ({ found: false, value: null }))
  assert.equal(cachedEntry?.found, true)
  assert.deepEqual(cachedEntry?.value, customDistill)

  // Sync path reads the same entry cleanly
  const syncRules = loadDistillRulesFromSettingsSync(db, { client, entity })
  assert.equal(syncRules.enabled, false)
})

test('readCachedSettingAsync/Sync remain backward-compatible with legacy { value } and { __missing: true } Redis entries', async () => {
  const client = new MultiTierCacheClient({ enabled: true })
  const entity = new EntityCache(client)
  const db = makeFakePgDb(new Map())

  // Pre-seed legacy Redis/L1 shapes without `found`
  entity.getSettingSync('legacy_present', () => ({ value: { enabled: true } }))
  entity.getSettingSync('legacy_missing', () => ({ __missing: true }))

  const present = await readCachedSettingAsync('legacy_present', null, { db, cache: { client, entity } })
  assert.deepEqual(present, { enabled: true })

  const missing = await readCachedSettingAsync('legacy_missing', 'FALLBACK', { db, cache: { client, entity } })
  assert.equal(missing, 'FALLBACK')
})

function createMemorySyncSettingsDb() {
  const rows = new Map()
  return {
    rows,
    prepare(sql) {
      const norm = String(sql).replace(/\s+/g, ' ').trim().toUpperCase()
      if (norm.startsWith('SELECT VALUE FROM SETTINGS')) {
        return {
          get(key) {
            const entry = rows.get(String(key))
            return entry ? { value: entry.value } : undefined
          },
        }
      }
      if (norm.includes('ON CONFLICT(KEY) DO UPDATE')) {
        return {
          run(key, value, updatedAt) {
            assert.equal(typeof value, 'string', 'stored JSON value must be a string, never undefined')
            rows.set(String(key), { key: String(key), value, updated_at: updatedAt })
            return { changes: 1 }
          },
        }
      }
      if (norm.includes('ON CONFLICT(KEY) DO NOTHING')) {
        return {
          run(key, value, updatedAt) {
            assert.equal(typeof value, 'string', 'stored JSON value must be a string, never undefined')
            const k = String(key)
            if (rows.has(k)) return { changes: 0 }
            rows.set(k, { key: k, value, updated_at: updatedAt })
            return { changes: 1 }
          },
        }
      }
      if (norm.startsWith('DELETE FROM SETTINGS')) {
        return {
          run(key) {
            return { changes: rows.delete(String(key)) ? 1 : 0 }
          },
        }
      }
      return {
        all() {
          return [...rows.values()].sort((a, b) => a.key.localeCompare(b.key))
        },
      }
    },
  }
}

test('SettingsRepo normalizes undefined to JSON null and defensively clones objects in isolated sync mode', () => {
  const memDb = createMemorySyncSettingsDb()
  const settings = new SettingsRepo(memDb)

  assert.equal(settings.set('undef_key', undefined), null)
  assert.equal(memDb.rows.get('undef_key')?.value, 'null')
  assert.equal(settings.has('undef_key'), true)
  assert.equal(settings.get('undef_key', 'fallback'), null)

  assert.equal(settings.setIfAbsent('undef_if_absent', undefined), null)
  assert.equal(memDb.rows.get('undef_if_absent')?.value, 'null')
  assert.equal(settings.get('undef_if_absent', 'fallback'), null)

  const inputObj = { nested: { count: 1 } }
  const setReturned = settings.set('clone_key', inputObj)
  inputObj.nested.count = 77
  setReturned.nested.count = 42
  assert.deepEqual(settings.get('clone_key'), { nested: { count: 1 } })

  const getReturned = settings.get('clone_key')
  getReturned.nested.count = 999
  assert.deepEqual(settings.get('clone_key'), { nested: { count: 1 } })

  const absentReturned = settings.setIfAbsent('clone_key', { nested: { count: 2 } })
  absentReturned.nested.count = 888
  assert.deepEqual(settings.get('clone_key'), { nested: { count: 1 } })
})

test('SettingsRepo PostgreSQL 18 sync/async writes normalize undefined, clone cached objects, deduplicate table invalidation, and target single keys', {
  skip: !getTestPgUrl(),
}, async () => {
  await withPgTestSchema(
    async (schemaUrl) => {
      const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-settings-pg-'))
      try {
        await openDatabaseAsync({
          dataDir: tmpDir,
          driver: 'postgres',
          connectionString: schemaUrl,
          pooled: false,
          enableAggregator: false,
        })
        const db = getDb()
        const settings = new SettingsRepo(db)

        assert.equal(settings.set('sync_undef', undefined), null)
        assert.equal(settings.get('sync_undef', 'fallback'), null)
        assert.equal(await settings.setAsync('pg_undef', undefined), null)
        assert.equal(await settings.getAsync('pg_undef', 'fallback'), null)
        assert.equal(await settings.setIfAbsentAsync('pg_undef_absent', undefined), null)
        assert.equal(await settings.getAsync('pg_undef_absent', 'fallback'), null)

        await settings.setAsync('pg_clone', { nested: { count: 1 } })
        const hitAsync = await settings.getAsync('pg_clone')
        hitAsync.nested.count = 123
        assert.deepEqual(await settings.getAsync('pg_clone'), { nested: { count: 1 } })
        const hitSync = settings.get('pg_clone')
        hitSync.nested.count = 456
        assert.deepEqual(settings.get('pg_clone'), { nested: { count: 1 } })

        const entity = getCacheRuntime()?.entity
        let invalidateAllCalls = 0
        const origInvalidateSettings = entity.invalidateSettings.bind(entity)
        entity.invalidateSettings = (...args) => {
          invalidateAllCalls += 1
          return origInvalidateSettings(...args)
        }
        try {
          await settings.setAsync('pg_single_notify', { v: 1 })
          assert.equal(invalidateAllCalls, 1)
          const existing = await settings.setIfAbsentAsync('pg_single_notify', { v: 2 })
          assert.deepEqual(existing, { v: 1 })
          assert.equal(invalidateAllCalls, 1)
        } finally {
          entity.invalidateSettings = origInvalidateSettings
        }

        settings.get('pg_clone')
        settings.get('pg_single_notify')
        const dbReads = []
        const origReadParsed = settings._readParsedEntry.bind(settings)
        settings._readParsedEntry = (k) => {
          dbReads.push(k)
          return origReadParsed(k)
        }
        try {
          assert.deepEqual(settings.get('pg_clone'), { nested: { count: 1 } })
          assert.deepEqual(settings.get('pg_single_notify'), { v: 1 })
          assert.deepEqual(dbReads, [])

          settings._invalidateSettingKey('pg_single_notify')
          assert.deepEqual(settings.get('pg_clone'), { nested: { count: 1 } })
          assert.deepEqual(dbReads, [])
          assert.deepEqual(settings.get('pg_single_notify'), { v: 1 })
          assert.deepEqual(dbReads, ['pg_single_notify'])
        } finally {
          settings._readParsedEntry = origReadParsed
        }
      } finally {
        await closeDatabaseAsync()
        fs.rmSync(tmpDir, { recursive: true, force: true })
      }
    },
    { baseUrl: getTestPgUrl(), prefix: 'vm2api_settings_parity' },
  )
})
