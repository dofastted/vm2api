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
import { SiwcBatch } from '@/features/import/siwc-batch'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { CodexCredentialPanel } from './codex-credential-panel'
import { vmSchedulableProps } from './schedulable-switch'
import {
  generateSiwcLink,
  matchSiwcCallbacks,
  type SiwcLink,
  type SiwcRow,
  submitSiwcCallbacks,
} from './siwc'
import { slotAction, slotQuota } from './vm-brief-model'
import { needsAttention } from './vm-rack-model'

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

beforeEach(() => void vi.mocked(api).mockReset())

function render(node: React.ReactNode, vms: Vm[] = []) {
  const client = new QueryClient()
  client.setQueryData(dashboardQueryOptions().queryKey, { vms } as never)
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
    expect(html.match(/生成链接/g)).toHaveLength(1 + 1) // 标题一次，按钮一次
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
    // 后端判定字段再乐观，也不能显示成可用。
    expect(
      availabilityStateOf({ ...signedIn, availability_state: 'available' })
    ).toBe('unavailable')
    expect(accountUsable(signedIn)).toBe(false)
    expect(needsAttention(signedIn)).toBe(false)
    expect(needsAttention(ended)).toBe(true)
  })

  it('状态、类型和操作', () => {
    for (const status of [accountStatus, poolStatus]) {
      expect(status(signedIn).text).toBe('SIWC · 已上号，不参与调度')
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
    expect(html).toContain('SIWC · 已上号，不参与调度')
    expect(html).toContain('siwc@example.invalid')
    expect(html).toContain('刷新凭证')
    expect(html).toContain('ChatGPT 设置')
    expect(html).not.toContain('role="tab"')
    expect(render(<CodexCredentialPanel vm={empty} />)).toContain('SIWC')
  })
})
