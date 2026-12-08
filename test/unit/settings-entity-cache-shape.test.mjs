import assert from 'node:assert/strict'
import test from 'node:test'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { EntityCache } from '../../src/lib/cache/entity-cache.mjs'
import { loadDistillRulesFromSettings, loadDistillRulesFromSettingsSync } from '../../src/lib/core/distill-detect.mjs'
import { readCachedSettingAsync, readCachedSettingSync } from '../../src/lib/protocol/unified-pre-dispatch.mjs'

import { openCaseDatabase } from '../lib/pg-test-db.mjs'
import { SettingsRepo } from '../../src/lib/db/repos/settings-repo.mjs'

test('readCachedSettingAsync writes { found, value } shape compatible with SettingsRepo on PG EntityCache', async (t) => {
  const client = new MultiTierCacheClient({ enabled: true })
  const entity = new EntityCache(client)
  const jevCfg = { enabled: true, base_url: 'https://api.typesafe.ai', api_keys: ['k1'], model: 'jev-latest' }
  const db = await openCaseDatabase(t, { global: true })
  new SettingsRepo(db).set('jev_intercept', jevCfg)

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
  new SettingsRepo(db).set('risk_audit_policy', { ban_steps: [10, 10, 0] })
  const syncVal = readCachedSettingSync('risk_audit_policy', null, { db, cache: { client, entity } })
  assert.deepEqual(syncVal, { ban_steps: [10, 10, 0] })
  const syncEntry = entity.getSettingSync('risk_audit_policy', () => ({ found: false, value: null }))
  assert.equal(syncEntry?.found, true)
  assert.deepEqual(syncEntry?.value, { ban_steps: [10, 10, 0] })
})

test('loadDistillRulesFromSettings writes { found, value } shape compatible with SettingsRepo', async (t) => {
  const client = new MultiTierCacheClient({ enabled: true })
  const entity = new EntityCache(client)
  const customDistill = { enabled: false, rules: [] }
  const db = await openCaseDatabase(t, { global: true })
  new SettingsRepo(db).set('distill_rules', customDistill)

  const rules = await loadDistillRulesFromSettings(db, { client, entity })
  assert.equal(rules.enabled, false)

  const cachedEntry = entity.getSettingSync('distill_rules', () => ({ found: false, value: null }))
  assert.equal(cachedEntry?.found, true)
  assert.deepEqual(cachedEntry?.value, customDistill)

  // Sync path reads the same entry cleanly
  const syncRules = loadDistillRulesFromSettingsSync(db, { client, entity })
  assert.equal(syncRules.enabled, false)
})

test('readCachedSettingAsync/Sync remain backward-compatible with legacy { value } and { __missing: true } Redis entries', async (t) => {
  const client = new MultiTierCacheClient({ enabled: true })
  const entity = new EntityCache(client)
  const db = await openCaseDatabase(t, { global: true })

  // Pre-seed legacy Redis/L1 shapes without `found`
  entity.getSettingSync('legacy_present', () => ({ value: { enabled: true } }))
  entity.getSettingSync('legacy_missing', () => ({ __missing: true }))

  const present = await readCachedSettingAsync('legacy_present', null, { db, cache: { client, entity } })
  assert.deepEqual(present, { enabled: true })

  const missing = await readCachedSettingAsync('legacy_missing', 'FALLBACK', { db, cache: { client, entity } })
  assert.equal(missing, 'FALLBACK')
})

test('detached PostgreSQL settings readers never use the primary pool or its cache entries', async (t) => {
  const primary = await openCaseDatabase(t, { global: true })
  const detached = await openCaseDatabase(t)
  const client = new MultiTierCacheClient({ enabled: true })
  const cache = { client, entity: new EntityCache(client) }
  for (const [db, enabled] of [
    [primary, true],
    [detached, false],
  ]) {
    const repo = new SettingsRepo(db)
    repo.set('test_flag', enabled)
    repo.set('distill_rules', { enabled })
  }
  // Cold detached reads exercise pool selection; alternating warm reads exercise cache keys.
  for (const db of [detached, primary, detached]) {
    assert.equal(await readCachedSettingAsync('test_flag', null, { db, cache }), db === primary)
    assert.equal(readCachedSettingSync('test_flag', null, { db, cache }), db === primary)
    assert.equal((await loadDistillRulesFromSettings(db, cache)).enabled, db === primary)
    assert.equal(loadDistillRulesFromSettingsSync(db, cache).enabled, db === primary)
  }
})
