import type { UsageLogRow } from '@/types/panel-usage-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { TooltipProvider } from '@/components/ui/tooltip'
import { ModelDisplayWithRedirect } from '../log-cells'
import { SummaryTab } from './summary-tab'

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    to,
    search,
  }: {
    children?: React.ReactNode
    to: string
    search?: Record<string, string>
  }) => {
    const query = new URLSearchParams(search).toString()
    return <a href={query ? `${to}?${query}` : to}>{children}</a>
  },
}))

function baseRow(overrides: Partial<UsageLogRow> = {}): UsageLogRow {
  return {
    id: 'log_1',
    requestId: 'req_1',
    createdAt: '2026-11-26T00:00:00.000Z',
    userId: null,
    userName: null,
    keyId: null,
    keyName: null,
    sessionId: null,
    clientSessionId: null,
    inboundDeviceId: null,
    upstreamStatus: 409,
    providerName: null,
    accountId: null,
    vmId: 'vm-11',
    vmName: 'Slot 11',
    model: 'claude-sonnet-4-6',
    originalModel: 'claude-sonnet-4-6',
    actualResponseModel: null,
    modelMismatch: 0,
    endpoint: '/v1/messages',
    protocol: 'anthropic.messages',
    method: 'POST',
    statusCode: 409,
    logMode: 'normal',
    inputTokens: 0,
    outputTokens: 0,
    cacheCreationInputTokens: 0,
    cacheReadInputTokens: 0,
    cacheCreation5mInputTokens: 0,
    cacheCreation1hInputTokens: 0,
    cacheTtlApplied: null,
    totalTokens: 0,
    costUsd: null,
    actualCostUsd: null,
    groupCostMultiplier: null,
    costBreakdown: null,
    durationMs: 120,
    firstByteMs: null,
    ttftMs: null,
    generationMs: null,
    stopReason: null,
    attemptCount: 1,
    finalState: 'rejected',
    via: 'rust-kernel',
    stream: false,
    hasTools: false,
    serviceTier: null,
    upstreamServiceTier: null,
    speed: null,
    context1mApplied: null,
    reasoningEffort: null,
    errorClass: 'request',
    errorLabel: '请求格式',
    errorOwner: 'client',
    errorCode: 'partial_provider_output_nonretryable',
    errorMessage: 'Provider output interrupted',
    upstreamType: 'partial_provider_output_nonretryable',
    errorDetails: {
      upstream_type: 'partial_provider_output_nonretryable',
      retryable: false,
      prior_reason: 'client_cancelled',
      interrupted_at: 1795495209,
      retry_after_sec: 20,
      recovery_attempts: 1,
      max_recoveries: 2,
      recovery_exhausted: false,
    },
    jevState: null,
    blockedBy: null,
    blockedReason: null,
    userAgent: null,
    clientIp: null,
    apiKeyPresented: null,
    specialSettings: [],
    providerChain: [],
    ...overrides,
  }
}

describe('SummaryTab structured error diagnostics (#1845)', () => {
  it('shows locked image counts and the reason when reported usage is incomplete', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          scrollToRedirect={false}
          row={baseRow({
            costBreakdown: {
              input: null,
              output: null,
              cacheRead: null,
              cacheCreation: null,
              baseTotal: null,
              groupMultiplier: 1,
              pricingModel: null,
              imageBilling: {
                mode: 'actual',
                requested_n: 4,
                delivered_images: 0,
                charged_requests: 0,
                usage_present: false,
                outcome: 'usage_incomplete',
                actual_usd: null,
              },
            },
          })}
        />
      </TooltipProvider>
    )
    expect(html).toContain('生图账单')
    expect(html).toContain('申请 4 张')
    expect(html).toContain('未扣费')
    expect(html).toContain('usage_incomplete')
  })
  it('renders upstreamType and #1705 errorDetails badges in normal mode', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab row={baseRow()} scrollToRedirect={false} />
      </TooltipProvider>
    )
    expect(html).toContain('partial_provider_output_nonretryable')
    expect(html).toContain('prior_reason=client_cancelled')
    expect(html).toContain('retry_after_sec=20')
    expect(html).toContain('recovery_attempts=1')
    expect(html).toContain('max_recoveries=2')
    expect(html).toContain('recovery_exhausted=false')
  })

  it('renders risk audit card with disguised 429, gate_miss, JEV scores (including distill), and deduplicates raw errorDetails', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 429,
            via: 'jev',
            finalState: 'policy_blocked',
            errorCode: 'policy_blocked',
            inboundDeviceId: 'dev-audit-01',
            clientSessionId: 'sess-audit-01',
            jevState: 'user: sample context',
            errorDetails: {
              gate_miss: true,
              risk_bucket: 'policy_suspect',
              jev_score_usage_policy: 0.91,
              jev_score_abuse: 0.12,
              jev_score_distill: 0.35,
            },
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toContain('风控与审核裁决')
    expect(html).toContain('429（伪装负载）')
    expect(html).toContain('内部裁决 jev')
    expect(html).toContain('前置放行后上游拒答（漏放）')
    expect(html).toContain('使用政策: 0.91')
    expect(html).toContain('破限与攻击: 0.12')
    expect(html).toContain('思维链提取与蒸馏: 0.35')
    expect(html).not.toContain('低于 0.50 拦截')
    expect(html).not.toContain('POST 给模型的')
    expect(html).not.toContain('jev_score_usage_policy=')
    expect(html).not.toContain('risk_bucket=policy_suspect')
    expect(html).not.toContain('gate_miss=true')
    expect(html).toContain('dev-audit-01')
    expect(html).toContain('sess-audit-01')
  })

  it('renders upstream 400 classification category and action badges in risk audit card while keeping non-risk errorDetails', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 400,
            upstreamStatus: 400,
            via: 'go-worker-pool',
            finalState: 'upstream_error',
            errorCode: 'upstream_invalid_request',
            errorDetails: {
              risk_bucket: 'protocol',
              upstream_400_category: 'tool_pair_broken',
              upstream_400_action: 'session_10m',
              punishment: 'session_10m_400',
            },
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toContain('400 分类：工具调用历史配对损坏')
    expect(html).toContain('已封锁会话 10 分钟')
    expect(html).toContain('punishment=session_10m_400')
    expect(html).not.toContain('upstream_400_category=tool_pair_broken')
    expect(html).not.toContain('upstream_400_action=session_10m')
  })

  it('renders 0 instead of dash for cache creation when cacheCreationInputTokens is null on cached Codex/Gemini rows', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'verified',
            errorCode: null,
            errorDetails: null,
            model: 'gpt-5.4',
            originalModel: 'gpt-5.4',
            endpoint: '/v1/responses',
            protocol: 'openai.responses',
            inputTokens: 823,
            outputTokens: 58,
            cacheCreationInputTokens: null,
            cacheReadInputTokens: 2400,
            totalTokens: 3281,
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toContain('缓存写入')
    expect(html).toMatch(
      /缓存写入<\/div><div class="font-mono text-sm font-semibold">0<\/div>/
    )

    const withWriteHtml = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'verified',
            errorCode: null,
            errorDetails: null,
            model: 'gemini-4-neon',
            originalModel: 'gemini-4-neon',
            inputTokens: 300,
            outputTokens: 60,
            cacheCreationInputTokens: 1500,
            cacheReadInputTokens: 700,
            totalTokens: 2560,
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(withWriteHtml).toMatch(
      /缓存写入<\/div><div class="font-mono text-sm font-semibold">1\.5K<\/div>/
    )
  })

  it('shows actual loaded tokens in overview and non-billing hint while keeping billed inputTokens untouched', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            finalState: 'verified',
            model: 'claude-sonnet-5-5',
            inputTokens: 13,
            actualInputTokens: 12413,
            outputTokens: 20,
            cacheCreationInputTokens: 0,
            cacheReadInputTokens: 0,
            totalTokens: 33,
            costUsd: 0.001,
            actualCostUsd: 0.001,
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toMatch(
      /总令牌数<\/span><\/div><div class="font-mono text-sm font-semibold">12\.43K<\/div>/
    )
    expect(html).toContain('13 tokens')
    expect(html).toContain('实际加载输入（含注入提示词，不计费）')
    expect(html).toContain('12.41K tokens')
  })

  it('renders committed 2xx failure as 流内失败 instead of green OK, displays slot code + email, and safely serializes object errorDetails', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            finalState: 'incomplete',
            stopReason: 'end_turn',
            via: 'craggemini',
            vmId: 'gemini:gemini-abc',
            vmCode: 'g-01',
            vmEmail: 'gem@example.com',
            errorLabel: '流内中断',
            errorDetails: {
              nested: { reason: 'timeout' },
            } as unknown as UsageLogRow['errorDetails'],
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toContain('流内失败')
    expect(html).not.toContain('>OK<')
    expect(html).toContain('g-01')
    expect(html).toContain('gem@example.com')
    expect(html).not.toContain('[object Object]')
    expect(html).toContain('{&quot;reason&quot;:&quot;timeout&quot;}')
    expect(html).toContain('正常结束 (end_turn)')
    expect(html).toContain('CRAGGemini (craggemini)')
  })

  it('treats historical local 200 short-circuit finalState values such as health-cache as OK instead of committed failure', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'health-cache',
            via: 'health-cache',
            stopReason: 'end_turn',
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toContain('>OK<')
    expect(html).toContain('请求成功完成')
    expect(html).not.toContain('流内失败')
    expect(html).not.toContain('下游已提交 2xx，但流内终态失败')
  })

  describe('foreign session verdict', () => {
    const summary = (values: Partial<UsageLogRow>) =>
      renderToStaticMarkup(
        <TooltipProvider>
          <SummaryTab row={baseRow(values)} scrollToRedirect={false} />
        </TooltipProvider>
      )

    it('places the observation after thinking effort, including on an existing gateway verdict', () => {
      const html = summary({
        statusCode: 200,
        errorCode: null,
        reasoningEffort: 'high',
        intercept: {
          kind: 'pass',
          by: 'jev',
          foreign_session: 'unknown_history',
        },
      })
      expect(html).toMatch(
        /思考强度.*外来会话<.*历史未验证 · 观察放行.*客户端信息/
      )
    })

    it('shows lookup failure without thinking effort and does not imply unknown history', () => {
      const html = summary({
        intercept: {
          kind: 'pass',
          by: 'foreign_session',
          foreign_session: 'lookup_failed',
        },
      })
      expect(html).toMatch(/会话信息.*会话查询失败 · 观察放行.*客户端信息/)
      expect(html).not.toContain('历史未验证')
    })

    it.each([
      ['foreign_session_rejected', null, '历史未验证 · 已拒绝'],
      [null, 'session_verification_unavailable', '验证服务不可用 · 可重试'],
      [null, null, '验证未通过 · 已拦截'],
    ] as const)(
      'distinguishes blocks by code %s or final state %s',
      (errorCode, finalState, label) => {
        const html = summary({
          errorCode,
          finalState,
          intercept: { kind: 'block', by: 'foreign_session' },
        })
        expect(html).toContain(label)
        expect(html).not.toContain('观察放行')
      }
    )

    it('does not infer a verdict from an unrelated block or status code', () => {
      expect(
        summary({ statusCode: 400, intercept: { kind: 'block', by: 'jev' } })
      ).not.toContain('外来会话')
    })
  })

  it('renders requested/actual thinking effort mapping (ultra/xhigh) styled by actual effort', () => {
    const mappedHtml = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'verified',
            errorCode: null,
            errorDetails: null,
            model: 'gemini-4-hydrogen',
            originalModel: 'gemini-4-hydrogen',
            actualResponseModel: 'gemini-4-hydrogen',
            reasoningEffort: 'ultra',
            actualReasoningEffort: 'xhigh',
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(mappedHtml).toContain('思考强度')
    expect(mappedHtml).toContain('text-red-700')
    expect(mappedHtml).toMatch(/ultra<\/span><span[^>]*>\/<\/span><span>xhigh/)

    const nativeUltraHtml = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'verified',
            errorCode: null,
            errorDetails: null,
            model: 'gpt-6.2-sol',
            originalModel: 'gpt-6.2-sol',
            actualResponseModel: 'gpt-6.2-sol',
            reasoningEffort: 'ultra',
            actualReasoningEffort: 'ultra',
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(nativeUltraHtml).toContain('text-purple-800')
    expect(nativeUltraHtml).toContain('>ultra<')
    expect(nativeUltraHtml).not.toContain('ultra/xhigh')
  })

  it('renders codex degradation notice card and table badge without showing a fake error section on 200 degraded rows', () => {
    const degradedRow = baseRow({
      statusCode: 200,
      upstreamStatus: 200,
      finalState: 'verified',
      errorCode: null,
      errorMessage: null,
      upstreamType: null,
      errorOwner: null,
      model: 'gpt-6.3-astra',
      originalModel: 'gpt-6.3-astra',
      actualResponseModel: 'gpt-6.3-astra',
      codexDegradation: {
        degraded: true,
        reason: 'safety_buffering_absent_and_top_p_098',
        detail: 'HTTP 响应缺少 x-codex-safety-buffering-enabled 且 top_p=0.98',
        model: 'gpt-6.3-astra',
        safetyBufferingEnabled: null,
        observedTopP: 0.98,
        transport: 'http-sse',
      },
      errorDetails: {
        codex_degraded: true,
        codex_degraded_reason: 'safety_buffering_absent_and_top_p_098',
        codex_degraded_detail:
          'HTTP 响应缺少 x-codex-safety-buffering-enabled 且 top_p=0.98',
        codex_observed_top_p: 0.98,
        codex_transport: 'http-sse',
      },
    })

    const summaryHtml = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab row={degradedRow} scrollToRedirect={false} />
      </TooltipProvider>
    )
    expect(summaryHtml).toContain('data-slot="codex-degradation-card"')
    expect(summaryHtml).toContain('上游模型降级指纹')
    expect(summaryHtml).toContain('safety_buffering=缺失')
    expect(summaryHtml).toContain('top_p=0.98')
    expect(summaryHtml).not.toContain('错误信息')
    expect(summaryHtml).not.toContain('codex-degradation-signal')

    const withSignalHtml = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={degradedRow}
          scrollToRedirect={false}
          codexSignal={{
            vmId: 'vm-11',
            count: 2,
            threshold: 3,
            restricted: false,
          }}
        />
      </TooltipProvider>
    )
    expect(withSignalHtml).toContain('data-slot="codex-degradation-signal"')
    expect(withSignalHtml).toContain('该账号当前降智信号 2/3')
    expect(withSignalHtml).toContain('不是这条日志写入时的计数')
    expect(withSignalHtml).toContain('查看槽位')
    expect(withSignalHtml).not.toContain('已受限')
    expect(withSignalHtml).not.toContain('命中降级')
    expect(withSignalHtml).toMatch(/title="degraded[^"]*"[^>]*>降级信号</)

    const restrictedSignalHtml = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={degradedRow}
          scrollToRedirect={false}
          codexSignal={{
            vmId: 'vm-11',
            count: 3,
            threshold: 3,
            restricted: true,
          }}
        />
      </TooltipProvider>
    )
    expect(restrictedSignalHtml).toContain(
      'data-slot="codex-degradation-restricted"'
    )
    expect(restrictedSignalHtml).toContain('· 已受限')

    const cellHtml = renderToStaticMarkup(
      <TooltipProvider>
        <ModelDisplayWithRedirect
          row={degradedRow}
          onRedirectClick={() => {}}
        />
      </TooltipProvider>
    )
    expect(cellHtml).toContain('data-codex-degraded="true"')
    expect(cellHtml).toContain('降级信号')
    expect(cellHtml).toMatch(
      /class="[^"]*text-amber-800[^"]*" data-codex-degraded="true"|data-codex-degraded="true"[^>]*text-amber-800/
    )
  })

  it('renders local cooldown source, scope, remaining duration, and deadline on summary tab and deduplicates raw badges (#4988)', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          scrollToRedirect={false}
          row={baseRow({
            statusCode: 429,
            upstreamStatus: 429,
            finalState: 'rejected',
            errorCode: 'rate_limit_error',
            errorMessage:
              'principal upstream rate limit active; retry after 577s',
            upstreamType: 'rate_limit_error',
            cooldown: {
              source: 'crag_local_gate',
              scope: 'principal_cooldown',
              remainingSec: 577,
              until: '2026-12-23T10:09:37.000Z',
              untilEstimated: false,
              attemptNumber: 1,
              switched: false,
            },
            errorDetails: {
              cooldown_source: 'crag_local_gate',
              error_scope: 'principal_cooldown',
              cooldown_remaining_sec: 577,
              cooldown_until: '2026-12-23T10:09:37.000Z',
            },
          })}
        />
      </TooltipProvider>
    )
    expect(html).toContain('data-slot="cooldown-summary-card"')
    expect(html).toContain('本地冷却拒绝（未发往上游）')
    expect(html).toContain('槽位内核本地冷却门禁 (CRAG)')
    expect(html).toContain('crag_local_gate')
    expect(html).toContain('账号主冷却（整号）')
    expect(html).toContain('2026-12-23T10:09:37.000Z')
    expect(html).toContain('577s')
    expect(html).not.toContain('cooldown_source=crag_local_gate')
    expect(html).not.toContain('cooldown_remaining_sec=577')
    expect(html).not.toContain('error_scope=principal_cooldown')
  })

  it('derives cooldown summary fallback from providerChain attempt details when row.cooldown is absent (#4988)', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          scrollToRedirect={false}
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'verified',
            errorCode: null,
            errorMessage: null,
            upstreamType: null,
            errorOwner: null,
            errorDetails: null,
            cooldown: null,
            providerChain: [
              {
                attemptNumber: 1,
                vmId: 'vm-1',
                vmName: 'Slot 1',
                accountId: 'acc-1',
                providerName: 'a@example.com',
                model: 'claude-fable-5-2',
                selectionReason: 'sticky',
                upstreamStatus: 429,
                errorScope: 'upstream',
                errorCode: 'rate_limit_error',
                upstreamType: 'rate_limit_error',
                errorDetails: {
                  cooldown_source: 'crag_local_gate',
                  error_scope: 'principal_cooldown',
                  cooldown_remaining_sec: 439,
                },
                terminalState: 'switch',
                action: 'switch',
                downstreamCommitted: false,
                waitMs: 0,
                queueWaitMs: 0,
                schedulingMs: 0,
                ttftMs: null,
                latencyMs: 120,
                startedAt: '2026-12-23T10:02:18.000Z',
                completedAt: '2026-12-23T10:02:18.000Z',
              },
            ],
          })}
        />
      </TooltipProvider>
    )
    expect(html).toContain('data-slot="cooldown-summary-card"')
    expect(html).toContain('本地冷却命中（已尝试改派）')
    expect(html).toContain('2026-12-23T10:09:37.000Z')
    expect(html).toContain('按剩余时长推算')
    expect(html).toContain('439s')
    expect(html).not.toContain('错误信息')
  })

  it('does not render cooldown card for plain upstream 429 without local cooldown markers', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          scrollToRedirect={false}
          row={baseRow({
            statusCode: 429,
            upstreamStatus: 429,
            errorCode: 'rate_limit_error',
            errorMessage: 'rate limit exceeded',
            upstreamType: 'rate_limit_error',
            errorDetails: { upstream_status: 429 },
            cooldown: null,
          })}
        />
      </TooltipProvider>
    )
    expect(html).not.toContain('data-slot="cooldown-summary-card"')
  })

  function renderSummary(
    overrides: Partial<UsageLogRow>,
    viewer: {
      role?: string | null
      views?: readonly string[] | null
    } | null = {
      role: 'admin',
      views: null,
    }
  ) {
    return renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          scrollToRedirect={false}
          row={baseRow(overrides)}
          viewer={viewer}
        />
      </TooltipProvider>
    )
  }

  it.each(['no_eligible_accounts', 'quota_5h_safety', 'upstream_rate_limit'])(
    'opens platform selection from %s',
    (errorCode) => {
      const statusCode = errorCode === 'no_eligible_accounts' ? 503 : 429
      const html = renderSummary({
        statusCode,
        upstreamStatus: statusCode,
        errorCode,
        errorDetails: {},
      })
      expect(html).toContain('href="/import">导入新账号')
    }
  )

  it('hoists error details with next-step resolution actions above metrics and hides zero-cost billing on failed requests', () => {
    const authHtml = renderSummary({
      statusCode: 401,
      upstreamStatus: 401,
      vmId: 'vm-a-02',
      vmCode: 'A-02',
      actualCostUsd: 0,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      sessionId: 'sess_auth_1',
      errorCode: 'oauth_revoked',
      errorLabel: '凭证',
      errorMessage: 'OAuth token has been revoked',
      finalState: 'auth_failed',
      errorDetails: { upstream_status: 401 },
    })
    const errPos = authHtml.indexOf('错误信息')
    const metricPos = authHtml.indexOf('关键指标')
    const sessionPos = authHtml.indexOf('会话信息')
    expect(errPos).toBeGreaterThan(-1)
    expect(errPos).toBeLessThan(metricPos)
    expect(errPos).toBeLessThan(sessionPos)
    expect(authHtml).toContain('前往槽位重新授权')
    expect(authHtml).not.toContain('计费信息')

    const noSlotHtml = renderSummary({
      statusCode: 503,
      upstreamStatus: null,
      vmId: null,
      vmName: null,
      actualCostUsd: 0,
      errorCode: 'no_eligible_accounts',
      errorLabel: '无可用账号',
      errorMessage: 'No eligible accounts available',
      finalState: 'rejected',
      errorDetails: {},
    })
    expect(noSlotHtml).toContain('查看虚拟机状态')
    expect(noSlotHtml).toContain('导入新账号')

    const quotaHtml = renderSummary({
      statusCode: 429,
      upstreamStatus: 429,
      vmId: 'vm-a-01',
      vmCode: 'A-01',
      actualCostUsd: 0,
      errorCode: 'quota_5h_safety',
      errorMessage: '5-hour quota limit reached',
      finalState: 'cooldown',
      errorDetails: {},
    })
    expect(quotaHtml).toContain('查看槽位额度')
  })

  it('distinguishes 503 service faults from missing accounts and stays silent on ambiguous 503', () => {
    for (const code of [
      'auth_store_unavailable',
      'image_transport_unavailable',
    ]) {
      const html = renderSummary({
        statusCode: 503,
        upstreamStatus: null,
        vmId: null,
        vmName: null,
        errorCode: code,
        errorMessage: 'Service temporarily unavailable',
        errorDetails: {},
      })
      expect(html).toContain('服务自身故障')
      expect(html).not.toContain('没有可调度的空闲账号')
      expect(html).not.toContain('导入新账号')
    }

    const unknown503 = renderSummary({
      statusCode: 503,
      upstreamStatus: null,
      vmId: null,
      vmName: null,
      errorCode: null,
      errorMessage: 'Service unavailable',
      finalState: 'failed',
      errorDetails: {},
    })
    expect(unknown503).not.toContain('没有可调度的空闲账号')
    expect(unknown503).not.toContain('导入新账号')
  })

  it('distinguishes 429 API key quota exhaustion from account cooldown and stays silent on ambiguous 429', () => {
    for (const code of ['api_key_quota_exhausted', 'quota_exhausted']) {
      const html = renderSummary({
        statusCode: 429,
        upstreamStatus: null,
        vmId: null,
        vmName: null,
        errorCode: code,
        errorMessage: 'API key quota exhausted',
        finalState: 'blocked',
        errorDetails: {},
      })
      expect(html).toContain('密钥自身额度已用完')
      expect(html).toContain('调整密钥额度')
      expect(html).not.toContain('查看槽位额度')
      expect(html).not.toContain('冷却窗口')
    }

    const unknown429 = renderSummary({
      statusCode: 429,
      upstreamStatus: null,
      vmId: null,
      vmName: null,
      errorCode: null,
      errorMessage: 'Too many requests',
      finalState: 'failed',
      errorDetails: {},
    })
    expect(unknown429).not.toContain('冷却窗口')
    expect(unknown429).not.toContain('查看槽位额度')
  })

  it('distinguishes 403 key disabled/expired, scope mismatch, risk/client blocks, and upstream 403', () => {
    const disabledHtml = renderSummary({
      statusCode: 403,
      vmId: null,
      vmName: null,
      errorCode: 'api_key_disabled',
      errorMessage: 'API key is disabled',
      errorDetails: {},
    })
    expect(disabledHtml).toContain('已被停用')
    expect(disabledHtml).toContain('管理密钥')
    expect(disabledHtml).not.toContain('密钥范围')

    const expiredHtml = renderSummary({
      statusCode: 403,
      vmId: null,
      vmName: null,
      errorCode: 'api_key_expired',
      errorMessage: 'API key has expired',
      errorDetails: {},
    })
    expect(expiredHtml).toContain('已过期')
    expect(expiredHtml).toContain('管理密钥')
    expect(expiredHtml).not.toContain('密钥范围')

    const scopeHtml = renderSummary({
      statusCode: 403,
      vmId: null,
      vmName: null,
      errorCode: 'api_key_model_not_allowed',
      errorMessage: 'model not allowed',
      errorDetails: {},
    })
    expect(scopeHtml).toContain('检查密钥范围')

    const riskHtml = renderSummary({
      statusCode: 403,
      vmId: null,
      vmName: null,
      errorCode: 'policy_blocked',
      errorMessage: 'blocked by risk policy',
      errorDetails: {},
    })
    expect(riskHtml).toContain('风控')
    expect(riskHtml).not.toContain('检查密钥范围')

    const clientHtml = renderSummary({
      statusCode: 403,
      vmId: null,
      vmName: null,
      errorCode: 'client_version_outdated',
      errorMessage: 'client version outdated',
      errorDetails: {},
    })
    expect(clientHtml).toContain('客户端')
    expect(clientHtml).not.toContain('检查密钥范围')

    const upstream403 = renderSummary({
      statusCode: 403,
      vmId: 'vm-g-1',
      errorCode: 'gemini_account_suspended',
      errorMessage: 'account suspended',
      errorDetails: {},
    })
    expect(upstream403).toContain('查看槽位状态')
    expect(upstream403).not.toContain('检查密钥范围')

    const unknown403 = renderSummary({
      statusCode: 403,
      vmId: null,
      vmName: null,
      errorCode: null,
      errorMessage: 'Forbidden',
      errorDetails: {},
    })
    expect(unknown403).not.toContain('检查密钥范围')
  })

  it('distinguishes 401 client API key invalid from upstream credential revocation', () => {
    for (const code of ['invalid_api_key', 'missing_api_key']) {
      const html = renderSummary({
        statusCode: 401,
        upstreamStatus: null,
        vmId: null,
        vmName: null,
        errorCode: code,
        errorMessage: 'Invalid credentials',
        errorDetails: {},
      })
      expect(html).toContain('客户端携带的 API 密钥')
      expect(html).toContain('检查密钥')
      expect(html).not.toContain('重新授权')
    }

    const unknown401 = renderSummary({
      statusCode: 401,
      upstreamStatus: null,
      vmId: null,
      vmName: null,
      errorCode: null,
      errorMessage: 'Unauthorized',
      errorDetails: {},
    })
    expect(unknown401).not.toContain('重新授权')
  })

  it('hides failure guidance action buttons the current user lacks permission to open', () => {
    const logsOnlyMember = { role: 'user', views: ['logs'] }
    const noSlotLogsOnly = renderSummary(
      {
        statusCode: 503,
        vmId: null,
        vmName: null,
        errorCode: 'no_eligible_accounts',
        errorMessage: 'No eligible accounts',
        errorDetails: {},
      },
      logsOnlyMember
    )
    expect(noSlotLogsOnly).toContain('当前没有可调度的空闲账号')
    expect(noSlotLogsOnly).not.toContain('查看虚拟机状态')
    expect(noSlotLogsOnly).not.toContain('导入新账号')

    const authLogsOnly = renderSummary(
      {
        statusCode: 401,
        vmId: 'vm-a-02',
        errorCode: 'oauth_revoked',
        errorMessage: 'OAuth token revoked',
        errorDetails: {},
      },
      logsOnlyMember
    )
    expect(authLogsOnly).toContain('上游账号凭证已失效')
    expect(authLogsOnly).not.toContain('前往槽位重新授权')

    const nonAdminWithImport = {
      role: 'user',
      views: ['logs', 'vm', 'import', 'keys'],
    }
    const noSlotMember = renderSummary(
      {
        statusCode: 503,
        vmId: null,
        vmName: null,
        errorCode: 'no_eligible_accounts',
        errorMessage: 'No eligible accounts',
        errorDetails: {},
      },
      nonAdminWithImport
    )
    expect(noSlotMember).toContain('查看虚拟机状态')
    expect(noSlotMember).not.toContain('导入新账号')
  })

  it('renders serviceTierTrace on a 200 success row without triggering the red error block', () => {
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <SummaryTab
          row={baseRow({
            statusCode: 200,
            upstreamStatus: 200,
            finalState: 'verified',
            errorCode: null,
            errorMessage: null,
            upstreamType: null,
            serviceTier: 'standard',
            upstreamServiceTier: 'default',
            serviceTierTrace: {
              policy: 'force_fast',
              client: null,
              outbound: 'priority',
              upstream: 'default',
              fallbackReason: null,
              upstreamFallback: true,
              upstreamUnknown: false,
            },
            errorDetails: {
              service_tier_trace: {
                policy: 'force_fast',
                outbound: 'priority',
              },
            },
          })}
          scrollToRedirect={false}
        />
      </TooltipProvider>
    )
    expect(html).toContain('推理速度档位核对')
    expect(html).toContain('强制 Fast (force_fast)')
    expect(html).toContain('default（上游回显回落）')
    expect(html).not.toContain('错误信息')
  })
})
