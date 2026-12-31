import type { ProxyAnthropicProbe, VmProxySnap } from '@/types/panel-vm'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import {
  ANTHROPIC_LATENCY_WARN_MS,
  ANTHROPIC_PROBE_CODES,
  anthropicBadgeView,
  anthropicFailureText,
} from './proxy-anthropic'
import {
  copyableProxies,
  copyProxyAddresses,
  MAX_BATCH_COPY,
  orderedSelectedProxies,
} from './proxy-batch-copy'
import {
  canUseProxyBatch,
  isProxyFailedOrDead,
  isProxyIdleExternal,
  matchesProxyBatchConfirmPhrase,
  partitionProxyBatchTargets,
  proxyBatchConfirmPhrase,
  proxyBatchKeepSelectedHint,
  proxyBatchPermissions,
  quickSelectProxyIds,
  runProxyBatchOperation,
  summarizeProxyBatchImpact,
  summarizeProxyBatchOutcomes,
  toggleProxyRangeSelection,
  type ProxyBatchExecutor,
} from './proxy-batch-model'

vi.mock('@/lib/api', () => ({ api: vi.fn() }))
const writeText = vi.fn()
const copyFixtures = [
  { id: 'px-local' },
  { id: 'proxy/a' },
  { id: 'proxy-b', enabled: false },
]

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

function anth(
  overrides: Partial<ProxyAnthropicProbe> = {}
): ProxyAnthropicProbe {
  return {
    ok: true,
    latency_ms: 420,
    code: null,
    error: null,
    mode: 'proxy',
    checked_at: '2026-12-03T10:00:00.000Z',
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

  it('excludes Gemini-capable rows when idle status cannot be verified', () => {
    const rows = [
      px({ id: 'socks', kind: 'socks5' }),
      px({ id: 'http', kind: 'http' }),
      px({ id: 'v6', address_family: 6 }),
      px({ id: 'bound', address_family: 6, bound_vm_ids: ['vm'] }),
    ]
    expect(quickSelectProxyIds(rows, 'idle', null)).toEqual(['v6'])
    expect(quickSelectProxyIds(rows, 'idle')).toEqual(['socks', 'http', 'v6'])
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
      accounts: ['Claude · vm-1', 'Claude · vm-2', 'Claude · vm-3'],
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
      anthropic: vi.fn(async () => ({ anthropic: anth() })),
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

describe('partitionProxyBatchTargets · anthropic', () => {
  const plain = px({ id: 'px-plain' })
  const v6 = px({ id: 'px-v6', blocked_reason: 'ipv6_disabled' })
  const controlLocal = px({
    id: 'px-local',
    kind: 'local',
    scheme: 'local',
    node_id: null,
  })
  const nodeLocal = px({
    id: 'px-local-n1',
    kind: 'local',
    scheme: 'local',
    node_id: 'n1',
  })

  it('skips only the policy-blocked row, with the same reason probe/geo give', () => {
    const part = partitionProxyBatchTargets('anthropic', [plain, v6])
    expect(part.eligible.map((p) => p.id)).toEqual(['px-plain'])
    expect(part.skipped).toEqual([{ proxy: v6, reason: 'IPv6 出口已关闭' }])
  })

  it('checks node-local rows like any other proxy; only the policy-blocked row is skipped', () => {
    const part = partitionProxyBatchTargets('anthropic', [
      plain,
      controlLocal,
      nodeLocal,
      v6,
    ])
    expect(part.eligible.map((p) => p.id)).toEqual([
      'px-plain',
      'px-local',
      'px-local-n1',
    ])
    expect(part.skipped.map((s) => s.proxy.id)).toEqual(['px-v6'])
    expect(part.skipped[0].reason).toBe('IPv6 出口已关闭')
  })

  it('keeps disabled proxies eligible (the check is informational only)', () => {
    const off = px({ id: 'px-off', enabled: false, status: 'dead' })
    expect(
      partitionProxyBatchTargets('anthropic', [off]).eligible.map((p) => p.id)
    ).toEqual(['px-off'])
  })

  it('skips rows without an id', () => {
    const part = partitionProxyBatchTargets('anthropic', [
      { host: '9.9.9.9' } as VmProxySnap,
    ])
    expect(part.eligible).toEqual([])
    expect(part.skipped[0].reason).toBe('缺少代理 ID')
  })

  it('does not widen the admin-only permission shape', () => {
    expect(Object.keys(proxyBatchPermissions('admin')).sort()).toEqual([
      'delete',
      'geo',
      'probe',
      'toggle',
    ])
  })
})

describe('runProxyBatchOperation · anthropic', () => {
  function makeExecutor(
    overrides?: Partial<ProxyBatchExecutor>
  ): ProxyBatchExecutor {
    return {
      probe: vi.fn(async () => ({ probe: { ok: true } })),
      anthropic: vi.fn(async () => ({ anthropic: anth() })),
      geo: vi.fn(async () => ({})),
      setEnabled: vi.fn(async () => ({})),
      remove: vi.fn(async () => ({})),
      ...overrides,
    }
  }

  it('calls executor.anthropic once per target and never the SOCKS probe', async () => {
    const executor = makeExecutor()
    const res = await runProxyBatchOperation({
      action: 'anthropic',
      targets: [px({ id: 'px-1' }), px({ id: 'px-2' })],
      executor,
    })
    expect(executor.anthropic).toHaveBeenCalledTimes(2)
    expect(executor.probe).not.toHaveBeenCalled()
    expect(summarizeProxyBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 2,
      warned: 0,
      failed: 0,
      cancelled: 0,
    })
  })

  it('records HTTP 200 with anthropic.ok === false as failed, using the Chinese reason', async () => {
    const executor = makeExecutor({
      anthropic: vi.fn(async (p) =>
        p.id === 'px-bad'
          ? {
              anthropic: anth({
                ok: false,
                latency_ms: null,
                code: 'tls_cert_invalid',
                error: 'SELF_SIGNED_CERT_IN_CHAIN',
              }),
            }
          : { anthropic: anth() }
      ),
    })
    const res = await runProxyBatchOperation({
      action: 'anthropic',
      targets: [px({ id: 'px-ok' }), px({ id: 'px-bad', label: 'HK-02' })],
      executor,
    })
    expect(summarizeProxyBatchOutcomes(res.outcomes)).toEqual({
      succeeded: 1,
      warned: 0,
      failed: 1,
      cancelled: 0,
    })
    const bad = res.outcomes.find((o) => o.id === 'px-bad')
    expect(bad?.status).toBe('failed')
    expect(bad?.error).toContain('证书')
    expect(bad?.error).toContain('SELF_SIGNED_CERT_IN_CHAIN')
    expect(bad?.error).not.toContain('tls_cert_invalid')
  })

  it('treats a 200 that carries no anthropic result as failed, not as success', async () => {
    const executor = makeExecutor({ anthropic: vi.fn(async () => ({})) })
    const res = await runProxyBatchOperation({
      action: 'anthropic',
      targets: [px({ id: 'px-1' })],
      executor,
    })
    expect(res.outcomes[0]).toMatchObject({
      status: 'failed',
      error: '未返回检测结果',
    })
  })

  it('records thrown errors (409 / 404) as failed with the message', async () => {
    const executor = makeExecutor({
      anthropic: vi.fn(async () => {
        throw new Error('ipv6_disabled')
      }),
    })
    const res = await runProxyBatchOperation({
      action: 'anthropic',
      targets: [px({ id: 'px-1' })],
      executor,
    })
    expect(res.outcomes[0]).toMatchObject({
      status: 'failed',
      error: 'ipv6_disabled',
    })
  })

  it('runs with bounded concurrency up to 3 and honors a mid-flight stop', async () => {
    let active = 0
    let maxActive = 0
    let stop = false
    const executor = makeExecutor({
      anthropic: vi.fn(async (p) => {
        active += 1
        maxActive = Math.max(maxActive, active)
        await new Promise((r) => setTimeout(r, 15))
        active -= 1
        if (p.id === 'px-6') stop = true
        return { anthropic: anth() }
      }),
    })
    const res = await runProxyBatchOperation({
      action: 'anthropic',
      targets: Array.from({ length: 9 }, (_, i) => px({ id: `px-${i + 1}` })),
      shouldStop: () => stop,
      executor,
    })
    expect(maxActive).toBe(3)
    const counts = summarizeProxyBatchOutcomes(res.outcomes)
    expect(counts.cancelled).toBeGreaterThan(0)
    expect(counts.succeeded + counts.cancelled).toBe(9)
  })
})

describe('anthropic failure text and keep-selected hint', () => {
  it('maps every contract code to Chinese without leaking the raw code', () => {
    for (const code of ANTHROPIC_PROBE_CODES) {
      const text = anthropicFailureText(
        anth({ ok: false, latency_ms: null, code })
      )
      expect(text).toMatch(/[\u4e00-\u9fa5]/)
      expect(text).not.toContain(code)
      // 每个已登记的码都要有自己的文案，不能悄悄落到通用兜底。
      expect(text).not.toBe('检测失败')
    }
  })

  it('knows node_egress_unavailable and describes the node forwarder, not an unsupported row', () => {
    expect(ANTHROPIC_PROBE_CODES).toContain('node_egress_unavailable')
    const text = anthropicFailureText(
      anth({ ok: false, latency_ms: null, code: 'node_egress_unavailable' })
    )
    expect(text).toContain('节点出口转发')
    for (const code of ANTHROPIC_PROBE_CODES) {
      expect(
        anthropicFailureText(anth({ ok: false, latency_ms: null, code }))
      ).not.toContain('暂不支持')
    }
  })

  it('falls back to the server error text, then to a generic message, for unknown codes', () => {
    expect(
      anthropicFailureText(
        anth({ ok: false, code: 'brand_new_code', error: 'boom' })
      )
    ).toContain('boom')
    expect(
      anthropicFailureText(anth({ ok: false, code: null, error: null }))
    ).toBe('检测失败')
  })

  it('adds the server detail only when it says more than the code', () => {
    const withDetail = anthropicFailureText(
      anth({
        ok: false,
        code: 'target_unreachable',
        error: 'connection refused',
      })
    )
    expect(withDetail).toContain('connection refused')
    const sameAsCode = anthropicFailureText(
      anth({ ok: false, code: 'timeout', error: 'timeout' })
    )
    expect(sameAsCode).not.toContain('timeout')
  })

  it('does not blame a proxy when the control plane dialled out directly', () => {
    // The control-plane row has no proxy: "代理无法连到 / 连接代理超时" would name the wrong party.
    for (const code of ['target_unreachable', 'timeout'] as const) {
      const text = anthropicFailureText(
        anth({ ok: false, latency_ms: null, code, mode: 'direct' })
      )
      expect(text).toContain('api.anthropic.com')
      expect(text).not.toContain('代理')
    }
    // Through a proxy the same codes still name the proxy.
    expect(
      anthropicFailureText(
        anth({ ok: false, latency_ms: null, code: 'timeout', mode: 'proxy' })
      )
    ).toContain('代理')
  })

  it('never suggests disabling or deleting after a failed Anthropic check', () => {
    expect(proxyBatchKeepSelectedHint('probe')).toContain('禁用或删除')
    const hint = proxyBatchKeepSelectedHint('anthropic')
    expect(hint).not.toMatch(/禁用|删除/)
    expect(hint).toContain('不影响')
  })
})

describe('anthropicBadgeView', () => {
  const base = px({ id: 'px-1' })

  it('shows an untested badge when there is no result', () => {
    for (const anthropic of [undefined, null]) {
      const v = anthropicBadgeView({ ...base, anthropic })
      expect(v).toMatchObject({ kind: 'idle', text: '—', slow: false })
      expect(v.title).toContain('尚未检测')
    }
  })

  it('uses its own warn threshold of 1000ms, strictly greater-than', () => {
    expect(ANTHROPIC_LATENCY_WARN_MS).toBe(1000)
    const view = (latency_ms: number) =>
      anthropicBadgeView({ ...base, anthropic: anth({ latency_ms }) })
    // 300 是「到代理一次握手」的阈值；这条检测至少 3–4 个往返，490ms 是常态，不能标慢。
    for (const ms of [120, 300, 301, 490, 999, 1000]) {
      const v = view(ms)
      expect(v).toMatchObject({ kind: 'ok', text: `${ms}ms`, slow: false })
      expect(v.aria).not.toContain('偏慢')
      expect(v.title).not.toContain('偏慢')
    }
    const slow = view(1001)
    expect(slow).toMatchObject({ kind: 'ok', text: '1001ms', slow: true })
    expect(slow.aria).toContain('高于 1000 毫秒')
    expect(slow.aria).toContain('偏慢')
    expect(slow.title).toContain('偏慢')
    expect(slow.title).toContain('1000')
  })

  it('states the mode for direct checks and shows failures with reason and code', () => {
    const direct = anthropicBadgeView({
      ...base,
      anthropic: anth({ mode: 'direct' }),
    })
    expect(direct.title).toContain('直连')
    expect(direct.aria).toContain('直连')
    const proxied = anthropicBadgeView({ ...base, anthropic: anth() })
    expect(proxied.title).not.toContain('直连')

    const failed = anthropicBadgeView({
      ...base,
      anthropic: anth({
        ok: false,
        latency_ms: null,
        code: 'proxy_auth_failed',
      }),
    })
    expect(failed).toMatchObject({ kind: 'failed', text: '失败' })
    expect(failed.title).toContain('账密')
    expect(failed.title).toContain('proxy_auth_failed')
    expect(failed.aria).toContain('账密')
  })

  it('marks only policy-blocked rows unsupported, even when a stale result exists', () => {
    const blocked = anthropicBadgeView({
      ...base,
      blocked_reason: 'ipv6_disabled',
      anthropic: anth(),
    })
    expect(blocked.kind).toBe('unsupported')
    expect(blocked.title).toContain('IPv6')
  })

  it('shows node-local rows like any other proxy, with no "not supported" wording', () => {
    const node = {
      ...base,
      id: 'px-local-n1',
      kind: 'local',
      scheme: 'local',
      node_id: 'n1',
    }
    const idle = anthropicBadgeView({ ...node, anthropic: null })
    expect(idle.kind).toBe('idle')
    const ok = anthropicBadgeView({ ...node, anthropic: anth() })
    expect(ok).toMatchObject({ kind: 'ok', text: '420ms' })
    const failed = anthropicBadgeView({
      ...node,
      anthropic: anth({
        ok: false,
        latency_ms: null,
        code: 'node_egress_unavailable',
      }),
    })
    expect(failed.kind).toBe('failed')
    expect(failed.title).toContain('节点出口转发')
    for (const v of [idle, ok, failed]) {
      expect(v.title).not.toContain('暂不支持')
      expect(v.aria).not.toContain('暂不支持')
    }
  })
})

describe('batch proxy address copy', () => {
  beforeEach(() => {
    vi.resetAllMocks()
    vi.stubGlobal('navigator', { clipboard: { writeText } })
  })
  it('skips local and missing IDs, preserving external proxy order', () => {
    expect(
      copyableProxies([...copyFixtures, {}, { id: 'px-local-node' }])
    ).toEqual(copyFixtures.slice(1))
  })
  it('reveals even disabled proxies and writes importable URI lines once', async () => {
    vi.mocked(api)
      .mockResolvedValueOnce({ uri: 'socks5://demo:p%40ss@192.0.2.1:1080' })
      .mockResolvedValueOnce({ uri: 'http://[2001:db8::1]:8080' })
    await expect(copyProxyAddresses(copyFixtures)).resolves.toBe(2)
    expect(api).toHaveBeenNthCalledWith(
      1,
      '/api/panel/proxies/proxy%2Fa/reveal',
      { method: 'POST' }
    )
    expect(writeText).toHaveBeenCalledExactlyOnceWith(
      'socks5://demo:p%40ss@192.0.2.1:1080\nhttp://[2001:db8::1]:8080'
    )
  })
  it('does not replace the clipboard with a partial export on a request failure', async () => {
    vi.mocked(api)
      .mockResolvedValueOnce({ uri: 'socks5://192.0.2.1:1080' })
      .mockRejectedValueOnce(new Error('Forbidden'))
    await expect(copyProxyAddresses(copyFixtures)).rejects.toThrow('Forbidden')
    expect(writeText).not.toHaveBeenCalled()
  })
  it('rejects empty selection and empty URI without writing', async () => {
    await expect(copyProxyAddresses([{ id: 'px-local' }])).rejects.toThrow(
      '请先选择外部代理'
    )
    expect(api).not.toHaveBeenCalled()
    vi.mocked(api).mockResolvedValue({ uri: '' })
    await expect(copyProxyAddresses(copyFixtures)).rejects.toThrow(
      '未取到完整地址'
    )
    expect(writeText).not.toHaveBeenCalled()
    vi.mocked(api).mockResolvedValue({ uri: '   ' })
    await expect(copyProxyAddresses(copyFixtures)).rejects.toThrow(
      '未取到完整地址'
    )
    expect(writeText).not.toHaveBeenCalled()
  })
  it('refuses more than the per-request budget before issuing any reveal call', async () => {
    const many = Array.from({ length: MAX_BATCH_COPY + 1 }, (_, i) => ({
      id: `proxy-${i}`,
    }))
    await expect(copyProxyAddresses(many)).rejects.toThrow('一次最多复制')
    expect(api).not.toHaveBeenCalled()
    expect(writeText).not.toHaveBeenCalled()
  })
  it('allows exactly the per-request budget', async () => {
    const exact = Array.from({ length: MAX_BATCH_COPY }, (_, i) => ({
      id: `proxy-${i}`,
    }))
    vi.mocked(api).mockResolvedValue({ uri: 'socks5://192.0.2.1:1080' })
    await expect(copyProxyAddresses(exact)).resolves.toBe(MAX_BATCH_COPY)
    expect(api).toHaveBeenCalledTimes(MAX_BATCH_COPY)
  })
  it('orders the selection by the visible list order and keeps hidden selected rows', () => {
    const sorted = [{ id: 'c' }, { id: 'a' }, { id: 'b' }, { id: 'd' }]
    expect(
      orderedSelectedProxies(sorted, new Set(['b', 'c', 'a'])).map((p) => p.id)
    ).toEqual(['c', 'a', 'b'])
    expect(orderedSelectedProxies(sorted, new Set(['zz']))).toEqual([])
  })
  it('reports clipboard permission failure', async () => {
    vi.mocked(api).mockResolvedValue({ uri: 'socks5://192.0.2.1:1080' })
    writeText.mockRejectedValue(new Error('NotAllowedError'))
    await expect(copyProxyAddresses(copyFixtures)).rejects.toThrow('剪贴板权限')
  })
})
