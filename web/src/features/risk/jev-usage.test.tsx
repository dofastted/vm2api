import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { RiskAuditPage } from './index'
import { JevUsagePanel } from './jev-usage'
import { usageMoney } from './jev-usage-format'
import { jevKeyStatusTone } from './model'
import { ModelSettings } from './model-settings'
import { RiskPolicyView } from './policy-view'
import { SessionBlockCopySettings } from './session-block-copy-settings'

const riskHarness = vi.hoisted(() => ({
  blockerStatus: 'idle' as 'idle' | 'blocked',
  proceedSpy: vi.fn(),
  resetSpy: vi.fn(),
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    isLoading?: boolean
    disabled?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
}))

vi.mock('@tanstack/react-router', () => ({
  useSearch: () => ({ view: 'status', rule: 'distill' }),
  useNavigate: () => vi.fn(),
  useBlocker: () =>
    riskHarness.blockerStatus === 'blocked'
      ? {
          status: 'blocked',
          next: { routeId: '/_authenticated/vm', search: {} },
          proceed: riskHarness.proceedSpy,
          reset: riskHarness.resetSpy,
        }
      : { status: 'idle' },
}))

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof riskHarness.confirmDialogs)[number]) => {
      riskHarness.confirmDialogs.push(props)
      return actual.ConfirmDialog(props as never)
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    children,
  }: {
    open?: boolean
    children?: ReactNode
  }) => (open ? <div data-slot='alert-dialog'>{children}</div> : null),
  AlertDialogContent: ({ children }: { children?: ReactNode }) => (
    <div data-slot='alert-dialog-content'>{children}</div>
  ),
  AlertDialogHeader: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogFooter: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogTitle: ({ children }: { children?: ReactNode }) => (
    <h2>{children}</h2>
  ),
  AlertDialogDescription: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogCancel: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => (
    <button type='button' disabled={disabled}>
      {children}
    </button>
  ),
}))

const refusalGuardsState = {
  isLoading: false,
  isError: false,
  error: null as Error | null,
  data: undefined as unknown,
}

const jevInterceptState = {
  isLoading: false,
  isError: false,
  error: null as Error | null,
  data: undefined as unknown,
}

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: { queryKey?: unknown[] }) =>
      options.queryKey?.[1] === 'refusal-guards'
        ? refusalGuardsState
        : options.queryKey?.[1] === 'jev-intercept'
          ? jevInterceptState
          : options.queryKey?.[1] === 'scheduler-pools'
            ? {
                data: [],
                isLoading: false,
                isError: false,
              }
            : {
                data: { items: [], rows: [], more: false },
                isLoading: false,
                isError: false,
              },
  }
})

const counts = {
  requests: 1,
  successful: 0,
  input_tokens: 0,
  output_tokens: 0,
  unknown_usage_requests: 1,
  estimated_cost_nano_usd: 0,
  unknown_cost_requests: 1,
}
function markup(errors = 0, open = true, exceeded = false) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: Infinity } },
  })
  client.setQueryData(['panel', 'jev-usage'], {
    pages: [
      {
        started_at: '2026-10-25T00:00:00.000Z',
        day: '2026-10-25',
        keys: [
          {
            number: 1,
            masked_key: 'demo********1234',
            key_fingerprint: 'abcdef123456',
            retired: false,
            requests: 1,
            successful: 0,
            estimated_cost_nano_usd: 0,
            unknown_cost_requests: 1,
            status: 'insufficient_balance',
            last_request_at: '2026-10-25T01:00:00.000Z',
            last_http_status: 402,
          },
        ],
        total: counts,
        today: counts,
        storage_errors_since_start: errors,
        rows: [
          {
            id: 'test-row',
            created_at: '2026-10-25T01:00:00.000Z',
            request_id: 'request-1',
            model: 'jev-1.14.0',
            key_fingerprint: 'abcdef123456',
            http_status: exceeded ? 400 : 402,
            outcome: exceeded ? 'max_tokens_exceeded' : 'http_error',
            duration_ms: 9,
            input_tokens: null,
            output_tokens: null,
            estimated_cost_nano_usd: null,
          },
        ],
        has_more: false,
        next_cursor: null,
      },
    ],
    pageParams: [null],
  })
  try {
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <JevUsagePanel defaultOpen={open} />
      </QueryClientProvider>
    )
  } finally {
    client.clear()
  }
}
describe('JEV usage display', () => {
  it('never formats missing cost as zero', () => {
    expect(usageMoney(null)).toBe('未知')
    expect(usageMoney(42000)).toBe('$0.00004200')
  })
  it('renders both summary and detail tables with masked keys and unknown usage for failed calls', () => {
    const html = markup()
    expect(html).not.toContain('abcdef123456')
    expect(html.match(/<table\b/g)).toHaveLength(2)
    expect(html.match(/demo\*{8}1234/g)).toHaveLength(2)
    expect(html).toContain('402')
    expect(html).toContain(jevKeyStatusTone('insufficient_balance').text)
    expect(html).not.toContain('余额暂不可查询')
    expect(html).toContain('未返回')
    expect(html).toContain('未知')
    expect(html).not.toContain('role="alert"')
  })
  it('distinguishes a confirmed context limit from generic HTTP failures', () => {
    expect(markup(0, true, true)).toContain('上下文超限')
    expect(markup()).not.toContain('上下文超限')
  })
  it('folds by default while keeping summary meta in the trigger', () => {
    const html = markup(0, false)
    expect(html).toContain('JEV 使用记录')
    expect(html).not.toContain('<table')
    expect(html).not.toContain('abcdef123456')
  })
  it('renders an alert banner when storage errors occurred', () => {
    const html = markup(2)
    expect(html).toContain('role="alert"')
    expect(html).toContain('2')
  })
  it('renders paused and cooling states with remaining seconds', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    client.setQueryData(['panel', 'jev-usage'], {
      pages: [
        {
          started_at: '2026-10-25T00:00:00.000Z',
          day: '2026-10-25',
          keys: [
            {
              number: 1,
              masked_key: 'auth********1111',
              key_fingerprint: '111111111111',
              retired: true,
              paused_reason: 'auth',
              seconds_left: null,
              requests: 1,
              successful: 1,
              estimated_cost_nano_usd: 0,
              unknown_cost_requests: 0,
              status: 'paused',
              last_request_at: '2026-10-25T01:00:00.000Z',
              last_http_status: 200,
            },
            {
              number: 2,
              masked_key: 'cool********2222',
              key_fingerprint: '222222222222',
              retired: true,
              paused_reason: 'overloaded',
              seconds_left: 24,
              last_probe_success_at: '2026-10-25T01:02:03.000Z',
              last_business_success_at: '2026-10-25T00:01:02.000Z',
              next_retry_at: '2026-10-25T01:03:04.000Z',
              requests: 1,
              successful: 1,
              estimated_cost_nano_usd: 0,
              unknown_cost_requests: 0,
              status: 'cooling',
              last_request_at: '2026-10-25T01:00:00.000Z',
              last_http_status: 529,
            },
          ],
          total: counts,
          today: counts,
          storage_errors_since_start: 0,
          fail_open_count_since_start: 37,
          rows: [],
          has_more: false,
          next_cursor: null,
        },
      ],
      pageParams: [null],
    })
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <JevUsagePanel defaultOpen />
        </QueryClientProvider>
      )
      expect(html).toContain(jevKeyStatusTone('paused').text)
      expect(html).toContain(
        jevKeyStatusTone('cooling', { seconds_left: 24 }).text
      )
      expect(html).toContain('529')
      expect(html).toMatch(/上次探测成功[^<]*09:02:03/)
      expect(html).toMatch(/上次业务判决成功[^<]*08:01:02/)
      expect(html).toMatch(/下次重试[^<]*09:03:04/)
      expect(html).toContain('故障放行 37 次')
      expect(html).not.toContain(`>${jevKeyStatusTone('normal').text}`)
    } finally {
      client.clear()
    }
  })
})

describe('session block copy settings', () => {
  it('displays default gentle examples and preset preview for gemini_upstream_unsupported', () => {
    refusalGuardsState.isLoading = false
    refusalGuardsState.isError = false
    refusalGuardsState.error = null
    refusalGuardsState.data = {
      risk_audit: {
        commercial_400_notice_enabled: true,
        commercial_400_preset: 'bilingual',
      },
      session_block_copy_scenarios: [
        { id: 'upstream_400', label: '上游 400 临时封锁（10 分钟）' },
        {
          id: 'gemini_upstream_unsupported',
          label: 'Gemini 上游不支持（10 分钟 · 400/404/413/422/内置工具）',
        },
      ],
      session_block_copy_presets: [
        {
          id: 'bilingual',
          label: '中英双语（国际商用）',
          description: '中英文对照返回',
          messages: {
            third_party_client: 'tp',
            flagged_session: 'flag',
            api_error_refusal: 'refusal',
            unable_to_respond: 'unable',
            upstream_400: '上游 400{category_suffix}{expires_suffix}',
            gemini_upstream_unsupported:
              '上游不支持{category_suffix}，当前会话已临时封锁{expires_suffix}。 / Upstream does not support this request{expires_suffix_en}.',
            jev_session: 'jev',
          },
        },
      ],
    }
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <SessionBlockCopySettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(html).toContain('上游 400 临时封锁（10 分钟）')
      expect(html).toContain(
        'Gemini 上游不支持（10 分钟 · 400/404/413/422/内置工具）'
      )
      expect(html).toContain(
        '上游不支持（上游拒绝内置工具调用），当前会话已临时封禁至 10 分钟后'
      )
      expect(html).toContain(
        '上游不支持（上游拒绝内置工具调用），当前会话已临时封锁（至 10 分钟后）。 / Upstream does not support this request for 10 minutes.'
      )
    } finally {
      client.clear()
    }
  })

  it('dynamically substitutes configured session_block_minutes and displays reasoning_extraction scenario', () => {
    refusalGuardsState.isLoading = false
    refusalGuardsState.isError = false
    refusalGuardsState.error = null
    refusalGuardsState.data = {
      risk_audit: {
        session_block_minutes: 1,
        commercial_400_notice_enabled: true,
        commercial_400_preset: 'bilingual',
      },
      session_block_copy_scenarios: [
        {
          id: 'reasoning_extraction',
          label: '推理提取违规（Reasoning Extraction）',
        },
        { id: 'upstream_400', label: '上游 400 临时封锁' },
        {
          id: 'gemini_upstream_unsupported',
          label: 'Gemini 上游不支持（400/404/413/422/内置工具）',
        },
      ],
      session_block_copy_presets: [
        {
          id: 'bilingual',
          label: '中英双语（国际商用）',
          description: '中英文对照返回',
          messages: {
            reasoning_extraction:
              '此会话触发推理提取违规，{punishment}。 / Reasoning extraction blocked.',
            upstream_400: '上游 400{category_suffix}{expires_suffix}',
            gemini_upstream_unsupported:
              '上游不支持{category_suffix}，当前会话已临时封锁{expires_suffix}。 / Upstream does not support this request{expires_suffix_en}.',
          },
        },
      ],
    }
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <SessionBlockCopySettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(html).toContain('推理提取违规（Reasoning Extraction）')
      expect(html).toContain('上游 400 临时封锁（1 分钟）')
      expect(html).toContain(
        'Gemini 上游不支持（1 分钟 · 400/404/413/422/内置工具）'
      )
      expect(html).toContain('当前会话已临时封禁至 1 分钟后')
      expect(html).toContain('for 1 minute.')
    } finally {
      client.clear()
    }
  })
})

describe('JEV single enable switch, provider single-select, and prescreen removal', () => {
  it('removes prescreen UI completely, renders single-select provider radio group, preserves TypeSafe long-context guards, and masks API keys', () => {
    jevInterceptState.isLoading = false
    jevInterceptState.isError = false
    jevInterceptState.error = null
    jevInterceptState.data = {
      enabled: false,
      hard_regex_enabled: true,
      provider: 'jev',
      base_url: 'https://api.typesafe.ai',
      model: 'jev-latest',
      timeout_ms: 4000,
      safety_instruction: '',
      safety_threshold: 0.5,
      block_if_below: true,
      fail_open: true,
      dedup_sec: 60,
      max_state_chars: 16000,
      endpoints: [],
      question_bank: [],
      builtin_questions: [],
      provider_profiles: {
        laya: {
          base_url: 'http://127.0.0.1:8000',
          model: '',
          api_key_set: true,
          api_key_count: 2,
        },
      },
    }
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelSettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(html).toContain('jev-1.16.0')
      expect(html).toContain('TypeSafe 长上下文')
      expect(html).toContain('max="64000"')
      expect(html).toContain('max="8000"')
      // Prescreen UI must be completely gone.
      expect(html).not.toContain('前置小模型预筛')
      expect(html).not.toContain('启用前置小模型预筛')
      expect(html).not.toContain('jev-prescreen-base-url')
      expect(html).not.toContain('jev-prescreen-api-key')
      expect(html).not.toContain('jev-prescreen-system-prompt')
      // Single-select provider radiogroup with preserved profile badge + builtin Safe-JEV badge.
      expect(html).toContain('data-testid="jev-provider-selector"')
      expect(html).toContain('role="radiogroup"')
      expect(html).toContain('已存 2 把 Key')
      expect(html).toContain('内置密钥')
      expect(html).not.toContain('type="password"')
      expect(html).toContain('masked-input')

      jevInterceptState.data = {
        ...(jevInterceptState.data as object),
        provider: 'laya',
        model: 'jev-1.16.0',
        endpoints: [
          { base_url: 'http://127.0.0.1:8000', keys: [] },
          { base_url: 'https://api.typesafe.ai', keys: [] },
        ],
        typesafe_long_context: true,
        max_state_chars: 180000,
        timeout_ms: 15000,
      }
      const nonTypeSafe = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelSettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(nonTypeSafe).not.toContain('TypeSafe 长上下文')
      expect(nonTypeSafe).toContain('value="64000"')
      expect(nonTypeSafe).toContain('value="8000"')

      jevInterceptState.data = {
        ...(jevInterceptState.data as object),
        provider: 'jev',
        endpoints: [
          { base_url: 'https://api.typesafe.ai', keys: [] },
          { base_url: 'https://api.us.typesafe.ai/v1', keys: [] },
        ],
        legacy_mixed_notice: {
          active_provider: 'jev',
          separated_provider: 'safe_jev',
          separated_endpoints: ['https://jevtest.tersemind.cn'],
          active_endpoints_empty: false,
          message:
            '检测到升级前的混用配置：已保留当前选中的「Jev」且未改变拦截开关，已自动隔离非本服务商地址（https://jevtest.tersemind.cn）。',
        },
      }
      const longCtxAndNotice = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelSettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(longCtxAndNotice).toContain('max="200000"')
      expect(longCtxAndNotice).toContain('max="30000"')
      expect(longCtxAndNotice).toContain('value="180000"')
      expect(longCtxAndNotice).toContain(
        'data-testid="jev-legacy-mixed-notice"'
      )
      expect(longCtxAndNotice).toContain('data-testid="jev-legacy-mixed-save"')
      expect(longCtxAndNotice).toContain('保存新格式')
      expect(longCtxAndNotice).toContain('已自动隔离升级前的混用服务商配置')
      expect(longCtxAndNotice).toContain('https://jevtest.tersemind.cn')
    } finally {
      client.clear()
    }
  })

  it('renders exactly one JEV enable switch across the entire RiskPolicyView page', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    const prevRefusal = refusalGuardsState.data
    const prevJev = jevInterceptState.data
    refusalGuardsState.isLoading = false
    refusalGuardsState.isError = false
    refusalGuardsState.error = null
    jevInterceptState.isLoading = false
    jevInterceptState.isError = false
    jevInterceptState.error = null
    refusalGuardsState.data = {
      enabled: true,
      similarity_enabled: false,
      similarity: 90,
      device_block_enabled: true,
      session_block_enabled: true,
      count: 0,
      items: [],
      device_count: 0,
      devices: [],
      session_count: 0,
      sessions: [],
      risk_audit: {
        ban_steps: [10, 30, 1440, 0],
        blocked_tools: [],
        block_system_prompt_rewrite: true,
        upstream_policy_phrases: [],
        downgrade_pool: '',
        downgrade_endpoint: '',
        downgrade_model: '',
        route_margin: 0.15,
        model_margin: 0.05,
        hard_rules_enabled: true,
        auto_backfill_enabled: false,
      },
    }
    jevInterceptState.data = {
      enabled: true,
      hard_regex_enabled: true,
      provider: 'jev',
      base_url: 'https://api.typesafe.ai',
      model: 'jev-latest',
      timeout_ms: 4000,
      safety_instruction: '',
      safety_threshold: 0.5,
      block_if_below: true,
      fail_open: true,
      dedup_sec: 60,
      max_state_chars: 16000,
      expand_base64: true,
      strip_reminders: true,
      openai_platform_enabled: false,
      account_platform_plans: [],
      account_types: [],
      account_plan_types: [],
      account_ids: [],
      api_key_set: true,
      api_key_count: 1,
      categories: [],
      patterns: [],
    }
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskPolicyView focusRule={null} onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      const jevEnableSwitches =
        html.match(/aria-label="启用 JEV 决策模型"/g) ?? []
      expect(jevEnableSwitches).toHaveLength(1)
      expect(html).not.toContain('前置小模型预筛')
      expect(html).not.toContain('启用前置小模型预筛')
    } finally {
      refusalGuardsState.data = prevRefusal
      jevInterceptState.data = prevJev
      client.clear()
    }
  })

  it('replaces window.confirm leave prompt on RiskAuditPage with ConfirmDialog', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    const prevRefusal = refusalGuardsState.data
    refusalGuardsState.data = undefined
    riskHarness.confirmDialogs.length = 0
    riskHarness.proceedSpy.mockReset()
    riskHarness.resetSpy.mockReset()

    try {
      riskHarness.blockerStatus = 'idle'
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskAuditPage />
        </QueryClientProvider>
      )
      expect(
        riskHarness.confirmDialogs[riskHarness.confirmDialogs.length - 1]?.open
      ).toBe(false)

      riskHarness.blockerStatus = 'blocked'
      const blockedHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskAuditPage />
        </QueryClientProvider>
      )
      const dialog =
        riskHarness.confirmDialogs[riskHarness.confirmDialogs.length - 1]
      expect(dialog?.open).toBe(true)
      expect(dialog?.title).toBe('放弃未保存的修改？')
      expect(blockedHtml).toContain(
        '有未保存的修改。离开会丢弃这些修改，确认离开？'
      )
      dialog?.onOpenChange(false)
      expect(riskHarness.resetSpy).toHaveBeenCalledTimes(1)
      dialog?.handleConfirm?.()
      expect(riskHarness.proceedSpy).toHaveBeenCalledTimes(1)
    } finally {
      refusalGuardsState.data = prevRefusal
      riskHarness.blockerStatus = 'idle'
      client.clear()
    }
  })

  it('renders upstream 400 similarity (default off, 95%) and cluster high-risk RPM (default off, no Device ID) in RiskPolicyView', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    const prevRefusal = refusalGuardsState.data
    const prevJev = jevInterceptState.data
    refusalGuardsState.isLoading = false
    refusalGuardsState.isError = false
    refusalGuardsState.error = null
    jevInterceptState.isLoading = false
    jevInterceptState.isError = false
    jevInterceptState.error = null
    jevInterceptState.data = {
      enabled: false,
      hard_regex_enabled: true,
      provider: 'jev',
      base_url: '',
      model: 'jev-latest',
      timeout_ms: 4000,
      safety_instruction: '',
      safety_threshold: 0.5,
      block_if_below: true,
      fail_open: true,
      dedup_sec: 60,
      max_state_chars: 12000,
      expand_base64: true,
      strip_reminders: true,
      openai_platform_enabled: false,
      account_platform_plans: [],
      account_types: [],
      account_plan_types: [],
      account_ids: [],
      api_key_set: false,
      api_key_count: 0,
      categories: [],
      patterns: [],
    }

    try {
      // 1. Omitted policy fields default OFF with 95% threshold and 20 / 60s cluster limits.
      refusalGuardsState.data = {
        enabled: true,
        similarity_enabled: false,
        similarity: 90,
        device_block_enabled: true,
        session_block_enabled: true,
        count: 0,
        items: [],
        device_count: 0,
        devices: [],
        session_count: 0,
        sessions: [],
        risk_audit: {
          ban_steps: [10, 30, 1440, 0],
          blocked_tools: [],
          block_system_prompt_rewrite: true,
          upstream_policy_phrases: [],
          downgrade_pool: '',
          downgrade_endpoint: '',
          downgrade_model: '',
          route_margin: 0.15,
          model_margin: 0.05,
          hard_rules_enabled: true,
          auto_backfill_enabled: false,
        },
      }
      const defaultHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskPolicyView focusRule={null} onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(defaultHtml).toContain('上游真实 400 自动相似拦截')
      expect(defaultHtml).toContain('400 自动相似拦截阈值 (%)')
      expect(defaultHtml).toMatch(
        /<button[^>]*role="switch"[^>]*aria-checked="false"[^>]*aria-label="上游真实 400 自动相似拦截"/
      )
      expect(defaultHtml).toMatch(
        /role="radio"[^>]*aria-checked="true"[^>]*>95%</
      )
      expect(defaultHtml).toContain('min="60"')
      expect(defaultHtml).toContain('max="100"')
      expect(defaultHtml).toContain('⑦ 高危集群 RPM 限流')
      expect(defaultHtml).toContain('不会因单次命中把整把 API Key 限速')
      expect(defaultHtml).toContain('不需要 Device ID')
      expect(defaultHtml).toMatch(
        /<button[^>]*role="switch"[^>]*aria-checked="false"[^>]*aria-label="⑦ 高危集群 RPM 限流"/
      )

      // 2. Enabled policy reflects custom threshold (85%) and enabled cluster high-risk RPM.
      refusalGuardsState.data = {
        ...(refusalGuardsState.data as Record<string, unknown>),
        risk_audit: {
          ...(
            refusalGuardsState.data as { risk_audit: Record<string, unknown> }
          ).risk_audit,
          upstream_400_similarity_enabled: true,
          upstream_400_similarity_threshold: 85,
          hard_rules: {
            high_risk_rpm_enabled: true,
            high_risk_max_rpm: 15,
            high_risk_rpm_window_sec: 120,
          },
        },
      }
      const enabledHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskPolicyView focusRule={null} onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(enabledHtml).toMatch(
        /<button[^>]*role="switch"[^>]*aria-checked="true"[^>]*aria-label="上游真实 400 自动相似拦截"/
      )
      expect(enabledHtml).toMatch(
        /role="radio"[^>]*aria-checked="true"[^>]*>85%</
      )
      expect(enabledHtml).toMatch(
        /<button[^>]*role="switch"[^>]*aria-checked="true"[^>]*aria-label="⑦ 高危集群 RPM 限流"/
      )
      expect(enabledHtml).toContain('value="15"')
      expect(enabledHtml).toContain('value="120"')
    } finally {
      refusalGuardsState.data = prevRefusal
      jevInterceptState.data = prevJev
      client.clear()
    }
  })

  it('renders Safe-JEV testing preset, consent notice, feedback key count, and telemetry stats in ModelSettings', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    const prevJev = jevInterceptState.data
    jevInterceptState.isLoading = false
    jevInterceptState.isError = false
    jevInterceptState.error = null
    const baseSafeJev = {
      consent_accepted: true,
      consent_version: 'safe-jev-test-v2',
      consent_required_version: 'safe-jev-test-v2',
      consent_reconfirm_required: false,
      consent_text:
        'Safe-JEV 为内置密钥的免费第三方测试判定服务，启用前请确认：\n1. 判定时，待审核文本将发送至 jevtest.tersemind.cn。\n2. 启用后自动生效：经 Safe-JEV 放行、随后被 Anthropic 以内容策略拒绝的请求，会自动上传脱敏后的完整对话、系统提示、工具内容与上游报错，对方会保存并用于模型训练。\n3. 数据回传是免费使用 Safe-JEV 的必要条件，不能单独关闭；不同意请勿启用。\n4. 以上条款适用于审核范围内的所有请求（含下游用户请求），数据一旦发出无法撤回。',
      feedback_active: true,
      builtin_key_configured: true,
      builtin_key_invalid: false,
      stats: { sent: 7, failed: 1, dropped: 2, queued: 0 },
    }
    const baseData = {
      enabled: true,
      hard_regex_enabled: true,
      provider: 'safe_jev',
      base_url: 'https://jevtest.tersemind.cn',
      model: 'M84',
      timeout_ms: 4000,
      safety_instruction: '',
      safety_threshold: 0.5,
      block_if_below: true,
      fail_open: true,
      dedup_sec: 60,
      max_state_chars: 16000,
      expand_base64: true,
      strip_reminders: true,
      openai_platform_enabled: false,
      account_platform_plans: [],
      account_types: [],
      account_plan_types: [],
      account_ids: [],
      api_key_set: true,
      api_key_count: 1,
      question_ids: ['safety'],
      categories: [],
      patterns: [],
      safe_jev: baseSafeJev,
    }
    jevInterceptState.data = baseData

    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelSettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(html).toContain('Safe-JEV（测试用）')
      expect(html).toContain('测试用')
      expect(html).toContain('jevtest.tersemind.cn')
      expect(html).toContain('内置密钥')
      expect(html).toContain('Anthropic')
      expect(html).toContain('不能单独关闭')
      expect(html).toContain('无法撤回')
      expect(html).toContain('已生效（随 Safe-JEV 自动开启）')
      expect(html).toContain('成功 7 · 失败 1 · 丢弃 2')
      expect(html).not.toContain('id="jev-base-')
      expect(html).not.toContain('id="jev-key-')
      expect(html).not.toContain('id="jev-model"')
      expect(html).not.toContain('获取模型')
      expect(html).not.toContain('开启上游内容策略拒绝回传')
      expect(html).not.toContain('允许回传的 API Key')
      expect(html).not.toContain('添加 Safe-JEV（测试用）')

      jevInterceptState.data = {
        ...baseData,
        safe_jev: {
          ...baseSafeJev,
          consent_accepted: false,
          consent_version: 'safe-jev-test-v1',
          consent_reconfirm_required: true,
          feedback_active: false,
          builtin_key_invalid: true,
          builtin_key_http_status: 403,
          builtin_key_error_message:
            'Safe-JEV 内置密钥已失效（HTTP 403），请升级版本',
        },
      }
      const htmlReconfirm = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <ModelSettings onDirtyChange={() => {}} />
        </QueryClientProvider>
      )
      expect(htmlReconfirm).toContain('Safe-JEV 条款已更新，需要重新确认')
      expect(htmlReconfirm).toContain('待重新确认条款')
      expect(htmlReconfirm).toContain(
        'Safe-JEV 内置密钥已失效（HTTP 403），请升级版本'
      )
    } finally {
      jevInterceptState.data = prevJev
      client.clear()
    }
  })

  it('shows discoverable Free JEV banner on RiskAuditPage when JEV is disabled and hides it once enabled', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: Infinity } },
    })
    const prevJev = jevInterceptState.data
    const prevRefusal = refusalGuardsState.data
    jevInterceptState.isLoading = false
    jevInterceptState.isError = false
    jevInterceptState.error = null
    refusalGuardsState.isLoading = false
    refusalGuardsState.isError = false
    refusalGuardsState.error = null
    refusalGuardsState.data = {
      enabled: true,
      count: 0,
      items: [],
      device_count: 0,
      devices: [],
      session_count: 0,
      sessions: [],
      risk_audit: {
        ban_steps: [10, 30, 1440, 0],
        blocked_tools: [],
        upstream_policy_phrases: [],
        hard_rules_enabled: true,
      },
    }
    const disabledJev = {
      enabled: false,
      hard_regex_enabled: true,
      provider: 'jev',
      base_url: '',
      model: 'jev-latest',
      timeout_ms: 4000,
      safety_instruction: '',
      safety_threshold: 0.5,
      block_if_below: true,
      fail_open: true,
      dedup_sec: 60,
      max_state_chars: 16000,
      expand_base64: true,
      strip_reminders: true,
      openai_platform_enabled: false,
      account_platform_plans: [],
      account_types: [],
      account_plan_types: [],
      account_ids: [],
      api_key_set: false,
      api_key_count: 0,
      question_ids: ['usage_policy', 'nsfw', 'abuse', 'distill'],
      categories: [],
      patterns: [],
      safe_jev: {
        consent_accepted: false,
        consent_version: '',
        consent_required_version: 'safe-jev-test-v2',
        consent_reconfirm_required: false,
        consent_text:
          'Safe-JEV 为内置密钥的免费第三方测试判定服务，启用前请确认：\n1. 判定时，待审核文本将发送至 jevtest.tersemind.cn。\n2. 启用后自动生效：经 Safe-JEV 放行、随后被 Anthropic 以内容策略拒绝的请求，会自动上传脱敏后的完整对话、系统提示、工具内容与上游报错，对方会保存并用于模型训练。\n3. 数据回传是免费使用 Safe-JEV 的必要条件，不能单独关闭；不同意请勿启用。\n4. 以上条款适用于审核范围内的所有请求（含下游用户请求），数据一旦发出无法撤回。',
        feedback_active: false,
        builtin_key_configured: true,
        builtin_key_invalid: false,
        stats: { sent: 0, failed: 0, dropped: 0, queued: 0 },
      },
    }

    try {
      jevInterceptState.data = disabledJev
      const disabledHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskAuditPage />
        </QueryClientProvider>
      )
      expect(disabledHtml).toContain('data-testid="free-jev-banner"')
      expect(disabledHtml).toContain('免费 JEV')
      expect(disabledHtml).toContain('免填地址与密钥')
      expect(disabledHtml).toContain('确认条款')

      jevInterceptState.data = {
        ...disabledJev,
        enabled: true,
        provider: 'safe_jev',
      }
      const enabledHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RiskAuditPage />
        </QueryClientProvider>
      )
      expect(enabledHtml).not.toContain('data-testid="free-jev-banner"')
    } finally {
      jevInterceptState.data = prevJev
      refusalGuardsState.data = prevRefusal
      client.clear()
    }
  })
})
