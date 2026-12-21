import { type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  classifyGeminiQuotaFamily,
  formatGeminiCredits,
  remainingQuotaTone,
  summarizeGeminiQuotaFamilies,
} from '@/lib/gemini-quota-groups'
import { Tabs } from '@/components/ui/tabs'
import { TooltipProvider } from '@/components/ui/tooltip'
import { SlotIdentity } from '@/components/platform-chip'
import { geminiSlot } from './gemini-slot'
import { OpenAiDegradationBadge } from './openai-degradation-badge'
import { DEGRADATION_LABEL } from './openai-degradation-state'
import { degradationTooltip } from './openai-degradation-tooltip'
import { VmDetailCard } from './vm-detail-card'
import {
  defaultPreferences,
  readPreferences,
  savePreferences,
  type ListPreferences,
} from './vm-list-columns'
import { VmTable } from './vm-list-table'
import { VmNameField } from './vm-name-field'
import { VmOverview, VmVendorTabs } from './vm-overview'
import { VmRowDetail } from './vm-row-detail'
import { VmSchedulingBlock, VmSchedulingEditor } from './vm-scheduling'
import { draftOf, fmtQuota, patchOf } from './vm-scheduling-model'
import { filterVms, vmListState } from './vm-table'

const openDetail = vi.hoisted(() => vi.fn())
const vmActionsMock = vi.hoisted(() => ({ readOnly: false }))
vi.mock('./vm-actions-context', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./vm-actions-context')>()
  const ctx = () => ({
    openDetail,
    openSupplierTag: vi.fn(),
    openSubscriptionExpiry: vi.fn(),
    readOnly: vmActionsMock.readOnly,
  })
  return {
    ...actual,
    useVmActions: ctx,
    useOptionalVmActions: ctx,
  }
})
vi.mock('./vm-action-menu', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./vm-action-menu')>()),
  VmActionMenu: () => null,
}))
const perms = vi.hoisted(() => ({ admin: false }))
vi.mock('./vm-perms', () => ({ useVmPerms: () => perms }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))
vi.mock('@/components/ui/dialog', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/components/ui/dialog')>()),
  DialogContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

function render(over: Partial<Vm> = {}) {
  return renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <VmTable vms={[{ id: 'vm-01', email: 'account@example.com', ...over }]} />
    </QueryClientProvider>
  )
}

describe('Claude account warm-up', () => {
  const vm: Vm = {
    id: 'vm-warmup',
    platform: 'anthropic',
    max_rpm: 12,
    rpm_override: true,
    warmup: {
      phase: 'warming',
      started_at: '2026-01-01T00:00:00Z',
      accumulated_minutes: 10,
      target_rpm: 12,
      last_fatal_at: null,
    },
  }

  function block(value: Vm) {
    return renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={value} />
      </QueryClientProvider>
    )
  }

  it('offers admins one action and reports elapsed time and RPM', () => {
    perms.admin = true
    try {
      const active = block({ ...vm, max_rpm: 8 })
      expect(active).toContain('预热中')
      expect(active).toContain('已累计 10 分钟 · 目标 12 RPM')
      expect(active).toContain('当前上限 8 RPM')
      expect(active).toContain('关闭预热')
      expect(active).not.toContain('开始预热')
      const inactive = block({ ...vm, warmup: null })
      expect(inactive).toContain('开始预热')
      expect(inactive).not.toContain('关闭预热')
      expect(block({ id: 'vm-codex', platform: 'openai' })).not.toContain(
        '开始预热'
      )
    } finally {
      perms.admin = false
    }
  })

  it.each([
    ['paused', '预热暂停'],
    ['abnormal', '预热异常'],
  ] as const)(
    'shows %s in detail without non-admin controls',
    (phase, label) => {
      const value = { ...vm, warmup: { ...vm.warmup!, phase } }
      const detail = block(value)
      expect(detail).toContain(label)
      expect(detail).not.toContain('关闭预热')
    }
  )
})

describe('VM scheduling priority', () => {
  it.each(['anthropic', 'openai'] as const)(
    'patches family limits on %s and reserves physical slots for Claude',
    (platform) => {
      const vm: Vm = { id: 'example', platform }
      const draft = draftOf(vm)
      draft.seats = { own: true, value: 5 }
      draft.primary = { own: true, value: 2 }
      draft.subagents = { own: true, value: 0 }
      expect(patchOf(vm, draft)).toEqual({
        ...(platform === 'anthropic' ? { session_slots: 5 } : {}),
        max_primary_sessions: 2,
        max_subagents_per_session: 0,
      })
    }
  )

  it.each(['anthropic', 'openai'] as const)(
    'shows and edits the same %s priority throughout the panel',
    (platform) => {
      const vm: Vm = {
        id: 'vm-01',
        platform,
        schedule_level: 8,
        schedule_level_mode: 'manual',
        weight: 42,
      }
      const detail = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingBlock vm={vm} />
        </QueryClientProvider>
      )
      expect(detail).toContain('>调度优先级</span>')
      expect(detail).toContain('>8 · 手动</span>')

      const editor = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingEditor vm={vm} />
        </QueryClientProvider>
      )
      expect(editor).toContain('role="radiogroup" aria-label="调度优先级"')
      expect(editor).toMatch(/role="radio" aria-checked="true"[^>]*>8</)
    }
  )
})

describe('VM row interaction and health', () => {
  function quickLook(slot: Vm, role = 'admin') {
    const client = new QueryClient()
    client.setQueryData(['panel', 'me'], { role })
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmRowDetail
          id='look'
          vm={slot}
          now={Date.now()}
          onOpenDetail={() => undefined}
        />
      </QueryClientProvider>
    )
  }

  it('keeps slot probes admin-only and exposes scheduling to all three panel roles', () => {
    const slot: Vm = {
      id: 'bound',
      node_id: 'vps',
      proxy: { id: 'p', kind: 'local', host: 'localhost', latency_ms: 888 },
    }
    const admin = quickLook(slot)
    expect(admin).toContain('出口为该节点本机')
    expect(admin).toContain('点击探测出口')
    expect(admin).not.toContain('888ms')
    expect(admin).toContain('role="switch"')
    expect(quickLook({ id: 'unbound' })).not.toContain('点击探测出口')
    expect(
      quickLook({
        ...slot,
        proxy: { ...slot.proxy!, blocked_reason: 'ipv6_disabled' },
      })
    ).not.toContain('点击探测出口')
    for (const role of ['user', 'super', 'unknown']) {
      const html = quickLook(slot, role)
      expect(html).not.toContain('点击探测出口')
      expect(html.includes('role="switch"')).toBe(role !== 'unknown')
    }
  })

  it('separates live requests, queues and session capacity with missing, zero and unlimited readings', () => {
    const codex = {
      id: 'o',
      platform: 'openai',
      inflight: 1,
      queue_depth: 0,
      session_active: 3,
      session_max: 0,
      schedule_level: 7,
    }
    const html = quickLook(codex)
    expect(html).toContain('在途 1')
    expect(html).toContain('排队 0')
    expect(html).toContain('调度等级 P7')
    expect(html).toContain('会话占用 3 / 不限')
    expect(quickLook({ ...codex, session_max: 5 })).toContain('会话占用 3 / 5')
    expect(quickLook({ id: 'o', platform: 'openai' })).toContain(
      '会话占用 — / —'
    )
    const claude = quickLook({ id: 'a', seats_used: 0, seats_max: 4 })
    expect(claude).toContain('会话占位 0 / 4')
    expect(claude).toContain('在途 —')
    expect(claude).toContain('排队 —')
    expect(claude).toContain('调度等级 —')
  })

  it('shows the concrete unavailable reason in ordinary and Google rows', () => {
    const disabled: Vm['gemini'] = {
      id: 'disabled',
      name: 'Disabled',
      proxy_id: 'p',
      runtime_ready: false,
      billing_ready: false,
      kernel_version: '0.5.0',
      created_at: null,
      updated_at: null,
      account: null,
      auth_state: 'disabled',
      auth_method: 'oauth',
      models: [],
    }
    for (const gemini of [undefined, disabled]) {
      const html = render({
        gemini,
        availability_state: 'unavailable',
        unschedulable_text: '代理出口未就绪',
      })
      expect(html).toContain('>代理出口未就绪</span>')
    }
  })
  it('shows family limits and the waiting children on a Claude root seat', () => {
    const vm: Vm = {
      id: 'vm-01',
      session_slots: 6,
      seats_max: 2,
      max_primary_sessions: 2,
      max_primary_sessions_override: true,
      max_subagents_per_session: 0,
      max_subagents_per_session_override: true,
      seat_sessions: [
        {
          index: 0,
          session_id: 'root',
          state: 'idle',
          inflight: 0,
          subagents_running: 0,
          subagents_queued: 2,
          subagents_max: 0,
        },
      ],
    }
    const block = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={vm} />
      </QueryClientProvider>
    )
    expect(block).toContain('主会话上限')
    expect(block).toContain('子代理 0/0 · 排队 2')
    expect(block).toContain('当前实例单独指定；全局 不限')
    expect(
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <VmSchedulingBlock vm={{ id: 'legacy' }} />
        </QueryClientProvider>
      )
    ).toContain('不限（共享主会话占位）')
    const editor = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingEditor vm={vm} />
      </QueryClientProvider>
    )
    expect(editor).toContain('控制每台 VM 的会话占位数')
    expect(editor).toContain('已成功对话在空闲窗口内保持粘性占座')
    expect(editor).toContain('跟随 · 6')
    expect(editor).toMatch(/<select[^>]*aria-label="每个主会话的子代理上限"/)
    expect(editor).toContain('<option value="20">20</option>')
  })
  it('opens detail from a left button and exposes a separate expand control', () => {
    const html = render()
    expect(html).toContain('data-vm-name')
    expect(html).toContain('aria-label="展开 vm-01 明细"')
    expect(html).toContain('aria-expanded="false"')
    expect(html).not.toContain('role="button"')
  })

  it('shows request success rate and never infers health without requests', () => {
    const buckets = Array.from({ length: 48 }, (_, i): [number, number] =>
      i === 47 ? [99, 1] : [0, 0]
    )
    const html = render({ health_24h: buckets })
    expect(html).toContain('>99.0%</b>')
    expect(html).toContain('近 24 小时 100 次请求，失败 1 次')
    expect(render({ health_24h: null })).toContain('24h 无请求')
    expect(render({ health_24h: null })).not.toContain('主机内存紧张')
  })

  it('switches vendor scope using main_pool, hides Google for non-admins and totals requests across all slots in a tab', () => {
    const rows: Vm[] = [
      { id: 'a', main_pool: 'anthropic', health_24h: [[9, 1]], today_cost: 2 },
      { id: 'b', main_pool: 'openai', health_24h: [[0, 1]], today_cost: 1 },
      { id: 'g', main_pool: 'google' },
    ]
    const tabs = (showGoogle: boolean) =>
      renderToStaticMarkup(
        <Tabs value='gpt'>
          <VmVendorTabs vms={rows} showGoogle={showGoogle}>
            当前厂牌
          </VmVendorTabs>
        </Tabs>
      )
    expect(tabs(true).match(/role="tab"/g)).toHaveLength(4)
    expect(tabs(true).match(/role="tabpanel"/g)).toHaveLength(4)
    expect(tabs(true).match(/当前厂牌/g)).toHaveLength(1)
    expect(tabs(false)).not.toContain('Google')
    expect(filterVms(rows, '', 'all', 'gpt')).toEqual([rows[1]])
    expect(filterVms(rows, '', 'all', 'gemini')).toEqual([rows[2]])
    const html = renderToStaticMarkup(
      <VmOverview vms={rows} filter='all' onFilter={() => undefined} />
    )
    expect(html).toContain('81.8%')
    expect(html).toContain('$3.00')
  })
  it('keeps the common list free of quota placeholders and bounds the page to 20 slots', () => {
    const slots = Array.from({ length: 43 }, (_, index) => ({
      id: `vm-${index}`,
      platform: 'openai',
      plan_type: 'pro',
      has_token: true,
      utilization_7d: 0.42,
    }))
    const html = renderToStaticMarkup(<VmTable vms={slots} />)
    expect(html.match(/data-vm-row=/g)).toHaveLength(20)
    expect(html).not.toMatch(/5H|7D|Fable/)
  })
  it('persists the layout per tab and rejects stale or duplicate column ids', () => {
    const stored = new Map<string, string>()
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => stored.get(key),
      setItem: (key: string, raw: string) => stored.set(key, raw),
    })
    try {
      const next: ListPreferences = {
        order: ['windows', 'plan', 'sessions', 'credits'],
        widths: { windows: 150 },
        showCode: false,
      }
      savePreferences('gpt', next)
      const layout = readPreferences('gpt')
      expect(layout).toEqual(next)
      const html = renderToStaticMarkup(
        <VmTable
          kind='gpt'
          layout={layout}
          vms={[
            {
              id: 'test',
              name: 'Demo',
              slot_code: 'vm-c-01',
              platform: 'openai',
            },
          ]}
        />
      )
      expect(html.indexOf('额度已用')).toBeLessThan(html.indexOf('套餐'))
      expect(html).not.toContain('>vm-c-01<')
      expect(readPreferences('all')).toEqual(defaultPreferences('all'))
      expect(readPreferences('claude')).toEqual(defaultPreferences('claude'))
      savePreferences('gpt', {
        ...next,
        order: ['windows', 'windows', 'plan', 'credits'],
        widths: { cost: 999 },
      })
      expect(readPreferences('gpt')).toEqual({
        ...defaultPreferences('gpt'),
        showCode: false,
      })
      savePreferences('gpt', defaultPreferences('gpt'))
      expect(readPreferences('gpt')).toEqual(defaultPreferences('gpt'))
    } finally {
      vi.unstubAllGlobals()
    }
  })
  it('counts only evidenced Codex windows, including real zero usage', () => {
    const slots: Vm[] = [
      { id: 'empty', has_token: false },
      {
        id: 'unprobed',
        codex_usage: { windows: [{ id: '7d', used_percent: null }] },
      },
      { id: 'short', utilization_5h: 0.4 },
      {
        id: 'both',
        utilization_5h: 0,
        codex_usage: { quota: { utilization_7d: 0 } },
      },
      {
        id: 'weekly',
        codex_usage: { windows: [{ id: '7d', used_percent: 0 }] },
      },
      {
        id: 'custom',
        codex_usage: { windows: [{ id: '24h', used_percent: 27 }] },
      },
    ].map((slot) => ({ platform: 'openai', has_token: true, ...slot }))
    const summary = renderToStaticMarkup(
      <VmOverview kind='gpt' vms={slots} filter='all' onFilter={vi.fn()} />
    ).replace(/<[^>]+>/g, '')
    expect(summary).toContain('双窗口1单周1自定义1未确认3')
  })
  it('shows Claude windows and counts only queried available reset cards', () => {
    const slots: Vm[] = [
      {
        id: 'max',
        has_token: true,
        verified_subscription: {
          subscription_type: 'max',
          rate_limit_tier: 'default_claude_max_20x',
        },
        utilization_5h: 0,
        utilization_7d: 0.3,
        utilization_7d_oi: 0.44,
        claude_reset_credits: { available_count: 2, held_count: 5 },
      },
      { id: 'empty', has_token: true, usage_has_fable: false },
    ]
    const html = renderToStaticMarkup(
      <>
        <VmOverview kind='claude' vms={slots} filter='all' onFilter={vi.fn()} />
        <VmTable kind='claude' vms={slots} />
      </>
    )
    for (const text of [
      '已查到 2 张可用重置卡',
      'Max 20x',
      '5H 已用',
      '7D 已用',
      'Fable 已用',
      '>0%<',
      '>44%<',
      '无独立窗口',
      '未查询',
    ])
      expect(html).toContain(text)
    expect(html).not.toMatch(/积分余额|今日用量|模型系列剩余/)
  })
})
describe('VM details and scheduling', () => {
  const renderTable = (node: ReactNode) =>
    renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        {node}
      </QueryClientProvider>
    )

  it.each(['pro', 'prolite'])(
    'renders only the weekly Codex window for %s in quick look',
    (plan_type) => {
      const slot = {
        id: 'openai-weekly',
        platform: 'openai',
        plan_type,
        has_token: true,
        utilization_7d: 0.42,
      }
      const html = renderTable(
        <VmRowDetail
          id='weekly'
          vm={slot}
          now={Date.now()}
          onOpenDetail={() => undefined}
        />
      )
      expect(html).toContain('7 天已用')
      expect(html).not.toMatch(/5H|5 小时已用|次窗口/)
      const list = renderTable(
        <>
          <VmOverview kind='gpt' vms={[slot]} filter='all' onFilter={vi.fn()} />
          <VmTable
            kind='gpt'
            vms={[
              {
                ...slot,
                codex_credits: { balance: 0 },
                session_active: 2,
                session_max: 8,
              },
            ]}
          />
        </>
      )
      for (const text of [
        '1 个单周账号',
        '>7D<',
        '42%',
        '积分余额',
        '活跃会话',
        '2 / 8',
        plan_type === 'pro' ? 'Pro 200' : 'Pro 100',
      ])
        expect(list).toContain(text)
      expect(list).not.toMatch(/5H|Fable|模型系列剩余/)
    }
  )

  it('keeps Teams available and states that quota is unknown in quick look', () => {
    const slot = geminiSlot({
      id: 'teams',
      name: 'Teams',
      proxy_id: 'p',
      auth_method: 'oauth',
      auth_state: 'authorized',
      proxy_ready: true,
      runtime_ready: true,
      billing_ready: true,
      models_discovered: true,
      models: ['gemini-3-pro'],
      kernel_version: '0.5.0',
      created_at: null,
      updated_at: null,
      account: {
        state: 'ok',
        checked_at: null,
        email: 'demo@example.test',
        project_id: null,
        region: null,
        plan: 'Gemini Teams Premium',
        plan_id: 'ws-gemini-teams-premium-tier',
        expires_at: null,
        quotas: [],
        credits: [],
      },
    })
    expect(vmListState(slot)).toBe('normal')
    const list = renderTable(
      <>
        <VmOverview
          kind='gemini'
          vms={[slot]}
          filter='all'
          onFilter={vi.fn()}
        />
        <VmTable kind='gemini' vms={[slot]} />
      </>
    )
    for (const text of [
      '1 个额度未知',
      '额度未知，按实际请求判断',
      '模型系列剩余',
      '最近业务成功',
      'Gemini Teams Premium',
    ])
      expect(list).toContain(text)
    expect(list).not.toMatch(/5H|Fable|积分余额/)
    const html = renderTable(
      <VmRowDetail
        id='teams'
        vm={slot}
        now={Date.now()}
        onOpenDetail={() => undefined}
      />
    )
    expect(html).toContain('额度未知，按实际请求判断')
  })

  it('renders compact Gemini status in VmRowDetail without sprawling computer profile, telemetry, or reset UI', () => {
    const richSlot = geminiSlot({
      id: 'gem-detail-1',
      name: 'Detail Gemini',
      proxy_id: 'px-us-ny',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.5.0',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: ['gemini-2.5-pro'],
      telemetry_enabled: true,
      effective_telemetry_enabled: true,
      computer_profile: {
        platform: 'windows',
        fingerprint_rev: 2,
        egress: {
          bound_ip: '203.0.113.5',
          request_ip_address: '203.0.113.9',
          geo: {
            country: 'United States',
            iso3166: 'US',
            region: 'New York',
            region_code: 'NY',
            city: 'New York',
            timezone: 'America/New_York',
            source: 'fallback',
          },
        },
        device: {
          hostname: 'WIN-LAB-09',
          mac_address: 'AA:BB:CC:DD:EE:FF',
          installation_id: 'install-00112233445566778899',
          device_fingerprint: 'devfp-99887766554433221100',
          source_profile: 'thinkpad-x1-win11',
        },
        account: {
          principal_email: 'ops.ny@gmail.com',
          oauth_client_id:
            'client-id-secret-middle-9876543210.apps.googleusercontent.com',
          tos_accepted: true,
        },
      },
      account: {
        state: 'ok',
        checked_at: '2026-11-24T01:00:00Z',
        email: 'ops.ny@gmail.com',
        project_id: null,
        region: null,
        plan: 'Google AI Pro',
        expires_at: null,
        quotas: [],
        credits: [],
      },
    })

    const detailHtml = renderTable(
      <VmRowDetail
        id='row-gem-detail-1'
        vm={richSlot}
        now={Date.parse('2026-11-24T02:00:00Z')}
        onOpenDetail={() => undefined}
      />
    )
    expect(detailHtml).toContain('ops.ny@gmail.com')
    expect(detailHtml).toContain('Google AI Pro')
    expect(detailHtml).toContain('已发现 1 个模型')
    expect(detailHtml).toContain('请求健康')
    expect(detailHtml).toContain('用量窗口')
    expect(detailHtml).toContain('成本')
    for (const removed of [
      '原生电脑画像与遥测',
      'Clearcut 遥测',
      '重置硬件指纹',
      'WIN-LAB-09',
      'AA:BB:CC:DD:EE:FF',
      'devfp-99',
      '遥测开',
      '遥测关',
    ]) {
      expect(detailHtml).not.toContain(removed)
    }

    // Legacy account without computer_profile and unknown telemetry
    const legacySlot = geminiSlot({
      id: 'gem-legacy-1',
      name: 'Legacy Gemini',
      proxy_id: 'px-old',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: false,
      kernel_version: '0.3.0',
      created_at: null,
      updated_at: null,
      models_discovered: false,
      models: [],
      telemetry_enabled: null,
      effective_telemetry_enabled: undefined,
      computer_profile: null,
      account: null,
    })
    const legacyHtml = renderTable(
      <VmRowDetail
        id='row-gem-legacy-1'
        vm={legacySlot}
        now={Date.parse('2026-11-24T02:00:00Z')}
        onOpenDetail={() => undefined}
      />
    )
    expect(legacyHtml).toContain('尚未拉取模型')
    for (const removed of [
      '原生电脑画像',
      '重置硬件指纹',
      '遥测未上报',
      '遥测开',
      '遥测关',
    ]) {
      expect(legacyHtml).not.toContain(removed)
    }
  })

  it('handles 3-way daily_session_limit override (inherit null vs 0 unlimited vs positive cap)', () => {
    expect(fmtQuota('daily_session_limit', 0)).toBe('不限')
    expect(fmtQuota('daily_session_limit', undefined)).toBe('不限')
    expect(fmtQuota('daily_session_limit', 50)).toBe('50 个/天')

    const baseVm: Vm = {
      id: 'vm-01',
      platform: 'anthropic',
      quota_inherited: {
        limit_5h: 0.85,
        limit_7d: 0.8,
        block_on_5h: true,
        block_on_7d: true,
        weekly_split: false,
        daily_session_limit: 50,
      },
      quota_policy: {
        limit_5h: 0.85,
        limit_7d: 0.8,
        block_on_5h: true,
        block_on_7d: true,
        weekly_split: false,
        daily_session_limit: 50,
      },
      daily_sessions: {
        enabled: true,
        active: true,
        used: 12,
        pending: 0,
        limit: 50,
        remaining: 38,
        blocked: false,
        day_key: '2026-12-01',
        timezone: 'Asia/Shanghai',
        reset_at: '2026-12-01T16:00:00.000Z',
        reset_at_ms: Date.parse('2026-12-01T16:00:00.000Z'),
        tier_key: 'max_5x',
        source: 'tier',
      },
    }

    // Inherit (absent override)
    const inheritedDraft = draftOf(baseVm)
    expect(inheritedDraft.quota.daily_session_limit).toEqual({
      own: false,
      value: 50,
    })
    expect(patchOf(baseVm, inheritedDraft)).toEqual({})

    // Set explicit 0 (unlimited override)
    const zeroOverrideDraft = {
      ...inheritedDraft,
      quota: {
        ...inheritedDraft.quota,
        daily_session_limit: { own: true, value: 0 },
      },
    }
    expect(patchOf(baseVm, zeroOverrideDraft)).toEqual({
      quota_override: { daily_session_limit: 0 },
    })

    // Set explicit positive integer override
    const positiveOverrideDraft = {
      ...inheritedDraft,
      quota: {
        ...inheritedDraft.quota,
        daily_session_limit: { own: true, value: 120 },
      },
    }
    expect(patchOf(baseVm, positiveOverrideDraft)).toEqual({
      quota_override: { daily_session_limit: 120 },
    })

    // VM already has explicit 0 override: unchanged -> no patch; clear -> quota_override: null
    const zeroVm: Vm = {
      ...baseVm,
      quota_override: { daily_session_limit: 0 },
      quota_policy: { ...baseVm.quota_policy!, daily_session_limit: 0 },
    }
    const zeroVmDraft = draftOf(zeroVm)
    expect(zeroVmDraft.quota.daily_session_limit).toEqual({
      own: true,
      value: 0,
    })
    expect(patchOf(zeroVm, zeroVmDraft)).toEqual({})
    expect(
      patchOf(zeroVm, {
        ...zeroVmDraft,
        quota: {
          ...zeroVmDraft.quota,
          daily_session_limit: { own: false, value: 0 },
        },
      })
    ).toEqual({ quota_override: null })

    // Block & editor SSR rendering
    const blockHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={baseVm} />
      </QueryClientProvider>
    )
    expect(blockHtml).toContain('每日新会话上限')
    expect(blockHtml).toContain('>12/50</span>')
    expect(blockHtml).not.toContain('每小时新会话')

    const hourlyVm: Vm = {
      ...baseVm,
      daily_sessions: {
        ...baseVm.daily_sessions!,
        hourly_active: true,
        hourly_used: 3,
        hourly_limit: 3,
        hourly_remaining: 0,
        hourly_blocked: true,
        hourly_release_at_ms: Date.now() + 600_000,
      },
    }
    const hourlyHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={hourlyVm} />
      </QueryClientProvider>
    )
    expect(hourlyHtml).toContain('每小时新会话')
    expect(hourlyHtml).toContain('>3/3</span>')
    expect(hourlyHtml).toContain('>12/50</span>')

    // Per-VM override stays active even when global daily_session_gate.enabled is false
    const perVmActiveWhileGlobalOff: Vm = {
      ...baseVm,
      quota_override: { daily_session_limit: 20 },
      quota_inherited: { ...baseVm.quota_inherited!, daily_session_limit: 0 },
      quota_policy: { ...baseVm.quota_policy!, daily_session_limit: 20 },
      daily_sessions: {
        ...baseVm.daily_sessions!,
        enabled: false,
        active: true,
        used: 5,
        limit: 20,
        remaining: 15,
        source: 'override',
      },
    }
    const perVmActiveHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={perVmActiveWhileGlobalOff} />
      </QueryClientProvider>
    )
    expect(perVmActiveHtml).toContain('>5/20</span>')
    expect(perVmActiveHtml).toContain('Asia/Shanghai')
    expect(perVmActiveHtml).not.toContain('全局闸门未启用')

    // Fully disabled (enabled: false, active: false) shows static policy + 全局闸门未启用 tooltip
    const disabledGateVm: Vm = {
      ...baseVm,
      quota_inherited: { ...baseVm.quota_inherited!, daily_session_limit: 0 },
      quota_policy: { ...baseVm.quota_policy!, daily_session_limit: 0 },
      daily_sessions: {
        ...baseVm.daily_sessions!,
        enabled: false,
        active: false,
        used: 0,
        limit: 0,
        remaining: null,
        source: 'disabled',
      },
    }
    const disabledGateHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={disabledGateVm} />
      </QueryClientProvider>
    )
    expect(disabledGateHtml).toContain('全局闸门未启用')

    const editorHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingEditor vm={baseVm} />
      </QueryClientProvider>
    )
    expect(editorHtml).toContain('每日新会话上限')
    expect(editorHtml).toContain('跟随 · 50 个/天')
  })
  it('handles upgraded slots where vm.name === vm.slot_code or legacy numeric names across table, SlotIdentity, detail card, and name field', () => {
    const renderView = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )
    const visibleText = (html: string) => html.replace(/<[^>]*>/g, ' ')

    // 1. Upgraded bound slot: vm.id = "vm-31", vm.name = "vm-c-01", vm.slot_code = "vm-c-01"
    const boundUpgraded: Vm = {
      id: 'vm-31',
      name: 'vm-c-01',
      slot_code: 'vm-c-01',
      slot_seq: 1,
      platform: 'openai',
      family: 'codex',
      email: 'codex.user@example.com',
      has_token: true,
      lifetime_usage: { cost: 18.25, tokens: 200 },
    }

    expect(
      visibleText(renderView(<VmTable vms={[boundUpgraded]} />)).match(
        /vm-c-01/g
      )
    ).toHaveLength(1)
    const idBoundShow = renderView(
      <SlotIdentity vm={boundUpgraded} compact showSlotCode />
    )
    expect(idBoundShow).toContain('data-slot-code="vm-c-01"')
    expect(idBoundShow).toContain('>codex.user@example.com</span>')
    expect(visibleText(idBoundShow).match(/vm-c-01/g)).toHaveLength(1)

    const idBoundHide = renderView(
      <SlotIdentity vm={boundUpgraded} compact showSlotCode={false} />
    )
    expect(idBoundHide).toContain('>codex.user@example.com</span>')
    expect(visibleText(idBoundHide)).not.toContain('vm-c-01')
    expect(idBoundHide).toContain(
      'title="vm-c-01 · codex.user@example.com · vm-31"'
    )

    // 2. Unbound/empty slots (both upgraded vm.name === vm.slot_code and legacy numeric name "31")
    const emptyVariants: Vm[] = [
      {
        id: 'vm-31',
        name: 'vm-c-01',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        platform: 'openai',
        family: 'codex',
      },
      {
        id: 'vm-31',
        name: '31',
        slot_code: 'vm-c-01',
        slot_seq: 1,
        platform: 'openai',
        family: 'codex',
      },
    ]
    for (const emptySlot of emptyVariants) {
      const idShow = renderView(
        <SlotIdentity vm={emptySlot} compact showSlotCode />
      )
      expect(idShow).toContain('data-slot-code="vm-c-01"')
      expect(visibleText(idShow).match(/vm-c-01/g)).toHaveLength(1)
      expect(visibleText(idShow)).toContain('空槽')

      const idHide = renderView(
        <SlotIdentity vm={emptySlot} compact showSlotCode={false} />
      )
      expect(idHide).not.toContain('data-slot-code="vm-c-01"')
      expect(visibleText(idHide)).not.toContain('vm-c-01')
      expect(visibleText(idHide)).toContain('空槽')
      expect(idHide).toContain('title="vm-c-01 · vm-31"')
    }

    const customBound: Vm = {
      ...boundUpgraded,
      name: '主号-Pro',
    }
    // 4. VmDetailCard & VmNameField do not repeat vm-c-01 as custom name while keeping real custom names
    const detailCard = renderView(
      <VmDetailCard vm={boundUpgraded} onOpenChange={() => undefined} />
    )
    expect(detailCard).toContain('data-slot-code="vm-c-01"')
    expect(detailCard).toContain('>—</span>')
    expect(detailCard).toContain('>vm-31</span>')

    const nameFieldAuto = renderView(
      <VmNameField
        vm={boundUpgraded}
        canEdit
        saving={false}
        onSave={() => undefined}
      />
    )
    expect(nameFieldAuto).toContain('placeholder="默认 vm-c-01"')
    expect(nameFieldAuto).not.toContain('value="vm-c-01"')
    expect(nameFieldAuto).not.toContain('保存编号')

    const nameFieldCustom = renderView(
      <VmNameField
        vm={customBound}
        canEdit
        saving={false}
        onSave={() => undefined}
      />
    )
    expect(nameFieldCustom).toContain('value="主号-Pro"')
  })
  it('classifies Google models into Claude / Gemini / Banana / other and summarizes remaining quotas and credits honestly', () => {
    expect(classifyGeminiQuotaFamily('claude-sonnet-4-6-high')).toBe('claude')
    expect(classifyGeminiQuotaFamily('gemini-3.1-flash-image')).toBe('banana')
    expect(classifyGeminiQuotaFamily('gemini-2.5-pro')).toBe('gemini')
    expect(classifyGeminiQuotaFamily('gpt-5')).toBe('other')

    expect(remainingQuotaTone(80)).toBe('ok')
    expect(remainingQuotaTone(35)).toBe('warn')
    expect(remainingQuotaTone(10)).toBe('bad')
    expect(remainingQuotaTone(null)).toBe('unknown')

    expect(formatGeminiCredits([])).toBeNull()
    expect(
      formatGeminiCredits([
        { type: 'GOOGLE_ONE_AI', amount: '1200' },
        { type: 'BONUS', amount: '50' },
      ])
    ).toMatchObject({ display: '1,250', total: 1250, empty: false })
    expect(
      formatGeminiCredits([{ type: 'GOOGLE_ONE_AI', amount: '0' }])
    ).toMatchObject({
      display: '0',
      total: 0,
      empty: true,
    })

    const now = Date.parse('2030-01-01T01:00:00Z')
    const env: NonNullable<Vm['gemini']> = {
      id: 'gem-ag-1',
      name: 'AG Pro Main',
      proxy_id: 'px-ag',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      kernel_version: '0.6.7',
      created_at: null,
      updated_at: null,
      models_discovered: true,
      models: [
        'claude-sonnet-4-6',
        'gemini-2.5-pro',
        'gemini-2.5-flash',
        'gemini-3.1-flash-image',
      ],
      account: {
        state: 'ok',
        checked_at: '2030-01-01T00:55:00Z',
        email: 'ag.ops@gmail.com',
        project_id: 'ag-proj-001',
        region: 'us',
        plan: 'Google AI Pro',
        expires_at: '2030-02-01T00:00:00Z',
        quotas: [
          {
            model: 'claude-sonnet-4-6',
            remaining_fraction: 0.85,
            reset_at: '2030-01-01T05:00:00Z',
          },
          {
            model: 'gemini-2.5-pro',
            remaining_fraction: 0.35,
            reset_at: '2030-01-01T04:00:00Z',
          },
          {
            model: 'gemini-2.5-flash',
            remaining_fraction: 0.9,
            reset_at: '2030-01-01T06:00:00Z',
          },
          {
            model: 'gemini-3.1-flash-image',
            remaining_fraction: 0.15,
            reset_at: '2030-01-01T03:00:00Z',
          },
        ],
        quota_groups: [],
        credits: [{ type: 'GOOGLE_ONE_AI', amount: '1000' }],
      },
    }

    const families = summarizeGeminiQuotaFamilies(env, now)
    expect(families.map((f) => [f.key, f.remainingPct])).toEqual([
      ['claude', 85],
      ['gemini', 35],
      ['banana', 15],
    ])
    expect(families[1].resetAt).toBe('2030-01-01T04:00:00Z')

    // Reset time must track the tightest bottleneck model, not a fuller model with an earlier reset.
    const misalignedResetEnv: NonNullable<Vm['gemini']> = {
      ...env,
      account: {
        ...env.account!,
        quotas: [
          {
            model: 'gemini-2.5-pro',
            remaining_fraction: 0.59,
            reset_at: '2030-01-06T06:00:00Z',
          },
          {
            model: 'gemini-2.5-flash',
            remaining_fraction: 1,
            reset_at: '2030-01-01T02:00:00Z',
          },
        ],
      },
    }
    const alignedFamilies = summarizeGeminiQuotaFamilies(
      misalignedResetEnv,
      now
    )
    const geminiFamily = alignedFamilies.find((f) => f.key === 'gemini')
    expect(geminiFamily?.remainingPct).toBeCloseTo(59)
    expect(geminiFamily?.resetAt).toBe('2030-01-06T06:00:00Z')

    // Snapshot marked unknown never fabricates remaining %
    const unknownEnv: NonNullable<Vm['gemini']> = {
      ...env,
      quota_status: {
        state: 'unknown',
        snapshot_state: 'unknown',
        model_count: 4,
        exhausted_models: [],
        unknown_count: 4,
        reset_at: null,
        checked_at: null,
      },
    }
    const unknownFamilies = summarizeGeminiQuotaFamilies(unknownEnv, now)
    expect(unknownFamilies.every((f) => f.remainingPct === null)).toBe(true)

    const agVm = geminiSlot(env)
    const renderNode = (node: ReactNode) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          {node}
        </QueryClientProvider>
      )

    const current = geminiSlot({
      ...env,
      account: {
        ...env.account!,
        quotas: env.account!.quotas.map((q) => ({ ...q, reset_at: null })),
      },
    })
    const list = renderNode(<VmTable kind='gemini' vms={[current]} />)
    expect(list).toContain('>35%<')
    expect(list).not.toContain('>90%<')
    expect(list).toContain('>15%<')
    const detail = renderNode(
      <VmRowDetail
        id='row-gem-ag-1'
        vm={agVm}
        now={now}
        onOpenDetail={() => undefined}
      />
    )
    expect(detail).toContain('data-gemini-row-quota')
    expect(detail).toContain('模型系列余量（剩余比例）')
    expect(detail).toContain('data-gemini-project-id="ag-proj-001"')
    expect(detail).toContain('data-gemini-credits="1,000"')
    expect(detail).toContain('gemini-3.1-flash-image')
  })
  it('keeps Button icon touch hitboxes centered without after:-inset-* offset collisions', async () => {
    const { VmActionMenu: RealVmActionMenu } =
      await vi.importActual<typeof import('./vm-action-menu')>(
        './vm-action-menu'
      )
    for (const target of [
      { id: 'vm-std' } as Vm,
      {
        id: 'gem-1',
        gemini: { auth_state: 'authorized', auth_method: 'oauth', models: [] },
      } as unknown as Vm,
    ]) {
      const menuHtml = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <RealVmActionMenu vm={target} />
        </QueryClientProvider>
      )
      expect(menuHtml).not.toContain('pointer-coarse:after:-inset-')
      expect(menuHtml).toContain('pointer-coarse:after:top-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:left-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:-translate-x-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:-translate-y-1/2')
      expect(menuHtml).toContain('pointer-coarse:after:min-h-11')
      expect(menuHtml).toContain('pointer-coarse:after:min-w-11')
      expect(menuHtml).toContain('pointer-coarse:size-9')
    }
  })
  it('always renders visible 需验证 and 已封禁 badges with clickable links for blocked Gemini accounts', () => {
    const verifyVm = geminiSlot({
      id: 'gem-verify-ui',
      name: 'gem-verify-ui',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      proxy_ready: true,
      kernel_version: '0.3.0',
      created_at: '2026-12-07T00:00:00Z',
      updated_at: '2026-12-07T00:00:00Z',
      models: [],
      schedulable: false,
      google_account_status: 'verification_required',
      validation_url: 'https://accounts.google.com/v3/signin/challenge?id=ui1',
      unschedulable: {
        reason: 'verification_required',
        upstream_reason: 'VALIDATION_REQUIRED',
        validation_url:
          'https://accounts.google.com/v3/signin/challenge?id=ui1',
      },
      account: {
        state: 'ok',
        checked_at: null,
        email: 'verify-ui@gmail.com',
        project_id: null,
        region: null,
        plan: null,
        expires_at: null,
        quotas: [],
        quota_groups: [],
        credits: [],
        eligibility: 'verification_required',
        validation_url:
          'https://accounts.google.com/v3/signin/challenge?id=ui1',
      },
    })
    const banVm = geminiSlot({
      id: 'gem-ban-ui',
      name: 'gem-ban-ui',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      billing_ready: true,
      proxy_ready: true,
      kernel_version: '0.3.0',
      created_at: '2026-12-07T00:00:00Z',
      updated_at: '2026-12-07T00:00:00Z',
      models: [],
      schedulable: false,
      google_account_status: 'banned',
      appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      unschedulable: {
        reason: 'account_tos_disabled',
        upstream_reason: 'TOS_VIOLATION',
        detail:
          'Google 因违反服务条款已停用该账号的 Antigravity 服务（403 TOS_VIOLATION），请通过申诉链接提交复核或更换其他健康账号 (gemini_account_ineligible)',
        appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      },
      account: {
        state: 'ok',
        checked_at: null,
        email: 'ban-ui@gmail.com',
        project_id: null,
        region: null,
        plan: null,
        expires_at: null,
        quotas: [],
        quota_groups: [],
        credits: [],
        eligibility: 'ineligible',
        upstream_reason: 'TOS_VIOLATION',
        appeal_url: 'https://forms.gle/hGzM9MEUv2azZsrb9',
      },
    })

    const html = renderTable(
      <VmRowDetail
        vm={banVm}
        now={Date.now()}
        id='ban'
        onOpenDetail={() => undefined}
      />
    )
    expect(html).toContain('已封禁')
    expect(html).toContain('href="https://forms.gle/hGzM9MEUv2azZsrb9"')
    expect(html).toContain('申诉')

    const verifyDetail = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmRowDetail
          id='row-gem-verify'
          vm={verifyVm}
          now={Date.now()}
          onOpenDetail={() => undefined}
        />
      </QueryClientProvider>
    )
    expect(verifyDetail).toContain('需验证')
    expect(verifyDetail).toContain(
      'href="https://accounts.google.com/v3/signin/challenge?id=ui1"'
    )
  })
  it('renders one prioritized Chinese degradation badge on Codex slots only (review items 1/2/5/6/7/11)', () => {
    const renderBadge = (vm: Vm, compact = true) =>
      renderToStaticMarkup(
        <TooltipProvider>
          <OpenAiDegradationBadge vm={vm} compact={compact} />
        </TooltipProvider>
      )
    const mainLabel = (html: string) =>
      html.match(/data-openai-degradation="[^"]*"[^>]*>([^<]*)/)?.[1]
    const text = (html: string) => html.replace(/<[^>]+>/g, '')

    const degradedCodex: Vm = {
      id: 'vm-cx-deg',
      platform: 'openai',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 2,
        degraded_threshold: 3,
        last_probe_detail: '400/AUDIO_REJECT (120ms)',
      },
    }
    const normalCodex: Vm = {
      id: 'vm-cx-ok',
      platform: 'openai',
      openai_degradation: {
        status: 'normal',
        consecutive_degraded: 0,
        degraded_threshold: 3,
        last_probe_detail: '200/OK (240ms)',
      },
    }
    const unprobedCodex: Vm = {
      id: 'vm-cx-new',
      platform: 'openai',
      openai_degradation: null,
    }
    const unknownCodex: Vm = {
      id: 'vm-cx-err',
      platform: 'openai',
      openai_degradation: {
        status: 'unknown',
        consecutive_degraded: 0,
        last_error: 'BUSY(503)',
      },
    }
    const claudeVm: Vm = {
      id: 'vm-cl-1',
      platform: 'anthropic',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
      },
    }
    const geminiVm: Vm = {
      id: 'vm-gm-1',
      platform: 'gemini',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
      },
    }

    // Item 6: the trigger is a focusable button with an opaque focus ring.
    const degHtml = renderBadge(degradedCodex)
    expect(degHtml).toMatch(
      /<button type="button" data-openai-degradation="degraded"/
    )
    expect(degHtml).toContain('focus-visible:ring-ring')
    expect(degHtml).not.toMatch(/focus-visible:ring-[a-z-]+\/\d+/)
    // Item 2: Chinese main label and 「降智信号 x/3」, no English / ×N.
    expect(mainLabel(degHtml)).toBe('降级')
    expect(text(degHtml)).toContain('· 降智信号 2/3')
    expect(degHtml).not.toContain('×')
    expect(degHtml).not.toContain('>degraded')

    // Item 1: restricted wins over degraded and over normal; never green.
    const restrictedDegraded: Vm = {
      id: 'vm-cx-res',
      platform: 'openai',
      openai_degradation: {
        status: 'degraded',
        consecutive_degraded: 3,
        degraded_threshold: 3,
        detection_source: 'passive',
        restricted: true,
        image_key_available: true,
      },
    }
    const resHtml = renderBadge(restrictedDegraded)
    expect(resHtml).toContain('data-openai-degradation="restricted"')
    expect(mainLabel(resHtml)).toBe('受限')
    expect(resHtml).toContain('text-amber-800')
    // Item 5: 「生图可用」 tag next to the restricted badge.
    expect(resHtml).toContain('data-openai-image-key="true"')
    expect(resHtml).toContain('生图可用')

    const restrictedNormalCleared: Vm = {
      id: 'vm-cx-res-norm',
      platform: 'openai',
      openai_degradation: {
        status: 'normal',
        consecutive_degraded: 0,
        degraded_threshold: 3,
        restricted: true,
      },
    }
    const resNormHtml = renderBadge(restrictedNormalCleared)
    expect(resNormHtml).toContain('data-openai-degradation="restricted"')
    expect(mainLabel(resNormHtml)).toBe('受限')
    expect(resNormHtml).not.toContain('status-ok')
    expect(resNormHtml).not.toContain('正常')
    expect(text(resNormHtml)).toContain('· 降智信号 0/3')
    // Round 3 item 3: 「降智信号 」 is a separate span so the phone list can hide it.
    expect(resNormHtml).toContain(
      '<span data-count-prefix="">降智信号 </span>0/3'
    )
    // Item 11: image key tag only when the field is explicitly true.
    expect(resNormHtml).not.toContain('生图可用')
    // Non-compact (detail page) spells out the cleared count; compact keeps it in the tooltip.
    expect(resNormHtml).not.toContain('计数已清零')
    expect(renderBadge(restrictedNormalCleared, false)).toContain(
      '计数已清零，等待定时探针确认恢复'
    )
    const restrictedNoField = renderBadge({
      ...restrictedNormalCleared,
      openai_degradation: {
        ...restrictedNormalCleared.openai_degradation!,
        image_key_available: false,
      },
    })
    expect(restrictedNoField).not.toContain('生图可用')

    const okHtml = renderBadge(normalCodex)
    expect(okHtml).toContain('data-openai-degradation="normal"')
    expect(mainLabel(okHtml)).toBe('正常')
    expect(okHtml).not.toContain('降智信号')

    // Item 7: unprobed Codex slots show a gray 「模型未探测」 (distinct from quota 「额度未探测」).
    for (const vm of [unprobedCodex, unknownCodex]) {
      const html = renderBadge(vm)
      expect(html).toContain('data-openai-degradation="unknown"')
      expect(mainLabel(html)).toBe('模型未探测')
    }
    // Round 3 item 2: the shared label is 「模型未探测」 and the tooltip doesn't double the prefix.
    expect(DEGRADATION_LABEL.unknown).toBe('模型未探测')
    const unknownTip = degradationTooltip(unknownCodex.openai_degradation)
    expect(unknownTip.split('\n')[0]).toBe(
      '模型未探测（unknown）：尚未完成有效降级探测'
    )
    expect(degradationTooltip(null)).toBe(
      '模型未探测：尚未执行 OpenAI 降级探测'
    )
    expect(unknownTip + degradationTooltip(null)).not.toContain('模型模型')
    // Claude and Gemini never show a degradation badge.
    expect(renderBadge(claudeVm)).toBe('')
    expect(renderBadge(geminiVm)).toBe('')
    // Tooltip: restricted first line, signal x/threshold, image key only when true, next scheduled check.
    const now = Date.parse('2026-12-21T00:00:00.000Z')
    const restrictedTip = degradationTooltip(
      {
        status: 'degraded',
        consecutive_degraded: 3,
        restricted: true,
        degraded_threshold: 3,
        image_key_available: true,
        scheduled_eligible: true,
        next_scheduled_probe_at: '2026-12-21T00:12:00.000Z',
      },
      now
    )
    expect(restrictedTip.split('\n')[0]).toContain('受限（restricted）')
    expect(restrictedTip).toContain('降智信号 3/3')
    expect(restrictedTip).toContain('生图专属密钥仍可用')
    expect(restrictedTip).toContain('下次定时检测：12 分钟后')
    expect(restrictedTip).not.toContain('需手动恢复')
    expect(restrictedTip).not.toContain('计数已清零')

    const clearedTip = degradationTooltip(
      {
        status: 'normal',
        consecutive_degraded: 0,
        restricted: true,
        degraded_threshold: 3,
        scheduled_eligible: true,
        next_scheduled_probe_at: '2026-12-21T00:05:00.000Z',
      },
      now
    )
    expect(clearedTip.split('\n')[0]).toBe(
      '受限（restricted）；最近探测：正常（normal）'
    )
    expect(clearedTip).not.toMatch(/^正常/)
    expect(clearedTip).toContain('计数已清零，等待定时探针确认恢复')
    // Item 11: missing image_key_available must not claim the key works.
    expect(clearedTip).not.toContain('生图专属密钥仍可用')
    expect(clearedTip).toContain('生图可用性未知')

    const normalTip = degradationTooltip(
      {
        status: 'normal',
        consecutive_degraded: 0,
        degraded_threshold: 3,
        scheduled_eligible: false,
      },
      now
    )
    expect(normalTip.split('\n')[0]).toMatch(/^正常（normal）/)
    expect(normalTip).toContain('降智信号 0/3')
    expect(normalTip).toContain('下次定时检测：仅手动')
    expect(normalTip).not.toContain('生图')
  })
  it('displays OpenAI session occupancy separately from live inflight request count in the scheduling panel', () => {
    const cappedCodex: Vm = {
      id: 'vm-cx-occ-1',
      name: 'codex-1',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      schedule_level: 5,
      schedule_level_mode: 'auto',
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 1,
      max_concurrency: 4,
      queue_depth: 1,
      session_active: 2,
      session_max: 6,
      online_sessions: 1,
      held_sessions: 1,
      max_primary_sessions: 3,
      max_subagents_per_session: 4,
      sessions: {
        active: 2,
        max: 6,
        idle_min: 5,
        items: [
          {
            index: 1,
            session_id: 'sess-codex-live-0001',
            state: 'active',
            inflight: 1,
          },
          {
            index: 2,
            session_id: 'sess-codex-held-0002',
            state: 'held',
            inflight: 0,
          },
        ],
      },
    }
    const schedHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <VmSchedulingBlock vm={cappedCodex} />
      </QueryClientProvider>
    )
    expect(schedHtml).toContain('会话占用')
    expect(schedHtml).toContain('2/6')
    expect(schedHtml).toContain('sess-cod…0001')
    expect(schedHtml).toContain('sess-cod…0002')
    expect(schedHtml).toContain('在线 1 · 保留中 1')
    expect(schedHtml).toContain('主会话上限')
    expect(schedHtml).toContain('每个主会话的子代理上限')
  })
})
