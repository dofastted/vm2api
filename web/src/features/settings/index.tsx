import { Suspense, lazy, useCallback, useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useParams } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { NotifyConfig } from '@/types/panel-routing'
import type { QuotaTierPolicy } from '@/types/panel-vm'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { flushStepperCommits } from '@/features/settings/int-input'
import {
  SETTINGS_TAB_LABELS,
  settingsTabId,
} from '@/features/settings/navigation'
import {
  geminiDaemonStatusQueryOptions,
  healthProbeQueryOptions,
  notifyQueryOptions,
  outboundProfileQueryOptions,
  routingQueryOptions,
  updatePanelRouting,
} from '@/features/settings/queries'
import {
  buildRoutingSavePayload,
  changedRoutingSections,
  computePendingCards,
  computeSettingsBlockedReason,
  dirtySettingsTabLabels,
  settingsSaveToast,
} from '@/features/settings/routing-draft'
import { SaveBar } from '@/features/settings/save-bar'
import { SettingsNav } from '@/features/settings/settings-nav'
import { SettingsSkeleton } from '@/features/settings/settings-skeleton'
import { uploadIntervalOf } from '@/features/settings/telemetry-interval'
import type { CapacityTable } from './capacity-dialog'

const AboutPane = lazy(() =>
  import('@/features/settings/about-pane').then((m) => ({
    default: m.AboutPane,
  }))
)
const BackupPane = lazy(() =>
  import('@/features/settings/backup-pane').then((m) => ({
    default: m.BackupPane,
  }))
)
const GeminiConfigPane = lazy(() =>
  import('@/features/settings/gemini-config-pane').then((m) => ({
    default: m.GeminiConfigPane,
  }))
)
const GeminiInstallPane = lazy(() =>
  import('@/features/settings/gemini-install-pane').then((m) => ({
    default: m.GeminiInstallPane,
  }))
)
const HealthPane = lazy(() =>
  import('@/features/settings/health-pane').then((m) => ({
    default: m.HealthPane,
  }))
)
const LogsPane = lazy(() =>
  import('@/features/settings/logs-pane').then((m) => ({
    default: m.LogsPane,
  }))
)
const NotifyPane = lazy(() =>
  import('@/features/settings/notify-pane').then((m) => ({
    default: m.NotifyPane,
  }))
)
const OfficialCcSettingsPane = lazy(() =>
  import('@/features/settings/official-cc-pane').then((m) => ({
    default: m.OfficialCcSettingsPane,
  }))
)
const OpenaiPane = lazy(() =>
  import('@/features/settings/openai-pane').then((m) => ({
    default: m.OpenaiPane,
  }))
)
const PoolPane = lazy(() =>
  import('@/features/settings/pool-pane').then((m) => ({
    default: m.PoolPane,
  }))
)
const QuotaTierPane = lazy(() =>
  import('@/features/settings/quota-tier-pane').then((m) => ({
    default: m.QuotaTierPane,
  }))
)
const RequestSizePane = lazy(() =>
  import('@/features/settings/quota-tier-pane').then((m) => ({
    default: m.RequestSizePane,
  }))
)
const Socks5Pane = lazy(() =>
  import('@/features/settings/socks5-pane').then((m) => ({
    default: m.Socks5Pane,
  }))
)
const StickyPane = lazy(() =>
  import('@/features/settings/sticky-pane').then((m) => ({
    default: m.StickyPane,
  }))
)
const TelemetryPane = lazy(() =>
  import('@/features/settings/telemetry-pane').then((m) => ({
    default: m.TelemetryPane,
  }))
)
const ProtocolPane = lazy(() =>
  import('./protocol-pane').then((m) => ({ default: m.ProtocolPane }))
)
const RedactionPane = lazy(() =>
  import('./redaction-pane').then((m) => ({ default: m.RedactionPane }))
)
const ThinkingSignaturesPane = lazy(() =>
  import('./thinking-signatures-pane').then((m) => ({
    default: m.ThinkingSignaturesPane,
  }))
)

const CapacityDialog = lazy(() => import('./capacity-dialog'))

function StaticSettingsSkeleton() {
  return (
    <div
      role='status'
      aria-busy='true'
      aria-label='正在加载设置'
      className="[&_[data-slot='skeleton']]:animate-none"
    >
      <SettingsSkeleton />
    </div>
  )
}

export function SettingsPage() {
  const { tab: raw } = useParams({ from: '/_authenticated/settings/$tab' })
  const tab = settingsTabId(raw)
  const routing = useQuery(routingQueryOptions())
  const [capacity, setCapacity] = useState<CapacityTable>()
  const qc = useQueryClient()
  const [draft, setDraftState] = useState<Record<string, unknown>>({})
  const draftRef = useRef(draft)
  draftRef.current = draft
  const setDraft = useCallback(
    (updater: React.SetStateAction<Record<string, unknown>>) => {
      const next =
        typeof updater === 'function' ? updater(draftRef.current) : updater
      draftRef.current = next
      setDraftState(next)
    },
    []
  )
  const [discardKey, setDiscardKey] = useState(0)
  const hydrated = useRef(false)
  const serverSnapshot = useRef<Record<string, unknown> | null>(null)
  const acceptNextServer = useRef(false)
  useEffect(() => {
    if (!routing.data) return
    const next = routing.data
    const shouldAccept = acceptNextServer.current
    acceptNextServer.current = false
    const previousSnapshot = serverSnapshot.current
    const wasHydrated = hydrated.current
    setDraft((current) => {
      const clean =
        previousSnapshot === null ||
        changedRoutingSections(current, previousSnapshot).size === 0
      if (!wasHydrated || clean || shouldAccept) return next
      return current
    })
    serverSnapshot.current = next
    hydrated.current = true
  }, [routing.data, setDraft])

  const save = useMutation({
    mutationFn: async () => {
      const { body, changedSections, telemetryOptIn } = buildRoutingSavePayload(
        draftRef.current,
        routing.data
      )
      const saved = await updatePanelRouting(body)
      return { saved, changedSections, telemetryOptIn }
    },
    onSuccess: async ({ saved, changedSections, telemetryOptIn }) => {
      const notice = settingsSaveToast({
        changedSections,
        telemetryOptIn,
        saved,
      })
      if (notice.level === 'warning') {
        toast.warning(notice.message)
      } else {
        toast.success(notice.message)
      }
      acceptNextServer.current = true
      await Promise.all([
        qc.invalidateQueries({ queryKey: routingQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        qc.invalidateQueries({
          queryKey: outboundProfileQueryOptions().queryKey,
        }),
        ...(changedSections.has('notify')
          ? [qc.invalidateQueries({ queryKey: notifyQueryOptions().queryKey })]
          : []),
        ...(changedSections.has('gemini')
          ? [
              qc.invalidateQueries({
                queryKey: geminiDaemonStatusQueryOptions().queryKey,
              }),
            ]
          : []),
        ...(changedSections.has('health_probe')
          ? [
              qc.invalidateQueries({
                queryKey: healthProbeQueryOptions().queryKey,
              }),
            ]
          : []),
      ])
    },
    onError: (error: Error) => toast.error(protocolFollowError(error.message)),
  })
  const sticky = (draft.sticky as Record<string, unknown> | undefined) || {}
  const pool = (draft.pool as Record<string, unknown> | undefined) || {}
  const failover = (draft.failover as Record<string, unknown> | undefined) || {}
  const quota = (draft.quota as Record<string, unknown> | undefined) || {}
  const logging = (draft.logging as Record<string, unknown> | undefined) || {}
  const inference =
    (draft.inference as Record<string, unknown> | undefined) || {}
  const changedSections = changedRoutingSections(draft, routing.data)
  const dirty =
    routing.data != null &&
    Object.keys(draft).length > 0 &&
    changedSections.size > 0
  const pendingCards = computePendingCards(draft, routing.data)
  const saveBlockedReason = dirty
    ? computeSettingsBlockedReason(draft, changedSections)
    : undefined
  const isNonRoutingTab =
    tab === 'socks5' || tab === 'backup' || tab === 'about' || tab === 'gemini'
  const dirtyLabels = dirty ? dirtySettingsTabLabels(draft, routing.data) : []
  const saveBarSummary = dirty
    ? isNonRoutingTab ||
      dirtyLabels.length > 1 ||
      (dirtyLabels.length === 1 && dirtyLabels[0] !== SETTINGS_TAB_LABELS[tab])
      ? `有未保存的设置更改（${dirtyLabels.join('、')}）`
      : '有未保存的更改'
    : undefined
  const showSaveBar = dirty
  const maxBodyMib =
    typeof routing.data?.max_body_mib === 'number'
      ? routing.data.max_body_mib
      : typeof routing.data?.max_body_bytes === 'number'
        ? Math.floor(routing.data.max_body_bytes / (1024 * 1024))
        : undefined

  const discard = () => {
    const next = routing.data ?? {}
    setDraft(next)
    serverSnapshot.current = next
    hydrated.current = true
    setDiscardKey((k) => k + 1)
  }

  const { isPending: isSaving, mutate: saveMutate } = save
  const triggerSave = useCallback(() => {
    flushStepperCommits()
    const currentDraft = draftRef.current
    const nextChanged = changedRoutingSections(currentDraft, routing.data)
    const nextDirty =
      routing.data != null &&
      Object.keys(currentDraft).length > 0 &&
      nextChanged.size > 0
    const nextBlocked = nextDirty
      ? computeSettingsBlockedReason(currentDraft, nextChanged)
      : undefined
    if (!nextDirty || isSaving || !!nextBlocked) return
    saveMutate()
  }, [routing.data, isSaving, saveMutate])

  const saveShortcutRef = useRef(triggerSave)
  saveShortcutRef.current = triggerSave

  // Ctrl/Cmd+S = 保存。设置页里浏览器的「保存网页」永远不是本意，直接拦。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.key !== 's') return
      e.preventDefault()
      saveShortcutRef.current()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  return (
    <PageHeader
      title={VIEW_TITLES.settings}
      description={
        tab === 'quota'
          ? 'Claude 配额闸线、同时请求数、RPM 和每日新会话闸门。GPT 配额在 OpenAI 页，请求体上限在共享配置。个人自用引导会把闸关掉并拉到上限；这里仍可再改。'
          : tab === 'openai'
            ? 'GPT 传输、准入、配额与客户端画像。全局 WebSocket 只作用于推理，不影响终端或集群。'
            : tab === 'gemini-config'
              ? 'Gemini 入口准入、CRAGGemini 单进程分片接管、并发调度、性能配置与故障保护。宿主安装与升级在「Gemini 维护」页。'
              : tab === 'logs'
                ? '设置请求日志的记录模式、保留天数与 Debug 载荷上限。逐条记录在日志页查看。'
                : undefined
      }
    >
      <div className='@2xl/content:grid @2xl/content:grid-cols-[10.5rem_1fr] @2xl/content:gap-8'>
        <SettingsNav active={tab} />
        <div
          className={cn(
            'mt-4 min-w-0 @2xl/content:mt-0',
            showSaveBar && 'pb-16'
          )}
        >
          <QueryGate
            loading={!isNonRoutingTab && routing.isLoading}
            error={isNonRoutingTab ? null : routing.error}
            skeleton={<StaticSettingsSkeleton />}
          >
            <Suspense fallback={<StaticSettingsSkeleton />}>
              <div
                key={`${tab}:${discardKey}`}
                className='animate-settings-pane-in space-y-3'
              >
                {['pool', 'quota', 'openai', 'gemini-config'].includes(tab) &&
                routing.data?.capacity_defaults ? (
                  <div className='flex flex-wrap items-center justify-between gap-3 rounded-lg border p-4'>
                    <div>
                      <h3 className='text-sm font-medium'>套餐默认值</h3>
                      <p className='text-xs text-muted-foreground'>
                        按平台与套餐设置并发、会话位和子代理上限。单账号自定义值优先。
                      </p>
                    </div>
                    <Button
                      variant='outline'
                      disabled={save.isPending}
                      onClick={() =>
                        setCapacity(
                          routing.data?.capacity_defaults as CapacityTable
                        )
                      }
                    >
                      设置套餐默认值
                    </Button>
                  </div>
                ) : null}
                {capacity && (
                  <Suspense fallback={null}>
                    <CapacityDialog
                      initial={capacity}
                      close={() => setCapacity(undefined)}
                    />
                  </Suspense>
                )}
                {tab === 'sticky' ? (
                  <StickyPane
                    value={sticky}
                    saving={save.isPending}
                    pending={dirty}
                    pendingCards={pendingCards.sticky}
                    onChange={(patch) =>
                      setDraft((current) => ({
                        ...current,
                        sticky: {
                          ...((current.sticky as Record<string, unknown>) ||
                            {}),
                          ...patch,
                        },
                      }))
                    }
                  />
                ) : null}
                {tab === 'pool' ? (
                  <div className='space-y-4'>
                    <PoolPane
                      pool={pool}
                      failover={failover}
                      inference={inference}
                      saving={save.isPending}
                      pending={dirty}
                      pendingCards={pendingCards.pool}
                      onPoolChange={(patch) =>
                        setDraft((current) => ({
                          ...current,
                          pool: {
                            ...((current.pool as Record<string, unknown>) ||
                              {}),
                            ...patch,
                          },
                        }))
                      }
                      onFailoverChange={(patch) =>
                        setDraft((current) => ({
                          ...current,
                          failover: {
                            ...((current.failover as Record<string, unknown>) ||
                              {}),
                            ...patch,
                          },
                        }))
                      }
                      onInferenceChange={(patch) =>
                        setDraft((current) => ({
                          ...current,
                          inference: {
                            ...((current.inference as Record<
                              string,
                              unknown
                            >) || {}),
                            ...patch,
                          },
                        }))
                      }
                    />
                  </div>
                ) : null}
                {tab === 'quota' ? (
                  <QuotaTierPane
                    tiers={
                      (draft.tiers as
                        Record<string, QuotaTierPolicy> | undefined) || {}
                    }
                    quota={quota}
                    onChange={(tier, next) =>
                      setDraft((current) => {
                        const currentTiers =
                          (current.tiers as
                            Record<string, QuotaTierPolicy> | undefined) || {}
                        return {
                          ...current,
                          tiers: {
                            ...currentTiers,
                            [tier]: {
                              ...(currentTiers[tier] || {}),
                              ...next,
                            },
                          },
                        }
                      })
                    }
                    onQuotaChange={(patch) =>
                      setDraft((current) => {
                        const currentQuota =
                          (current.quota as Record<string, unknown>) || {}
                        const currentWeekly =
                          (currentQuota.weekly_split as
                            Record<string, unknown> | undefined) || {}
                        const currentDaily =
                          (currentQuota.daily_session_gate as
                            Record<string, unknown> | undefined) || {}
                        const patchDaily =
                          patch.daily_session_gate &&
                          typeof patch.daily_session_gate === 'object' &&
                          !Array.isArray(patch.daily_session_gate)
                            ? (patch.daily_session_gate as Record<
                                string,
                                unknown
                              >)
                            : null
                        const currentDailyLimits =
                          (currentDaily.tier_limits as
                            Record<string, unknown> | undefined) || {}
                        const patchDailyLimits =
                          patchDaily?.tier_limits &&
                          typeof patchDaily.tier_limits === 'object' &&
                          !Array.isArray(patchDaily.tier_limits)
                            ? (patchDaily.tier_limits as Record<
                                string,
                                unknown
                              >)
                            : null
                        const currentHourlyLimits =
                          (currentDaily.hourly_tier_limits as
                            Record<string, unknown> | undefined) || {}
                        const patchHourlyLimits =
                          patchDaily?.hourly_tier_limits &&
                          typeof patchDaily.hourly_tier_limits === 'object' &&
                          !Array.isArray(patchDaily.hourly_tier_limits)
                            ? (patchDaily.hourly_tier_limits as Record<
                                string,
                                unknown
                              >)
                            : null
                        return {
                          ...current,
                          quota: {
                            ...currentQuota,
                            ...patch,
                            ...(patch.weekly_split
                              ? {
                                  weekly_split: {
                                    ...currentWeekly,
                                    ...(patch.weekly_split as Record<
                                      string,
                                      unknown
                                    >),
                                  },
                                }
                              : {}),
                            ...(patchDaily
                              ? {
                                  daily_session_gate: {
                                    ...currentDaily,
                                    ...patchDaily,
                                    ...(patchDailyLimits
                                      ? {
                                          tier_limits: {
                                            ...currentDailyLimits,
                                            ...patchDailyLimits,
                                          },
                                        }
                                      : {}),
                                    ...(patchHourlyLimits
                                      ? {
                                          hourly_tier_limits: {
                                            ...currentHourlyLimits,
                                            ...patchHourlyLimits,
                                          },
                                        }
                                      : {}),
                                  },
                                }
                              : {}),
                          },
                        }
                      })
                    }
                    saving={save.isPending}
                    pending={dirty}
                    pendingCards={pendingCards.quota}
                  />
                ) : null}
                {tab === 'request-size' ? (
                  <RequestSizePane
                    failover={failover}
                    maxBodyMib={maxBodyMib}
                    onFailoverChange={(patch) =>
                      setDraft((current) => ({
                        ...current,
                        failover: {
                          ...((current.failover as Record<string, unknown>) ||
                            {}),
                          ...patch,
                        },
                      }))
                    }
                    saving={save.isPending}
                  />
                ) : null}
                {tab === 'openai' ? (
                  <OpenaiPane
                    websocket={
                      (draft.websocket as
                        Record<string, unknown> | undefined) || {}
                    }
                    codex={
                      (draft.codex as Record<string, unknown> | undefined) || {}
                    }
                    onWebsocketChange={(next) =>
                      setDraft((current) => ({ ...current, websocket: next }))
                    }
                    onCodexChange={(next) =>
                      setDraft((current) => ({ ...current, codex: next }))
                    }
                    saving={save.isPending}
                    pending={dirty}
                    pendingQuotaCards={pendingCards.openai}
                  />
                ) : null}
                {tab === 'gemini-config' ? (
                  <GeminiConfigPane
                    value={
                      (draft.gemini as Record<string, unknown> | undefined) ||
                      {}
                    }
                    onChange={(next) =>
                      setDraft((current) => ({ ...current, gemini: next }))
                    }
                    saving={save.isPending}
                    pendingCards={pendingCards.gemini}
                  />
                ) : null}
                {tab === 'logs' ? (
                  <LogsPane
                    value={logging}
                    debugCharsFallback={
                      typeof draft.debug_body_chars_fallback === 'number'
                        ? draft.debug_body_chars_fallback
                        : undefined
                    }
                    onChange={(next) => setDraft({ ...draft, logging: next })}
                  />
                ) : null}
                {tab === 'init' ? (
                  <OfficialCcSettingsPane
                    config={
                      (draft.official_cc as
                        Record<string, unknown> | undefined) || {}
                    }
                    onChange={(next) =>
                      setDraft({ ...draft, official_cc: next })
                    }
                  />
                ) : null}
                {tab === 'protocol' ? (
                  <ProtocolPane
                    compat={
                      (draft.compatibility as
                        Record<string, unknown> | undefined) || {}
                    }
                    inference={inference}
                    oauth={
                      (draft.oauth as Record<string, unknown> | undefined) || {}
                    }
                    onOauthChange={(next) =>
                      setDraft((current) => ({ ...current, oauth: next }))
                    }
                    onCompatChange={(next) =>
                      setDraft((current) => ({
                        ...current,
                        compatibility: next,
                      }))
                    }
                    onInferenceChange={(patch) =>
                      setDraft((current) => ({
                        ...current,
                        inference: {
                          ...((current.inference as
                            Record<string, unknown> | undefined) || {}),
                          ...patch,
                        },
                      }))
                    }
                  />
                ) : null}
                {tab === 'thinking-signatures' ? (
                  <ThinkingSignaturesPane
                    compat={
                      (draft.compatibility as
                        Record<string, unknown> | undefined) || {}
                    }
                    failover={
                      (draft.failover as Record<string, unknown> | undefined) ||
                      {}
                    }
                    onChange={(next) =>
                      setDraft((current) => ({
                        ...current,
                        compatibility: next,
                      }))
                    }
                    onFailoverChange={(patch) =>
                      setDraft((current) => ({
                        ...current,
                        failover: {
                          ...((current.failover as
                            Record<string, unknown> | undefined) || {}),
                          ...patch,
                        },
                      }))
                    }
                  />
                ) : null}
                {tab === 'redaction' ? (
                  <RedactionPane
                    redaction={
                      (draft.redaction as
                        Record<string, unknown> | undefined) || {
                        enabled: false,
                        secrets: true,
                        personal: true,
                        words: [],
                        wordsAnyCase: false,
                        rules: [],
                        kinds: {},
                        allow: [],
                      }
                    }
                    runtime={
                      (draft.redaction_runtime as
                        Record<string, unknown> | undefined) || {}
                    }
                    onChange={(next) =>
                      setDraft((current) => ({ ...current, redaction: next }))
                    }
                  />
                ) : null}
                {tab === 'health' ? (
                  <HealthPane
                    title={SETTINGS_TAB_LABELS[tab]}
                    healthProbe={
                      draft.health_probe as Record<string, unknown> | undefined
                    }
                    compatibility={
                      (draft.compatibility as
                        Record<string, unknown> | undefined) || {}
                    }
                    onHealthProbeChange={(next) =>
                      setDraft({ ...draft, health_probe: next })
                    }
                    onCompatibilityChange={(next) =>
                      setDraft({ ...draft, compatibility: next })
                    }
                  />
                ) : null}
                {tab === 'notify' ? (
                  <NotifyPane
                    value={draft.notify as NotifyConfig | undefined}
                    onChange={(next) => setDraft({ ...draft, notify: next })}
                  />
                ) : null}
                {tab === 'telemetry' ? (
                  <TelemetryPane
                    auditRetention={Number(
                      (draft.telemetry as Record<string, unknown> | undefined)
                        ?.audit_retention_days ?? 7
                    )}
                    onAuditRetentionChange={(days) =>
                      setDraft((current) => ({
                        ...current,
                        telemetry: {
                          ...((current.telemetry as Record<string, unknown>) ||
                            {}),
                          audit_retention_days: days,
                        },
                      }))
                    }
                    interval={uploadIntervalOf(
                      (draft.telemetry as Record<string, unknown> | undefined)
                        ?.upload_interval_seconds
                    )}
                    defaultEnabled={
                      (draft.telemetry as Record<string, unknown> | undefined)
                        ?.default_enabled === true
                    }
                    disableNonessentialTraffic={
                      (draft.telemetry as Record<string, unknown> | undefined)
                        ?.disable_nonessential_traffic === true
                    }
                    onIntervalChange={(seconds) =>
                      setDraft((current) => ({
                        ...current,
                        telemetry: {
                          ...((current.telemetry as Record<string, unknown>) ||
                            {}),
                          upload_interval_seconds: seconds,
                        },
                      }))
                    }
                    onDefaultEnabledChange={(enabled) =>
                      setDraft((current) => ({
                        ...current,
                        telemetry: {
                          ...((current.telemetry as Record<string, unknown>) ||
                            {}),
                          default_enabled: enabled,
                        },
                      }))
                    }
                    onDisableNonessentialTrafficChange={(enabled) =>
                      setDraft((current) => ({
                        ...current,
                        telemetry: {
                          ...((current.telemetry as Record<string, unknown>) ||
                            {}),
                          disable_nonessential_traffic: enabled,
                        },
                      }))
                    }
                  />
                ) : null}
                {tab === 'socks5' ? <Socks5Pane /> : null}
                {tab === 'backup' ? <BackupPane /> : null}
                {tab === 'about' ? <AboutPane /> : null}
                {tab === 'gemini' ? (
                  <GeminiInstallPane
                    onDefaultGoogleSearchSaved={(enabled) => {
                      setDraft((current) => {
                        const prevGemini =
                          current.gemini &&
                          typeof current.gemini === 'object' &&
                          !Array.isArray(current.gemini)
                            ? (current.gemini as Record<string, unknown>)
                            : {}
                        return {
                          ...current,
                          gemini: {
                            ...prevGemini,
                            default_google_search: enabled,
                          },
                        }
                      })
                      if (serverSnapshot.current) {
                        const snapGemini =
                          serverSnapshot.current.gemini &&
                          typeof serverSnapshot.current.gemini === 'object' &&
                          !Array.isArray(serverSnapshot.current.gemini)
                            ? (serverSnapshot.current.gemini as Record<
                                string,
                                unknown
                              >)
                            : {}
                        serverSnapshot.current = {
                          ...serverSnapshot.current,
                          gemini: {
                            ...snapGemini,
                            default_google_search: enabled,
                          },
                        }
                      }
                    }}
                  />
                ) : null}
              </div>
            </Suspense>
          </QueryGate>
        </div>
      </div>
      {showSaveBar ? (
        <SaveBar
          blockedReason={saveBlockedReason}
          summary={saveBarSummary}
          saving={save.isPending}
          onSave={triggerSave}
          onDiscard={discard}
        />
      ) : null}
    </PageHeader>
  )
}

function protocolFollowError(message: string) {
  if (/config_missing|kernel_start_failed|wrap_cli_missing/i.test(message)) {
    return '内核文件缺失，先到内核页拉取 wrap/crag 二进制再同步'
  }
  return message
}
