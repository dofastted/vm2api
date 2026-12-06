import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { AccountQuota } from '../../src/lib/pool/account-quota.mjs'
import {
  computeWeeklySplit,
  publicWeeklySplit,
  splitBlocksModel,
  weeklySplitConfig,
} from '../../src/lib/pool/weekly-split.mjs'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

function close(actual, expected) {
  assert.ok(Math.abs(Number(actual) - expected) < 1e-9, `${actual} !~ ${expected}`)
}

const admissionCases = [
  [0.3, 65, 0, false, false, 0.3, 0.05],
  [0.3, 70, 0, false, true, 0.3, 0],
  [0.3, 30, 100, true, false, 0, 0.7],
  [0, 0, 0, true, false, 0, 1],
  [0, 99, 0, true, false, 0, 0.01],
  [1, 0, 0, false, true, 1, 0],
  [1, 99, 99, false, true, 0.01, 0],
  [0.5, 10, 20, false, false, 0.4, 0.5],
  [0.5, 50, 0, false, true, 0.5, 0],
  [0.5, 50, 100, true, false, 0, 0.5],
  [0.5, 100, 100, true, true, 0, 0],
]

for (const [share, u7, uOi, fableBlocked, regularBlocked, fableRemain, regularRemain] of admissionCases) {
  test(`weekly split admission: share=${share}, u7=${u7}%, uOi=${uOi}%`, () => {
    const split = computeWeeklySplit({ fable_share: share, utilization_7d: u7 / 100, utilization_7d_oi: uOi / 100 })
    assert.equal(split.fable_share, share)
    close(split.fable_remain_weekly, fableRemain)
    close(split.regular_remain_weekly, regularRemain)
    assert.equal(split.fable_blocked, fableBlocked)
    assert.equal(split.regular_blocked, regularBlocked)
    assert.equal(split.mode, regularBlocked ? 'fable_only' : fableBlocked ? 'regular_only' : 'open')
    assert.equal(splitBlocksModel(split, 'claude-fable-5'), fableBlocked ? 'fable_split' : null)
    assert.equal(splitBlocksModel(split, 'claude-sonnet-5'), regularBlocked ? 'regular_split' : null)
  })
}

test('weekly split 50/50 matches every field of the old formula', () => {
  const legacySplit = ({ u7, uOi, oiRejected, enabled }) => {
    const share = 0.5
    const fableUsed = Math.min(share, Math.max(0, uOi * share))
    const regularUsed = Math.min(1, Math.max(0, u7 - fableUsed))
    const fableRemain = Math.max(0, share - fableUsed)
    const regularRemain = Math.max(0, share - regularUsed)
    const fableBlocked = enabled && (fableRemain <= 1e-9 || oiRejected || uOi >= 1)
    const regularBlocked = enabled && regularRemain <= 1e-9
    return {
      enabled,
      fable_share: share,
      fable_used_weekly: fableUsed,
      regular_used_weekly: regularUsed,
      fable_remain_weekly: fableRemain,
      regular_remain_weekly: regularRemain,
      fable_blocked: fableBlocked,
      regular_blocked: regularBlocked,
      mode: regularBlocked ? 'fable_only' : fableBlocked ? 'regular_only' : 'open',
    }
  }
  for (const { u7, uOi, oiRejected } of [
    ...admissionCases.filter(([share]) => share === 0.5).map(([, u7, uOi]) => ({ u7, uOi })),
    { u7: 20, uOi: 36, oiRejected: true },
  ]) {
    for (const enabled of [true, false]) {
      const split = computeWeeklySplit({
        fable_share: 0.5,
        utilization_7d: u7 / 100,
        utilization_7d_oi: uOi / 100,
        status_7d_oi: oiRejected ? 'rejected' : 'allowed',
        enabled,
      })
      assert.deepEqual(split, legacySplit({ u7: u7 / 100, uOi: uOi / 100, oiRejected, enabled }))
    }
  }
})

test('weekly split share accepts both endpoints but defaults for invalid values', () => {
  for (const [share, expected] of [
    [0, 0],
    [1, 1],
    [-0.1, 0.5],
    [1.1, 0.5],
    ['abc', 0.5],
    [null, 0.5],
    [NaN, 0.5],
    [Infinity, 0.5],
  ]) {
    assert.equal(weeklySplitConfig({ weekly_split: { enabled: true, fable_share: share } }).fable_share, expected)
    assert.equal(computeWeeklySplit({ fable_share: share }).fable_share, expected)
  }
})

test('weekly split preserves endpoint shares in the Rust ConfigSnapshot', () => {
  for (const share of [0, 0.3, 0.5, 1]) {
    const weeklySplit = { enabled: true, fable_share: share }
    const runtime = createSchedulerRuntime({
      getDb: () => null,
      getVms: () => [],
      routingConfig: { quota: { weekly_split: weeklySplit } },
    })
    assert.deepEqual(runtime.buildConfigSnapshot().anthropic_quota.quota.weekly_split, weeklySplit)
  }
})

test('uOi 20% leaves 40% of weekly for Fable', () => {
  const s = computeWeeklySplit({ utilization_7d: 0.1, utilization_7d_oi: 0.2 })
  close(s.fable_used_weekly, 0.1)
  close(s.fable_remain_weekly, 0.4)
  close(s.regular_used_weekly, 0)
  close(s.regular_remain_weekly, 0.5)
  assert.equal(s.mode, 'open')
  assert.equal(s.fable_blocked, false)
  assert.equal(s.regular_blocked, false)
})

test('case 1: regular half full and Fable unused → fable_only', () => {
  const s = computeWeeklySplit({ utilization_7d: 0.5, utilization_7d_oi: 0 })
  close(s.regular_used_weekly, 0.5)
  close(s.regular_remain_weekly, 0)
  close(s.fable_used_weekly, 0)
  close(s.fable_remain_weekly, 0.5)
  assert.equal(s.mode, 'fable_only')
  assert.equal(s.regular_blocked, true)
  assert.equal(s.fable_blocked, false)
  assert.equal(splitBlocksModel(s, 'claude-sonnet-5'), 'regular_split')
  assert.equal(splitBlocksModel(s, 'claude-fable-5'), null)
})

test('case 2: 7d_oi full or rejected → regular_only', () => {
  const full = computeWeeklySplit({ utilization_7d: 0.5, utilization_7d_oi: 1 })
  close(full.fable_used_weekly, 0.5)
  close(full.fable_remain_weekly, 0)
  assert.equal(full.mode, 'regular_only')
  assert.equal(full.fable_blocked, true)
  assert.equal(full.regular_blocked, false)
  assert.equal(splitBlocksModel(full, 'claude-fable-5'), 'fable_split')
  assert.equal(splitBlocksModel(full, 'claude-opus-5'), null)

  const rejected = computeWeeklySplit({
    utilization_7d: 0.2,
    utilization_7d_oi: 0.36,
    status_7d_oi: 'rejected',
  })
  assert.equal(rejected.mode, 'regular_only')
  assert.equal(rejected.fable_blocked, true)
  assert.equal(splitBlocksModel(rejected, 'claude-fable-5'), 'fable_split')
})

test('7d_oi rejected with elapsed reset does not block Fable in weekly split', () => {
  const now = Date.parse('2026-10-19T09:00:00Z')
  const s = computeWeeklySplit({
    utilization_7d: 0.2,
    utilization_7d_oi: 0.36,
    status_7d_oi: 'rejected',
    reset_7d_oi: '1792206000',
    now,
  })
  assert.equal(s.fable_blocked, false)
  assert.equal(s.mode, 'open')
})

test('enabled=false never intercepts', () => {
  const s = computeWeeklySplit({
    enabled: false,
    utilization_7d: 0.5,
    utilization_7d_oi: 1,
    status_7d_oi: 'rejected',
  })
  assert.equal(s.enabled, false)
  assert.equal(s.mode, 'open')
  assert.equal(s.fable_blocked, false)
  assert.equal(s.regular_blocked, false)
  assert.equal(splitBlocksModel(s, 'claude-sonnet-5'), null)
  assert.equal(splitBlocksModel(s, 'claude-fable-5'), null)
  assert.equal(publicWeeklySplit(s), null)
  assert.equal(weeklySplitConfig({}).enabled, false)
  assert.equal(weeklySplitConfig({ weekly_split: { enabled: false } }).enabled, false)
})

test('misaligned 7d vs 7d_oi uses the difference as regular usage', () => {
  const s = computeWeeklySplit({ utilization_7d: 0.23, utilization_7d_oi: 0.36 })
  close(s.fable_used_weekly, 0.18)
  close(s.regular_used_weekly, 0.05)
  assert.equal(s.mode, 'open')
})

test('AccountQuota.weeklySplitOf reads unified windows and config', async (t) => {
  const testDb = await openTestDatabase({ prefix: 'weekly_split' })
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-wsplit-'))
  t.after(async () => {
    await testDb.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const q = new AccountQuota({
    db: testDb.db,
    dataDir: dir,
    config: { quota: { weekly_split: { enabled: true, fable_share: 0.5 } } },
  })
  q.ingestHeaders('acc-1', {
    'anthropic-ratelimit-unified-7d-utilization': '0.50',
    'anthropic-ratelimit-unified-7d_oi-utilization': '0',
    'anthropic-ratelimit-unified-7d_oi-status': 'allowed',
  })
  const split = q.weeklySplitOf('acc-1')
  assert.equal(split.enabled, true)
  assert.equal(split.mode, 'fable_only')
  assert.equal(split.regular_blocked, true)
  q.reloadConfig({ quota: { weekly_split: { enabled: false, fable_share: 0.5 } } })
  const off = q.weeklySplitOf('acc-1')
  assert.equal(off.enabled, false)
  assert.equal(splitBlocksModel(off, 'claude-sonnet-5'), null)
})
