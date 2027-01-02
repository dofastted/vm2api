import { QueryClient } from '@tanstack/react-query'
import type { ProxyPoolPayload } from '@/types/panel-proxy'
import type { VmProxySnap } from '@/types/panel-vm'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { useAuthStore } from '@/stores/auth-store'
import { ApiError, api } from '@/lib/api'
import {
  currentBatchProxy,
  extractBatchProxyPool,
  PROXY_RANDOM,
  resolveBatchProxies,
  type BatchProxySnap,
} from './batch-proxy'
import {
  previewCodexAccounts,
  removeLeftovers,
  regenerateCodexLinks,
  resetCodexProxy,
  forgetUnknownCodexRow,
  retryRow,
  retryRowWithFile,
  setRowProxyChoice,
  startFileBatch,
  startOauthBatch,
  submitCallbacks,
  useCodexBatch,
  type CodexSource,
} from './codex-batch-store'

vi.hoisted(() =>
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
)
vi.mock('@/lib/api', async (original) => ({
  ...(await original<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))

type Item = { status: string; message?: string; email?: string }

function mkProxy(
  id: string,
  overrides: Partial<BatchProxySnap> = {}
): BatchProxySnap {
  return {
    id,
    host: `198.51.100.${id.replace(/\D/g, '') || '1'}`,
    port: 1080,
    scheme: 'socks5',
    kind: 'socks5',
    enabled: true,
    status: 'ok',
    bound_vm_ids: [],
    ...overrides,
  }
}

function fakePanel(initialProxies?: VmProxySnap[], poolBindLimit = 5) {
  const slots = new Map<string, string | null>()
  const slotProxy = new Map<string, string>()
  const calls: { path: string; method: string; body: never }[] = []
  const proxies: VmProxySnap[] = (
    initialProxies ?? [
      mkProxy('px-local', {
        host: 'local',
        port: 0,
        scheme: 'local',
        kind: 'local',
      }),
      mkProxy('px-1', { label: '东京-1', bind_limit: poolBindLimit }),
      mkProxy('px-2', { label: '新加坡-2', bind_limit: poolBindLimit }),
    ]
  ).map((p) => ({ ...p, bound_vm_ids: [...(p.bound_vm_ids ?? [])] }))
  const state = {
    created: 0,
    allocated: '',
    reboundAfterWrite: '',
    badImport: '',
    badStart: '',
    degradedPoolIds: [] as string[],
  }
  const write = (id: string, who: string) => {
    if (who === state.badImport) throw new ApiError('换票失败', 502, 'x')
    if ([...slots].some(([vm, held]) => vm !== id && held === who)) {
      throw new ApiError(`账号已在槽位`, 409, 'account_exists')
    }
    slots.set(id, who)
    if (state.reboundAfterWrite) slotProxy.set(id, state.reboundAfterWrite)
    return { vm: { email: `${who}@x.io` } }
  }
  vi.mocked(api).mockImplementation(async (path, opts = {}) => {
    const method = opts.method ?? 'GET'
    const body = opts.body ? JSON.parse(String(opts.body)) : undefined
    calls.push({ path, method, body: body as never })
    const id = path.split('/')[4]?.split('?')[0] ?? ''
    if (path === '/api/panel/proxies') {
      const payload: ProxyPoolPayload = {
        proxies: proxies.map((p) => ({
          ...p,
          bound_vm_ids: [...(p.bound_vm_ids ?? [])],
          bound_count: p.bound_vm_ids?.length ?? 0,
        })),
        config: {
          bind_limit: poolBindLimit,
          degraded_pool_ids: state.degradedPoolIds,
        },
        totals: { bind_limit: poolBindLimit },
      }
      return payload
    }
    if (path.endsWith('/batch/preview')) {
      const items = (body.files as CodexSource[]).flatMap(
        ({ text }, source): (Item & { source: number; pointer: string })[] => {
          const trimmed = text.trim()
          try {
            const parsed = JSON.parse(trimmed)
            const list = Array.isArray(parsed.accounts)
              ? (parsed.accounts as { who: string }[]).map((a, i) => ({
                  a,
                  pointer: `/accounts/${i}`,
                }))
              : [{ a: parsed as { who: string }, pointer: '' }]
            return list.map(({ a, pointer }) => ({
              source,
              pointer,
              email: `${a.who}@x.io`,
              ...([...slots.values()].includes(a.who)
                ? { status: 'exists', message: '账号已在槽位 vm-1' }
                : { status: 'ready' }),
            }))
          } catch {
            const lines = trimmed.split('\n').filter(Boolean)
            if (lines.length >= 2) {
              try {
                return lines.map((line, i) => {
                  const a = JSON.parse(line) as { who: string }
                  return {
                    source,
                    pointer: `/__ndjson/${i}`,
                    email: `${a.who}@x.io`,
                    status: 'ready',
                  }
                })
              } catch {
                // ignore
              }
            }
            const message = '不是合法 JSON'
            return [{ source, pointer: '', status: 'invalid', message }]
          }
        }
      )
      return { items }
    }
    if (path.endsWith('/create-options')) return {}
    if (path.endsWith('/vms/create')) {
      const pid = body.proxy_id as string | undefined
      if (!pid) {
        throw new ApiError('没有可用代理，未创建槽位', 409, 'proxy_required')
      }
      const row = proxies.find((p) => p.id === pid)
      if (!row || row.enabled === false || row.status === 'dead') {
        throw new ApiError('所选出口已失效或已禁用', 409, 'proxy_unavailable')
      }
      if (row.status === 'fail') {
        throw new ApiError('所选代理探测失败', 409, 'proxy_unavailable')
      }
      const used = row.bound_vm_ids?.length ?? 0
      const cap = row.bind_limit ?? poolBindLimit
      if (used >= cap) {
        throw new ApiError(
          `所选代理已达绑定上限（${used}/${cap}）`,
          409,
          'proxy_bind_limit'
        )
      }
      state.created += 1
      const vm = `vm-${state.created}`
      slots.set(vm, null)
      slotProxy.set(vm, state.allocated || pid)
      row.bound_vm_ids = [...(row.bound_vm_ids ?? []), vm]
      return {
        vm: { id: vm },
        allocated_proxy: {
          id: slotProxy.get(vm),
          label: '服务端出口',
          host: row.host,
          port: row.port,
        },
      }
    }
    if (path.endsWith('/vms/import')) {
      return write(body.vm_id, body.auth_json.who)
    }
    if (path.endsWith('/generate-auth-url')) {
      return {
        proxy_id: slotProxy.get(id),
        auth_url: `https://login/${id}`,
        session_id: `session-${id}`,
        state: `state-${id}`,
        expires_at: Date.now() + 60_000,
      }
    }
    if (path.endsWith('/exchange-code')) {
      const params = new URL(body.code).searchParams
      expect(params.get('state')).toBe(`state-${id}`)
      return write(id, params.get('code') ?? '')
    }
    if (path.endsWith('/start')) {
      if (slots.get(id) === state.badStart) {
        return {
          boot: { rust_ok: false, rust: { error: 'kernel boot failed' } },
        }
      }
      return {
        boot: { rust_ok: true },
        allocated_proxy: { id: slotProxy.get(id) },
      }
    }
    if (path.endsWith('/openai-quota/refresh')) return {}
    if (method === 'DELETE') {
      slots.delete(id)
      const pid = slotProxy.get(id)
      if (pid) {
        const row = proxies.find((p) => p.id === pid)
        if (row) {
          row.bound_vm_ids = (row.bound_vm_ids ?? []).filter((v) => v !== id)
        }
      }
      return
    }
    const held = slots.get(id)
    if (held === 'siwc') return { vm: { has_token: false, siwc: {} } }
    return {
      vm: {
        id,
        has_token: Boolean(held),
        proxy_id: slotProxy.get(id),
        proxy: { id: slotProxy.get(id), label: '服务端出口' },
      },
    }
  })
  return { slots, slotProxy, proxies, calls, state }
}

const file = (name: string, ...who: string[]): CodexSource => ({
  name,
  text: JSON.stringify({
    accounts: who.map((w) => ({ who: w, token: `rt-secret-${w}` })),
  }),
})

const rows = () => useCodexBatch.getState().rows
const settled = () =>
  vi.waitFor(() =>
    expect(rows().filter((row) => row.status === 'running')).toEqual([])
  )
const callback = (vm: string, who: string) =>
  `http://localhost:1455/auth/callback?code=${who}&state=state-${vm}`

describe('批量代理选择与随机分散', () => {
  it('按面板给的 Codex 名额分配，指定代理被拒后不换成其他代理', () => {
    const allowed = { selectable: true, reason: null }
    const shared = {
      ...mkProxy('last'),
      seats: {
        claude_codex: { used: 4, limit: 5 },
        gemini: { used: 0, limit: 5 },
      },
      eligibility: { claude: allowed, codex: allowed, gemini: allowed },
    }
    const blocked = {
      ...shared,
      id: 'blocked',
      eligibility: {
        ...shared.eligibility,
        codex: { selectable: false, reason: '代理探测失败' },
      },
    }
    const pool = extractBatchProxyPool({ proxies: [blocked, shared] })
    const result = resolveBatchProxies(
      [
        { key: 'manual', choice: 'blocked' },
        { key: 'first', choice: PROXY_RANDOM },
        { key: 'second', choice: PROXY_RANDOM },
      ],
      pool,
      { rng: () => 0 }
    )
    expect(result.get('manual')).toMatchObject({
      proxyId: null,
      error: '代理探测失败',
    })
    expect(result.get('first')?.proxyId).toBe('last')
    expect(result.get('second')?.proxyId).toBeNull()
  })
  it('显示服务端绑定，换绑和解绑都不回显旧代理', () => {
    const row = { vmId: 'vm-a', proxyId: 'px-old', proxyLabel: '旧线路' }
    const pool = extractBatchProxyPool({
      proxies: [mkProxy('px-new', { label: '新线路', bound_vm_ids: ['vm-a'] })],
    })
    expect(currentBatchProxy(row, pool)).toContain('新线路')
    expect(currentBatchProxy(row, pool)).toContain('不一致')
    pool.proxies[0].bound_vm_ids = []
    expect(currentBatchProxy(row, pool)).toBe('未绑定代理')
  })
  it('随机只选可用、对 Codex 开放、非本地、有空位的代理并尽量分散', () => {
    const pool = extractBatchProxyPool({
      proxies: [
        mkProxy('px-local', {
          host: 'local',
          port: 0,
          scheme: 'local',
          kind: 'local',
        }),
        mkProxy('px-ok-1', { label: 'US-1', bound_vm_ids: [] }),
        mkProxy('px-ok-2', { label: 'JP-2', bound_vm_ids: [] }),
        mkProxy('px-fail', { status: 'fail' }),
        mkProxy('px-dead', { status: 'dead' }),
        mkProxy('px-off', { enabled: false }),
        mkProxy('px-full', { bound_vm_ids: ['v1', 'v2'], bind_limit: 2 }),
        mkProxy('px-deg', { label: '降级专属' }),
        mkProxy('px-tenant', { owner_user_id: 'user-1' }),
      ],
      config: { bind_limit: 2, degraded_pool_ids: ['px-deg'] },
    })
    const res = resolveBatchProxies(
      [
        { key: 'a', choice: PROXY_RANDOM },
        { key: 'b', choice: PROXY_RANDOM },
        { key: 'c', choice: PROXY_RANDOM },
        { key: 'd', choice: PROXY_RANDOM },
        { key: 'e', choice: PROXY_RANDOM },
      ],
      pool,
      { rng: () => 0 }
    )
    const picked = ['a', 'b', 'c', 'd'].map((k) => res.get(k)?.proxyId)
    expect(picked.filter((id) => id === 'px-ok-1')).toHaveLength(2)
    expect(picked.filter((id) => id === 'px-ok-2')).toHaveLength(2)
    expect(res.get('e')?.proxyId).toBeNull()
    expect(res.get('e')?.error).toContain('不会自动直连')
  })

  it('仅有本地代理时随机不会悄悄直连', () => {
    const pool = extractBatchProxyPool({
      proxies: [
        mkProxy('px-local', {
          host: 'local',
          port: 0,
          scheme: 'local',
          kind: 'local',
        }),
      ],
      config: { bind_limit: 5 },
    })
    const res = resolveBatchProxies([{ key: 'a', choice: PROXY_RANDOM }], pool)
    expect(res.get('a')?.proxyId).toBeNull()
    expect(res.get('a')?.error).toContain('不会自动直连')
  })
})

describe('Codex 批量上号', () => {
  let client: QueryClient
  beforeEach(() => {
    client = new QueryClient()
    useCodexBatch.setState({ rows: [] })
  })

  it('建槽分配了别的代理时停下，文件和授权都不继续', async () => {
    const panel = fakePanel()
    panel.state.allocated = 'px-2'
    await startOauthBatch(client, ['px-1'])
    await startFileBatch(client, await previewCodexAccounts([file('a', 'a')]), {
      '0:/accounts/0': 'px-1',
    })
    await settled()
    expect(rows().map((r) => r.status)).toEqual(['failed', 'failed'])
    expect(rows().every((r) => r.message.includes('代理'))).toBe(true)
    expect(
      panel.calls.filter((c) =>
        /generate-auth-url|vms\/import|\/start$/.test(c.path)
      )
    ).toHaveLength(0)
  })

  it('等待中换绑不换票，失败后清理空槽改选新代理，只用新链接上线', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, ['px-1'])
    await settled()
    const original = rows()[0]
    panel.slotProxy.set(original.vmId!, 'px-2')
    submitCallbacks(client, callback(original.vmId!, 'a'))
    await settled()
    expect(rows()[0]).toMatchObject({ status: 'failed', link: undefined })
    expect(rows()[0].message).toContain('重新生成')
    expect(panel.calls.some((c) => c.path.endsWith('/exchange-code'))).toBe(
      false
    )
    await retryRow(client, rows()[0])
    expect(rows()[0].status).toBe('failed')
    await removeLeftovers(client)
    setRowProxyChoice(original.key, 'px-2')
    await retryRow(client, rows()[0])
    expect(rows()[0]).toMatchObject({ status: 'waiting', proxyId: 'px-2' })
    expect(rows()[0].vmId).not.toBe(original.vmId)
    submitCallbacks(client, callback(rows()[0].vmId!, 'a'))
    await settled()
    expect(rows()[0].status).toBe('done')
    expect(panel.slotProxy.get(rows()[0].vmId!)).toBe('px-2')
  })

  it('全部重发仅核对无可用地址的待登录行，单行换绑不影响其他行', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, ['px-1', 'px-1', 'px-1', 'px-1', 'px-1'])
    await settled()
    const [kept, expired, missing, rebound, failed] = rows()
    useCodexBatch.setState({
      rows: [
        kept,
        { ...expired, link: { ...expired.link!, expiresAt: Date.now() - 1 } },
        { ...missing, link: undefined },
        { ...rebound, link: undefined },
        { ...failed, status: 'failed', link: undefined },
      ],
    })
    panel.slotProxy.set(rebound.vmId!, 'px-2')
    expect(
      submitCallbacks(client, callback(expired.vmId!, 'late'))
    ).toHaveLength(1)
    await Promise.all([
      regenerateCodexLinks(client),
      regenerateCodexLinks(client),
    ])
    expect(
      panel.calls.filter((c) => c.path.endsWith('/generate-auth-url'))
    ).toHaveLength(7)
    expect(panel.calls.some((c) => c.path.endsWith('/exchange-code'))).toBe(
      false
    )
    expect(rows().map((r) => r.status)).toEqual([
      'waiting',
      'waiting',
      'waiting',
      'failed',
      'failed',
    ])
    expect(rows()[0].link).toEqual(kept.link)
    expect(panel.state.created).toBe(5)
  })

  it('单行换代理只清理指定空槽，凭据和其他链接保持，未知结果仅移除记录', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, ['px-1', 'px-1', 'px-1'])
    await settled()
    const [first, protectedRow, kept] = rows()
    panel.slots.set(protectedRow.vmId!, 'existing')
    useCodexBatch.setState({
      rows: [
        { ...first, status: 'failed' },
        { ...protectedRow, status: 'failed' },
        kept,
        {
          ...kept,
          key: 'unknown',
          vmId: undefined,
          status: 'failed',
          recovery: 'unknown',
        },
      ],
    })
    await resetCodexProxy(client, first.key)
    await resetCodexProxy(client, protectedRow.key)
    forgetUnknownCodexRow('unknown')
    forgetUnknownCodexRow(kept.key)
    expect(rows()).toHaveLength(3)
    expect(rows()[2]).toEqual(kept)
    expect(rows()[1].credentialed).toBe(true)
    expect(
      panel.calls.filter((c) => c.method === 'DELETE').map((c) => c.path)
    ).toEqual([`/api/panel/vms/${first.vmId}`])
    expect(rows()[0].vmId).toBeUndefined()
    setRowProxyChoice(first.key, 'px-2')
    await retryRow(client, rows()[0])
    expect(rows()[0].proxyId).toBe('px-2')
    expect(rows()[2]).toEqual(kept)
  })

  it('换票后换绑不启动，恢复原代理后只开机', async () => {
    const panel = fakePanel()
    panel.state.reboundAfterWrite = 'px-2'
    await startOauthBatch(client, ['px-1'])
    await settled()
    submitCallbacks(client, callback(rows()[0].vmId!, 'a'))
    await settled()
    expect(rows()[0]).toMatchObject({ status: 'failed', credentialed: true })
    expect(panel.calls.some((c) => c.path.endsWith('/start'))).toBe(false)
    panel.slotProxy.set(rows()[0].vmId!, 'px-1')
    await retryRow(client, rows()[0])
    expect(rows()[0].status).toBe('done')
    expect(
      panel.calls.filter((c) => c.path.endsWith('/exchange-code'))
    ).toHaveLength(1)
    expect(
      panel.calls.find((c) => c.path.endsWith('/start'))?.body
    ).toMatchObject({ expected_proxy_id: 'px-1' })
  })

  it('刷新恢复逐项选择的出口，只拦住绑定不一致的账号', async () => {
    const saved = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: (key: string) => saved.get(key) ?? null,
      setItem: (key: string, value: string) => saved.set(key, value),
      removeItem: (key: string) => saved.delete(key),
    })
    useAuthStore.setState({ token: 'sample', user: 'operator' })
    const panel = fakePanel()
    await startOauthBatch(client, ['px-2', 'px-1'])
    await settled()
    const expected = rows().map(({ vmId, proxyId }) => ({ vmId, proxyId }))
    expect(expected.map((r) => r.proxyId)).toEqual(['px-2', 'px-1'])
    for (const row of expected)
      expect(panel.slotProxy.get(row.vmId!)).toBe(row.proxyId)
    vi.resetModules()
    const auth = await import('@/stores/auth-store')
    auth.useAuthStore.setState({ token: 'sample', user: 'operator' })
    const restored = await import('./codex-batch-store')
    panel.slotProxy.set(expected[1].vmId!, 'px-2')
    const before = panel.calls.length
    await restored.reconcileCodexBatch()
    expect(restored.useCodexBatch.getState().rows).toMatchObject([
      { ...expected[0], status: 'waiting' },
      {
        ...expected[1],
        status: 'failed',
        message: expect.stringContaining('代理不一致'),
      },
    ])
    expect(
      panel.calls
        .slice(before)
        .some((c) =>
          /generate-auth-url|exchange|vms\/import|\/start$/.test(c.path)
        )
    ).toBe(false)
    auth.useAuthStore.setState({ token: '', user: '' })
    useAuthStore.setState({ token: '', user: '' })
    vi.unstubAllGlobals()
  })

  it('刷新后随机行仍能按原代理提交，不持久化文件或回调，退出即清空', async () => {
    vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
    const saved = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: (k: string) => saved.get(k) ?? null,
      setItem: (k: string, v: string) => saved.set(k, v),
      removeItem: (k: string) => saved.delete(k),
    })
    useAuthStore.setState({ token: 'panel-test', user: 'operator' })
    const panel = fakePanel()
    panel.state.badImport = 'b'
    await startOauthBatch(client, [PROXY_RANDOM])
    await startFileBatch(
      client,
      await previewCodexAccounts([file('b', 'b')]),
      {}
    )
    await settled()
    const { vmId, proxyId } = rows()[0]
    expect(rows()[0].proxyLabel).toContain('服务端出口')
    expect([...saved.values()].join('')).not.toMatch(
      /rt-secret|panel-test|auth_json|"url"|"code"|https:|@|\.json/
    )
    vi.resetModules()
    const auth = await import('@/stores/auth-store')
    auth.useAuthStore.setState({ token: 'panel-test', user: 'operator' })
    const refreshed = await import('./codex-batch-store')
    const { hasPendingBatches } = await import('../auth/pending-batches')
    expect(hasPendingBatches()).toBe(true)
    const created = panel.state.created
    expect(
      refreshed.submitCallbacks(client, callback(vmId!, 'before-check'))
    ).toHaveLength(1)
    await refreshed.reconcileCodexBatch()
    expect(refreshed.useCodexBatch.getState().rows).toHaveLength(2)
    const restored = () => refreshed.useCodexBatch.getState().rows[0]
    expect(restored()).toMatchObject({ vmId, proxyId, status: 'waiting' })
    expect(restored().link).toEqual({ ...rows()[0].link, url: '' })
    expect(restored().message).toContain('粘贴')
    const fileRow = refreshed.useCodexBatch.getState().rows[1]
    expect(fileRow.status).toBe('failed')
    expect(fileRow.auth).toBeUndefined()
    expect(fileRow.message).toContain('重新选择账号文件')
    const calls = panel.calls.length
    await refreshed.retryRow(client, fileRow)
    expect(panel.calls).toHaveLength(calls)
    expect(
      panel.calls.filter((c) => c.path.endsWith('/generate-auth-url'))
    ).toHaveLength(1)
    expect(panel.state.created).toBe(created)
    expect(
      refreshed.submitCallbacks(client, callback(vmId!, 'after-refresh'))
    ).toEqual([])
    await vi.waitFor(() => expect(restored().status).toBe('done'))
    expect(panel.slotProxy.get(vmId!)).toBe(proxyId)
    expect(hasPendingBatches()).toBe(false)
    refreshed.useCodexBatch.setState({ rows: [restored()] })
    expect(hasPendingBatches()).toBe(false)
    expect([...saved.values()].join('')).not.toContain('after-refresh')
    vi.resetModules()
    const completedAuth = await import('@/stores/auth-store')
    completedAuth.useAuthStore.setState({
      token: 'panel-test',
      user: 'operator',
    })
    expect((await import('../auth/pending-batches')).hasPendingBatches()).toBe(
      false
    )
    auth.useAuthStore.setState({ token: '', user: '' })
    expect(saved.size).toBe(0)
    useAuthStore.setState({ token: '', user: '' })
    vi.unstubAllGlobals()
  })

  it('本批语言与区域只随新建请求发送，失败重试不重复建槽', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, ['px-1'], {
      locale: 'ja_JP.UTF-8',
      region: 'ap-east',
    })
    await settled()
    expect(rows()[0].spec).toEqual({ locale: 'ja_JP.UTF-8', region: 'ap-east' })
    await retryRow(client, rows()[0])
    const requests = panel.calls.filter((c) => c.path.endsWith('/vms/create'))
    expect(requests).toHaveLength(1)
    expect(requests[0].body).toMatchObject({
      locale: 'ja_JP.UTF-8',
      region: 'ap-east',
      proxy_id: 'px-1',
    })
    expect(panel.calls.some((c) => c.path.includes('routing'))).toBe(false)
  })

  it('刷新先核对已上线、待开机、换绑和建槽结果不明的行，隔离用户', async () => {
    vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
    const saved = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: (k: string) => saved.get(k) ?? null,
      setItem: (k: string, v: string) => saved.set(k, v),
      removeItem: (k: string) => saved.delete(k),
    })
    useAuthStore.setState({ token: 'sample', user: 'operator' })
    const panel = fakePanel()
    await startOauthBatch(client, ['px-1', 'px-2', 'px-2'])
    await settled()
    const [first, second, third] = rows()
    useCodexBatch.setState({
      rows: [
        { ...first, status: 'done' },
        { ...second, status: 'running' },
        third,
        {
          ...third,
          key: 'new',
          status: 'running',
          vmId: undefined,
          message: '建槽',
          creating: true,
          link: undefined,
        },
      ],
    })
    vi.resetModules()
    const auth = await import('@/stores/auth-store')
    auth.useAuthStore.setState({ token: 'sample', user: 'operator' })
    const store = await import('./codex-batch-store')
    const { hasPendingBatches } = await import('../auth/pending-batches')
    expect(hasPendingBatches()).toBe(true)
    const requests: string[] = []
    vi.mocked(api).mockImplementation(async (path) => {
      requests.push(path)
      const id = path.split('/')[4].split('?')[0]
      return {
        vm: {
          id,
          proxy_id: id === third.vmId ? 'another' : panel.slotProxy.get(id),
          has_token: true,
          status: id === first.vmId ? 'running' : 'stopped',
        },
      }
    })
    await store.reconcileCodexBatch()
    const restored = store.useCodexBatch.getState().rows
    expect(restored.map((r) => r.status)).toEqual([
      'done',
      'failed',
      'failed',
      'failed',
    ])
    expect(restored[1].credentialed).toBe(true)
    expect(restored[2].message).toContain('代理不一致')
    await store.retryRow(client, restored[3])
    expect(requests).toHaveLength(3)
    expect(requests.every((path) => path.endsWith('?refresh=1'))).toBe(true)
    expect(hasPendingBatches()).toBe(false)
    vi.resetModules()
    const other = await import('@/stores/auth-store')
    other.useAuthStore.setState({ token: 'other', user: 'reader' })
    expect(
      (await import('./codex-batch-store')).useCodexBatch.getState().rows
    ).toEqual([])
    useAuthStore.setState({ token: '', user: '' })
    vi.unstubAllGlobals()
  })

  it('三个文件坏一个：两个上线并记录选中的随机代理，坏的写明原因并能换文件单独重试', async () => {
    const panel = fakePanel()
    const preview = await previewCodexAccounts([
      file('a.json', 'a'),
      { name: 'bad.json', text: '{' },
      file('c.json', 'c'),
    ])
    await startFileBatch(client, preview, {})
    await settled()
    expect(rows().map((row) => [row.label, row.status, row.message])).toEqual([
      ['a@x.io', 'done', '已上线'],
      ['bad.json', 'failed', '不是合法 JSON'],
      ['c@x.io', 'done', '已上线'],
    ])
    expect(new Set([rows()[0].proxyId, rows()[2].proxyId])).toEqual(
      new Set(['px-1', 'px-2'])
    )
    expect(rows()[0].proxyLabel).toBeTruthy()
    expect(panel.state.created).toBe(2)
    expect(JSON.stringify(rows())).not.toContain('rt-secret')

    await retryRowWithFile(client, rows()[1], file('b.json', 'b'))
    expect(rows()[1]).toMatchObject({ label: 'b@x.io', status: 'done' })
    expect([...panel.slots.values()].sort()).toEqual(['a', 'b', 'c'])
  })

  it('一个代理满额只影响选了它的账号，其他账号照常导入；失败行重试沿用同一代理，改选后用新代理', async () => {
    const panel = fakePanel(
      [
        mkProxy('px-full', {
          label: '满额线',
          bound_vm_ids: ['old-1'],
          bind_limit: 1,
        }),
        mkProxy('px-free', {
          label: '空闲线',
          bound_vm_ids: [],
          bind_limit: 5,
        }),
      ],
      5
    )
    const preview = await previewCodexAccounts([file('two.json', 'a', 'b')])
    await startFileBatch(client, preview, {
      '0:/accounts/0': 'px-full',
      '0:/accounts/1': 'px-free',
    })
    await settled()
    expect(rows()[0]).toMatchObject({
      label: 'a@x.io',
      status: 'failed',
      proxyId: 'px-full',
    })
    expect(rows()[0].vmId).toBeUndefined()
    expect(rows()[0].message).toContain('绑定上限')
    expect(rows()[1]).toMatchObject({
      label: 'b@x.io',
      status: 'done',
      proxyId: 'px-free',
    })

    await retryRow(client, rows()[0])
    expect(rows()[0]).toMatchObject({ status: 'failed', proxyId: 'px-full' })
    const createCalls = panel.calls.filter((c) =>
      c.path.endsWith('/vms/create')
    )
    expect(createCalls[createCalls.length - 1]?.body).toMatchObject({
      proxy_id: 'px-full',
      require_proxy: true,
      auto_allocate_proxy: false,
    })

    setRowProxyChoice(rows()[0].key, 'px-free')
    await retryRow(client, rows()[0])
    expect(rows()[0]).toMatchObject({
      status: 'done',
      proxyId: 'px-free',
      label: 'a@x.io',
    })
  })

  it('写入成功后开机失败，重试只开机不重复建槽、不重复消耗凭证', async () => {
    const panel = fakePanel()
    panel.state.badStart = 'b'
    const preview = await previewCodexAccounts([file('two.json', 'a', 'b')])
    await startFileBatch(client, preview, {})
    await settled()
    expect(rows().map((row) => row.status)).toEqual(['done', 'failed'])
    expect(rows()[1].credentialed).toBe(true)
    const { vmId } = rows()[1]
    const importsBefore = panel.calls.filter((c) =>
      c.path.endsWith('/vms/import')
    ).length
    panel.state.badStart = ''
    await retryRow(client, rows()[1])
    expect(rows()[1]).toMatchObject({ status: 'done', vmId })
    expect(panel.state.created).toBe(2)
    expect(
      panel.calls.filter((c) => c.path.endsWith('/vms/import')).length
    ).toBe(importsBefore)
  })

  it('支持粘贴多行 NDJSON 账号并逐个提取导入', async () => {
    const panel = fakePanel()
    const ndjson = [
      JSON.stringify({ who: 'nd1', token: 'rt-secret-nd1' }),
      JSON.stringify({ who: 'nd2', token: 'rt-secret-nd2' }),
    ].join('\n')
    const preview = await previewCodexAccounts([
      { name: '粘贴内容', text: ndjson },
    ])
    await startFileBatch(client, preview, {})
    await settled()
    expect(rows().map((r) => [r.label, r.status])).toEqual([
      ['nd1@x.io', 'done'],
      ['nd2@x.io', 'done'],
    ])
    expect(panel.state.created).toBe(2)
  })

  it('没有可用外部代理时随机导入报错且不建槽、不悄悄直连', async () => {
    const panel = fakePanel([
      mkProxy('px-local', {
        host: 'local',
        port: 0,
        scheme: 'local',
        kind: 'local',
      }),
    ])
    await startOauthBatch(client, [PROXY_RANDOM, PROXY_RANDOM])
    await settled()
    expect(panel.state.created).toBe(0)
    expect(rows().every((r) => r.status === 'failed')).toBe(true)
    expect(rows()[0].message).toContain('不会自动直连')
  })

  it('乱序粘贴的回调按 state 进各自的槽，对不上的行只报行号', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, ['px-1', 'px-2', PROXY_RANDOM])
    await settled()
    const [first, second, third] = rows().map((row) => row.vmId ?? '')
    const problems = submitCallbacks(
      client,
      [
        callback(third, 'c'),
        '',
        callback(first, 'a'),
        callback('vm-unknown', 'secret-code'),
        callback(second, 'b'),
        callback(first, 'a'),
      ].join('\n')
    )
    await settled()
    expect(problems).toEqual([
      '第 4 行：找不到对应的授权链接',
      '第 6 行：重复或正在处理',
    ])
    expect(rows().map((row) => [row.label, row.status])).toEqual([
      ['a@x.io', 'done'],
      ['b@x.io', 'done'],
      ['c@x.io', 'done'],
    ])
    expect([first, second, third].map((id) => panel.slots.get(id))).toEqual([
      'a',
      'b',
      'c',
    ])
  })

  it('已有的账号跳过：文件不建槽，OAuth 换票后删掉空槽', async () => {
    const panel = fakePanel()
    panel.slots.set('vm-held', 'a')
    const preview = await previewCodexAccounts([file('a.json', 'a')])
    await startFileBatch(client, preview, {})
    await settled()
    expect(rows()[0]).toMatchObject({
      status: 'skipped',
      message: '账号已在槽位 vm-1',
    })
    expect(panel.state.created).toBe(0)

    await startOauthBatch(client, [PROXY_RANDOM])
    await settled()
    submitCallbacks(client, callback(rows()[1].vmId ?? '', 'a'))
    await settled()
    expect(rows()[1]).toMatchObject({ status: 'skipped', vmId: undefined })
    expect([...panel.slots.keys()]).toEqual(['vm-held'])
  })

  it('清理空槽时保留其实已经写入凭据的槽和中途 SIWC 上号的槽', async () => {
    const panel = fakePanel()
    await startOauthBatch(client, [PROXY_RANDOM, PROXY_RANDOM])
    await settled()
    const [kept, removed] = rows().map((row) => row.vmId ?? '')
    panel.slots.set(kept, 'a')
    await removeLeftovers(client)
    expect([...panel.slots.keys()]).toEqual([kept])
    expect(removed).not.toBe('')
    expect(rows()[0]).toMatchObject({ credentialed: true, vmId: kept })

    useCodexBatch.setState({ rows: [] })
    await startOauthBatch(client, [PROXY_RANDOM, PROXY_RANDOM])
    await settled()
    const keptSiwc = rows()[0].vmId ?? ''
    panel.slots.set(keptSiwc, 'siwc')
    await removeLeftovers(client)
    expect([...panel.slots.keys()]).toContain(keptSiwc)
  })
})
