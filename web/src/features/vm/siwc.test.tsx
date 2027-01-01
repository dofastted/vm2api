import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api, ApiError } from '@/lib/api'
import {
  canRefreshCredential,
  credEndpointOf,
  credTypeFromMode,
  credTypeLabel,
  credTypeOf,
} from '@/lib/cred-type'
import { slotUnboundLabel, vmHasAccount } from '@/lib/vm-kind'
import {
  accountStatus,
  accountUsable,
  availabilityStateOf,
  credentialStatus,
  poolStatus,
} from '@/lib/vm-status'
import { PROXY_RANDOM } from '@/features/import/batch-proxy'
import type { BatchProxyOptionsState } from '@/features/import/batch-proxy-select'
import { CodexBatch, ProxyCell } from '@/features/import/codex-batch'
import { NewSlotRow, SiwcBatch } from '@/features/import/siwc-batch'
import {
  removeSiwcLeftovers,
  regenerateSiwcLinks,
  retrySiwcNewRow,
  setSiwcRowProxyChoice,
  startSiwcCreateBatch,
  submitAllSiwcCallbacks,
  useSiwcBatch,
} from '@/features/import/siwc-batch-store'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { CodexCredentialPanel } from './codex-credential-panel'
import { vmSchedulableProps } from './schedulable-switch'
import {
  acceptSiwcTerms,
  fetchSiwcTerms,
  generateSiwcLink,
  matchSiwcCallbacks,
  type SiwcLink,
  type SiwcRow,
  type SiwcTermsState,
  siwcTermsQueryOptions,
  submitSiwcCallbacks,
} from './siwc'
import { SiwcPanel } from './siwc-panel'
import { SiwcTermsStatusBar } from './siwc-terms-gate'
import { slotAction, slotQuota } from './vm-brief-model'
import { needsAttention } from './vm-rack-model'

vi.hoisted(() =>
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
)
vi.mock('@tanstack/react-router', () => ({
  useBlocker: () => ({ status: 'idle' }),
  Link: ({ children }: { children?: React.ReactNode }) => children ?? null,
}))
vi.mock('@/lib/api', async (original) => ({
  ...(await original<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))

const NOW = 1_800_000_000_000
const link = (n: number, expiresAt = NOW + 600_000): SiwcLink => ({
  vmId: `vm-c-0${n}`,
  sessionId: `session-${n}`,
  state: `state-${n}`,
  authUrl: `https://auth.example.invalid/${n}`,
  expiresAt,
})
const callback = (state: string) =>
  `http://127.0.0.1:1455/auth/callback?code=code-${state}&state=${state}&client_id=app_1`

const empty = {
  id: 'vm-c-01',
  name: '空槽一',
  platform: 'openai',
  has_token: false,
  schedulable: false,
  schedule_state: 'unschedulable',
  unschedulable_reason: 'no_credential',
  can_import_credential: true,
} as Vm
const signedIn = {
  ...empty,
  id: 'vm-c-02',
  name: '已上号',
  email: 'siwc@example.invalid',
  credential_mode: 'siwc',
  siwc: {
    enabled: false,
    email: 'siwc@example.invalid',
    expires_at: NOW + 3_600_000,
    refreshed_at: '2027-01-15T08:00:00.000Z',
    refresh_error: null,
  },
} as Vm
const ended = {
  ...signedIn,
  siwc: { ...signedIn.siwc, refresh_error: 'reauth_required' },
} as Vm

const SAMPLE_TERMS: SiwcTermsState['terms'] = {
  product: 'siwc',
  version: '2026-12-30',
  title: '使用 Sign in with ChatGPT 前的风险提示',
  official_terms_url: 'https://openai.com/policies/sign-in-with-chatgpt-terms/',
  lawyer_reviewed: false,
  sections: [
    {
      title: '这是什么与当前状态',
      text: 'Sign in with ChatGPT 用于把你的 ChatGPT 账号连接到本系统。',
    },
    {
      title: '第 3.1 节的明确禁止',
      text: '官方条款第 3.1 节明确禁止轮换账号、放入号池或向其他工具提供通用 API。',
    },
  ],
  confirmation: '我已了解上述风险，并自行决定使用。',
}

const ACCEPTED_TERMS: SiwcTermsState = {
  enabled: true,
  terms: SAMPLE_TERMS,
  consent: {
    accepted: true,
    accepted_version: '2026-12-30',
    accepted_at: '2026-12-30T03:00:00Z',
    accepted_by: 'admin',
    withdrawn_at: null,
  },
  usable: true,
}

const UNACCEPTED_TERMS: SiwcTermsState = {
  enabled: true,
  terms: SAMPLE_TERMS,
  consent: {
    accepted: false,
    accepted_version: null,
    accepted_at: null,
    accepted_by: null,
    withdrawn_at: null,
  },
  usable: false,
}

beforeEach(() => void vi.mocked(api).mockReset())

function render(
  node: React.ReactNode,
  vms: Vm[] = [],
  terms: SiwcTermsState | null = ACCEPTED_TERMS
) {
  const client = new QueryClient()
  client.setQueryData(dashboardQueryOptions().queryKey, { vms } as never)
  if (terms) {
    client.setQueryData(siwcTermsQueryOptions().queryKey, terms)
  }
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>{node}</QueryClientProvider>
  )
}

describe('批量回调地址匹配', () => {
  it('按 state 对应，乱序也能对上', () => {
    const lines = matchSiwcCallbacks(
      `${callback('state-2')}\n\n  ${callback('state-1')}  `,
      [link(1), link(2)],
      NOW
    )
    expect(lines.map((line) => line.link?.vmId)).toEqual(['vm-c-02', 'vm-c-01'])
  })

  it('重复、过期、对不上和不完整的行各自报错，不影响其他行', () => {
    const lines = matchSiwcCallbacks(
      [
        callback('state-1'),
        callback('state-1'),
        callback('state-2'),
        callback('state-9'),
        'code-only',
        callback('state-3').replace('127.0.0.1', 'localhost'),
        callback('state-3'),
      ].join('\n'),
      [link(1), link(2, NOW), link(3)],
      NOW
    )
    expect(lines.map((line) => line.issue ?? line.link?.vmId)).toEqual([
      'vm-c-01',
      '重复',
      'vm-c-02 的链接已过期，请重新生成',
      '没有对应的授权链接',
      '不是完整的回调地址',
      '不是完整的回调地址',
      'vm-c-03',
    ])
  })
})

describe('批量提交', () => {
  it('一台失败不影响其他台，只有服务不可用时能原样重试', async () => {
    vi.mocked(api).mockImplementation(async (path) => {
      if (String(path).includes('vm-c-02'))
        throw new ApiError('授权被拒绝', 400, 'siwc_rejected')
      if (String(path).includes('vm-c-03'))
        throw new ApiError('稍后重试', 502, 'siwc_unavailable')
      return {}
    })
    const links = [link(1), link(2), link(3), link(4)]
    const rows: Record<string, SiwcRow> = {}
    const results = await submitSiwcCallbacks(
      links.map((item) => ({ link: item, text: callback(item.state) })),
      (id, row) => (rows[id] = row)
    )
    expect(rows).toEqual({
      'vm-c-01': { done: true },
      'vm-c-02': { link: undefined, error: '授权被拒绝' },
      'vm-c-03': { link: links[2], error: '稍后重试' },
      'vm-c-04': { done: true },
    })
    expect(results.filter((r) => r.link).map((r) => r.text)).toEqual([
      callback('state-3'),
    ])
    expect(api).toHaveBeenCalledTimes(4)
    expect(vi.mocked(api).mock.calls[0]).toEqual([
      '/api/panel/vms/vm-c-01/oauth/exchange-code',
      {
        method: 'POST',
        body: JSON.stringify({
          session_id: 'session-1',
          code: callback('state-1'),
          flavor: 'siwc',
        }),
      },
    ])
  })

  it('应用名留空时用默认值', async () => {
    vi.mocked(api).mockResolvedValue({
      auth_url: 'https://auth.example.invalid',
      session_id: 's',
      state: 't',
      expires_at: NOW,
    })
    await generateSiwcLink('vm-c-01', '  ')
    expect(vi.mocked(api).mock.calls[0][1]?.body).toBe(
      JSON.stringify({ flavor: 'siwc', agent_name: 'vm2api' })
    )
  })

  it('只列空的 GPT 槽，未绑出口的不能生成链接', () => {
    const html = render(<SiwcBatch />, [
      empty,
      signedIn,
      { ...empty, id: 'vm-c-03', name: '有凭证', has_token: true } as Vm,
      { ...empty, id: 'vm-04', name: 'Claude 槽', platform: 'anthropic' } as Vm,
      {
        ...empty,
        id: 'vm-c-05',
        name: '没出口',
        can_import_credential: false,
      } as Vm,
    ])
    expect(html).toContain('空槽一')
    expect(html).toContain('没出口')
    expect(html).toContain('未绑出口')
    expect(html).toContain('从零新建槽并生成链接')
    expect(html).toContain('建槽并生成链接')
    expect(html).toContain('代理和规格')
    expect(html).toContain('上线验证')
    expect(html.match(/>生成链接</g)).toHaveLength(1)
    for (const name of ['已上号', '有凭证', 'Claude 槽'])
      expect(html).not.toContain(name)
  })
})

describe('SIWC 槽的标识', () => {
  it('不是空槽，也不是可用账号', () => {
    expect(vmHasAccount(signedIn)).toBe(true)
    expect(vmHasAccount(empty)).toBe(false)
    expect(slotUnboundLabel({ siwc: signedIn.siwc })).toBe('未绑定邮箱')
    expect(availabilityStateOf(signedIn)).toBe('unavailable')
    expect(
      availabilityStateOf({ ...signedIn, availability_state: 'available' })
    ).toBe('unavailable')
    expect(accountUsable(signedIn)).toBe(false)
    expect(needsAttention(signedIn)).toBe(false)
    expect(needsAttention(ended)).toBe(true)
  })

  it('状态、类型和操作', () => {
    for (const status of [accountStatus, poolStatus]) {
      expect(status(signedIn).text).toBe('SIWC · 已上号，未加入推理号池')
      expect(status(ended)).toMatchObject({ key: 'bad', cls: 'bad' })
    }
    expect(credentialStatus(signedIn).text).toBe('有效')
    expect(credentialStatus(ended).text).toBe('需重新授权')
    expect(credTypeLabel(credTypeOf(signedIn))).toBe('SIWC')
    expect(credTypeFromMode('siwc')).toBe('siwc')
    expect(credEndpointOf(signedIn)).toBe('siwc')
    expect(canRefreshCredential(signedIn)).toBe(true)
    expect(vmSchedulableProps(signedIn)).toMatchObject({
      disabled: true,
      schedulable: false,
    })
    expect(slotQuota(signedIn, NOW)).toMatchObject({ kind: 'text' })
    expect(slotAction(signedIn)).toEqual({ kind: 'detail', label: '查看账号' })
    expect(slotAction(ended)).toEqual({ kind: 'reauth', label: '重新授权' })
  })

  it('面板显示账号和刷新按钮，收起其他添加方式', () => {
    const html = render(<CodexCredentialPanel vm={signedIn} />)
    expect(html).toContain('SIWC · 已上号，未加入推理号池')
    expect(html).toContain('siwc@example.invalid')
    expect(html).toContain('刷新凭证')
    expect(html).toContain('ChatGPT 设置')
    expect(html).not.toContain('role="tab"')
    expect(render(<CodexCredentialPanel vm={empty} />)).toContain('SIWC')
  })

  it('管理员在槽位详情的 SIWC 面板看到单槽推理开关', () => {
    const html = render(<SiwcPanel vm={signedIn} canToggle />)
    expect(html).toContain('加入 SIWC 推理号池')
    expect(html).toContain('role="switch"')
  })
})

describe('SIWC 批量从零建槽与逐槽选代理', () => {
  beforeEach(() => {
    useSiwcBatch.setState({ newRows: [], existingRows: {} })
  })

  it('刷新后新槽和已有槽都保留原绑定，回调前重新核对', async () => {
    const saved = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: (key: string) => saved.get(key) ?? null,
      setItem: (key: string, value: string) => saved.set(key, value),
      removeItem: (key: string) => saved.delete(key),
    })
    const { useAuthStore } = await import('@/stores/auth-store')
    useAuthStore.setState({ token: 'panel-test', user: 'operator' })
    const newLink = { ...link(1, Date.now() + 60000), proxyId: 'px-a' }
    const existing = { ...link(2, Date.now() + 60000), proxyId: 'px-b' }
    useSiwcBatch.setState({
      newRows: [
        {
          key: 'a',
          label: 'a',
          status: 'waiting',
          message: '',
          vmId: newLink.vmId,
          proxyChoice: 'px-a',
          proxyId: 'px-a',
          proxyLabel: 'A',
          proxySource: 'manual',
          link: newLink,
        },
      ],
      existingRows: { [existing.vmId]: { link: existing } },
    })
    expect([...saved.values()].join('')).not.toMatch(
      /https:|panel-test|authUrl|"code"|"url"/
    )
    vi.resetModules()
    const auth = await import('@/stores/auth-store')
    auth.useAuthStore.setState({ token: 'panel-test', user: 'operator' })
    const restored = await import('@/features/import/siwc-batch-store')
    const { hasPendingBatches } =
      await import('@/features/auth/pending-batches')
    expect(hasPendingBatches()).toBe(true)
    const sent: string[] = []
    let rebound = false
    vi.mocked(api).mockImplementation(async (path) => {
      const slot = path.includes(`/${existing.vmId}`) ? existing : newLink
      if (path.includes('?refresh=1'))
        return {
          vm: { id: slot.vmId, proxy_id: rebound ? 'px-a' : slot.proxyId },
        }
      if (path.endsWith('/generate-auth-url'))
        return {
          auth_url: slot.authUrl,
          proxy_id: slot.proxyId,
          session_id: slot.sessionId,
          state: slot.state,
          expires_at: slot.expiresAt,
        }
      if (path.endsWith('/oauth/exchange-code')) sent.push(path)
      return {}
    })
    expect(restored.allSiwcLinks(restored.useSiwcBatch.getState())).toEqual([])
    await restored.reconcileSiwcBatch()
    expect(restored.allSiwcLinks(restored.useSiwcBatch.getState())).toEqual(
      [newLink, existing].map((link) => ({ ...link, authUrl: '' }))
    )
    expect(hasPendingBatches()).toBe(true)
    rebound = true
    const result = await restored.submitAllSiwcCallbacks(
      new QueryClient(),
      [callback(existing.state), callback(newLink.state)].join('\n'),
      Date.now()
    )
    expect(result).toMatchObject({ done: 1, failed: 1 })
    expect(sent).toEqual([`/api/panel/vms/${newLink.vmId}/oauth/exchange-code`])
    expect(
      restored.useSiwcBatch.getState().existingRows[existing.vmId].error
    ).toContain('重新生成')
    expect(hasPendingBatches()).toBe(false)
    restored.useSiwcBatch.setState({ existingRows: {} })
    expect(hasPendingBatches()).toBe(false)
    auth.useAuthStore.setState({ token: '', user: '' })
    useAuthStore.setState({ token: '', user: '' })
    expect(saved.size).toBe(0)
  })

  it('新建和已有空槽失败行刷新后仍可重试，核对时保护，核对后允许换版', async () => {
    vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
    const saved = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: (k: string) => saved.get(k) ?? null,
      setItem: (k: string, v: string) => saved.set(k, v),
      removeItem: (k: string) => saved.delete(k),
    })
    vi.resetModules()
    const auth = await import('@/stores/auth-store')
    auth.useAuthStore.setState({ user: 'sample', token: 'sample' })
    const store = await import('@/features/import/siwc-batch-store')
    const guard = await import('@/features/auth/pending-batches')
    const row = {
      key: 's',
      label: 's',
      status: 'failed',
      message: 'error',
      vmId: 'sample-1',
      proxyId: 'px',
      proxyChoice: 'px',
      proxySource: 'manual',
      proxyLabel: 'a',
    } as const
    store.useSiwcBatch.setState({
      newRows: [row],
      existingRows: { 'sample-2': { error: 'error', proxyId: 'px' } },
    })
    expect(guard.hasPendingBatches()).toBe(false)
    vi.resetModules()
    ;(await import('@/stores/auth-store')).useAuthStore.setState({
      user: 'sample',
      token: 'sample',
    })
    const restored = await import('@/features/import/siwc-batch-store')
    const { hasPendingBatches } =
      await import('@/features/auth/pending-batches')
    vi.mocked(api).mockImplementation(async (path) => ({
      vm: { id: path.split('/')[4].split('?')[0], proxy_id: 'px' },
    }))
    const checking = restored.reconcileSiwcBatch()
    expect(hasPendingBatches()).toBe(true)
    await checking
    expect(hasPendingBatches()).toBe(false)
    expect(restored.useSiwcBatch.getState().newRows[0].status).toBe('failed')
    expect(
      restored.useSiwcBatch.getState().existingRows['sample-2'].error
    ).toBeTruthy()
    vi.unstubAllGlobals()
  })

  it('已有槽批量重发仅处理过期或没有地址的待登录行', async () => {
    const slots = [
      link(1, Date.now() + 60000),
      link(2, 1),
      link(3, Date.now() + 60000),
    ]
    useSiwcBatch.setState({
      existingRows: Object.fromEntries(
        slots.map((l, i) => [
          l.vmId,
          { link: { ...l, proxyId: 'px', authUrl: i === 2 ? '' : l.authUrl } },
        ])
      ),
    })
    const sent: string[] = []
    vi.mocked(api).mockImplementation(async (path) => {
      if (path.includes('?refresh=1'))
        return { vm: { id: path.split('/')[4].split('?')[0], proxy_id: 'px' } }
      sent.push(path)
      return {
        auth_url: 'https://example.test/new',
        proxy_id: 'px',
        session_id: 'sample',
        state: 'sample',
        expires_at: Date.now() + 60000,
      }
    })
    await regenerateSiwcLinks(new QueryClient(), 'sample')
    expect(sent.sort()).toEqual(
      slots
        .slice(1)
        .map((l) => `/api/panel/vms/${l.vmId}/oauth/generate-auth-url`)
    )
  })

  it('从零新建多槽：随机分散代理、单槽满额不影响其他槽、重试不重复建槽', async () => {
    const client = new QueryClient()
    let created = 0
    const bound: Record<string, string[]> = {
      'px-full': ['old-1'],
      'px-a': [],
      'px-b': [],
    }
    const deleted: string[] = []
    const exchanges: string[] = []
    const binding = (id: string) =>
      Object.keys(bound).find((pid) => bound[pid].includes(id))
    vi.mocked(api).mockImplementation(async (path, opts = {}) => {
      const method = opts.method ?? 'GET'
      const body = opts.body ? JSON.parse(String(opts.body)) : undefined
      if (path === '/api/panel/proxies') {
        return {
          proxies: [
            {
              id: 'px-full',
              host: '198.51.100.1',
              port: 1080,
              scheme: 'socks5',
              kind: 'socks5',
              enabled: true,
              status: 'ok',
              bound_vm_ids: bound['px-full'],
              bind_limit: 1,
            },
            {
              id: 'px-a',
              label: '线 A',
              host: '198.51.100.2',
              port: 1080,
              scheme: 'socks5',
              kind: 'socks5',
              enabled: true,
              status: 'ok',
              bound_vm_ids: bound['px-a'],
              bind_limit: 5,
            },
            {
              id: 'px-b',
              label: '线 B',
              host: '198.51.100.3',
              port: 1080,
              scheme: 'socks5',
              kind: 'socks5',
              enabled: true,
              status: 'ok',
              bound_vm_ids: bound['px-b'],
              bind_limit: 5,
            },
          ],
          config: { bind_limit: 5, degraded_pool_ids: [] },
        }
      }
      if (path === '/api/panel/vms/create-options') return {}
      if (path === '/api/panel/vms/create') {
        const pid = body.proxy_id as string
        if (pid === 'px-full') {
          throw new ApiError('所选代理已达绑定上限', 409, 'proxy_bind_limit')
        }
        created += 1
        const id = `vm-new-${created}`
        bound[pid] = [...(bound[pid] ?? []), id]
        return { vm: { id }, allocated_proxy: { id: pid } }
      }
      if (String(path).endsWith('/oauth/generate-auth-url')) {
        const id = String(path).split('/')[4]
        return {
          auth_url: `https://auth.example.invalid/${id}`,
          proxy_id: binding(id),
          session_id: `sess-${id}`,
          state: `st-${id}`,
          expires_at: NOW + 600_000,
        }
      }
      if (String(path).endsWith('/oauth/exchange-code')) {
        const id = String(path).split('/')[4]
        exchanges.push(id)
        return { vm: { id, siwc: { email: `${id}@example.invalid` } } }
      }
      if (method === 'DELETE') {
        const id = String(path).split('/')[4]
        deleted.push(id)
        return {}
      }
      if (String(path).includes('?refresh=1')) {
        const id = String(path).split('/')[4].split('?')[0]
        return {
          vm: {
            id,
            proxy_id: binding(id),
            has_token: false,
            has_refresh: false,
          },
        }
      }
      return {}
    })

    await startSiwcCreateBatch(client, 'vm2api', [
      'px-full',
      PROXY_RANDOM,
      PROXY_RANDOM,
    ])
    await vi.waitFor(() =>
      expect(
        useSiwcBatch.getState().newRows.filter((r) => r.status === 'running')
      ).toEqual([])
    )
    const after = useSiwcBatch.getState().newRows
    expect(after[0]).toMatchObject({
      status: 'failed',
      proxyId: 'px-full',
    })
    expect(after[0].vmId).toBeUndefined()
    expect(after[0].message).toContain('绑定上限')
    expect(after[1].status).toBe('waiting')
    expect(after[2].status).toBe('waiting')
    expect(new Set([after[1].proxyId, after[2].proxyId])).toEqual(
      new Set(['px-a', 'px-b'])
    )

    await retrySiwcNewRow(client, after[0], 'vm2api')
    expect(useSiwcBatch.getState().newRows[0]).toMatchObject({
      status: 'failed',
      proxyId: 'px-full',
    })

    setSiwcRowProxyChoice(after[0].key, 'px-a')
    await retrySiwcNewRow(client, useSiwcBatch.getState().newRows[0], 'vm2api')
    const retried = useSiwcBatch.getState().newRows[0]
    expect(retried.status).toBe('waiting')
    expect(retried.vmId).toBe('vm-new-3')

    const cb = `http://127.0.0.1:1455/auth/callback?code=c1&state=${after[1].link!.state}&client_id=app_1`
    await submitAllSiwcCallbacks(client, cb, NOW)
    expect(useSiwcBatch.getState().newRows[1].status).toBe('done')
    const old = after[2].proxyId!
    const next = old === 'px-a' ? 'px-b' : 'px-a'
    bound[old] = bound[old].filter((id) => id !== after[2].vmId)
    bound[next].push(after[2].vmId!)
    await submitAllSiwcCallbacks(client, callback(after[2].link!.state), NOW)
    expect(exchanges).toEqual([after[1].vmId])
    expect(useSiwcBatch.getState().newRows[2]).toMatchObject({
      status: 'failed',
      link: undefined,
    })
    await removeSiwcLeftovers(client)
    expect(deleted).toContain(after[2].vmId)
    expect(deleted).toContain(retried.vmId)
    expect(deleted).not.toContain(after[1].vmId)
  })
})

describe('SIWC 一次性风险提示门禁与接口对接', () => {
  it('按新版 terms-api.md 只调用查询和同意接口（无撤回接口）', async () => {
    vi.mocked(api)
      .mockResolvedValueOnce(UNACCEPTED_TERMS)
      .mockResolvedValueOnce(ACCEPTED_TERMS)

    const fetched = await fetchSiwcTerms()
    expect(fetched.usable).toBe(false)
    expect(vi.mocked(api).mock.calls[0]).toEqual(['/api/panel/siwc/terms'])

    const accepted = await acceptSiwcTerms(
      SAMPLE_TERMS.version,
      SAMPLE_TERMS.confirmation
    )
    expect(accepted.usable).toBe(true)
    expect(vi.mocked(api).mock.calls[1]).toEqual([
      '/api/panel/siwc/terms/accept',
      {
        method: 'POST',
        body: JSON.stringify({
          version: '2026-12-30',
          confirmation: '我已了解上述风险，并自行决定使用。',
        }),
      },
    ])
    expect(api).toHaveBeenCalledTimes(2)
  })

  it('首次未同意时：批量与单台 SIWC 上号均展示条款全文、复选框不预先勾选且阻断上号操作', () => {
    for (const html of [
      render(<SiwcBatch />, [empty], UNACCEPTED_TERMS),
      render(<SiwcPanel vm={empty} />, [], UNACCEPTED_TERMS),
    ]) {
      expect(html).toContain(SAMPLE_TERMS.title)
      expect(html).toContain(SAMPLE_TERMS.sections[0].title)
      expect(html).toContain(SAMPLE_TERMS.sections[0].text)
      expect(html).toContain(SAMPLE_TERMS.sections[1].text)
      expect(html).toContain(SAMPLE_TERMS.official_terms_url)
      expect(html).toContain(SAMPLE_TERMS.confirmation)
      expect(html).toContain('未经律师审阅')
      expect(html).toContain('data-state="unchecked"')
      expect(html).not.toContain('data-state="checked"')
      expect(html).toContain('同意并继续')
      expect(html).not.toContain('撤回同意')
      expect(html).not.toContain('建槽并生成链接')
      expect(html).not.toContain('生成授权链接')
    }
  })

  it('确认过一次就不再弹窗（即使条款版本变更），且不出现撤回或重新同意界面', () => {
    const olderAccepted: SiwcTermsState = {
      enabled: true,
      terms: SAMPLE_TERMS,
      consent: {
        accepted: true,
        accepted_version: '2026-12-01',
        accepted_at: '2026-12-01T00:00:00Z',
        accepted_by: 'admin',
        withdrawn_at: null,
      },
      usable: true,
    }
    const batchHtml = render(<SiwcBatch />, [empty], olderAccepted)
    expect(batchHtml).toContain('建槽并生成链接')
    expect(batchHtml).not.toContain('同意并继续')
    expect(batchHtml).not.toContain('撤回同意')
    expect(batchHtml).not.toContain('重新阅读')

    const singleHtml = render(<SiwcPanel vm={empty} />, [], olderAccepted)
    expect(singleHtml).toContain('生成授权链接')
    expect(singleHtml).not.toContain('同意并继续')
    expect(singleHtml).not.toContain('撤回同意')
    expect(singleHtml).not.toContain('重新阅读')

    const barHtml = render(<SiwcTermsStatusBar state={olderAccepted} />)
    expect(barHtml).toContain('查看风险提示')
    expect(barHtml).not.toContain('撤回同意')
  })

  it('未加载条款或被关闭时 fail-closed，不放行上号表单', () => {
    const loadingHtml = render(<SiwcBatch />, [empty], null)
    expect(loadingHtml).not.toContain('建槽并生成链接')

    const disabledHtml = render(<SiwcPanel vm={empty} />, [], {
      ...ACCEPTED_TERMS,
      enabled: false,
      usable: false,
    })
    expect(disabledHtml).toContain('已关闭')
    expect(disabledHtml).not.toContain('生成授权链接')
  })

  it('普通 Codex 批量导入不受影响，不弹 SIWC 条款也不请求条款接口', () => {
    const html = render(<CodexBatch />, [empty], UNACCEPTED_TERMS)
    expect(html).not.toContain(SAMPLE_TERMS.title)
    expect(html).not.toContain('同意并继续')
    expect(html).toContain('生成授权链接')
    expect(api).not.toHaveBeenCalled()
  })

  it('单行确认清理空槽后才允许换代理', () => {
    const proxyState: BatchProxyOptionsState = {
      isLoading: false,
      isError: false,
      pool: { proxies: [], poolLimit: 5, degradedPoolIds: new Set<string>() },
      selection: { choices: [], actions: [], options: [] },
      randomEligible: [],
      randomSeats: 0,
      labelOpts: {},
    }
    const codexWithSlot = render(
      <ProxyCell
        row={{
          key: 'c-broken',
          method: 'oauth',
          label: '账号 1',
          status: 'failed',
          message: '虚拟机 SOCKS5 不可用',
          vmId: 'vm-c-09',
          proxyChoice: 'px-bad',
          proxyId: 'px-bad',
          proxyLabel: '故障节点 · 198.51.100.9:1080',
          proxySource: 'manual',
        }}
        proxyState={proxyState}
      />
    )
    expect(codexWithSlot).toContain('换代理重试')
    expect(codexWithSlot).not.toContain('更改 账号 1 的代理')

    const codexWithoutSlot = render(
      <ProxyCell
        row={{
          key: 'c-cleaned',
          method: 'oauth',
          label: '账号 1',
          status: 'failed',
          message: '已清理',
          proxyChoice: 'px-bad',
          proxyId: 'px-bad',
          proxyLabel: '故障节点 · 198.51.100.9:1080',
          proxySource: 'manual',
        }}
        proxyState={proxyState}
      />
    )
    expect(codexWithoutSlot).not.toContain('换代理重试')
    expect(codexWithoutSlot).toContain('更改 账号 1 的代理')

    const siwcWithSlot = render(
      <NewSlotRow
        row={{
          key: 's-broken',
          label: '新建槽位 1',
          status: 'failed',
          message: '虚拟机 SOCKS5 不可用',
          vmId: 'vm-c-10',
          proxyChoice: 'px-bad',
          proxyId: 'px-bad',
          proxyLabel: '故障节点 · 198.51.100.9:1080',
          proxySource: 'manual',
        }}
        proxyState={proxyState}
        disabled={false}
        onRetry={() => {}}
      />
    )
    expect(siwcWithSlot).toContain('换代理重试')
    expect(siwcWithSlot).not.toContain('更改 新建槽位 1 的代理')

    const siwcWithoutSlot = render(
      <NewSlotRow
        row={{
          key: 's-cleaned',
          label: '新建槽位 1',
          status: 'failed',
          message: '已清理',
          proxyChoice: 'px-bad',
          proxyId: 'px-bad',
          proxyLabel: '故障节点 · 198.51.100.9:1080',
          proxySource: 'manual',
        }}
        proxyState={proxyState}
        disabled={false}
        onRetry={() => {}}
      />
    )
    expect(siwcWithoutSlot).not.toContain('换代理重试')
    expect(siwcWithoutSlot).toContain('更改 新建槽位 1 的代理')
  })
})
