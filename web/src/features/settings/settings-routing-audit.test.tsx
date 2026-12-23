import { isValidElement, type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { readFileSync } from 'node:fs'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { LogsPane } from './logs-pane'
import { SETTINGS_NAV_GROUPS, settingsTabId } from './navigation'
import { OpenaiPane } from './openai-pane'
import { PersonaTemplateEditor, VarsHint } from './persona-editors'
import { PoolLivePanel } from './pool-live-panel'
import { PoolPane } from './pool-pane'
import { ProtocolPane } from './protocol-pane'
import { PlatformAccountList } from './quota-controls'
import { QuotaTierPane, RequestSizePane } from './quota-tier-pane'
import {
  DAILY_SESSION_LIMIT_MAX,
  formatDailySessionGateSummary,
} from './quota-values'
import { RedactionPane } from './redaction-pane'
import {
  BUILTIN_CODEX_CLIENT_VERSION,
  DEFAULT_CODEX_USER_AGENT as DEFAULT_USER_AGENT,
  FAILOVER_DEFAULTS,
  POOL_DEFAULTS,
  REDACTION_RULE_LIMIT,
  REDACTION_WORD_LIMIT,
  buildRoutingSavePayload,
  changedRoutingSections,
  codexCatalogVersionError,
  compareSemver,
  computePendingCards,
  computeSettingsBlockedReason,
  dailySessionGateError,
  dirtySettingsTabLabels,
  effectiveSeatCap,
  exhaustionGuardOrderError,
  extractCodexUserAgentVersion,
  inspectCodexUserAgent,
  normalizeDailySessionGate,
  settingsSaveToast,
  validateLoggingDraft,
  validateRedactionDraft,
} from './routing-draft'
import {
  ChipGroup,
  DraftIntInput,
  SliderSetting,
  handleRovingKeyDown,
} from './scheduler-controls'
import { SettingsNav } from './settings-nav'
import { StickyPane } from './sticky-pane'
import { ThinkingSignaturesPane } from './thinking-signatures-pane'

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    to,
    params,
    children,
    className,
  }: {
    to: string
    params?: Record<string, string>
    children: React.ReactNode
    className?: string
  }) => (
    <a
      data-router-to={to}
      data-router-params={params ? JSON.stringify(params) : undefined}
      className={className}
    >
      {children}
    </a>
  ),
}))

describe('P1-01 & P2-01: routing draft normalization, preservation, and cross-tab toasts', () => {
  it('routes to unified thinking signature controls and saves only changed policies', () => {
    const tab = 'thinking-signatures'
    expect(settingsTabId(tab)).toBe(tab)
    expect(
      SETTINGS_NAV_GROUPS.flatMap(({ items }) => items).filter(
        ({ id }) => id === tab
      )
    ).toHaveLength(1)
    const render = (
      compat: Record<string, unknown>,
      failover: Record<string, unknown> = {}
    ) =>
      renderToStaticMarkup(
        <ThinkingSignaturesPane
          compat={compat}
          failover={failover}
          onChange={() => {}}
          onFailoverChange={() => {}}
        />
      )
    const defaultHtml = render({})
    expect(
      defaultHtml.match(/role="switch"[^>]*aria-checked="false"/g)
    ).toHaveLength(3)
    expect(defaultHtml).toContain('实时示范：当前设置下思考签名是否存在')
    expect(defaultHtml).toContain('已移除 signature')
    expect(defaultHtml).toContain('已移除 thoughtSignature')
    expect(defaultHtml).toContain('始终有签名')
    const server = {
      compatibility: {
        preserve_thinking_signatures: false,
        craggemini_preserve_thought_signatures: true,
        crag_drop_foreign_thinking: 'foreign_only',
        count_tokens: true,
      },
      failover: { signature_repair: true, max_same_account_retries: 2 },
    }
    const html = render(server.compatibility, server.failover)
    expect(html).toContain('已移除 signature')
    expect(html).toContain('保留原 thoughtSignature')
    expect(html).toContain('已开启自动修复')
    expect(html).toMatch(
      /data-state="unchecked"[^>]*aria-label="保留 Anthropic 思考签名"/
    )
    expect(html).toMatch(
      /data-state="checked"[^>]*aria-label="保留 Google 思考签名"/
    )
    expect(html).toMatch(
      /data-state="checked"[^>]*aria-label="思考签名自动修复"/
    )
    expect(html).not.toContain('旧版 Node：CRAG 丢弃外来 thinking')
    for (const patch of [
      { preserve_thinking_signatures: true },
      { craggemini_preserve_thought_signatures: false },
    ]) {
      const draft = {
        ...server,
        compatibility: { ...server.compatibility, ...patch },
      }
      expect(dirtySettingsTabLabels(draft, server)).toEqual(['思考签名'])
      expect(buildRoutingSavePayload(draft, server).body).toEqual({
        compatibility: patch,
      })
    }
    const repairDraft = {
      ...server,
      failover: { ...server.failover, signature_repair: false },
    }
    expect(dirtySettingsTabLabels(repairDraft, server)).toEqual(['思考签名'])
    expect(buildRoutingSavePayload(repairDraft, server).body).toEqual({
      failover: { signature_repair: false },
    })
    const protocol = {
      ...server,
      compatibility: { ...server.compatibility, count_tokens: false },
    }
    const saved = buildRoutingSavePayload(protocol, server).body.compatibility
    expect(saved).not.toHaveProperty('preserve_thinking_signatures')
    expect(saved).not.toHaveProperty('craggemini_preserve_thought_signatures')
    expect(saved).toHaveProperty('crag_drop_foreign_thinking', 'foreign_only')
  })

  it('derives the visible navigation from the route and reports changes across scopes', () => {
    const html = renderToStaticMarkup(<SettingsNav active='gemini' />)
    for (const label of [
      '共享配置',
      'Anthropic',
      'Google',
      'OpenAI',
      'Gemini 维护',
    ]) {
      expect(html).toContain(label)
    }
    expect(html).not.toContain('日志保留')
    expect(html).not.toContain('初装')
    const server = { failover: { max_request_mib: 32 }, quota: { rpm: 1 } }
    const draft = { failover: { max_request_mib: 64 }, quota: { rpm: 2 } }
    expect(dirtySettingsTabLabels(draft, server).sort()).toEqual(
      ['请求体上限', '配额'].sort()
    )
    expect(
      dirtySettingsTabLabels({ ...server, failover: draft.failover }, server)
    ).toEqual(['请求体上限'])
  })

  it('preserves unexposed compatibility fields instead of clobbering overlay_preset/cache_breakpoints', () => {
    const server = {
      compatibility: {
        persona_preset: 'official_full',
        overlay_preset: 'minimal',
        persona_park: true,
        cache_ttl: '1h',
        cache_breakpoints: {
          enabled: true,
          preserve_client: true,
          system_tail: true,
          tools_tail: true,
          messages: 'custom',
        },
        count_tokens: false,
      },
      redaction_runtime: { enabled: false, ready: true },
      max_body_bytes: 33554432,
      max_body_mib: 32,
    }
    const draft = {
      ...server,
      compatibility: {
        ...server.compatibility,
        count_tokens: true,
      },
    }
    const { body, changedSections } = buildRoutingSavePayload(draft, server)
    expect(changedSections.has('compatibility')).toBe(true)
    expect(body.redaction_runtime).toBeUndefined()
    expect(body.max_body_bytes).toBeUndefined()
    expect(body.max_body_mib).toBeUndefined()
    const compat = body.compatibility as Record<string, unknown>
    expect(compat.overlay_preset).toBe('minimal')
    expect(compat.persona_park).toBe(true)
    expect(compat.cache_breakpoints).toEqual(
      server.compatibility.cache_breakpoints
    )
    expect(compat.count_tokens).toBe(true)
    expect(compat.count_tokens_mode).toBe('local')

    for (const legacyMode of ['calibrated', 'passthrough']) {
      const legacyServer = {
        ...server,
        compatibility: {
          ...server.compatibility,
          count_tokens_mode: legacyMode,
        },
      }
      const legacyDraft = {
        ...legacyServer,
        compatibility: {
          ...legacyServer.compatibility,
          count_tokens: true,
        },
      }
      const legacyCompat = buildRoutingSavePayload(legacyDraft, legacyServer)
        .body.compatibility as Record<string, unknown>
      expect(legacyCompat.count_tokens_mode).toBe('local')
    }
    expect(compat.preserve_pruned_tool_results).toBe(false)
    expect(compat.tool_result_prune_cache_mib).toBe(32)
  })

  it('does not call inheritProtocolOnSlots from SettingsPage source', () => {
    const source = readFileSync(new URL('./index.tsx', import.meta.url), 'utf8')
    expect(source).not.toContain('inheritProtocolOnSlots')
  })

  it('keys toasts and warnings off changed sections & server results, including telemetry fleet opt-in and kernel skipped warnings', () => {
    const failedTelemetry = settingsSaveToast({
      changedSections: new Set(['telemetry']),
      telemetryOptIn: true,
      saved: {
        telemetry_sync: {
          updated: 2,
          opted_in: 3,
          failed: ['vm-remote-1'],
        },
      },
    })
    expect(failedTelemetry.level).toBe('warning')
    expect(failedTelemetry.message).toContain('批量开启遥测（3 个）')
    expect(failedTelemetry.message).toContain('已确认发布 2 个 VM')
    expect(failedTelemetry.message).toContain('1 个未生效：vm-remote-1')

    const kernelSkipped = settingsSaveToast({
      changedSections: new Set(['compatibility']),
      saved: {
        kernel_persona: { updated: 0, skipped: 2 },
      },
    })
    expect(kernelSkipped.level).toBe('warning')
    expect(kernelSkipped.message).toContain(
      '2 个实例 kernel 配置跳过或同步失败'
    )
    expect(kernelSkipped.message).not.toContain('kernel 配置已一致')

    const kernelConsistent = settingsSaveToast({
      changedSections: new Set(['compatibility']),
      saved: {
        kernel_persona: { updated: 0, skipped: 0 },
      },
    })
    expect(kernelConsistent.level).toBe('success')
    expect(kernelConsistent.message).toContain('kernel 配置已一致')
  })

  it('tracks dirty tabs accurately and ignores read-only metadata changes', () => {
    const server = {
      sticky: { enabled: true, ttl_seconds: 86400 },
      redaction_runtime: { enabled: false, ready: true },
      sessions: { total: 1 },
      max_body_mib: 32,
    }
    const unchanged = {
      ...server,
      sessions: { total: 99 },
      redaction_runtime: { enabled: true, ready: true },
    }
    expect(changedRoutingSections(unchanged, server).size).toBe(0)

    const dirtyDraft = {
      ...server,
      sticky: { enabled: false, ttl_seconds: 86400 },
    }
    expect(dirtySettingsTabLabels(dirtyDraft, server)).toEqual(['粘性'])
  })

  it('sends only changed top-level routing sections so notify saves do not trigger kernel or Gemini sync', () => {
    const server = {
      notify: {
        enabled: false,
        quota_scope: 'claude',
      },
      compatibility: {
        persona_preset: 'official_full',
        cache_ttl: '1h',
      },
      inference: {
        session_slots: 6,
        session_idle_ttl_seconds: 900,
      },
      gemini: {
        attach_native_side_requests: true,
        pool: { accounts_per_daemon: 2 },
      },
      oauth: {
        captcha_solver: {
          base_url: 'https://solver.example',
          client_key: '',
          client_key_set: true,
        },
      },
      redaction_runtime: { enabled: false, ready: true },
    }
    const draft = {
      ...server,
      notify: {
        ...server.notify,
        quota_scope: 'all',
      },
    }
    const { body, changedSections } = buildRoutingSavePayload(draft, server)
    expect([...changedSections]).toEqual(['notify'])
    expect(body).toEqual({
      notify: {
        enabled: false,
        quota_scope: 'all',
      },
    })
    expect(body).not.toHaveProperty('compatibility')
    expect(body).not.toHaveProperty('inference')
    expect(body).not.toHaveProperty('gemini')
    expect(body).not.toHaveProperty('oauth')
    expect(
      settingsSaveToast({
        changedSections,
        saved: { kernel_persona: null, gemini_sync: null },
      })
    ).toEqual({ level: 'success', message: '已保存' })
  })
})

describe('P1-02: StickyPane copy distinguishes routing affinity from seat occupancy', () => {
  it('explains immediate seat release and references protocol idle timeout', () => {
    const html = renderToStaticMarkup(
      <StickyPane
        value={{ enabled: true, ttl_seconds: 86400 }}
        onChange={() => {}}
      />
    )
    expect(html).toContain('单轮结束即释放会话占位')
    expect(html).toContain('仅记忆 session → 实例路由亲和，不占会话占位')
    expect(html).toContain('协议 → 实例空闲超时')
    expect(html).not.toContain('session 占着的槽位跟这个绑定一起留')
    expect(html).not.toContain('也是请求结束后 session 继续占槽的时间')
  })
})

describe('P1-03, P2-04 & P2-05: PoolPane defaults, seatCap, no dead pool keys, router Links', () => {
  it('matches routing.json failover defaults and PoolScheduler familyLimitsOf seatCap', () => {
    expect(FAILOVER_DEFAULTS.max_account_switches).toBe(3)
    const shipped = JSON.parse(
      readFileSync(
        new URL('../../../../config/routing.json', import.meta.url),
        'utf8'
      )
    )
    expect(FAILOVER_DEFAULTS.max_accounts_per_request).toBe(4)
    expect(FAILOVER_DEFAULTS.max_accounts_per_request).toBe(
      shipped.failover.max_accounts_per_request
    )
    expect(FAILOVER_DEFAULTS.max_same_account_retries).toBe(3)
    expect(
      effectiveSeatCap(
        { max_primary_sessions: 5, max_subagents_per_session: null },
        { session_slots: 20 }
      )
    ).toBe(20)
    expect(
      effectiveSeatCap(
        { max_primary_sessions: 5, max_subagents_per_session: 2 },
        { session_slots: 20 }
      )
    ).toBe(5)
    expect(
      effectiveSeatCap(
        { max_primary_sessions: null, max_subagents_per_session: 2 },
        { session_slots: 12 }
      )
    ).toBe(12)
  })

  it('removes dead pool key sliders and hardcoded /console/#/ anchors from PoolPane', () => {
    const source = readFileSync(
      new URL('./pool-pane.tsx', import.meta.url),
      'utf8'
    )
    // Keys nobody reads since the M3 Rust-scheduler cutover & Batch B2 retirement.
    for (const dead of [
      'seat_grace_ms',
      'seat_budget_reserve_pct',
      'sticky_wait_timeout_ms',
      'kernel_lease_queue_grace_ms',
      'heartbeat_stale_ms',
      'circuit_failure_threshold',
      'circuit_open_ms',
    ]) {
      expect(source).not.toContain(dead)
    }
    expect(source).not.toContain('旧席位宽限')
    expect(source).not.toContain('故障保护')
    expect(source).not.toContain("href='/console/#/vm'")
    expect(source).not.toContain("href='/console/#/settings/sticky'")
    expect(source).toContain("to='/vm'")
    expect(source).toContain("to='/settings/$tab'")
  })

  it('clamps PoolPane failover switches to max_accounts_per_request - 1 and documents Web SSOT cap', () => {
    const source = readFileSync(
      new URL('./pool-pane.tsx', import.meta.url),
      'utf8'
    )
    const typesSource = readFileSync(
      new URL('../../types/panel-routing.ts', import.meta.url),
      'utf8'
    )
    expect(source).toContain(
      'const draftMaxSwitchesCap = Math.max(0, draftAccountCap - 1)'
    )
    expect(source).toContain('max={draftMaxSwitchesCap}')
    expect(source).not.toContain(
      "id='failover-switches'\n                  label='切号上限'\n                  desc='严格限制切号次数，同时受上方账号总数限制。上游拒答拦截直接返回，不切号。'"
    )
    expect(source).toContain('Web 权威总上限')
    expect(source).toContain('上游 400 与拒答拦截直接返回，不切号')
    expect(typesSource).toContain('export type RoutingFailoverConfig')
    expect(typesSource).toContain('max_accounts_per_request?: number')
  })
})

describe('P2-06 & P2-07: QuotaTierPane exhaustion ordering and KIN_MAX_BODY ceiling', () => {
  it('flags exhaustion_guard_new_session > exhaustion_guard_stop', () => {
    expect(
      exhaustionGuardOrderError({
        exhaustion_guard_new_session: 0.95,
        exhaustion_guard_stop: 0.8,
      })
    ).toContain('不能高于')
    expect(
      exhaustionGuardOrderError({
        exhaustion_guard_new_session: 0.85,
        exhaustion_guard_stop: 0.85,
      })
    ).toBeNull()
  })

  it('renders KIN_MAX_BODY ceiling warning and calibrated reload timing copy', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <RequestSizePane
          failover={{ max_request_mib: 64 }}
          maxBodyMib={32}
          onFailoverChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('KIN_MAX_BODY 上限（32 MiB）')
    expect(html).toContain('codex-kernel 在下次空闲请求时应用新上限')
  })

  it.each([
    [128, 128, true],
    [128, undefined, true],
    [128, 64, false],
    [64, 128, false],
  ] as const)(
    'shows the CRAG SHM limit only above 64 MiB (setting %s, process %s)',
    (configured, ceiling, visible) => {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <RequestSizePane
            failover={{ max_request_mib: configured }}
            maxBodyMib={ceiling}
            onFailoverChange={() => {}}
          />
        </QueryClientProvider>
      )
      expect(html.includes('Claude CRAG 的 SHM 传输上限为 64 MiB')).toBe(
        visible
      )
      if (visible) expect(html).toContain('128 MiB')
    }
  )
})

describe('P2-08: OpenaiPane catalog version validation and empty-on-blur fallback', () => {
  it('validates catalog_client_version and normalizes empty strings on save', () => {
    expect(codexCatalogVersionError('auto')).toBeNull()
    expect(codexCatalogVersionError('0.170.0')).toBeNull()
    expect(codexCatalogVersionError('v0.171.0')).toBeNull()
    expect(codexCatalogVersionError('')).toBeNull()
    expect(codexCatalogVersionError('latest')).toContain('语义版本号')
    expect(codexCatalogVersionError('0.170')).toContain('语义版本号')

    const { body } = buildRoutingSavePayload(
      { codex: { catalog_client_version: '   ', user_agent: '  ' } },
      {
        codex: {
          catalog_client_version: 'auto',
          user_agent: DEFAULT_USER_AGENT,
        },
      }
    )
    expect((body.codex as Record<string, unknown>).catalog_client_version).toBe(
      'auto'
    )
    expect(DEFAULT_USER_AGENT).toBe('auto')
    expect((body.codex as Record<string, unknown>).user_agent).toBe('auto')

    const { body: manualBody } = buildRoutingSavePayload(
      { codex: { user_agent: '  codex_cli_rs/0.170.0 (linux x86_64)  ' } },
      { codex: { user_agent: 'auto' } }
    )
    expect((manualBody.codex as Record<string, unknown>).user_agent).toBe(
      'codex_cli_rs/0.170.0 (linux x86_64)'
    )
  })

  it('renders inline validation error when catalog_client_version is invalid', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <OpenaiPane
          websocket={{ enabled: true }}
          codex={{ catalog_client_version: 'latest', user_agent: '' }}
          onWebsocketChange={() => {}}
          onCodexChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('仅支持 auto 或语义版本号')
  })

  it('inspects codex.user_agent semver, warns on stale/manual overrides, omits warning on auto, and restores auto on click', () => {
    expect(BUILTIN_CODEX_CLIENT_VERSION).toBe('0.180.0')
    expect(extractCodexUserAgentVersion('auto')).toBeNull()
    expect(
      extractCodexUserAgentVersion('codex_cli_rs/0.170.0 (linux x86_64)')
    ).toBe('0.170.0')
    expect(
      extractCodexUserAgentVersion('codex_cli_rs/0.180.0 (Mac OS 15.2.0)')
    ).toBe('0.180.0')
    expect(extractCodexUserAgentVersion('custom-client/v0.181.2')).toBe(
      '0.181.2'
    )
    expect(extractCodexUserAgentVersion('custom-ua')).toBeNull()

    expect(compareSemver('0.170.0', '0.180.0')).toBe(-1)
    expect(compareSemver('0.180.0', '0.180.0')).toBe(0)
    expect(compareSemver('0.181.0', '0.180.0')).toBe(1)

    expect(inspectCodexUserAgent('auto')).toEqual({
      kind: 'auto',
      raw: 'auto',
      version: null,
    })
    expect(inspectCodexUserAgent('')).toEqual({
      kind: 'auto',
      raw: 'auto',
      version: null,
    })
    expect(
      inspectCodexUserAgent('codex_cli_rs/0.170.0 (linux x86_64)')
    ).toEqual({
      kind: 'stale_override',
      raw: 'codex_cli_rs/0.170.0 (linux x86_64)',
      version: '0.170.0',
    })
    expect(
      inspectCodexUserAgent('codex_cli_rs/0.180.0 (linux x86_64)')
    ).toEqual({
      kind: 'manual_override',
      raw: 'codex_cli_rs/0.180.0 (linux x86_64)',
      version: '0.180.0',
    })
    expect(
      inspectCodexUserAgent('codex_cli_rs/0.181.0 (linux x86_64)')
    ).toEqual({
      kind: 'manual_override',
      raw: 'codex_cli_rs/0.181.0 (linux x86_64)',
      version: '0.181.0',
    })

    const renderPane = (userAgent: unknown) =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <OpenaiPane
            websocket={{ enabled: true }}
            codex={{ catalog_client_version: 'auto', user_agent: userAgent }}
            onWebsocketChange={() => {}}
            onCodexChange={() => {}}
          />
        </QueryClientProvider>
      )

    for (const autoVal of ['auto', 'AUTO', '', null, undefined]) {
      const autoHtml = renderPane(autoVal)
      expect(autoHtml).not.toContain('data-slot="alert"')
      expect(autoHtml).not.toContain('检测到旧版本 User-Agent 手填覆盖')
      expect(autoHtml).not.toContain('已启用自定义 User-Agent 手填覆盖')
      expect(autoHtml).not.toContain('>恢复 auto</button>')
    }

    const staleHtml = renderPane('codex_cli_rs/0.170.0 (linux x86_64)')
    expect(staleHtml).toContain('检测到旧版本 User-Agent 手填覆盖')
    expect(staleHtml).toContain('0.170.0')
    expect(staleHtml).toContain('0.180.0')
    expect(staleHtml).toContain('gpt-6.3-astra')
    expect(staleHtml).toContain('恢复 auto')

    const currentManualHtml = renderPane('codex_cli_rs/0.180.0 (linux x86_64)')
    expect(currentManualHtml).toContain('已启用自定义 User-Agent 手填覆盖')
    expect(currentManualHtml).toContain('不低于当前内置默认版本')
    expect(currentManualHtml).not.toContain('检测到旧版本 User-Agent 手填覆盖')
    expect(currentManualHtml).not.toContain('gpt-6.3-astra')
    expect(currentManualHtml).toContain('恢复 auto')

    const newerManualHtml = renderPane('codex_cli_rs/0.181.0 (linux x86_64)')
    expect(newerManualHtml).toContain('已启用自定义 User-Agent 手填覆盖')
    expect(newerManualHtml).toContain('0.181.0')
    expect(newerManualHtml).not.toContain('检测到旧版本 User-Agent 手填覆盖')
    expect(newerManualHtml).toContain('恢复 auto')

    // Click the "恢复 auto" button and verify codex.user_agent is reset to 'auto'
    const onCodexChange = vi.fn()
    const tree = OpenaiPane({
      websocket: { enabled: true },
      codex: {
        catalog_client_version: 'auto',
        user_agent: 'codex_cli_rs/0.170.0 (linux x86_64)',
        enabled: true,
      },
      onWebsocketChange: () => {},
      onCodexChange,
    })
    const textContent = (node: ReactNode): string => {
      if (typeof node === 'string' || typeof node === 'number') {
        return String(node)
      }
      if (Array.isArray(node)) return node.map(textContent).join('')
      if (isValidElement<{ children?: ReactNode }>(node)) {
        return textContent(node.props.children)
      }
      return ''
    }
    const findClickByText = (
      node: ReactNode,
      label: string
    ): (() => void) | undefined => {
      if (Array.isArray(node)) {
        for (const item of node) {
          const hit = findClickByText(item, label)
          if (hit) return hit
        }
        return undefined
      }
      if (
        isValidElement<{ children?: ReactNode; onClick?: () => void }>(node)
      ) {
        if (
          typeof node.props.onClick === 'function' &&
          textContent(node.props.children).trim() === label
        ) {
          return node.props.onClick
        }
        return findClickByText(node.props.children, label)
      }
      return undefined
    }
    const restoreClick = findClickByText(tree, '恢复 auto')
    expect(restoreClick).toBeTypeOf('function')
    restoreClick?.()
    expect(onCodexChange).toHaveBeenCalledWith({
      catalog_client_version: 'auto',
      user_agent: 'auto',
      enabled: true,
    })
  })
})

describe('Setup Token captcha solver routing draft', () => {
  it('redacts status fields, preserves or replaces keys, clears explicitly, and blocks invalid pairs', () => {
    const server = {
      oauth: {
        captcha_solver: {
          base_url: 'https://solver.example',
          client_key: '',
          client_key_set: true,
        },
      },
    }
    const retained = {
      oauth: {
        captcha_solver: {
          base_url: 'https://new-solver.example',
          client_key: '',
          client_key_set: true,
        },
      },
    }
    const retainedChanged = changedRoutingSections(server, retained)
    const retainedSave = buildRoutingSavePayload(retained, server)
    expect(retainedChanged.has('oauth')).toBe(true)
    expect(dirtySettingsTabLabels(retained, server)).toEqual(['协议'])
    expect(retainedSave.body.oauth).toEqual({
      captcha_solver: {
        base_url: 'https://new-solver.example',
        client_key: '',
      },
    })
    expect(
      computeSettingsBlockedReason(retained, retainedChanged)
    ).toBeUndefined()
    const unrelatedSave = buildRoutingSavePayload(
      { sticky: { session_ttl_seconds: 120 } },
      { ...server, sticky: { session_ttl_seconds: 60 } }
    )
    expect(unrelatedSave.body).not.toHaveProperty('oauth')

    const replaced = structuredClone(retained)
    replaced.oauth.captcha_solver.client_key = 'replacement-secret'
    expect(buildRoutingSavePayload(replaced, server).body.oauth).toEqual({
      captcha_solver: {
        base_url: 'https://new-solver.example',
        client_key: 'replacement-secret',
      },
    })

    const cleared = {
      oauth: {
        captcha_solver: {
          base_url: '',
          client_key: '',
          client_key_set: false,
          clear_client_key: true,
        },
      },
    }
    expect(buildRoutingSavePayload(cleared, server).body.oauth).toEqual({
      captcha_solver: { base_url: '', client_key: '', clear_client_key: true },
    })
    expect(
      computeSettingsBlockedReason(
        cleared,
        changedRoutingSections(server, cleared)
      )
    ).toBeUndefined()

    for (const captcha_solver of [
      {
        base_url: 'https://solver.example',
        client_key: '',
        client_key_set: false,
      },
      { base_url: 'not-a-url', client_key: 'secret', client_key_set: false },
      {
        base_url: 'https://user:pass@solver.example',
        client_key: 'secret',
        client_key_set: false,
      },
    ]) {
      const draft = { oauth: { captcha_solver } }
      expect(
        computeSettingsBlockedReason(
          draft,
          changedRoutingSections(server, draft)
        )
      ).toBeTruthy()
    }
  })
})

describe('P2-09: ProtocolPane calibrated engine scope and model catalog window copy', () => {
  it('distinguishes cli-node/cli-hop from full CRAG v2 and references model catalog default window', () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <ProtocolPane
          compat={{}}
          inference={{}}
          oauth={{
            captcha_solver: {
              base_url: 'https://solver.example',
              client_key: '',
              client_key_set: true,
            },
          }}
          onOauthChange={() => {}}
          onCompatChange={() => {}}
          onInferenceChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('完整 CRAG v2')
    expect(html).toContain('完整 CRAG v2 实例不按此项回收空闲会话')
    expect(html).toContain('模型目录（model catalog）')
    expect(html).toContain('4.6 / 4.7 / 5.x / Fable / Mythos')
    expect(html).toContain('Setup Token hCaptcha')
    expect(html).toContain('https://solver.example')
    expect(html).toContain('已保存，留空不改')
  })
})

describe('P1-04 & P2-10: RedactionPane empty policy, empty rule, and limit validation', () => {
  it('blocks enabled policy with nothing to protect and blank custom rules', () => {
    const emptyPolicy = validateRedactionDraft({
      enabled: true,
      secrets: false,
      personal: false,
      words: ['   '],
      rules: [],
    })
    expect(emptyPolicy.emptyPolicyError).toBeTruthy()
    expect(emptyPolicy.blockingError).toBe(emptyPolicy.emptyPolicyError)

    const blankRule = validateRedactionDraft({
      enabled: true,
      secrets: true,
      personal: true,
      words: [],
      rules: [{ kind: 'KEY', prefix: '', regex: '' }],
    })
    expect(blankRule.ruleErrors[0]).toContain('不能为空')
    expect(blankRule.blockingError).toContain('不能为空')

    const tooManyWords = validateRedactionDraft({
      enabled: true,
      secrets: true,
      personal: true,
      words: Array.from(
        { length: REDACTION_WORD_LIMIT + 1 },
        (_, i) => `word_${i}`
      ),
      rules: [],
    })
    expect(tooManyWords.wordsError).toContain(String(REDACTION_WORD_LIMIT))

    const html = renderToStaticMarkup(
      <RedactionPane
        redaction={{
          enabled: true,
          secrets: false,
          personal: false,
          words: [],
          rules: [{ kind: 'EMPTY', prefix: '', regex: '' }],
          allow: [],
        }}
        runtime={{ enabled: false, ready: true }}
        onChange={() => {}}
      />
    )
    expect(html).toContain(`0 / ${REDACTION_WORD_LIMIT}`)
    expect(html).toContain(`1 / ${REDACTION_RULE_LIMIT}`)
    expect(html).toContain('内容不能为空')
  })
})

describe('P2-13: LogsPane MiB labeling and retention/size validation', () => {
  it('keeps the Debug character presets and environment fallback separate from MiB', () => {
    const logging = { debug_body_chars: null, max_mb: 128 }
    const html = renderToStaticMarkup(
      <LogsPane
        value={logging}
        debugCharsFallback={75000}
        onChange={() => {}}
      />
    )
    expect(html).toContain('自动（75000）')
    for (const preset of ['5 万', '10 万', '20 万', '50 万']) {
      expect(html).toContain(preset)
    }
    expect(validateLoggingDraft(logging).blockingError).toBeNull()
    expect(
      computeSettingsBlockedReason(
        { logging: { debug_body_chars: 500001 } },
        new Set(['logging'])
      )
    ).toContain('单条 Debug 字符上限')
    const draft = {
      logging: { ...logging, debug_body_chars: 50000 },
      debug_body_chars_fallback: 75000,
    }
    expect(buildRoutingSavePayload(draft, { logging }).body).toEqual({
      logging: draft.logging,
    })
    const onChange = vi.fn()
    const tree = LogsPane({ value: draft.logging, onChange })
    type InputProps = {
      id?: string
      type?: string
      children?: ReactNode
      onChange?: (event: { currentTarget: { value: string } }) => void
    }
    function findInput(node: ReactNode): InputProps | undefined {
      if (Array.isArray(node)) return node.map(findInput).find(Boolean)
      if (!isValidElement<InputProps>(node)) return
      if (node.props.id === 'logs-debug-body-chars') return node.props
      return findInput(node.props.children)
    }
    const input = findInput(tree)
    expect(input?.type).toBe('text')
    input?.onChange?.({ currentTarget: { value: '1e' } })
    const invalid = { logging: onChange.mock.calls[0][0] }
    const { changedSections } = buildRoutingSavePayload(invalid, draft)
    expect(computeSettingsBlockedReason(invalid, changedSections)).toContain(
      '单条 Debug 字符上限'
    )
    expect(
      renderToStaticMarkup(
        <LogsPane value={invalid.logging} onChange={onChange} />
      )
    ).toContain('id="logs-chars-error"')
    input?.onChange?.({ currentTarget: { value: '' } })
    expect(onChange).toHaveBeenLastCalledWith(logging)
  })

  it('validates retain_days, debug_retain_days <= retain_days, and max_mb <= 102400', () => {
    expect(
      validateLoggingDraft({
        retain_days: 7,
        debug_retain_days: 3,
        max_mb: 2048,
      }).blockingError
    ).toBeNull()
    expect(
      validateLoggingDraft({
        retain_days: 0,
        debug_retain_days: 1,
        max_mb: 2048,
      }).retainDaysError
    ).toContain('1–90')
    expect(
      validateLoggingDraft({
        retain_days: 5,
        debug_retain_days: 6,
        max_mb: 2048,
      }).debugRetainDaysError
    ).toContain('不能大于保留天数')
    expect(
      validateLoggingDraft({
        retain_days: 7,
        debug_retain_days: 3,
        max_mb: 102401,
      }).maxMbError
    ).toContain('102400')

    const html = renderToStaticMarkup(
      <LogsPane
        value={{
          mode: 'normal',
          retain_days: 5,
          debug_retain_days: 6,
          max_mb: 2048,
        }}
        onChange={() => {}}
      />
    )
    expect(html).toContain('Debug 载荷上限 (MiB)')
    expect(html).not.toContain('存储上限 MB')
    expect(html).toContain('不能大于保留天数')
    expect(html).toContain('每 10 分钟')
    expect(html).toContain('归档')
  })

  it('surfaces logging/redaction/openai errors in computeSettingsBlockedReason', () => {
    const blocked = computeSettingsBlockedReason(
      { logging: { retain_days: 5, debug_retain_days: 8, max_mb: 1024 } },
      new Set(['logging'])
    )
    expect(blocked).toContain('不能大于保留天数')
  })
})

describe('P3-02: per-card pending badges reflect only the edited card slice', () => {
  it('marks only the single edited card pending across all 14 cards', () => {
    const server = {
      sticky: {
        enabled: true,
        ttl_seconds: 86400,
        outbound_session: 'rebuild',
      },
      pool: {
        strategy: 'balanced',
        reset_priority: true,
        queue_max: 50,
        fallback_wait_timeout_ms: 30000,
      },
      inference: { session_slots: 20, prewarm_enabled: false },
      tiers: {
        default: {
          limit_5h: 0.85,
          limit_7d: 0.8,
          max_concurrency: 2,
          max_rpm: 0,
        },
        pro: { limit_5h: 0.85, limit_7d: 0.8, max_concurrency: 2, max_rpm: 0 },
        max: { limit_5h: 0.95, limit_7d: 0.95, max_concurrency: 4, max_rpm: 0 },
      },
      quota: { block_on_5h: true, block_on_7d: true },
      codex: {
        quota: {
          limit_5h: 1,
          limit_7d: 1,
          max_concurrency: 2,
          max_rpm: 0,
          max_sessions: 0,
        },
      },
    }

    // Editing only sticky.ttl_seconds must ONLY flip sticky.ttl
    const draft = {
      ...server,
      sticky: { ...server.sticky, ttl_seconds: 3600 },
    }
    const pending = computePendingCards(draft, server)
    expect(pending).toEqual({
      sticky: { binding: false, ttl: true, outbound: false },
      pool: { strategy: false, seats: false, queue: false },
      quota: {
        gates: false,
        concurrency: false,
        rpm: false,
        dailySessions: false,
      },
      openai: {
        strategy: false,
        gates: false,
        concurrency: false,
        rpm: false,
        sessions: false,
      },
      gemini: {
        strategy: false,
      },
    })

    // Editing only codex.quota.max_sessions must ONLY flip openai.sessions
    const openaiDraft = {
      ...server,
      codex: {
        quota: { ...server.codex.quota, max_sessions: 8 },
      },
    }
    expect(computePendingCards(openaiDraft, server)).toEqual({
      sticky: { binding: false, ttl: false, outbound: false },
      pool: { strategy: false, seats: false, queue: false },
      quota: {
        gates: false,
        concurrency: false,
        rpm: false,
        dailySessions: false,
      },
      openai: {
        strategy: false,
        gates: false,
        concurrency: false,
        rpm: false,
        sessions: true,
      },
      gemini: {
        strategy: false,
      },
    })

    // Editing only quota.daily_session_gate must ONLY flip quota.dailySessions (not quota.gates)
    const dailySessionDraft = {
      ...server,
      quota: {
        ...server.quota,
        daily_session_gate: {
          enabled: true,
          reset_timezone: 'Asia/Shanghai',
          tier_limits: {
            default: 0,
            pro: 20,
            max_5x: 50,
            max_20x: 100,
            team: 0,
            enterprise: 0,
          },
        },
      },
    }
    expect(computePendingCards(dailySessionDraft, server)).toEqual({
      sticky: { binding: false, ttl: false, outbound: false },
      pool: { strategy: false, seats: false, queue: false },
      quota: {
        gates: false,
        concurrency: false,
        rpm: false,
        dailySessions: true,
      },
      openai: {
        strategy: false,
        gates: false,
        concurrency: false,
        rpm: false,
        sessions: false,
      },
      gemini: {
        strategy: false,
      },
    })

    // Editing only quota.block_on_5h must ONLY flip quota.gates (not quota.dailySessions)
    const gatesOnlyDraft = {
      ...server,
      quota: { ...server.quota, block_on_5h: false },
    }
    expect(computePendingCards(gatesOnlyDraft, server).quota).toEqual({
      gates: true,
      concurrency: false,
      rpm: false,
      dailySessions: false,
    })
  })
})

describe('Anthropic daily session creation gate (Settings -> Quota)', () => {
  it('normalizes defaults, canonicalizes IANA timezone, and clamps tier limits', () => {
    expect(normalizeDailySessionGate(undefined)).toEqual({
      enabled: false,
      reset_timezone: 'UTC',
      tier_limits: {
        default: 0,
        pro: 0,
        max_5x: 0,
        max_20x: 0,
        team: 0,
        enterprise: 0,
      },
      hourly_tier_limits: {
        default: 0,
        pro: 0,
        max_5x: 0,
        max_20x: 0,
        team: 0,
        enterprise: 0,
      },
    })
    expect(
      normalizeDailySessionGate({
        enabled: true,
        reset_timezone: 'asia/shanghai',
        tier_limits: {
          pro: 25,
          max_5x: -10,
          max_20x: DAILY_SESSION_LIMIT_MAX + 500,
        },
        hourly_tier_limits: { pro: 5, max_5x: -1 },
      })
    ).toEqual({
      enabled: true,
      reset_timezone: 'Asia/Shanghai',
      tier_limits: {
        default: 0,
        pro: 25,
        max_5x: 0,
        max_20x: DAILY_SESSION_LIMIT_MAX,
        team: 0,
        enterprise: 0,
      },
      hourly_tier_limits: {
        default: 0,
        pro: 5,
        max_5x: 0,
        max_20x: 0,
        team: 0,
        enterprise: 0,
      },
    })
    expect(
      normalizeDailySessionGate({ reset_timezone: 'Invalid/Zone' })
        .reset_timezone
    ).toBe('UTC')
  })

  it('validates every daily_session_gate rule individually', () => {
    expect(dailySessionGateError({})).toBeNull()
    expect(dailySessionGateError({ daily_session_gate: undefined })).toBeNull()
    expect(dailySessionGateError({ daily_session_gate: null })).toContain(
      '必须是对象'
    )
    expect(dailySessionGateError({ daily_session_gate: [] })).toContain(
      '必须是对象'
    )
    expect(
      dailySessionGateError({ daily_session_gate: { extra_key: 1 } })
    ).toContain('未知字段')
    expect(
      dailySessionGateError({ daily_session_gate: { enabled: 'yes' } })
    ).toContain('布尔值')
    expect(
      dailySessionGateError({ daily_session_gate: { reset_timezone: '' } })
    ).toContain('IANA')
    expect(
      dailySessionGateError({
        daily_session_gate: { reset_timezone: '+08:00' },
      })
    ).toContain('IANA')
    expect(
      dailySessionGateError({
        daily_session_gate: { reset_timezone: 'Mars/Olympus' },
      })
    ).toContain('IANA')
    expect(
      dailySessionGateError({ daily_session_gate: { tier_limits: null } })
    ).toContain('分档上限必须是对象')
    expect(
      dailySessionGateError({ daily_session_gate: { tier_limits: [] } })
    ).toContain('分档上限必须是对象')
    expect(
      dailySessionGateError({
        daily_session_gate: { tier_limits: { max: 50 } },
      })
    ).toContain('未知账号等级')
    expect(
      dailySessionGateError({
        daily_session_gate: { tier_limits: { pro: -1 } },
      })
    ).toContain('Pro')
    expect(
      dailySessionGateError({
        daily_session_gate: { tier_limits: { max_5x: 1.5 } },
      })
    ).toContain('Max 5x')
    expect(
      dailySessionGateError({
        daily_session_gate: { tier_limits: { max_20x: '50' } },
      })
    ).toContain('Max 20x')
    expect(
      dailySessionGateError({
        daily_session_gate: {
          tier_limits: { enterprise: DAILY_SESSION_LIMIT_MAX + 1 },
        },
      })
    ).toContain('Enterprise')
    expect(
      dailySessionGateError({
        daily_session_gate: {
          enabled: true,
          reset_timezone: 'Asia/Shanghai',
          tier_limits: {
            default: 0,
            pro: 20,
            max_5x: 50,
            max_20x: 100,
            team: 30,
            enterprise: 200,
          },
        },
      })
    ).toBeNull()
  })

  it('blocks saving invalid daily_session_gate and canonicalizes valid save payloads', () => {
    const blocked = computeSettingsBlockedReason(
      { quota: { daily_session_gate: { reset_timezone: 'Mars/Olympus' } } },
      new Set(['quota'])
    )
    expect(blocked).toContain('IANA')

    const server = {
      quota: {
        block_on_5h: true,
        daily_session_gate: {
          enabled: false,
          reset_timezone: 'UTC',
          tier_limits: {
            default: 0,
            pro: 0,
            max_5x: 0,
            max_20x: 0,
            team: 0,
            enterprise: 0,
          },
        },
      },
    }
    const draft = {
      quota: {
        ...server.quota,
        daily_session_gate: {
          enabled: true,
          reset_timezone: 'asia/shanghai',
          tier_limits: { pro: 20, max_5x: 50 },
          hourly_tier_limits: { pro: 4 },
        },
      },
    }
    const { body, changedSections } = buildRoutingSavePayload(draft, server)
    expect(changedSections.has('quota')).toBe(true)
    expect((body.quota as Record<string, unknown>).block_on_5h).toBe(true)
    expect((body.quota as Record<string, unknown>).daily_session_gate).toEqual({
      enabled: true,
      reset_timezone: 'Asia/Shanghai',
      tier_limits: {
        default: 0,
        pro: 20,
        max_5x: 50,
        max_20x: 0,
        team: 0,
        enterprise: 0,
      },
      hourly_tier_limits: {
        default: 0,
        pro: 4,
        max_5x: 0,
        max_20x: 0,
        team: 0,
        enterprise: 0,
      },
    })
  })

  it('formats summaries and renders the 4th QuotaSummary card and PlatformAccountList daily usage', () => {
    expect(formatDailySessionGateSummary(undefined)).toBe('已关闭')
    expect(
      formatDailySessionGateSummary({ enabled: true, reset_timezone: 'UTC' })
    ).toBe('已开启 · 全部不限 · UTC')
    expect(
      formatDailySessionGateSummary({
        enabled: true,
        reset_timezone: 'Asia/Shanghai',
        tier_limits: { pro: 20, max_5x: 50, max_20x: 100 },
      })
    ).toBe('Pro 20 · Max 5x 50 · Max 20x 100 · Asia/Shanghai')
    expect(
      formatDailySessionGateSummary({
        enabled: true,
        reset_timezone: 'UTC',
        tier_limits: { pro: 20 },
        hourly_tier_limits: { pro: 3, max_5x: 5 },
      })
    ).toBe('Pro 20/日 3/时 · Max 5x 5/时 · UTC')
    expect(
      dailySessionGateError({
        daily_session_gate: { hourly_tier_limits: { pro: 1.5 } },
      })
    ).toContain('每小时新会话上限')

    const htmlOff = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <QuotaTierPane
          tiers={{}}
          quota={{}}
          pendingCards={{
            gates: false,
            concurrency: false,
            rpm: false,
            dailySessions: true,
          }}
          onChange={() => {}}
          onQuotaChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(htmlOff).toContain('每日新会话闸门')
    expect(htmlOff).not.toContain('允许的最大请求体')
    expect(htmlOff).toContain('已关闭')
    expect(htmlOff).toContain('待保存')

    const htmlOn = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <QuotaTierPane
          tiers={{}}
          quota={{
            daily_session_gate: {
              enabled: true,
              reset_timezone: 'Asia/Shanghai',
              tier_limits: { pro: 20, max_5x: 50, max_20x: 100 },
            },
          }}
          onChange={() => {}}
          onQuotaChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(htmlOn).toContain('Pro 20 · Max 5x 50 · Max 20x 100 · Asia/Shanghai')

    const listHtml = renderToStaticMarkup(
      <PlatformAccountList
        platform='claude'
        loading={false}
        error={null}
        items={[
          {
            id: 'vm-01',
            name: 'Claude 1',
            quota_override: { daily_session_limit: 0 },
            daily_sessions: {
              enabled: true,
              active: false,
              used: 12,
              pending: 0,
              limit: 0,
              remaining: null,
              blocked: false,
              day_key: '2026-12-01',
              timezone: 'UTC',
              reset_at: '2026-12-02T00:00:00.000Z',
              reset_at_ms: Date.parse('2026-12-02T00:00:00.000Z'),
              tier_key: 'pro',
              source: 'override',
            },
          },
          {
            id: 'vm-02',
            name: 'Claude 2',
            quota_override: { daily_session_limit: null },
            daily_sessions: {
              enabled: true,
              active: true,
              used: 50,
              pending: 0,
              limit: 50,
              remaining: 0,
              blocked: true,
              day_key: '2026-12-01',
              timezone: 'UTC',
              reset_at: '2026-12-02T00:00:00.000Z',
              reset_at_ms: Date.parse('2026-12-02T00:00:00.000Z'),
              tier_key: 'max_5x',
              source: 'tier',
            },
          },
        ]}
      />
    )
    expect(listHtml).toContain('来源：当前实例覆盖')
    expect(listHtml).toContain('来源：跟随全局')
    expect(listHtml).toContain('今日新会话：12/不限')
    expect(listHtml).toContain('今日新会话：50/50')
  })

  it('preserves disabled Gemini queue and keeps queue changes separate from session slots', () => {
    const server = {
      pool: { queue_max: 50, fallback_wait_timeout_ms: 30000 },
      inference: { session_slots: 5 },
      gemini: {
        pool: {
          max_concurrency_per_account: 3,
          max_queue: 7,
          queue_timeout_ms: 6000,
        },
      },
    }
    const draft = {
      ...server,
      pool: { queue_max: 23, fallback_wait_timeout_ms: 17000 },
      gemini: { pool: { ...server.gemini.pool, max_queue: 0 } },
    }
    const pending = computePendingCards(draft, server)
    expect(pending.pool.queue).toBe(true)
    expect(pending.pool.seats).toBe(false)
    const { body } = buildRoutingSavePayload(draft, server)
    expect(body.pool).toEqual(draft.pool)
    expect(body.gemini).toEqual(draft.gemini)
    expect(body).not.toHaveProperty('inference')
  })

  it('tracks inference.mode_b_builder_profile and mode_b_max_builders in pool.seats pending state, tab labels, and save payload', () => {
    const server = {
      inference: {
        session_slots: 20,
        prewarm_enabled: false,
        mode_b_builder_profile: 'auto',
        mode_b_max_builders: null,
      },
      pool: {
        strategy: 'balanced',
        reset_priority: true,
        queue_max: 50,
        fallback_wait_timeout_ms: 30000,
      },
    }
    const draftProfile = {
      ...server,
      inference: {
        ...server.inference,
        mode_b_builder_profile: 'performance',
      },
    }
    expect(computePendingCards(draftProfile, server).pool.seats).toBe(true)
    expect(dirtySettingsTabLabels(draftProfile, server)).toContain('账号池')
    const { body: profileBody } = buildRoutingSavePayload(draftProfile, server)
    expect(
      (profileBody.inference as Record<string, unknown>).mode_b_builder_profile
    ).toBe('performance')
    expect(
      (profileBody.inference as Record<string, unknown>).mode_b_max_builders
    ).toBe(null)

    const draftMax = {
      ...server,
      inference: {
        ...server.inference,
        mode_b_max_builders: 3,
      },
    }
    expect(computePendingCards(draftMax, server).pool.seats).toBe(true)
    expect(dirtySettingsTabLabels(draftMax, server)).toContain('账号池')
    const { body: maxBody } = buildRoutingSavePayload(draftMax, server)
    expect(
      (maxBody.inference as Record<string, unknown>).mode_b_builder_profile
    ).toBe('auto')
    expect(
      (maxBody.inference as Record<string, unknown>).mode_b_max_builders
    ).toBe(3)
  })
})

describe('3-pool scheduling strategies (balanced | fill | cache_first) & live main_pools', () => {
  it('preserves cache_first across anthropic/openai/google, normalizes legacy round_robin, and clears codex strategy to null on inherit', () => {
    const server = {
      pool: { strategy: 'balanced', reset_priority: true },
      codex: {
        enabled: true,
        pool: { strategy: 'fill' },
        quota: {
          limit_5h: 1,
          limit_7d: 1,
          max_concurrency: 2,
          max_rpm: 0,
          max_sessions: 0,
        },
      },
      gemini: { pool: { strategy: 'round_robin' } },
    }
    const draft = {
      pool: { strategy: 'cache_first', reset_priority: true },
      codex: {
        ...server.codex,
        pool: { strategy: 'cache_first' },
      },
      gemini: { pool: { strategy: 'round_robin' } },
    }
    const pending = computePendingCards(draft, server)
    expect(pending.pool.strategy).toBe(true)
    expect(pending.openai.strategy).toBe(true)

    const { body } = buildRoutingSavePayload(draft, server)
    expect((body.pool as Record<string, unknown>).strategy).toBe('cache_first')
    expect(
      ((body.codex as Record<string, unknown>).pool as Record<string, unknown>)
        .strategy
    ).toBe('cache_first')

    // Clearing OpenAI strategy back to inherit emits explicit null so backend shallow-merge clears it
    const resetDraft = {
      ...server,
      codex: { ...server.codex, pool: { strategy: null } },
      gemini: { pool: { strategy: 'cache_first' } },
    }
    expect(computePendingCards(resetDraft, server).openai.strategy).toBe(true)
    const { body: resetBody } = buildRoutingSavePayload(resetDraft, server)
    expect(
      (
        (resetBody.codex as Record<string, unknown>).pool as Record<
          string,
          unknown
        >
      ).strategy
    ).toBeNull()
    expect(
      (
        (resetBody.gemini as Record<string, unknown>).pool as Record<
          string,
          unknown
        >
      ).strategy
    ).toBe('cache_first')

    // Legacy round_robin in gemini draft normalizes to balanced on save
    const legacyGeminiSave = buildRoutingSavePayload(
      { ...server, gemini: { pool: { strategy: 'round_robin' } } },
      { ...server, gemini: { pool: { strategy: 'fill' } } }
    )
    expect(
      (
        (legacyGeminiSave.body.gemini as Record<string, unknown>)
          .pool as Record<string, unknown>
      ).strategy
    ).toBe('balanced')

    // Clearing Gemini strategy back to inherit emits explicit null, flips gemini.strategy pending, and marks Gemini tab dirty
    const geminiOverrideServer = {
      ...server,
      gemini: { pool: { strategy: 'cache_first', accounts_per_daemon: 50 } },
    }
    const geminiResetDraft = {
      ...geminiOverrideServer,
      gemini: { pool: { strategy: null, accounts_per_daemon: 50 } },
    }
    expect(
      computePendingCards(geminiResetDraft, geminiOverrideServer).gemini
        .strategy
    ).toBe(true)
    expect(
      dirtySettingsTabLabels(geminiResetDraft, geminiOverrideServer)
    ).toContain('Gemini')
    const { body: geminiResetBody } = buildRoutingSavePayload(
      geminiResetDraft,
      geminiOverrideServer
    )
    expect(
      (
        (geminiResetBody.gemini as Record<string, unknown>).pool as Record<
          string,
          unknown
        >
      ).strategy
    ).toBeNull()

    // Inheriting on both draft (null / '' / 'inherit') and server (null / omitted) keeps gemini.strategy clean
    const geminiBothInherit = computePendingCards(
      { ...server, gemini: { pool: { strategy: 'inherit' } } },
      { ...server, gemini: { pool: { strategy: null } } }
    )
    expect(geminiBothInherit.gemini.strategy).toBe(false)

    // Setting explicit override from null server marks gemini.strategy dirty and preserves value
    const geminiSetDraft = {
      ...server,
      gemini: { pool: { strategy: 'fill', accounts_per_daemon: 50 } },
    }
    const geminiNullServer = {
      ...server,
      gemini: { pool: { strategy: null, accounts_per_daemon: 50 } },
    }
    expect(
      computePendingCards(geminiSetDraft, geminiNullServer).gemini.strategy
    ).toBe(true)
    expect(
      (
        (
          buildRoutingSavePayload(geminiSetDraft, geminiNullServer).body
            .gemini as Record<string, unknown>
        ).pool as Record<string, unknown>
      ).strategy
    ).toBe('fill')

    const openaiHtml = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <OpenaiPane
          websocket={{}}
          codex={{ enabled: true, pool: { strategy: 'cache_first' } }}
          onWebsocketChange={() => {}}
          onCodexChange={() => {}}
        />
      </QueryClientProvider>
    )
    expect(openaiHtml).toContain('OpenAI 主池调度策略')
    expect(openaiHtml).toContain('跟随全局')
    expect(openaiHtml).toContain('缓存优先')
  })

  it('tracks and normalizes pool.unbound_idle_first_window_seconds (0..86400 or null default)', () => {
    const server = {
      pool: { strategy: 'cache_first', reset_priority: true },
    }
    const draftZero = {
      pool: {
        strategy: 'cache_first',
        reset_priority: true,
        unbound_idle_first_window_seconds: 0,
      },
    }
    expect(computePendingCards(draftZero, server).pool.strategy).toBe(true)
    const { body } = buildRoutingSavePayload(draftZero, server)
    expect(
      (body.pool as Record<string, unknown>).unbound_idle_first_window_seconds
    ).toBe(0)

    // The effective runtime default is 300s (Claude / mixed pools); a draft equal to it is not a change,
    // and the old 3600 is now an explicit override.
    const draftDefault = {
      pool: {
        strategy: 'cache_first',
        reset_priority: true,
        unbound_idle_first_window_seconds: 300,
      },
    }
    expect(computePendingCards(draftDefault, server).pool.strategy).toBe(false)
    const draftLegacyDefault = {
      pool: {
        strategy: 'cache_first',
        reset_priority: true,
        unbound_idle_first_window_seconds: 3600,
      },
    }
    expect(computePendingCards(draftLegacyDefault, server).pool.strategy).toBe(
      true
    )
    expect(POOL_DEFAULTS.unbound_idle_first_window_seconds).toBe(300)

    // Out-of-range values are clamped to 0..86400 before they reach the API.
    const clamped = buildRoutingSavePayload(
      {
        pool: {
          strategy: 'cache_first',
          reset_priority: true,
          unbound_idle_first_window_seconds: 999999,
        },
      },
      server
    ).body
    expect(
      (clamped.pool as Record<string, unknown>)
        .unbound_idle_first_window_seconds
    ).toBe(86400)
    const clampedLow = buildRoutingSavePayload(
      {
        pool: {
          strategy: 'cache_first',
          reset_priority: true,
          unbound_idle_first_window_seconds: -5,
        },
      },
      server
    ).body
    expect(
      (clampedLow.pool as Record<string, unknown>)
        .unbound_idle_first_window_seconds
    ).toBe(0)
  })

  it('wires strategy and main_pools 3-pool 2-state summary into PoolLivePanel', () => {
    const qc = new QueryClient()
    qc.setQueryData(['panel', 'vms'], {
      items: [
        {
          id: 'vm-1',
          name: 'A-1',
          main_pool: 'anthropic',
          availability_state: 'available',
          restricted: true,
          restrict_reasons: ['seats_full'],
          seats_used: 4,
          seats_max: 4,
        },
      ],
      pool_queue: { global_queue_depth: 1, queue_max: 50 },
      main_pools: {
        anthropic: {
          main_pool: 'anthropic',
          pool_id: '__virtual_claude__',
          strategy: 'cache_first',
          available_count: 5,
          unrestricted_count: 4,
          restricted_count: 1,
          unavailable_count: 2,
          queue_depth: 3,
          queue_max: 50,
        },
        openai: {
          main_pool: 'openai',
          pool_id: '__virtual_codex__',
          strategy: 'fill',
          available_count: 3,
          unrestricted_count: 3,
          restricted_count: 0,
          unavailable_count: 1,
          queue_depth: 0,
          queue_max: 50,
        },
        google: {
          main_pool: 'google',
          pool_id: '__virtual_gemini__',
          strategy: 'balanced',
          available_count: 2,
          unrestricted_count: 1,
          restricted_count: 1,
          unavailable_count: 0,
          queue_depth: 0,
          queue_max: 50,
        },
      },
    })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <PoolLivePanel strategy='cache_first' queueMax={50} />
      </QueryClientProvider>
    )
    expect(html).toContain('策略：缓存优先')
    expect(html).toContain('三主池实时汇总')
    expect(html).toContain('可用 5（含受限 1）')
    expect(html).toContain('不可用 2')
    expect(html).toContain('可用 3')
    expect(html).toContain('可用 2（含受限 1）')
  })

  it('wires all LogsPane SettingRow labels to their controls', () => {
    const html = renderToStaticMarkup(
      <LogsPane
        value={{
          mode: 'normal',
          retain_days: 7,
          debug_retain_days: 3,
          max_mb: 2048,
        }}
        onChange={() => undefined}
      />
    )
    const labels = [
      ...html.matchAll(/<label[^>]*for="([^"]+)"[^>]*>([^<]+)<\/label>/g),
    ]
    expect(labels.map((m) => m[2])).toEqual([
      '记录模式',
      '保留天数',
      'Debug 保留天数',
      '单条 Debug 字符上限',
      'Debug 载荷上限 (MiB)',
    ])
    for (const [, targetId] of labels) {
      expect(html).toContain(`id="${targetId}"`)
    }
  })

  it('wires SliderSetting thumb id/labelledby, ChipGroup roving tabIndex, and handleRovingKeyDown arrows', () => {
    const sliderHtml = renderToStaticMarkup(
      <SliderSetting
        id='slider-test'
        label='测试阈值'
        value={30}
        min={10}
        max={60}
        format={(v) => `${v}s`}
        onChange={() => {}}
      />
    )
    expect(sliderHtml).toContain('id="slider-test-label"')
    expect(sliderHtml).toMatch(
      /data-slot="slider-thumb"[^>]*id="slider-test"[^>]*aria-labelledby="slider-test-label"/
    )

    const chipHtml = renderToStaticMarkup(
      <ChipGroup
        label='模式选择'
        value='b'
        options={[
          ['a', '选项 A'],
          ['b', '选项 B'],
          ['c', '选项 C'],
        ]}
        onChange={() => {}}
      />
    )
    expect(chipHtml).toContain('role="radiogroup"')
    expect(chipHtml).toMatch(
      /aria-checked="true"[^>]*tabindex="0"|tabindex="0"[^>]*aria-checked="true"/
    )
    expect(chipHtml).toMatch(
      /aria-checked="false"[^>]*tabindex="-1"|tabindex="-1"[^>]*aria-checked="false"/
    )

    const selected: string[] = []
    const focusFirst = vi.fn()
    const focusLast = vi.fn()
    const mkEvent = (key: string) =>
      ({
        key,
        preventDefault: vi.fn(),
        currentTarget: {
          closest: () => ({
            querySelectorAll: () => [
              { focus: focusFirst },
              { focus: vi.fn() },
              { focus: focusLast },
            ],
          }),
        },
      }) as unknown as React.KeyboardEvent<HTMLElement>

    const evRight = mkEvent('ArrowRight')
    handleRovingKeyDown(evRight, ['a', 'b', 'c'], 1, (v) => selected.push(v))
    expect(evRight.preventDefault).toHaveBeenCalled()
    expect(selected[0]).toBe('c')
    expect(focusLast).toHaveBeenCalled()

    const evWrap = mkEvent('ArrowLeft')
    handleRovingKeyDown(evWrap, ['a', 'b', 'c'], 0, (v) => selected.push(v))
    expect(selected[1]).toBe('c')
  })

  it('renders VarsHint as a definition list, binds PersonaBlockCard switches, and secures QuotaTierPane & PoolPane controls', () => {
    const varsHtml = renderToStaticMarkup(
      <VarsHint vars={[['billing', '账单占位']]} />
    )
    expect(varsHtml).toContain('<dl')
    expect(varsHtml).toContain('{{billing}}')
    expect(varsHtml).toContain('账单占位')
    expect(varsHtml).not.toContain('title="账单占位"')

    const editorHtml = renderToStaticMarkup(
      <PersonaTemplateEditor
        text='[{"id":"b1","type":"text","text":"hi"}]'
        blocks={[{ id: 'b1', type: 'text', text: 'hi' }]}
        hasErrors={false}
        onTextChange={() => {}}
        onBlocksChange={() => {}}
      />
    )
    expect(editorHtml).toContain('border-destructive/45')
    expect(editorHtml).toMatch(/<label[^>]*for="[^"]+-hide"[^>]*>遮罩<\/label>/)
    expect(editorHtml).toMatch(/<label[^>]*for="[^"]+-drop"[^>]*>空丢<\/label>/)

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const poolHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <PoolPane
          pool={{ strategy: 'balanced', idle_first_window_seconds: 15 }}
          failover={{}}
          inference={{}}
          onPoolChange={() => {}}
          onFailoverChange={() => {}}
          onInferenceChange={() => {}}
        />
      </QueryClientProvider>
    )
    const quotaHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <QuotaTierPane
          tiers={{}}
          quota={{}}
          onChange={() => {}}
          onQuotaChange={() => {}}
        />
      </QueryClientProvider>
    )
    qc.clear()
    expect(poolHtml).toContain('会话占位容量')
    expect(poolHtml).toContain('排队等待')
    expect(poolHtml).toContain('min-h-11')

    const draftInputHtml = renderToStaticMarkup(
      <DraftIntInput
        id='pool-idle-first-window'
        min={0}
        max={86400}
        fallback={0}
        value={15}
        onCommit={() => {}}
      />
    )
    expect(draftInputHtml).toContain('id="pool-idle-first-window"')
    expect(draftInputHtml).toContain('value="15"')

    expect(quotaHtml).toContain('每日新会话闸门')
    expect(quotaHtml).toContain('min-h-11')

    const reqSizeHtml = renderToStaticMarkup(
      <RequestSizePane
        failover={{}}
        maxBodyMib={16}
        onFailoverChange={() => {}}
      />
    )
    expect(reqSizeHtml).toContain(
      '<legend class="sr-only">请求体上限设置</legend>'
    )
  })
})
