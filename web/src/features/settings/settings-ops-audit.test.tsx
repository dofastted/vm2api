import type { ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  keepPreviousData,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { databaseMetricsQueryOptions } from '@/features/database/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { AboutPane } from './about-pane'
import { BackupPane } from './backup-pane'
import {
  backupActionDisabled,
  backupEngineOf,
  backupFormatBadge,
  backupRestoreDisabled,
  parseBackupFilename,
} from './backup-utils'
import { NotifyPane } from './notify-pane'
import { NotifyAuditTable } from './notify/notify-audit-table'
import { NotifyEfficiencyPanel } from './notify/notify-efficiency-panel'
import {
  NotifyPreviewCard,
  type NotifyPreviewMap,
  rejectPreviewRequest,
  resolvePreviewRequest,
  shouldAutoFetchPreview,
  startPreviewRequest,
} from './notify/notify-preview-card'
import { OfficialCcSettingsPane } from './official-cc-pane'
import {
  backupConfigQueryOptions,
  backupsQueryOptions,
  geminiDaemonStatusQueryOptions,
  healthProbeQueryOptions,
  notifyDeliveriesQueryOptions,
  notifyEfficiencyQueryOptions,
  notifyQueryOptions,
  routingQueryOptions,
} from './queries'
import { Socks5Pane } from './socks5-pane'
import { TelemetryPane } from './telemetry-pane'

const {
  confirmDialogCalls,
  recordedMutations,
  mockApi,
  toastSuccess,
  toastError,
  mutationPendingOverride,
} = vi.hoisted(() => ({
  confirmDialogCalls: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    confirmText?: ReactNode
    cancelBtnText?: string
    destructive?: boolean
    isLoading?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
  recordedMutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    mutateSpy: ReturnType<typeof vi.fn>
  }>,
  mockApi: vi.fn(),
  toastSuccess: vi.fn(),
  toastError: vi.fn(),
  mutationPendingOverride: { pendingIndex: null as number | null },
}))

vi.mock('@/lib/api', async (importOriginal) => {
  const original = await importOriginal<typeof import('@/lib/api')>()
  return {
    ...original,
    api: mockApi,
  }
})

vi.mock('sonner', () => ({
  toast: {
    success: toastSuccess,
    error: toastError,
  },
}))

vi.mock('@/components/confirm-dialog', () => ({
  ConfirmDialog: (props: (typeof confirmDialogCalls)[number]) => {
    confirmDialogCalls.push(props)
    return (
      <div
        data-confirm-dialog={String(props.title)}
        data-loading={String(Boolean(props.isLoading))}
      />
    )
  },
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const original =
    await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...original,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const idx = recordedMutations.length
      const result = (original.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn(result.mutate)
      recordedMutations.push({ options, mutateSpy })
      if (mutationPendingOverride.pendingIndex === idx) {
        return { ...result, isPending: true, mutate: mutateSpy }
      }
      return { ...result, mutate: mutateSpy }
    }) as typeof UseMutationFn,
  }
})

beforeEach(() => {
  confirmDialogCalls.length = 0
  recordedMutations.length = 0
  mockApi.mockReset()
  toastSuccess.mockReset()
  toastError.mockReset()
  mutationPendingOverride.pendingIndex = null
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children, to }: { children: ReactNode; to: string }) => (
    <a href={to}>{children}</a>
  ),
}))

vi.mock('@/components/ui/collapsible', () => ({
  Collapsible: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  CollapsibleTrigger: ({ children }: { children: ReactNode }) => (
    <button type='button'>{children}</button>
  ),
  CollapsibleContent: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
}))

function renderWithClient(
  node: ReactNode,
  seed?: (client: QueryClient) => void
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  seed?.(client)
  try {
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>{node}</QueryClientProvider>
    )
  } finally {
    client.clear()
  }
}

describe('P3-03: OfficialCcSettingsPane copy and hello placeholder', () => {
  it('adds placeholder="hello" and calibrates OAuth profile vs usage tier copy', () => {
    const html = renderToStaticMarkup(
      <OfficialCcSettingsPane config={{}} onChange={() => {}} />
    )
    expect(html).toContain('官方 Claude Code 初装')
    expect(html).toContain('placeholder="hello"')
    expect(html).toContain(
      '优先取官方 OAuth profile 等级，缺失时按完整官方 usage 推断'
    )
    expect(html).not.toContain('账号等级以完整官方 usage 为准')
    expect(html).not.toContain('首次对话后保持常驻')
  })
})

describe('P2-11 & P3-05: TelemetryPane card separation, retroactive warning, and Socks5Pane copy', () => {
  it('splits immediate slot switches from deferred global policy card and warns on retroactive opt-in', () => {
    const html = renderWithClient(
      <TelemetryPane
        auditRetention={7}
        onAuditRetentionChange={() => {}}
        interval={600}
        defaultEnabled={true}
        disableNonessentialTraffic={false}
        onIntervalChange={() => {}}
        onDefaultEnabledChange={() => {}}
        onDisableNonessentialTrafficChange={() => {}}
      />,
      (client) => {
        client.setQueryData(routingQueryOptions().queryKey, {
          telemetry: { default_enabled: false },
        })
        client.setQueryData(dashboardQueryOptions().queryKey, {
          vms: [
            {
              id: 'vm-01',
              name: 'Claude 1',
              status: 'running',
              seed_policy: { telemetry_disabled: true },
            },
          ],
        } as never)
      }
    )

    expect(html).toContain('实例遥测开关')
    expect(html).toContain('即时生效')
    expect(html).toContain('全局遥测策略')
    expect(html).toContain('CRAG 上传回执保留时间')
    expect(html).toContain('1 个月（30 天）')
    expect(html).toContain('需底部保存')
    expect(html).toContain('默认开启遥测（保存时同步现有 Claude 实例）')
    expect(html).toContain('当前有 1 个现有 Claude 实例处于关闭状态')
    expect(html).not.toContain('>新建槽默认开启<')
  })

  it('notes per-node bind_limit adjustment on /proxies in Socks5Pane', () => {
    const html = renderWithClient(<Socks5Pane />)
    expect(html).toContain('bind_limit')
    expect(html).toContain('/proxies')
    expect(html).toContain('默认上限 5 台')
  })
})

describe('P2-12: NotifyPane console placeholder and email SMTP channel', () => {
  it('renders /cc placeholder, 4th email status pill, and SMTP config card', () => {
    const seed = (client: QueryClient) => {
      client.setQueryData(notifyQueryOptions().queryKey, {
        config: {} as never,
        channels: {
          email: true,
          telegram: false,
          wecom: false,
          feishu: false,
          dingtalk: true,
          any: true,
        },
      })
    }
    const rulesHtml = renderWithClient(
      <NotifyPane value={undefined} onChange={() => {}} defaultTab='rules' />,
      seed
    )
    expect(rulesHtml).toContain('placeholder="https://panel.example.com/cc"')
    expect(rulesHtml).toContain('邮件已就绪')
    expect(rulesHtml).toContain('钉钉已就绪')

    const channelsHtml = renderWithClient(
      <NotifyPane
        value={undefined}
        onChange={() => {}}
        defaultTab='channels'
      />,
      seed
    )
    expect(channelsHtml).toContain('钉钉群自定义机器人')
    expect(channelsHtml).toContain('aria-label="钉钉 Webhook"')
    expect(channelsHtml).toContain('aria-label="钉钉加签密钥"')
    expect(channelsHtml).toContain('aria-label="钉钉 @所有人"')
    expect(channelsHtml).toContain('邮件通知（SMTP）')
    expect(channelsHtml).toContain('aria-label="SMTP 服务器"')
    expect(channelsHtml).toContain('aria-label="SMTP 端口"')
    expect(channelsHtml).toContain('aria-label="邮件收件人"')
  })

  it('renders 4-column efficiency KPIs, 3-platform snapshot, Telegram preview, anti-noise rules, and audit log filters', () => {
    const seed = (client: QueryClient) => {
      client.setQueryData(notifyQueryOptions().queryKey, {
        config: { enabled: true } as never,
        channels: {
          email: false,
          telegram: true,
          wecom: false,
          feishu: false,
          any: true,
        },
        active_incidents: 1,
        snapshot: {
          platforms: {
            anthropic: {
              total: 20,
              with_token: 20,
              valid: 18,
              limited: 1,
              invalid: 1,
              today_revoked: 1,
              recoverable: 2,
              no_token: 0,
            },
            openai: {
              total: 10,
              with_token: 10,
              valid: 9,
              limited: 1,
              invalid: 0,
              today_revoked: 0,
              recoverable: 1,
              no_token: 0,
            },
            google: {
              total: 8,
              with_token: 8,
              valid: 7,
              limited: 0,
              invalid: 1,
              today_revoked: 0,
              recoverable: 1,
              no_token: 0,
            },
          },
          periods: {
            daily: {
              cost_total: 142.86,
              cost_by_platform: {
                anthropic: 89.2,
                openai: 38.16,
                google: 15.5,
              },
              errors_total: 12,
              sla_pct: 99.1,
              anthropic_400: {
                upstream_total: 19,
                risk_audit: 4,
                downstream_total: 5,
              },
            },
          },
          rpm: {
            total: 86,
            by_platform: { anthropic: 48, openai: 26, google: 12 },
          },
          servers: {
            count: 1,
            offline_count: 0,
            nodes: [
              {
                id: 'local',
                name: 'local',
                online: true,
                cpu_pct: 34,
                mem_pct: 62,
                disk_pct: 48,
              },
            ],
          },
        },
      })
      client.setQueryData(notifyEfficiencyQueryOptions('24h').queryKey, {
        range: '24h',
        kpi: {
          total_evaluated: 142,
          sent: 14,
          failed: 0,
          suppressed: 110,
          suppressed_debounce: 50,
          suppressed_dedup: 40,
          suppressed_cooldown: 15,
          suppressed_quiet_hours: 5,
          merged: 18,
          skipped_healthy: 0,
          noise_reduced: 128,
          noise_reduction_rate: 0.9014,
          delivery_success_rate: 1,
          effective_signal_rate: 0.92,
          debounce_suppression_rate: 0.35,
          active_incidents: 1,
        },
        series: [],
        by_decision: [
          { decision: 'suppressed_debounce', count: 50, pct: 0.352 },
          { decision: 'merged', count: 18, pct: 0.127 },
        ],
        by_event_type: [],
        by_platform: [],
        active_incidents: [],
      })
      client.setQueryData(
        notifyDeliveriesQueryOptions({ decision: undefined, limit: 50 })
          .queryKey,
        {
          items: [
            {
              id: 'deliv-1',
              created_at: '2026-12-03T09:00:00.000Z',
              category: 'incident',
              event_type: 'anthropic_400_burst',
              severity: 'p1',
              platform: 'anthropic',
              fingerprint: 'anthropic_400:2026-12-03T09',
              decision: 'suppressed_debounce',
              channel: 'all',
              merged_count: 1,
              reason: '等待防抖持续 60s',
              title: 'Anthropic 上游 400 突增',
              payload_preview: null,
              latency_ms: null,
              error_message: null,
            },
          ],
          next_cursor: null,
          has_more: false,
        }
      )
    }

    const overviewHtml = renderWithClient(
      <NotifyPane value={undefined} onChange={() => {}} />,
      seed
    )
    expect(overviewHtml).toContain('90.1%')
    expect(overviewHtml).toContain('100.0%')
    expect(overviewHtml).toContain('Anthropic')
    expect(overviewHtml).toContain('OpenAI')
    expect(overviewHtml).toContain('Google')
    expect(overviewHtml).toContain('上游全量')
    expect(overviewHtml).toContain('风控审计')
    // Inactive sub-tabs are not mounted on initial render (no eager preview/deliveries queries).
    expect(overviewHtml).not.toContain('Telegram 实时预览')
    expect(overviewHtml).not.toContain('推送审计日志')

    const reportsHtml = renderWithClient(
      <NotifyPane value={undefined} onChange={() => {}} defaultTab='reports' />,
      seed
    )
    expect(reportsHtml).toContain('Telegram 实时预览')
    expect(reportsHtml).toContain('立即发送一次')

    const rulesHtml = renderWithClient(
      <NotifyPane value={undefined} onChange={() => {}} defaultTab='rules' />,
      seed
    )
    expect(rulesHtml).toContain('aria-label="防抖持续时长（秒）"')
    expect(rulesHtml).toContain('aria-label="Anthropic 400 阈值"')

    const channelsHtml = renderWithClient(
      <NotifyPane
        value={undefined}
        onChange={() => {}}
        defaultTab='channels'
      />,
      seed
    )
    expect(channelsHtml).toContain('aria-label="Telegram 代理地址"')
    expect(channelsHtml).toContain('aria-label="Telegram Topic Thread ID"')
    expect(channelsHtml).toContain('推送审计日志')
    expect(channelsHtml).toContain('等待防抖持续 60s')

    expect(notifyEfficiencyQueryOptions('24h').placeholderData).toBe(
      keepPreviousData
    )
    expect(
      notifyDeliveriesQueryOptions({ decision: undefined, limit: 50 })
        .placeholderData
    ).toBe(keepPreviousData)

    const weeklyPreviewHtml = renderWithClient(
      <NotifyPreviewCard
        previewType='weekly'
        onPreviewTypeChange={() => {}}
        previewEntries={{
          weekly: {
            requestId: 1,
            pending: false,
            error: null,
            data: {
              type: 'weekly',
              title: '运维周报',
              html: '<p>周报快照正文 #weekly</p>',
              text: '周报快照正文 #weekly',
              char_count: 13,
              max_chars: 4096,
              chunks: 1,
              parse_mode: 'HTML' as const,
            },
          },
        }}
        onEnsurePreview={() => {}}
        onRefreshPreview={() => {}}
      />
    )
    expect(weeklyPreviewHtml).toMatch(
      /aria-selected="true"[^>]*>周报<\/button>/
    )
    expect(weeklyPreviewHtml).toMatch(
      /aria-selected="false"[^>]*>日报<\/button>/
    )
    expect(weeklyPreviewHtml).toContain('周报快照正文 #weekly')

    // Re-entering while weekly request is still in flight reuses the active request and ignores stale late responses.
    let previewMap: NotifyPreviewMap = {}
    const req1 = startPreviewRequest(previewMap, 'weekly')
    previewMap = req1.map
    expect(shouldAutoFetchPreview(previewMap.weekly)).toBe(false)
    const pendingWeeklyHtml = renderWithClient(
      <NotifyPreviewCard
        previewType='weekly'
        onPreviewTypeChange={() => {}}
        previewEntries={previewMap}
        onEnsurePreview={() => {}}
        onRefreshPreview={() => {}}
      />
    )
    expect(pendingWeeklyHtml).toContain('aria-busy="true"')
    expect(pendingWeeklyHtml).toContain('role="status"')
    expect(pendingWeeklyHtml).toContain('data-slot="skeleton"')
    expect(pendingWeeklyHtml).toMatch(/disabled=""[^>]*>.*刷新预览/s)

    // Out-of-order response: newer refresh #2 resolves first, older #1 arrives later and cannot overwrite #2.
    const req2 = startPreviewRequest(previewMap, 'weekly')
    previewMap = req2.map
    const weekly2 = {
      type: 'weekly' as const,
      title: '周报 #2',
      html: '<p>weekly#2</p>',
      text: 'weekly#2',
      char_count: 8,
      max_chars: 4096,
      chunks: 1,
      parse_mode: 'HTML' as const,
    }
    const weekly1 = {
      ...weekly2,
      title: '周报 #1',
      html: '<p>weekly#1</p>',
      text: 'weekly#1',
    }
    previewMap = resolvePreviewRequest(
      previewMap,
      'weekly',
      req2.requestId,
      weekly2
    )
    previewMap = resolvePreviewRequest(
      previewMap,
      'weekly',
      req1.requestId,
      weekly1
    )
    previewMap = rejectPreviewRequest(
      previewMap,
      'weekly',
      req1.requestId,
      new Error('late timeout')
    )
    expect(previewMap.weekly?.data?.text).toBe('weekly#2')
    expect(previewMap.weekly?.error).toBeNull()
    expect(previewMap.weekly?.pending).toBe(false)

    // Per-template error & pending isolation: weekly 503 never leaks into cached daily, and daily stays refreshable.
    const dailyPayload = {
      type: 'daily' as const,
      title: '日报 #1',
      html: '<p>daily#1</p>',
      text: 'daily#1',
      char_count: 7,
      max_chars: 4096,
      chunks: 1,
      parse_mode: 'HTML' as const,
    }
    let isolatedMap: NotifyPreviewMap = {}
    const dReq1 = startPreviewRequest(isolatedMap, 'daily')
    isolatedMap = resolvePreviewRequest(
      dReq1.map,
      'daily',
      dReq1.requestId,
      dailyPayload
    )
    const wReq1 = startPreviewRequest(isolatedMap, 'weekly')
    isolatedMap = rejectPreviewRequest(
      wReq1.map,
      'weekly',
      wReq1.requestId,
      new Error('HTTP 503 Service Unavailable')
    )

    const weeklyErrHtml = renderWithClient(
      <NotifyPreviewCard
        previewType='weekly'
        onPreviewTypeChange={() => {}}
        previewEntries={isolatedMap}
        onEnsurePreview={() => {}}
        onRefreshPreview={() => {}}
      />
    )
    expect(weeklyErrHtml).toContain('预览生成失败')
    expect(weeklyErrHtml).toContain('HTTP 503 Service Unavailable')

    const dailyAfterWeeklyErrHtml = renderWithClient(
      <NotifyPreviewCard
        previewType='daily'
        onPreviewTypeChange={() => {}}
        previewEntries={isolatedMap}
        onEnsurePreview={() => {}}
        onRefreshPreview={() => {}}
      />
    )
    expect(dailyAfterWeeklyErrHtml).toContain('daily#1')
    expect(dailyAfterWeeklyErrHtml).not.toContain('预览生成失败')
    expect(dailyAfterWeeklyErrHtml).not.toMatch(/disabled=""[^>]*>.*刷新预览/s)

    // Even when weekly is pending, cached daily remains interactive and refreshable.
    const wPendingReq = startPreviewRequest(isolatedMap, 'weekly')
    const dailyWhileWeeklyPendingHtml = renderWithClient(
      <NotifyPreviewCard
        previewType='daily'
        onPreviewTypeChange={() => {}}
        previewEntries={wPendingReq.map}
        onEnsurePreview={() => {}}
        onRefreshPreview={() => {}}
      />
    )
    expect(dailyWhileWeeklyPendingHtml).toContain('daily#1')
    expect(dailyWhileWeeklyPendingHtml).not.toMatch(
      /disabled=""[^>]*>.*刷新预览/s
    )
    const dReq2 = startPreviewRequest(wPendingReq.map, 'daily')
    const daily2 = { ...dailyPayload, text: 'daily#2' }
    const afterDailyRefresh = resolvePreviewRequest(
      dReq2.map,
      'daily',
      dReq2.requestId,
      daily2
    )
    expect(afterDailyRefresh.daily?.data?.text).toBe('daily#2')
    expect(afterDailyRefresh.weekly?.pending).toBe(true)

    const auditWithSelectedHtml = renderWithClient(
      <NotifyAuditTable
        filter=''
        onFilterChange={() => {}}
        selected={{
          id: 'deliv-1',
          created_at: '2026-12-03T09:00:00.000Z',
          category: 'incident',
          event_type: 'anthropic_400_burst',
          severity: 'p1',
          platform: 'anthropic',
          fingerprint: 'anthropic_400:2026-12-03T09',
          decision: 'suppressed_debounce',
          channel: 'all',
          merged_count: 1,
          reason: '等待防抖持续 60s',
          title: 'Anthropic 上游 400 突增',
          payload_preview: null,
          latency_ms: null,
          error_message: null,
        }}
        onSelect={() => {}}
      />,
      seed
    )
    expect(auditWithSelectedHtml).toContain(
      '审计详情 · Anthropic 上游 400 突增'
    )
  })
})

describe('P2-14: BackupPane localized config form, item metadata, disabled actions, and filename parsing', () => {
  it('parses .tar.gz and .pgdump filenames from Content-Disposition and falls back to item file_name safely', () => {
    expect(
      parseBackupFilename(
        'attachment; filename="kin-backup-20261125.tar.gz"',
        'bak_1'
      )
    ).toBe('kin-backup-20261125.tar.gz')
    expect(
      parseBackupFilename(
        "attachment; filename*=UTF-8''kin-backup-%E6%B5%8B%E8%AF%95.tar.gz",
        'bak_2'
      )
    ).toBe('kin-backup-测试.tar.gz')
    expect(parseBackupFilename(null, 'bak_3')).toBe('backup-bak_3.tar.gz')
    expect(
      parseBackupFilename(null, 'bak_pg', 'kin-backup-20261126.pgdump')
    ).toBe('kin-backup-20261126.pgdump')
    expect(
      parseBackupFilename('', 'bak_ndjson', 'kin-backup-20261126.pg.ndjson.gz')
    ).toBe('kin-backup-20261126.pg.ndjson.gz')
    expect(
      parseBackupFilename(
        'attachment; filename="header-wins.pgdump"',
        'bak_pg',
        'fallback.pgdump'
      )
    ).toBe('header-wins.pgdump')
    expect(
      parseBackupFilename('attachment; filename="../../etc/passwd"', 'bak_4')
    ).toBe('....etcpasswd')
  })

  it('infers backup engine/format and disables cross-engine restore while keeping download enabled', () => {
    const pgDumpItem = {
      id: 'bak_pg_dump',
      status: 'ok',
      file_exists: true,
      file_name: 'kin-backup-1.tar.gz',
      includes: {
        db: true,
        engine: 'postgres' as const,
        format: 'pg_dump_custom',
      },
    }
    const pgNdjsonOrphan = {
      id: 'bak_pg_orphan',
      kind: 'imported',
      status: 'ok',
      file_exists: true,
      file_name: 'kin-backup-2.pg.ndjson.gz',
      includes: null,
    }
    const legacySqliteTar = {
      id: 'bak_sqlite_legacy',
      status: 'ok',
      file_exists: true,
      file_name: 'kin-backup-legacy.tar.gz',
      includes: { db: true, vms: 2, config: 1 },
    }
    const sqliteDbGz = {
      id: 'bak_sqlite_dbgz',
      status: 'ok',
      file_exists: true,
      file_name: 'kin-backup-3.db.gz',
      includes: null,
    }

    expect(backupEngineOf(pgDumpItem)).toBe('postgres')
    expect(backupFormatBadge(pgDumpItem)).toBe('PostgreSQL · pg_dump')
    expect(backupEngineOf(pgNdjsonOrphan)).toBe('postgres')
    expect(backupFormatBadge(pgNdjsonOrphan)).toBe('PostgreSQL · NDJSON')
    expect(backupEngineOf(legacySqliteTar)).toBe('sqlite')
    expect(backupFormatBadge(legacySqliteTar)).toBe('SQLite')
    expect(backupEngineOf(sqliteDbGz)).toBe('sqlite')
    expect(backupFormatBadge(sqliteDbGz)).toBe('SQLite · db.gz')

    // Cross-engine: SQLite backup on PostgreSQL server -> download allowed, restore disabled with Chinese reason
    expect(backupActionDisabled(legacySqliteTar)).toBe(false)
    expect(backupRestoreDisabled(legacySqliteTar, 'postgres')).toEqual({
      disabled: true,
      reason:
        '备份引擎（SQLite）与当前数据库（PostgreSQL）不一致，无法直接恢复',
    })
    // Cross-engine: PG backup on SQLite server -> download allowed, restore disabled with Chinese reason
    expect(backupActionDisabled(pgNdjsonOrphan)).toBe(false)
    expect(backupRestoreDisabled(pgNdjsonOrphan, 'sqlite')).toEqual({
      disabled: true,
      reason:
        '备份引擎（PostgreSQL）与当前数据库（SQLite）不一致，无法直接恢复',
    })
    // Matching engine -> restore enabled
    expect(backupRestoreDisabled(pgDumpItem, 'postgres')).toEqual({
      disabled: false,
    })
  })

  it('renders imported label, engine/format badges, cross-engine restore guard (keeping download enabled), and hides raw envelope fields', () => {
    expect(
      backupActionDisabled({ id: 'b1', status: 'ok', file_exists: true })
    ).toBe(false)
    expect(
      backupActionDisabled({ id: 'b2', status: 'failed', file_exists: false })
    ).toBe(true)
    expect(
      backupActionDisabled({ id: 'b3', status: 'ok', file_exists: false })
    ).toBe(true)

    const html = renderWithClient(<BackupPane />, (client) => {
      client.setQueryData(backupConfigQueryOptions().queryKey, {
        ok: true,
        config: { enabled: true, interval_hours: 12, retention: 10 },
        next_auto_at: '2026-11-26T00:00:00Z',
      })
      client.setQueryData(backupsQueryOptions().queryKey, {
        engine: 'postgres',
        items: [
          {
            id: 'bak_ok',
            kind: 'manual',
            created_at: '2026-11-25T10:00:00Z',
            file_name: 'kin-backup-pg.tar.gz',
            size_bytes: 2048,
            status: 'ok',
            file_exists: true,
            includes: {
              db: true,
              engine: 'postgres',
              format: 'pg_dump_custom',
            },
          },
          {
            id: 'bak_imported_sqlite',
            kind: 'imported',
            created_at: '2026-11-25T09:30:00Z',
            file_name: 'kin-backup-legacy.tar.gz',
            size_bytes: 4096,
            status: 'ok',
            file_exists: true,
            includes: null,
          },
          {
            id: 'bak_fail',
            kind: 'scheduled',
            created_at: '2026-11-25T09:00:00Z',
            size_bytes: null,
            status: 'failed',
            file_exists: false,
            error: 'disk full',
          },
        ],
      })
    })

    expect(html).toContain('自动备份策略')
    expect(html).toContain('备份间隔（小时）')
    expect(html).toContain('保留份数')
    expect(html).toContain('下次自动备份')
    expect(html).not.toContain('"interval_hours":12')
    expect(html).toContain('当前数据库：PostgreSQL')
    expect(html).toContain('手动')
    expect(html).toContain('自动')
    expect(html).toContain('磁盘导入')
    expect(html).not.toContain('>imported<')
    expect(html).toContain('PostgreSQL · pg_dump')
    expect(html).toContain('SQLite')
    expect(html).toContain('2.0KB')
    expect(html).toContain('disk full')
    expect(html).toContain('该备份已失败，无法下载或恢复')

    // Inspect rows individually: matching PG row has restore enabled; cross-engine SQLite row keeps download enabled & disables restore
    const rows = html.match(/<tr[^>]*>[\s\S]*?<\/tr>/g) || []
    const pgRow = rows.find((r) => r.includes('bak_ok'))
    const sqliteRow = rows.find((r) => r.includes('bak_imported_sqlite'))
    expect(pgRow).toBeTruthy()
    expect(sqliteRow).toBeTruthy()
    expect(sqliteRow).toContain(
      '备份引擎（SQLite）与当前数据库（PostgreSQL）不一致，无法直接恢复'
    )

    const pgButtons = pgRow!.match(/<button[\s\S]*?<\/button>/g) || []
    const pgRestoreBtn = pgButtons.find((b) => b.includes('>恢复<'))
    expect(pgRestoreBtn).toBeTruthy()
    expect(pgRestoreBtn).not.toContain('disabled=""')

    const sqliteButtons = sqliteRow!.match(/<button[\s\S]*?<\/button>/g) || []
    const downloadBtn = sqliteButtons.find((b) => b.includes('>下载<'))
    const restoreBtn = sqliteButtons.find((b) => b.includes('>恢复<'))
    const deleteBtn = sqliteButtons.find((b) => b.includes('>删除<'))
    expect(downloadBtn).toBeTruthy()
    expect(downloadBtn).not.toContain('disabled=""')
    expect(restoreBtn).toBeTruthy()
    expect(restoreBtn).toContain('disabled=""')
    expect(restoreBtn).toContain(
      'title="备份引擎（SQLite）与当前数据库（PostgreSQL）不一致，无法直接恢复"'
    )
    expect(deleteBtn).toBeTruthy()
    expect(deleteBtn).not.toContain('disabled=""')
  })

  it('wires DELETE /api/panel/backups/:id through ConfirmDialog with isLoading lock, toast, and query invalidation', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const invalidateSpy = vi
      .spyOn(client, 'invalidateQueries')
      .mockResolvedValue()
    client.setQueryData(backupConfigQueryOptions().queryKey, {
      ok: true,
      config: { enabled: true, interval_hours: 24, retention: 7 },
    })
    client.setQueryData(backupsQueryOptions().queryKey, {
      engine: 'postgres',
      items: [
        {
          id: 'bak_del_1',
          kind: 'imported',
          status: 'ok',
          file_exists: true,
          file_name: 'kin-backup-del.pgdump',
        },
      ],
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <BackupPane />
      </QueryClientProvider>
    )

    // BackupPane mounts restore & delete ConfirmDialogs; locate the delete dialog
    const deleteDialog = confirmDialogCalls.find(
      (d) => d.title === '确认删除备份'
    )
    expect(deleteDialog).toBeDefined()
    expect(deleteDialog?.destructive).toBe(true)
    expect(deleteDialog?.confirmText).toBe('确认删除')
    expect(deleteDialog?.cancelBtnText).toBe('取消')
    expect(deleteDialog?.isLoading).toBe(false)

    // 4th useMutation in BackupPane is `remove` (saveConfig=0, create=1, restore=2, remove=3)
    const removeMutation = recordedMutations[3]
    expect(removeMutation).toBeDefined()
    mockApi.mockResolvedValueOnce({ ok: true, deleted: 'bak_del_1' })
    await removeMutation.options.mutationFn?.('bak_del_1', {} as never)
    expect(api).toHaveBeenCalledWith('/api/panel/backups/bak_del_1', {
      method: 'DELETE',
    })

    await removeMutation.options.onSuccess?.(
      { ok: true, deleted: 'bak_del_1' },
      'bak_del_1',
      undefined,
      {} as never
    )
    expect(toastSuccess).toHaveBeenCalledWith('备份已删除')
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: backupsQueryOptions().queryKey,
    })
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: backupConfigQueryOptions().queryKey,
    })

    // Re-render with delete mutation pending: ConfirmDialog locks with isLoading=true and blocks re-entry
    confirmDialogCalls.length = 0
    recordedMutations.length = 0
    mutationPendingOverride.pendingIndex = 3
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <BackupPane />
      </QueryClientProvider>
    )
    const pendingDeleteDialog = confirmDialogCalls.find(
      (d) => d.title === '确认删除备份'
    )
    expect(pendingDeleteDialog?.isLoading).toBe(true)
    pendingDeleteDialog?.handleConfirm?.()
    expect(recordedMutations[3].mutateSpy).not.toHaveBeenCalled()

    client.clear()
  })

  it('surfaces backup list load error instead of claiming no backups exist', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, retryOnMount: false } },
    })
    await client.prefetchQuery({
      queryKey: backupsQueryOptions().queryKey,
      queryFn: () => Promise.reject(new Error('backups endpoint 503')),
      retry: false,
    })
    try {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <BackupPane />
        </QueryClientProvider>
      )
      expect(html).toContain('role="alert"')
      expect(html).toContain('无法读取备份记录：backups endpoint 503')
      expect(html).not.toContain('暂无备份记录')
    } finally {
      client.clear()
    }
  })

  it('disables background polling on ops settings and database metrics queries', () => {
    expect(healthProbeQueryOptions().refetchIntervalInBackground).toBe(false)
    expect(geminiDaemonStatusQueryOptions().refetchIntervalInBackground).toBe(
      false
    )
    expect(databaseMetricsQueryOptions().refetchIntervalInBackground).toBe(
      false
    )
  })
})

describe('NotifyEfficiencyPanel platform account status table', () => {
  it('does not double-count vacant no_token slots already included in backend invalid count', () => {
    const html = renderToStaticMarkup(
      <NotifyEfficiencyPanel
        range='24h'
        onRangeChange={() => {}}
        efficiency={undefined}
        isLoading={false}
        isError={false}
        onRetry={() => {}}
        enabled={true}
        onJumpToChannels={() => {}}
        snapshot={{
          at: '2026-12-08T12:00:00.000Z',
          platforms: {
            anthropic: {
              total: 3,
              with_token: 2,
              no_token: 1,
              valid: 1,
              limited: 0,
              invalid: 2,
              recoverable: 0,
              today_revoked: 1,
            },
          },
        }}
      />
    )
    expect(html).toMatch(
      />Anthropic<\/td><td[^>]*>1<\/td><td[^>]*>2<\/td><td[^>]*>1<\/td><td[^>]*>0<\/td>/
    )
    expect(html).toContain('role="status"')
    expect(html).toContain('aria-busy="true"')
    expect(html).toContain('正在加载推送与降噪拦截趋势图表')
    expect(html).toContain('data-slot="skeleton"')
  })

  it('renders loading placeholders with status semantics and keeps heights while loading', () => {
    const html = renderToStaticMarkup(
      <NotifyEfficiencyPanel
        range='24h'
        onRangeChange={() => {}}
        efficiency={undefined}
        isLoading={true}
        isError={false}
        onRetry={() => {}}
        enabled={false}
        onJumpToChannels={() => {}}
        snapshot={undefined}
      />
    )
    expect(html).toContain('role="status"')
    expect(html).toContain('aria-busy="true"')
    expect(html).toContain('正在加载推送与降噪拦截趋势')
    expect(html).toContain('正在加载拦截原因分布')
    expect(html).toContain('h-[252px]')
    expect(html).toContain('h-8')
    expect(html).toContain('data-slot="skeleton"')
  })
})

describe('Settings UX accessibility & destructive-outline conformance', () => {
  it('renders NotifyAuditTable accessible captions, scope=col, aria-label refresh, aria-pressed filters, and button row trigger', () => {
    const html = renderWithClient(
      <NotifyAuditTable filter='failed' onFilterChange={() => {}} />,
      (client) => {
        client.setQueryData(
          notifyDeliveriesQueryOptions({ decision: 'failed', limit: 50 })
            .queryKey,
          {
            items: [
              {
                id: 'del-1',
                created_at: '2026-12-08T10:00:00.000Z',
                event_type: 'pool_empty',
                category: 'alert',
                title: '主池空告警',
                severity: 'critical',
                decision: 'failed',
                reason: 'smtp timeout',
                latency_ms: 120,
                fingerprint: 'fp-1',
                platform: 'anthropic',
                channel: 'email',
                merged_count: 1,
                payload_preview: '',
                error_message: '',
              },
            ],
            next_cursor: '',
            has_more: false,
          }
        )
      }
    )
    expect(html).toContain(
      '<caption class="sr-only">推送审计日志列表</caption>'
    )
    expect(html).toContain('<th scope="col"')
    expect(html).toContain('aria-label="刷新审计日志"')
    expect(html).toContain('aria-pressed="true"')
    expect(html).toContain('aria-expanded="false"')
    expect(html).toContain('>主池空告警</button>')
    expect(html).not.toMatch(/<tr[^>]*cursor-pointer/)
  })

  it('renders NotifyEfficiencyChart figure caption and accessible data table', async () => {
    const { default: NotifyEfficiencyChart } =
      await import('./notify/notify-efficiency-chart')
    const html = renderToStaticMarkup(
      <NotifyEfficiencyChart
        series={[
          {
            bucket: '2026-12-08T10:00:00Z',
            label: '10:00',
            sent: 3,
            suppressed: 2,
            merged: 1,
            skipped_healthy: 0,
            failed: 0,
          },
        ]}
      />
    )
    expect(html).toContain('<figure')
    expect(html).toContain('通知推送趋势图，共 1 个时段')
    expect(html).toContain('查看趋势数据明细表（1 个时段）')
    expect(html).toContain('<th scope="col"')
  })

  it('renders BackupPane destructive-outline triggers with aria-labels and AboutPane fallback command', () => {
    const backupHtml = renderWithClient(<BackupPane />, (client) => {
      client.setQueryData(backupConfigQueryOptions().queryKey, {
        config: { enabled: true, interval_hours: 24, retention: 7 },
      })
      client.setQueryData(backupsQueryOptions().queryKey, {
        engine: 'postgres',
        items: [
          {
            id: 'bak-1',
            created_at: '2026-12-08T10:00:00.000Z',
            kind: 'manual',
            size_bytes: 1024,
            status: 'ok',
            file_exists: true,
            file_name: 'bak-1.tar.gz',
            includes: {
              db: true,
              engine: 'postgres',
              format: 'pg_dump_custom',
            },
          },
        ],
      })
    })
    expect(backupHtml).toContain(
      '<caption class="sr-only">备份记录列表</caption>'
    )
    expect(backupHtml).toContain('aria-label="下载备份 bak-1"')
    expect(backupHtml).toContain('aria-label="恢复备份 bak-1"')
    expect(backupHtml).toContain('aria-label="删除备份 bak-1"')
    expect(backupHtml).toContain('border-destructive/45')

    const socksHtml = renderWithClient(<Socks5Pane />)
    expect(socksHtml).toContain('role="heading" aria-level="2"')

    const aboutHtml = renderWithClient(<AboutPane />)
    expect(aboutHtml).toContain('复制命令')
    expect(aboutHtml).toContain('sudo bash -s -- upgrade')
  })
})
