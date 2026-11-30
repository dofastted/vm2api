import type { VmProxySnap } from '@/types/panel-vm'
import { describe, expect, it, vi } from 'vitest'
import {
  canUseProxyBatch,
  isProxyFailedOrDead,
  isProxyIdleExternal,
  matchesProxyBatchConfirmPhrase,
  partitionProxyBatchTargets,
  proxyBatchConfirmPhrase,
  proxyBatchPermissions,
  quickSelectProxyIds,
  runProxyBatchOperation,
  summarizeProxyBatchImpact,
  summarizeProxyBatchOutcomes,
  toggleProxyRangeSelection,
  type ProxyBatchExecutor,
} from './proxy-batch-model'

function px(overrides: Partial<VmProxySnap> & { id: string }): VmProxySnap {
  return {
    host: '1.2.3.4',
    port: 1080,
    status: 'ok',
    enabled: true,
    bound_vm_ids: [],
    ...overrides,
  }
}

describe('proxyBatchPermissions & canUseProxyBatch', () => {
  it('grants batch permissions strictly to admin (matching panel-acl.mjs)', () => {
    expect(proxyBatchPermissions('admin')).toEqual({
      probe: true,
      geo: true,
      toggle: true,
      delete: true,
    })
    expect(canUseProxyBatch('admin')).toBe(true)

    for (const role of ['super', 'user', '', null, undefined]) {
      expect(proxyBatchPermissions(role)).toEqual({
        probe: false,
        geo: false,
        toggle: false,
        delete: false,
      })
      expect(canUseProxyBatch(role)).toBe(false)
    }
  })
})

describe('isProxyFailedOrDead & quickSelectProxyIds', () => {
  it('distinguishes probe failures and auto-dead proxies from manual disable and policy blocks', () => {
    const ok = px({ id: 'px-ok', status: 'ok', enabled: true })
    const fail = px({
      id: 'px-fail',
      status: 'fail',
      enabled: true,
      last_error: 'timeout',
    })
    const autoDead = px({
      id: 'px-dead-auto',
      status: 'dead',
      enabled: false,
      last_error: 'ECONNREFUSED',
    })
    const manualOff = px({
      id: 'px-manual-off',
      status: 'dead',
      enabled: false,
      last_error: undefined,
    })
    const blocked = px({
      id: 'px-v6',
      status: 'dead',
      enabled: true,
      blocked_reason: 'ipv6_disabled',
      last_error: 'ipv6_disabled',
    })

    expect(isProxyFailedOrDead(ok)).toBe(false)
    expect(isProxyFailedOrDead(fail)).toBe(true)
    expect(isProxyFailedOrDead(autoDead)).toBe(true)
    expect(isProxyFailedOrDead(manualOff)).toBe(false)
    expect(isProxyFailedOrDead(blocked)).toBe(false)

    const all = [ok, fail, autoDead, manualOff, blocked]
    expect(quickSelectProxyIds(all, 'failed')).toEqual([
      'px-fail',
      'px-dead-auto',
    ])
  })

  it('selects unbound external proxies as idle while excluding local VPS proxies', () => {
    const localIdle = px({
      id: 'px-local',
      kind: 'local',
      scheme: 'local',
      bound_vm_ids: [],
    })
    const bound = px({ id: 'px-bound', bound_vm_ids: ['vm-1'] })
    const idle1 = px({ id: 'px-idle-1', bound_vm_ids: [] })
    const idle2 = px({ id: 'px-idle-2', bound_vm_ids: [] })

    expect(isProxyIdleExternal(localIdle)).toBe(false)
    expect(isProxyIdleExternal(bound)).toBe(false)
    expect(isProxyIdleExternal(idle1)).toBe(true)
    expect(
      quickSelectProxyIds([localIdle, bound, idle1, idle2], 'idle')
    ).toEqual(['px-idle-1', 'px-idle-2'])
  })
})

describe('partitionProxyBatchTargets & summarizeProxyBatchImpact', () => {
  it('skips policy-blocked proxies for probe/geo and matching states for enable/disable', () => {
    const active = px({ id: 'px-1', enabled: true })
    const disabled = px({ id: 'px-2', enabled: false, status: 'dead' })
    const blocked = px({
      id: 'px-3',
      enabled: true,
      blocked_reason: 'ipv6_disabled',
    })

    expect(
      partitionProxyBatchTargets('probe', [
        active,
        disabled,
        blocked,
      ]).eligible.map((p) => p.id)
    ).toEqual(['px-1', 'px-2'])
    expect(
      partitionProxyBatchTargets('geo', [active, blocked]).skipped
    ).toHaveLength(1)

    expect(
      partitionProxyBatchTargets('enable', [active, disabled]).eligible.map(
        (p) => p.id
      )
    ).toEqual(['px-2'])
    expect(
      partitionProxyBatchTargets('disable', [active, disabled]).eligible.map(
        (p) => p.id
      )
    ).toEqual(['px-1'])
    expect(
      partitionProxyBatchTargets('delete', [
        active,
        disabled,
        blocked,
      ]).eligible.map((p) => p.id)
    ).toEqual(['px-1', 'px-2', 'px-3'])
  })

  it('summarizes bound VMs and local proxies accurately', () => {
    const impact = summarizeProxyBatchImpact([
      px({
        id: 'px-local',
        kind: 'local',
        bound_vm_ids: ['vm-1', 'vm-2'],
      }),
      px({ id: 'px-a', bound_vm_ids: ['vm-3'] }),
      px({ id: 'px-b', bound_vm_ids: [] }),
    ])
    expect(impact).toEqual({
      boundProxies: 2,
      totalBoundVms: 3,
      localCount: 1,
    })
  })
})

describe('selection & confirm phrase helpers', () => {
  it('supports single toggle and Shift+click range selection', () => {
    const ordered = ['p1', 'p2', 'p3', 'p4']
    const s1 = toggleProxyRangeSelection(ordered, new Set(), 'p1', null, false)
    expect([...s1]).toEqual(['p1'])

    const s2 = toggleProxyRangeSelection(ordered, s1, 'p3', 'p1', true)
    expect([...s2]).toEqual(['p1', 'p2', 'p3'])

    // Shift-clicking an already selected item clears the range.
    const s3 = toggleProxyRangeSelection(ordered, s2, 'p2', 'p3', true)
    expect([...s3]).toEqual(['p1'])
  })

  it('requires typed DELETE N confirmation only for delete', () => {
    expect(proxyBatchConfirmPhrase('probe', 3)).toBeNull()
    expect(proxyBatchConfirmPhrase('disable', 3)).toBeNull()
    expect(proxyBatchConfirmPhrase('delete', 4)).toBe('DELETE 4')

    expect(matchesProxyBatchConfirmPhrase('probe', 3, '')).toBe(true)
    expect(matchesProxyBatchConfirmPhrase('delete', 4, 'delete   4')).toBe(true)
    expect(matchesProxyBatchConfirmPhrase('delete', 4, 'DELETE 3')).toBe(false)
  })
})

describe('runProxyBatchOperation', () => {
  function makeExecutor(
    overrides?: Partial<ProxyBatchExecutor>
  ): ProxyBatchExecutor {
    return {
      probe: vi.fn(async () => ({ probe: { ok: true, latency_ms: 42 } })),
      geo: vi.fn(async () => ({ geo: { country: 'US', timezone: 'UTC' } })),
      setEnabled: vi.fn(async () => ({ ok: true })),
      remove: vi.fn(async () => ({ ok: true })),
      ...overrides,
    }
  }

  it('marks probe HTTP 200 with probe.ok === false as failed with reason', async () => {
    const executor = makeExecutor({
      probe: vi.fn(async (p) =>
        p.id === 'px-bad'
          ? { probe: { ok: false, error: 'ETIMEDOUT' } }
          : { probe: { ok: true, latency_ms: 35 } }
      ),
    })

    const res = await runProxyBatchOperation({
      action: 'probe',
      targets: [px({ id: 'px-ok' }), px({ id: 'px-bad', label: 'HK-02' })],
      executor,
    })

    expect(summarizeProxyBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 1,
      warned: 0,
      failed: 1,
      cancelled: 0,
    })
    expect(res.outcomes.find((o) => o.id === 'px-bad')).toMatchObject({
      status: 'failed',
      error: 'ETIMEDOUT',
    })
  })

  it('executes delete strictly sequentially (concurrency = 1) and honors mid-flight stop', async () => {
    let active = 0
    let maxActive = 0
    let stop = false
    const deleted: string[] = []

    const executor = makeExecutor({
      remove: vi.fn(async (p) => {
        active += 1
        maxActive = Math.max(maxActive, active)
        await new Promise((r) => setTimeout(r, 15))
        deleted.push(p.id || '')
        active -= 1
        if (p.id === 'px-1') stop = true
      }),
    })

    const res = await runProxyBatchOperation({
      action: 'delete',
      targets: [px({ id: 'px-1' }), px({ id: 'px-2' }), px({ id: 'px-3' })],
      shouldStop: () => stop,
      executor,
    })

    expect(maxActive).toBe(1)
    expect(deleted).toEqual(['px-1'])
    expect(summarizeProxyBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 1,
      warned: 0,
      failed: 0,
      cancelled: 2,
    })
  })

  it('runs light actions with bounded concurrency up to 3 and captures errors', async () => {
    let active = 0
    let maxActive = 0
    const executor = makeExecutor({
      geo: vi.fn(async (p) => {
        active += 1
        maxActive = Math.max(maxActive, active)
        await new Promise((r) => setTimeout(r, 15))
        active -= 1
        if (p.id === 'px-4') throw new Error('geo_lookup_failed')
        return { geo: { country: 'JP' } }
      }),
    })

    const res = await runProxyBatchOperation({
      action: 'geo',
      targets: [
        px({ id: 'px-1' }),
        px({ id: 'px-2' }),
        px({ id: 'px-3' }),
        px({ id: 'px-4' }),
        px({ id: 'px-5' }),
      ],
      executor,
    })

    expect(maxActive).toBeLessThanOrEqual(3)
    expect(maxActive).toBeGreaterThan(1)
    expect(summarizeProxyBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 4,
      warned: 0,
      failed: 1,
      cancelled: 0,
    })
  })
})
