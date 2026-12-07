import assert from 'node:assert/strict'
import test from 'node:test'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { EntityCache } from '../../src/lib/cache/entity-cache.mjs'
import { loadDistillRulesFromSettings, loadDistillRulesFromSettingsSync } from '../../src/lib/core/distill-detect.mjs'
import { readCachedSettingAsync, readCachedSettingSync } from '../../src/lib/protocol/unified-pre-dispatch.mjs'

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
