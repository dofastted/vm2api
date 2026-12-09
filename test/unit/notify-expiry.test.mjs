import assert from 'node:assert/strict'
import test from 'node:test'
import { DEFAULT_NOTIFY, normalizeNotifyConfig } from '../../src/lib/admin/notify.mjs'
import { createNoiseEngine } from '../../src/lib/admin/notify/noise-engine.mjs'
import {
  collectExpirySnapshot,
  detectOperationalSignals,
  parseExpiryTimestampMs,
} from '../../src/lib/admin/notify/snapshot.mjs'

const DAY_MS = 86_400_000

test('normalizeNotifyConfig includes expiry defaults and clamps warn-day thresholds', () => {
  const def = normalizeNotifyConfig({})
  assert.equal(def.events.subscription_expiring, true)
  assert.equal(def.events.api_key_expiring, true)
  assert.equal(def.events.crag_license_expiring, true)
  assert.equal(def.thresholds.subscription_expiry_warn_days, DEFAULT_NOTIFY.thresholds.subscription_expiry_warn_days)
  assert.equal(def.thresholds.api_key_expiry_warn_days, DEFAULT_NOTIFY.thresholds.api_key_expiry_warn_days)
  assert.equal(def.thresholds.crag_license_expiry_warn_days, DEFAULT_NOTIFY.thresholds.crag_license_expiry_warn_days)

  const custom = normalizeNotifyConfig({
    events: { subscription_expiring: false, api_key_expiring: true, crag_license_expiring: false },
    thresholds: {
      subscription_expiry_warn_days: 0,
      api_key_expiry_warn_days: 999,
      crag_license_expiry_warn_days: 30,
    },
  })
  assert.equal(custom.events.subscription_expiring, false)
  assert.equal(custom.events.api_key_expiring, true)
  assert.equal(custom.events.crag_license_expiring, false)
  assert.equal(custom.thresholds.subscription_expiry_warn_days, 1)
  assert.equal(custom.thresholds.api_key_expiry_warn_days, 365)
  assert.equal(custom.thresholds.crag_license_expiry_warn_days, 30)
})

test('parseExpiryTimestampMs handles date-only, ISO, epoch seconds, and epoch ms', () => {
  assert.equal(parseExpiryTimestampMs('2026-12-20'), Date.parse('2026-12-20T23:59:59.999Z'))
  assert.equal(parseExpiryTimestampMs('2026-12-20T12:00:00Z'), Date.parse('2026-12-20T12:00:00Z'))
  assert.equal(parseExpiryTimestampMs(1_800_000_000), 1_800_000_000_000)
  assert.equal(parseExpiryTimestampMs(1_800_000_000_000), 1_800_000_000_000)
  assert.equal(parseExpiryTimestampMs(''), null)
  assert.equal(parseExpiryTimestampMs(null), null)
  assert.equal(parseExpiryTimestampMs(0), null)
})

test('collectExpirySnapshot gathers subscriptions, active API keys, and deduplicates shared CRAG licenses', async () => {
  const expiry = await collectExpirySnapshot({
    vmList: [
      {
        id: 'gpt-1',
        kind: 'codex',
        email: 'a@example.com',
        subscription_expires_at: '2026-12-15',
      },
      {
        id: 'gpt-disabled',
        kind: 'codex',
        enabled: false,
        email: 'off@example.com',
        subscription_expires_at: '2026-12-10',
      },
    ],
    geminiEnvs: [
      { id: 'gem-1', auth_state: 'authorized', email: 'g@example.com' },
      { id: 'gem-off', auth_state: 'disabled', email: 'goff@example.com', subscription_expires_at: '2026-12-10' },
    ],
    geminiSlotPrefs: {
      get(id) {
        if (id === 'gem-1') {
          return { subscription_expires_at: '2026-12-12', subscription_expires_account: 'g@example.com' }
        }
        return null
      },
    },
    apiKeyStore: {
      async listAsync() {
        return [
          {
            id: 'k1',
            name: 'Prod Key',
            key_prefix: 'sk-vm-1234',
            status: 'active',
            expires_at: '2026-12-14T00:00:00Z',
          },
          { id: 'k2', name: 'Disabled Key', status: 'disabled', expires_at: '2026-12-10T00:00:00Z' },
          { id: 'k3', name: 'No Expiry', status: 'active', expires_at: null },
        ]
      },
    },
    cragLicensesFn: () => [
      { vm_id: 'claude-01', license_id: 'lic-shared', status: 'valid', valid: true, expires_at: 1_800_000_000 },
      { vm_id: 'claude-02', license_id: 'lic-shared', status: 'valid', valid: true, expires_at: 1_800_000_000 },
      { vm_id: 'claude-03', license_id: null, status: 'absent', valid: false, expires_at: null },
    ],
  })

  assert.equal(expiry.subscriptions.length, 2)
  assert.deepEqual(expiry.subscriptions.map((s) => `${s.platform}:${s.id}`).sort(), ['google:gem-1', 'openai:gpt-1'])
  assert.equal(expiry.api_keys.length, 1)
  assert.equal(expiry.api_keys[0].id, 'k1')
  assert.equal(expiry.api_keys[0].name, 'Prod Key')
  assert.equal(expiry.crag_licenses.length, 1)
  assert.equal(expiry.crag_licenses[0].license_id, 'lic-shared')
  assert.deepEqual(expiry.crag_licenses[0].vm_ids, ['claude-01', 'claude-02'])
  assert.equal(expiry.crag_licenses[0].slot_count, 2)
})

test('detectOperationalSignals emits tiered expiry signals and respects event toggles', () => {
  const now = Date.parse('2026-12-09T00:00:00Z')
  const snapshot = {
    expiry: {
      subscriptions: [
        { id: 's-ok', label: 'ok@ex.com', platform: 'openai', expires_at_ms: now + 30 * DAY_MS },
        { id: 's-warn', label: 'warn@ex.com', platform: 'openai', expires_at_ms: now + 5 * DAY_MS },
        { id: 's-urgent', label: 'urgent@ex.com', platform: 'google', expires_at_ms: now + 2 * DAY_MS },
        { id: 's-exp', label: 'exp@ex.com', platform: 'anthropic', expires_at_ms: now - 1 * DAY_MS },
      ],
      api_keys: [
        { id: 'k-ok', name: 'LongKey', expires_at_ms: now + 20 * DAY_MS },
        { id: 'k-warn', name: 'WarnKey', key_prefix: 'sk-vm-abcd', expires_at_ms: now + 6 * DAY_MS },
        { id: 'k-exp', name: 'ExpKey', expires_at_ms: now - 2 * DAY_MS },
      ],
      crag_licenses: [
        { id: 'lic-ok', license_id: 'lic-ok', label: 'lic-ok', vm_ids: ['c0'], expires_at_ms: now + 60 * DAY_MS },
        {
          id: 'lic-warn',
          license_id: 'lic-warn',
          label: 'lic-warn',
          vm_ids: ['c1', 'c2'],
          expires_at_ms: now + 10 * DAY_MS,
        },
        {
          id: 'lic-urgent',
          license_id: 'lic-urgent',
          label: 'lic-urgent',
          vm_ids: ['c3'],
          expires_at_ms: now + 2 * DAY_MS,
        },
        { id: 'lic-exp', license_id: 'lic-exp', label: 'lic-exp', vm_ids: ['c4'], expires_at_ms: now - 3600_000 },
      ],
    },
  }

  const cfg = normalizeNotifyConfig({})
  const signals = detectOperationalSignals(snapshot, cfg, now)
  const byFp = new Map(signals.map((s) => [s.fingerprint, s]))

  assert.equal(byFp.has('subscription_expiring:openai:s-ok'), false)
  assert.equal(byFp.get('subscription_expiring:openai:s-warn')?.severity, 'p2')
  assert.equal(byFp.get('subscription_expiring:google:s-urgent')?.severity, 'p1')
  assert.equal(byFp.get('subscription_expiring:anthropic:s-exp')?.severity, 'p1')

  assert.equal(byFp.has('api_key_expiring:k-ok'), false)
  assert.equal(byFp.get('api_key_expiring:k-warn')?.severity, 'p2')
  assert.equal(byFp.get('api_key_expiring:k-exp')?.severity, 'p1')

  assert.equal(byFp.has('crag_license_expiring:lic-ok'), false)
  assert.equal(byFp.get('crag_license_expiring:lic-warn')?.severity, 'p2')
  assert.match(byFp.get('crag_license_expiring:lic-warn')?.details[0] || '', /影响槽位 2 个/)
  assert.equal(byFp.get('crag_license_expiring:lic-urgent')?.severity, 'p1')
  assert.equal(byFp.get('crag_license_expiring:lic-exp')?.severity, 'p0')

  const disabledCfg = normalizeNotifyConfig({
    events: {
      subscription_expiring: false,
      api_key_expiring: false,
      crag_license_expiring: false,
    },
  })
  assert.equal(detectOperationalSignals(snapshot, disabledCfg, now).length, 0)
})

test('expiry signals integrate with noise engine: dedup, severity escalation, and recovery on renewal', () => {
  const engine = createNoiseEngine()
  const cfg = normalizeNotifyConfig({ anti_noise: { aggregate_window_sec: 0 } })
  const baseNow = Date.parse('2026-12-09T00:00:00Z')
  const expiresAt = baseNow + 10 * DAY_MS

  const snap = (expMs) => ({
    expiry: {
      crag_licenses: [
        { id: 'lic-1', license_id: 'lic-1', label: 'lic-1', vm_ids: ['claude-01'], expires_at_ms: expMs },
      ],
    },
  })

  // 1. 10 days left -> p2 fires immediately (debounce_sec: 0)
  const r1 = engine.evaluate(detectOperationalSignals(snap(expiresAt), cfg, baseNow), cfg, baseNow)
  assert.equal(r1.sendBatches.length, 1)
  assert.equal(r1.sendBatches[0].severity, 'p2')

  // 2. 1 hour later -> deduplicated within 24h cooldown
  const r2 = engine.evaluate(
    detectOperationalSignals(snap(expiresAt), cfg, baseNow + 3600_000),
    cfg,
    baseNow + 3600_000,
  )
  assert.equal(r2.sendBatches.length, 0)

  // 3. 8 days later (2 days left) -> escalates p2 -> p1 and re-alerts
  const t3 = baseNow + 8 * DAY_MS
  const r3 = engine.evaluate(detectOperationalSignals(snap(expiresAt), cfg, t3), cfg, t3)
  assert.equal(r3.sendBatches.length, 1)
  assert.equal(r3.sendBatches[0].severity, 'p1')

  // 4. 10 days + 1h later (expired) -> escalates p1 -> p0 and re-alerts
  const t4 = expiresAt + 3600_000
  const r4 = engine.evaluate(detectOperationalSignals(snap(expiresAt), cfg, t4), cfg, t4)
  assert.equal(r4.sendBatches.length, 1)
  assert.equal(r4.sendBatches[0].severity, 'p0')

  // 5. Renewed for 365 days -> signal disappears -> recovery notification emitted
  const t5 = t4 + 60_000
  const r5 = engine.evaluate(detectOperationalSignals(snap(t5 + 365 * DAY_MS), cfg, t5), cfg, t5)
  assert.equal(r5.sendBatches.length, 0)
  assert.equal(r5.recoveries.length, 1)
  assert.equal(r5.recoveries[0].event_type, 'crag_license_expiring')
})
