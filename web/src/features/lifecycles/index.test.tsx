import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type {
  AutoStopSummary,
  CredentialLifecycleEvent,
  CredentialLifecycleOverviewSummary,
  CredentialLifecycleSummary,
} from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  cancelGeminiAutoStop,
  cancelVmAutoStop,
  fetchCredentialLifecycleEvents,
  fetchCredentialLifecycles,
} from '@/lib/api'
import { setSession } from '@/lib/session'
import {
  AutoStopBadge,
  autoStopTooltip,
  formatAutoStopCountdown,
} from '@/features/vm/auto-stop-badge'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import { LifecyclesPage, resolveRangeSince } from './index'
import {
  EVENT_TYPE_FILTER_OPTIONS,
  lifecycleEndReasonLabel,
  lifecycleEventTypeMeta,
  lifecycleGeminiEnvId,
  lifecycleLoadSourceLabel,
  lifecycleStatusMeta,
} from './labels'

const queryState = vi.hoisted(() => ({
  role: 'user' as 'user' | 'admin' | 'super',
  policies: [] as Record<string, unknown>[],
  viewTabOverride: null as 'ledger' | 'events' | null,
  summary: null as CredentialLifecycleOverviewSummary | null,
  lifecycles: [] as CredentialLifecycleSummary[],
  events: [] as CredentialLifecycleEvent[],
  byEventType: {} as Record<string, number>,
  lastLedgerParams: null as Record<string, unknown> | null,
  lastEventsParams: null as Record<string, unknown> | null,
  ledgerCalls: [] as Record<string, unknown>[],
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    params,
  }: {
    children?: ReactNode
    params?: { id?: string }
  }) => <a href={params?.id ? `/vm/${params.id}` : '#'}>{children}</a>,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual =
    (await importOriginal()) as typeof import('@tanstack/react-query')
  return {
    ...actual,
    useQuery: ({ queryKey, ...options }: { queryKey: readonly unknown[] }) => {
      if (queryKey[1] === 'me') return { data: { role: queryState.role } }
      if (queryKey[1] === 'credential-lifecycles')
        queryState.policies.push(options)
      if (queryKey[1] === 'credential-lifecycles' && queryKey[2] === 'list') {
        queryState.lastLedgerParams = (queryKey[3] || {}) as Record<
          string,
          unknown
        >
        queryState.ledgerCalls.push(queryState.lastLedgerParams)
        return {
          data: {
            lifecycles: queryState.lifecycles,
            total: queryState.lifecycles.length,
            summary: queryState.summary,
          },
          isLoading: false,
          isFetching: false,
          isError: false,
          error: null,
          refetch: vi.fn(),
        }
      }
      if (queryKey[1] === 'credential-lifecycles' && queryKey[2] === 'events') {
        queryState.lastEventsParams = (queryKey[3] || {}) as Record<
          string,
          unknown
        >
        return {
          data: {
            events: queryState.events,
            total: queryState.events.length,
            by_event_type: queryState.byEventType,
          },
          isLoading: false,
          isFetching: false,
          isError: false,
          error: null,
          refetch: vi.fn(),
        }
      }
      return {
        data: undefined,
        isLoading: false,
        isFetching: false,
        isError: false,
        error: null,
        refetch: vi.fn(),
      }
    },
  }
})

const SAMPLE_SUMMARY: CredentialLifecycleOverviewSummary = {
  total_imported: 42,
  distinct_accounts: 31,
  by_status: {
    active: 18,
    swapped: 6,
    unloaded: 4,
    revoked: 5,
    banned: 3,
    disabled: 2,
    deleted: 3,
    migrated: 1,
  },
  dead_total: 8,
  by_provider: {
    anthropic: { total: 20, active: 10, dead: 4, unloaded: 2 },
    openai: { total: 12, active: 5, dead: 2, unloaded: 1 },
    gemini: { total: 10, active: 3, dead: 2, unloaded: 1 },
  },
  totals: {
    requests: 12500,
    success_requests: 12000,
    error_requests: 500,
    input_tokens: 1_000_000,
    output_tokens: 500_000,
    cache_read_tokens: 200_000,
    cache_creation_tokens: 100_000,
    total_tokens: 1_800_000,
    total_cost: 345.67,
    actual_cost: 345.67,
    active_ms: 86_400_000,
  },
}

const SAMPLE_BANNED_RECORD: CredentialLifecycleSummary = {
  lifecycle_id: 'lc-ban-01',
  credential_key: 'anthropic:org-ban',
  provider: 'anthropic',
  slot_id: 'vm-09',
  slot_code: 'c-09',
  email: 'banned@example.com',
  owner_user_id: 'u-1',
  load_source: 'oauth_import',
  status: 'banned',
  loaded_at: '2026-12-01T08:00:00Z',
  ended_at: '2026-12-02T10:30:00Z',
  end_reason: 'organization_disabled',
  end_detail: 'upstream 403 organization has been disabled',
  actor: 'system',
  active_ms: 95_400_000,
  requests: 250,
  success_requests: 240,
  error_requests: 10,
  total_tokens: 450_000,
  total_cost: 18.25,
}

const SAMPLE_EVENTS: CredentialLifecycleEvent[] = [
  {
    event_id: 'ev-1',
    lifecycle_id: 'lc-ban-01',
    credential_key: 'anthropic:org-ban',
    provider: 'anthropic',
    slot_id: 'vm-09',
    slot_code: 'c-09',
    email: 'banned@example.com',
    owner_user_id: 'u-1',
    event_type: 'auto_close_scheduled',
    reason: 'organization_disabled',
    detail: 'scheduled auto-stop in 3600s',
    actor: 'system',
    meta: { due_at: '2026-12-02T11:30:00Z', delay_sec: 3600 },
    created_at: '2026-12-02T10:30:01Z',
  },
  {
    event_id: 'ev-2',
    lifecycle_id: 'lc-ban-01',
    credential_key: 'anthropic:org-ban',
    provider: 'anthropic',
    slot_id: 'vm-09',
    slot_code: 'c-09',
    email: 'banned@example.com',
    owner_user_id: 'u-1',
    event_type: 'auto_close_cancelled',
    reason: 'operator_cancel',
    detail: null,
    actor: 'admin',
    meta: null,
    created_at: '2026-12-02T10:40:00Z',
  },
]

describe('lifecycle labels and single-slot panel', () => {
  it('maps banned status, terminal death reasons, and all 16 event types in Chinese', () => {
    expect(lifecycleStatusMeta('banned').label).toBe('已封禁')
    expect(lifecycleStatusMeta('banned').cls).toContain('--status-bad')
    expect(lifecycleEndReasonLabel('organization_disabled')).toBe('组织已停用')
    expect(lifecycleEndReasonLabel('account_tos_disabled')).toBe('违反条款封禁')
    expect(lifecycleEndReasonLabel('permanent_ban')).toBe('永久封禁')
    expect(lifecycleEndReasonLabel('owner_changed')).toBe('换租户，重新计费')
    expect(lifecycleLoadSourceLabel('owner_changed')).toBe('换租户，重新计费')
    expect(lifecycleEndReasonLabel('oauth_no_refresh')).toBe('无刷新令牌')
    expect(lifecycleEndReasonLabel('gemini_reimport_account_changed')).toBe(
      '重导换号'
    )
    expect(EVENT_TYPE_FILTER_OPTIONS).toHaveLength(16)
    for (const type of EVENT_TYPE_FILTER_OPTIONS) {
      const meta = lifecycleEventTypeMeta(type)
      expect(meta.label).not.toBe(type)
      expect(meta.label).not.toBe('未知事件')
    }
    // Contract A5: Gemini load sources, end reasons, navigation helper, and auto-disable wording
    expect(lifecycleLoadSourceLabel('gemini_oauth_import')).toBe(
      'Gemini OAuth 导入'
    )
    expect(lifecycleLoadSourceLabel('gemini_create')).toBe('Gemini 创建')
    expect(lifecycleLoadSourceLabel('manual_enable')).toBe('手动启用')
    expect(lifecycleEndReasonLabel('schedule_reopened')).toBe('已恢复调度')
    expect(lifecycleEndReasonLabel('credential_reimport')).toBe('重新导入凭证')
    expect(lifecycleEndReasonLabel('recovered_before_due')).toBe('到期前已恢复')
    expect(lifecycleGeminiEnvId('gemini:env-01', 'gemini')).toBe('env-01')
    expect(lifecycleGeminiEnvId('vm-01', 'anthropic')).toBeNull()
    expect(lifecycleEventTypeMeta('auto_closed', 'gemini').label).toBe(
      '已自动停用'
    )
    expect(lifecycleEventTypeMeta('auto_close_scheduled', 'gemini').label).toBe(
      '计划自动停用'
    )
    const gemPending: AutoStopSummary = {
      state: 'pending',
      reason: 'account_suspended',
      detected_at: '2026-12-06T00:00:00Z',
      due_at: '2026-12-06T00:30:00Z',
      stopped_at: null,
      cancelled_at: null,
      attempts: 0,
      last_error: null,
      remaining_sec: 1800,
    }
    expect(
      formatAutoStopCountdown(
        gemPending,
        Date.parse('2026-12-06T00:00:00Z'),
        true
      )
    ).toBe('30 分钟后自动停用')
    expect(autoStopTooltip(gemPending, true)).toContain('计划停用')
  })

  it('renders banned badge, load_source, actor, end_reason and end_detail in CredentialLifecyclePanel', () => {
    const html = renderToStaticMarkup(
      <CredentialLifecyclePanel lifecycle={SAMPLE_BANNED_RECORD} />
    )
    expect(html).toContain('已封禁')
    expect(html).toContain('OAuth 导入')
    expect(html).toContain('操作人：系统')
    expect(html).toContain('结束原因：组织已停用')
    expect(html).toContain('upstream 403 organization has been disabled')
  })
})

describe('LifecyclesPage KPI summary and ledger view', () => {
  beforeEach(() => {
    queryState.summary = SAMPLE_SUMMARY
    queryState.lifecycles = [SAMPLE_BANNED_RECORD]
    queryState.events = SAMPLE_EVENTS
    queryState.byEventType = {
      auto_close_scheduled: 1,
      auto_close_cancelled: 1,
    }
    queryState.ledgerCalls = []
    queryState.role = 'user'
    queryState.policies = []
  })

  it('renders KPI cards, provider breakdown, filter toolbar, and ledger rows', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LifecyclesPage />
      </QueryClientProvider>
    )
    expect(html).toContain('账号生命周期')
    expect(html).toContain('累计导入')
    expect(html).toContain('去重 31 个账号')
    expect(html).toContain('吊销 / 封禁')
    expect(html).toContain('吊销 5 · 封禁 3')
    expect(html).toContain('注销 / 卸载')
    expect(html).toContain('换号 / 迁移')
    expect(html).toContain('$345.67')
    expect(html).toContain('账号台账')
    expect(html).toContain('事件流水')
    expect(html).toContain('banned@example.com')
    expect(html).toContain('c-09')
    expect(html).toContain('组织已停用')
    expect(html).toContain('已封禁')
    expect(html).toContain('Claude')
    expect(html).toContain('Codex')
    expect(html).toContain('Gemini')
    expect(html).toContain('注销 / 卸载 / 停用')
    expect(html).toMatch(/data-kpi="unloaded"[\s\S]*?>9</)
    expect(queryState.ledgerCalls[0]).toMatchObject({
      time_field: 'active',
      include_summary: 1,
    })
  })

  it('revalidates tenant ledger and detail data and drops inactive cache entries', () => {
    renderToStaticMarkup(<LifecyclesPage />)
    expect(queryState.policies.length).toBeGreaterThan(0)
    for (const policy of queryState.policies) {
      expect(policy).toMatchObject({
        staleTime: 0,
        gcTime: 0,
        refetchOnWindowFocus: true,
        refetchInterval: 30_000,
      })
      expect(policy.placeholderData).toBeUndefined()
    }
  })

  it.each(['admin', 'super'] as const)(
    'keeps %s history on the normal cache policy',
    (role) => {
      queryState.role = role
      renderToStaticMarkup(<LifecyclesPage />)
      expect(queryState.policies[0].staleTime).toBe(15_000)
      expect(queryState.policies[0].refetchInterval).toBeUndefined()
    }
  )

  it('computes deterministic since timestamps for time ranges', () => {
    const fixedNow = Date.parse('2026-12-06T12:00:00Z')
    expect(resolveRangeSince('all', fixedNow)).toBeUndefined()
    expect(resolveRangeSince('7d', fixedNow)).toBe('2026-11-29T12:00:00.000Z')
    expect(resolveRangeSince('30d', fixedNow)).toBe('2026-11-06T12:00:00.000Z')
    expect(resolveRangeSince('today', fixedNow)).toBeTypeOf('string')
  })
})

describe('AutoStopBadge countdown, completed marker, and API endpoints', () => {
  const fixedNow = Date.parse('2026-12-06T10:00:00Z')
  const pendingAutoStop: AutoStopSummary = {
    state: 'pending',
    reason: 'oauth_revoked',
    detected_at: '2026-12-06T09:58:00Z',
    due_at: '2026-12-06T10:58:00Z',
    remaining_sec: 3480,
    stopped_at: null,
    cancelled_at: null,
    attempts: 0,
    last_error: null,
  }

  beforeEach(() => {
    const store = new Map<string, string>()
    vi.stubGlobal('location', {
      hostname: 'console.example',
      protocol: 'https:',
    })
    vi.stubGlobal('document', { cookie: '' })
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => store.get(k) ?? null,
      setItem: (k: string, v: string) => void store.set(k, v),
      removeItem: (k: string) => void store.delete(k),
      clear: () => store.clear(),
    })
    setSession('test-token')
  })

  afterEach(() => {
    vi.unstubAllGlobals()
  })

  it('formats remaining countdown text and tooltips accurately', () => {
    expect(formatAutoStopCountdown(pendingAutoStop, fixedNow)).toBe(
      '58 分钟后自动关机'
    )
    expect(
      formatAutoStopCountdown(
        { ...pendingAutoStop, due_at: '2026-12-06T11:15:00Z' },
        fixedNow
      )
    ).toBe('1 小时 15 分钟后自动关机')
    expect(
      formatAutoStopCountdown(
        { ...pendingAutoStop, due_at: '2026-12-06T10:00:25Z' },
        fixedNow
      )
    ).toBe('不足 1 分钟后自动关机')
    expect(autoStopTooltip(pendingAutoStop)).toContain('触发原因：OAuth 吊销')
  })

  it('renders cancel button only when permitted and hides cancelled state', () => {
    const withCancel = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <AutoStopBadge vmId='vm-01' autoStop={pendingAutoStop} canCancel />
      </QueryClientProvider>
    )
    expect(withCancel).toContain('取消自动关机')
    expect(withCancel).toContain('原因：OAuth 吊销')

    const readOnly = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <AutoStopBadge
          vmId='vm-01'
          autoStop={pendingAutoStop}
          canCancel={false}
        />
      </QueryClientProvider>
    )
    expect(readOnly).not.toContain('取消自动关机')
  })

  it('calls exact backend contract endpoints for lifecycles, events, and auto-stop cancel', async () => {
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      return new Response(
        JSON.stringify({
          ok: true,
          data: {
            url,
            method: init?.method || 'GET',
            cancelled: true,
            auto_stop: null,
          },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    })
    vi.stubGlobal('fetch', fetchMock)

    await fetchCredentialLifecycles({
      provider: 'anthropic',
      status: 'revoked,banned',
      q: 'test@example.com',
      sort: 'total_cost_desc',
      limit: 20,
      offset: 0,
    })
    await fetchCredentialLifecycleEvents({
      provider: 'gemini',
      event_type: 'auto_close_scheduled,auto_closed',
      limit: 50,
    })
    await cancelVmAutoStop('vm-09')
    await cancelGeminiAutoStop('gem-01')

    expect(fetchMock).toHaveBeenCalledTimes(4)
    expect(String(fetchMock.mock.calls[0]?.[0])).toBe(
      '/api/panel/credentials/lifecycles?provider=anthropic&status=revoked%2Cbanned&q=test%40example.com&sort=total_cost_desc&limit=20&offset=0&include_summary=1'
    )
    expect(String(fetchMock.mock.calls[1]?.[0])).toBe(
      '/api/panel/credentials/lifecycles/events?provider=gemini&event_type=auto_close_scheduled%2Cauto_closed&limit=50'
    )
    expect(String(fetchMock.mock.calls[2]?.[0])).toBe(
      '/api/panel/vms/vm-09/auto-stop/cancel'
    )
    expect(fetchMock.mock.calls[2]?.[1]?.method).toBe('POST')
    expect(String(fetchMock.mock.calls[3]?.[0])).toBe(
      '/api/panel/gemini/environments/gem-01/auto-stop/cancel'
    )
    expect(fetchMock.mock.calls[3]?.[1]?.method).toBe('POST')
  })

  it('renders concrete end_detail and active live unavailable details inline without requiring hover', () => {
    const activeBlockedRecord: CredentialLifecycleSummary = {
      lifecycle_id: 'lc-gem-active-blocked',
      credential_key: 'gemini:gem-02',
      provider: 'gemini',
      slot_id: 'gemini:gem-02',
      slot_code: 'g-02',
      email: 'gem02@example.com',
      load_source: 'gemini_oauth_import',
      status: 'active',
      loaded_at: '2026-12-10T08:00:00Z',
      requests: 12,
      success_requests: 10,
      error_requests: 2,
      total_tokens: 1200,
      total_cost: 0.42,
      current_availability: 'unavailable',
      current_health_reason: 'verification_required',
      current_health_detail:
        '403 VALIDATION_REQUIRED: verify account at Google',
    }
    queryState.summary = SAMPLE_SUMMARY
    queryState.lifecycles = [SAMPLE_BANNED_RECORD, activeBlockedRecord]

    const pageHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LifecyclesPage />
      </QueryClientProvider>
    )
    expect(pageHtml).toContain('upstream 403 organization has been disabled')
    expect(pageHtml).toContain('需 Google 账号验证')
    expect(pageHtml).toContain(
      '403 VALIDATION_REQUIRED: verify account at Google'
    )

    const panelHtml = renderToStaticMarkup(
      <CredentialLifecyclePanel lifecycle={activeBlockedRecord} />
    )
    expect(panelHtml).toContain('当前状态：需 Google 账号验证')
    expect(panelHtml).toContain(
      '403 VALIDATION_REQUIRED: verify account at Google'
    )
  })

  it('does not render benign valid/unknown/ok states as errors on healthy active lifecycles', () => {
    const healthyValidRecord: CredentialLifecycleSummary = {
      lifecycle_id: 'lc-gem-healthy-valid',
      credential_key: 'gemini:gem-03',
      provider: 'gemini',
      slot_id: 'gemini:gem-03',
      slot_code: 'g-03',
      email: 'gem03@example.com',
      load_source: 'gemini_oauth_import',
      status: 'active',
      last_state: 'valid',
      loaded_at: '2026-12-10T08:00:00Z',
      requests: 8,
      success_requests: 8,
      error_requests: 0,
      total_tokens: 800,
      total_cost: 0.12,
      current_availability: 'available',
      current_health_reason: 'valid',
    }
    queryState.summary = SAMPLE_SUMMARY
    queryState.lifecycles = [healthyValidRecord]

    const pageHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LifecyclesPage />
      </QueryClientProvider>
    )
    expect(pageHtml).not.toContain('当前异常')
    expect(pageHtml).not.toContain('>valid<')

    const panelHtml = renderToStaticMarkup(
      <CredentialLifecyclePanel lifecycle={healthyValidRecord} />
    )
    expect(panelHtml).not.toContain('当前状态：')
  })

  it('exposes semantic Tabs, accessible table caption/headers, search landmark, and native row detail buttons', () => {
    queryState.summary = SAMPLE_SUMMARY
    queryState.lifecycles = [SAMPLE_BANNED_RECORD]

    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LifecyclesPage />
      </QueryClientProvider>
    )
    expect(html).toContain('role="tabpanel"')
    expect(html).toContain('aria-label="生命周期视图"')
    expect(html).toContain(
      '<caption class="sr-only">账号生命周期台账列表</caption>'
    )
    expect(html).toContain('<th scope="col"')
    expect(html).toContain('<search')
    expect(html).toContain('aria-label="查看 banned@example.com 生命周期详情"')
    expect(html).toContain('pointer-coarse:after:min-h-11')
    expect(html).toContain('aria-label="上一页（已在第一页）"')
    expect(html).not.toContain('<tr class="cursor-pointer')
  })
})
