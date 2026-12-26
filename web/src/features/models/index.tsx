import { useEffect, useMemo, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useBlocker } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import type { SyncStatus } from '@/types/panel-pricing'
import { AlertTriangle } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtAgo } from '@/lib/format'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { EmptyState } from '@/components/empty-state'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import {
  apiModelsViewQueryOptions,
  modelPolicyQueryOptions,
  pricingQueryOptions,
} from '@/features/models/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import { ApiChannelsTab } from './api-channels-tab'
import { EntryStrip } from './entry-strip'
import { ImageToolSection } from './image-tool-section'
import { ModelAdvanced } from './model-advanced'
import { mappingTargets } from './model-mapping'
import { ModelMappingCard } from './model-mapping-card'
import { ModelRow } from './model-row'
import { resetConfirmText, syncConfirmText } from './page-messages'
import {
  type BetaFilter,
  type CatalogMode,
  type CatalogTab,
  type ExtendedPolicyPrice,
  type ModelEntry,
  type ModelParams,
  type ModelPlatform,
  type ModelPolicy,
  type Pass1mMode,
  type PolicyDefaults,
  type PolicyPayload,
  apiModelStatus,
  applyPassContext1m,
  cloneJson,
  familyOptions,
  filterModels,
  flattenApiModels,
  hydratePolicy,
  listModelEntries,
  policyStats,
} from './policy'
import { PricingTab } from './pricing-tab'

const BETA_FILTERS: [BetaFilter, string][] = [
  ['all', '全部'],
  ['pass', '透传 1M'],
  ['strip', '剥离'],
  ['inherit', '跟随通配'],
]

export function GoogleThirdPartyToggleCard({
  checked,
  onCheckedChange,
}: {
  checked: boolean
  onCheckedChange: (checked: boolean) => void
}) {
  return (
    <section className='rounded-2xl border border-border/70 bg-card/60 p-4'>
      <div className='flex items-start gap-3'>
        <Checkbox
          id='gemini-allow-third-party'
          checked={checked}
          onCheckedChange={(v) => onCheckedChange(v === true)}
          className='mt-0.5'
        />
        <label
          htmlFor='gemini-allow-third-party'
          className='cursor-pointer space-y-1'
        >
          <div className='text-sm leading-none font-medium'>
            允许 Antigravity 第三方模型（anti-claude-* / ag-gpt-*）
          </div>
          <p className='text-xs leading-5 text-muted-foreground'>
            Claude 模型使用 anti- 前缀、GPT 等第三方模型使用 ag- 前缀与原生
            Claude / GPT 池隔离；关闭后将隐藏并拒绝所有 Antigravity 第三方模型。
          </p>
        </label>
      </div>
    </section>
  )
}

type PendingConfirm =
  | { kind: 'expand'; id: string }
  | { kind: 'platform'; next: ModelPlatform }
  | {
      kind: 'sync'
      platform: 'anthropic' | 'openai' | 'google'
      desc: string
      requestId: number
    }
  | { kind: 'reset'; desc: string; requestId: number }

export function ModelsPage() {
  const qc = useQueryClient()
  const [pageTab, setPageTab] = useState<'models' | 'pricing'>('models')
  const [catalogPlatform, setCatalogPlatform] =
    useState<ModelPlatform>('anthropic')
  const [apiTabActive, setApiTabActive] = useState(false)
  const [onlyLive, setOnlyLive] = useState(false)
  const q = useQuery(modelPolicyQueryOptions(catalogPlatform, true))
  const pricingQ = useQuery(pricingQueryOptions())
  const apiViewQ = useQuery({
    ...apiModelsViewQueryOptions(),
    enabled: pageTab === 'models' && apiTabActive,
  })
  const routingQ = useQuery({
    ...routingQueryOptions(),
    enabled:
      pageTab === 'models' && !apiTabActive && catalogPlatform === 'openai',
  })
  const [draft, setDraft] = useState<ModelPolicy>(() => hydratePolicy(null))
  const [savedSnap, setSavedSnap] = useState('')
  const [qtext, setQtext] = useState('')
  const [family, setFamily] = useState('all')
  const [beta, setBeta] = useState<BetaFilter>('all')
  const [expanded, setExpanded] = useState<string | null>(null)
  const [showMissing, setShowMissing] = useState(false)
  const [pendingConfirm, setPendingConfirm] = useState<PendingConfirm | null>(
    null
  )
  const confirmSeqRef = useRef(0)
  const platformTabsRef = useRef<HTMLDivElement | null>(null)
  const activePlatformTabRef = useRef<HTMLElement | null>(null)

  useEffect(() => {
    if (!q.data) return
    const pol = hydratePolicy(q.data.policy)
    setDraft(pol)
    setSavedSnap(JSON.stringify(pol))
  }, [q.data])

  useEffect(() => {
    activePlatformTabRef.current =
      platformTabsRef.current?.querySelector<HTMLElement>(
        '[role="tab"][aria-selected="true"]'
      ) ?? null
  }, [catalogPlatform, pageTab, q.isLoading])

  const rows = useMemo(() => listModelEntries(draft), [draft])
  // 账号都没有的模型默认收起；配置仍在，账号重新探测到就会回来。
  const owned = useMemo(() => {
    const ids = q.data?.available
    return ids ? rows.filter((m) => ids.includes(m.id)) : rows
  }, [rows, q.data?.available])
  const missing = rows.length - owned.length
  const all = showMissing ? rows : owned
  const effectiveIds = useMemo(() => {
    const ids = new Set<string>()
    for (const row of q.data?.effective || []) {
      if (row.id) ids.add(row.id)
    }
    return ids
  }, [q.data?.effective])
  const visible = useMemo(
    () => filterModels(all, draft, qtext, family, beta, onlyLive, effectiveIds),
    [all, draft, qtext, family, beta, onlyLive, effectiveIds]
  )
  const families = useMemo(() => familyOptions(all), [all])
  const stats = policyStats(all, effectiveIds)
  const apiModels = useMemo(
    () => flattenApiModels(apiViewQ.data?.items),
    [apiViewQ.data?.items]
  )
  const apiStats = useMemo(() => {
    const live = apiModels.filter((r) => apiModelStatus(r).live).length
    const enabled = apiModels.filter((r) => !r.channelDisabled).length
    return {
      configured: apiModels.length,
      enabled,
      live,
      hidden: apiModels.length - live,
    }
  }, [apiModels])
  const mappingsByTarget = useMemo(() => {
    const out = new Map<string, string[]>()
    const codex = (
      routingQ.data as { codex?: { model_mappings?: Record<string, string> } }
    )?.codex
    for (const [alias, target] of Object.entries(codex?.model_mappings || {})) {
      if (!target) continue
      const list = out.get(target) || []
      list.push(alias)
      out.set(target, list)
    }
    return out
  }, [routingQ.data])
  const dirty = JSON.stringify(draft) !== savedSnap

  useEffect(() => {
    const onLeave = (e: BeforeUnloadEvent) => {
      if (!dirty) return
      e.preventDefault()
    }
    window.addEventListener('beforeunload', onLeave)
    return () => window.removeEventListener('beforeunload', onLeave)
  }, [dirty])

  // beforeunload only covers tab close/reload — client-side route changes
  // (sidebar nav, browser back) go through the router and never fire it.
  const leaveBlocker = useBlocker({
    shouldBlockFn: () => dirty,
    enableBeforeUnload: false,
    withResolver: true,
  })

  const save = useMutation({
    mutationFn: () =>
      api('/api/panel/model-policy', {
        method: 'PUT',
        body: JSON.stringify({ policy: draft, platform: catalogPlatform }),
      }),
    onSuccess: async () => {
      toast.success('模型策略已保存')
      await qc.invalidateQueries({
        queryKey: modelPolicyQueryOptions(catalogPlatform).queryKey,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const clearConfirmIfMatch = (
    requestId: number | undefined,
    matches: (cur: PendingConfirm) => boolean
  ) => {
    if (requestId == null) return
    setPendingConfirm((cur) => (cur && matches(cur) ? null : cur))
  }

  const reset = useMutation({
    mutationFn: (_requestId?: number) =>
      api('/api/panel/model-policy/reset', {
        method: 'POST',
        body: JSON.stringify({ platform: catalogPlatform }),
      }),
    onSuccess: async (_data, requestId) => {
      toast.success('已恢复默认')
      clearConfirmIfMatch(
        requestId,
        (cur) => cur.kind === 'reset' && cur.requestId === requestId
      )
      await qc.invalidateQueries({
        queryKey: modelPolicyQueryOptions(catalogPlatform).queryKey,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const sync = useMutation({
    mutationFn: (_requestId?: number) =>
      api<PolicyPayload>('/api/panel/model-policy/sync-worker', {
        method: 'POST',
        body: '{}',
      }),
    onSuccess: async (data, requestId) => {
      toast.success(`已同步 Worker 目录 (${data.synced || 0})`)
      clearConfirmIfMatch(
        requestId,
        (cur) =>
          cur.kind === 'sync' &&
          cur.platform === 'anthropic' &&
          cur.requestId === requestId
      )
      await qc.invalidateQueries({
        queryKey: modelPolicyQueryOptions('anthropic').queryKey,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const syncGpt = useMutation({
    mutationFn: (_requestId?: number) =>
      api<PolicyPayload>('/api/panel/model-policy/sync-codex', {
        method: 'POST',
        body: '{}',
      }),
    onSuccess: async (data, requestId) => {
      toast.success(`已同步 GPT 目录 (${data.synced || 0})`)
      clearConfirmIfMatch(
        requestId,
        (cur) =>
          cur.kind === 'sync' &&
          cur.platform === 'openai' &&
          cur.requestId === requestId
      )
      await qc.invalidateQueries({
        queryKey: modelPolicyQueryOptions('openai').queryKey,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })
  const syncGemini = useMutation({
    mutationFn: (_requestId?: number) =>
      api<PolicyPayload>('/api/panel/model-policy/sync-gemini', {
        method: 'POST',
        body: '{}',
      }),
    onSuccess: async (data, requestId) => {
      toast.success(`已同步 Google Gemini 目录 (${data.synced || 0})`)
      clearConfirmIfMatch(
        requestId,
        (cur) =>
          cur.kind === 'sync' &&
          cur.platform === 'google' &&
          cur.requestId === requestId
      )
      await Promise.all([
        qc.invalidateQueries({
          queryKey: modelPolicyQueryOptions('google').queryKey,
        }),
        qc.invalidateQueries({ queryKey: pricingQueryOptions().queryKey }),
      ])
    },
    onError: (error: Error) => toast.error(error.message),
  })

  function patchModel(id: string, fn: (rec: Omit<ModelEntry, 'id'>) => void) {
    setDraft((prev) => {
      const next = cloneJson(prev)
      const rec = next.models?.[id]
      if (!rec) return prev
      fn(rec)
      return next
    })
  }

  function setParam(
    id: string,
    key: keyof ModelParams,
    value: string | number
  ) {
    patchModel(id, (rec) => {
      rec.params = rec.params || {}
      if (key === 'on_enabled') {
        rec.params.on_enabled = String(value)
        return
      }
      if (key === 'on_adaptive') {
        rec.params.on_adaptive = String(value)
        return
      }
      if (key === 'default_effort') {
        const effort = String(value)
        rec.params.default_effort =
          effort === 'off' ||
          effort === 'minimal' ||
          effort === 'low' ||
          effort === 'medium' ||
          effort === 'high' ||
          effort === 'xhigh' ||
          effort === 'max'
            ? effort
            : ''
        if (catalogPlatform === 'google') {
          rec.params.default_effort_pinned = true
        }
        return
      }
      if (key === 'default_effort_pinned') {
        rec.params.default_effort_pinned = Boolean(value)
        return
      }
      rec.params[key] = Number(value) || 0
    })
  }

  function batch(action: 'enable' | 'disable' | 'invert') {
    setDraft((prev) => {
      const next = cloneJson(prev)
      for (const { id } of all) {
        const rec = next.models?.[id]
        if (!rec) continue
        if (action === 'enable') rec.enabled = true
        else if (action === 'disable') rec.enabled = false
        else rec.enabled = rec.enabled === false
      }
      return next
    })
  }

  function requestExpand(id: string) {
    if (expanded && expanded !== id && dirty) {
      setPendingConfirm({ kind: 'expand', id })
      return
    }
    setExpanded((cur) => (cur === id ? null : id))
  }

  function setImageTool(id: string, on: boolean) {
    setDraft((prev) => {
      const next = cloneJson(prev)
      next.image_tools = { ...(next.image_tools || {}), [id]: { enabled: on } }
      return next
    })
  }

  function setPass1m(id: string, mode: Pass1mMode) {
    patchModel(id, (rec) => applyPassContext1m(rec, mode))
  }

  function patchDefaults(patch: Partial<PolicyDefaults>) {
    setDraft((prev) => {
      const next = cloneJson(prev)
      next.defaults = { ...(next.defaults || {}), ...patch }
      return next
    })
  }

  function setCatalog(mode: CatalogMode) {
    setDraft((prev) => {
      const next = cloneJson(prev)
      next.catalog_mode = mode
      return next
    })
  }

  function resetTabFilters() {
    setQtext('')
    setOnlyLive(false)
    setFamily('all')
    setBeta('all')
    setExpanded(null)
  }

  function applyPlatformSwitch(next: ModelPlatform) {
    const nextTab = platformTabsRef.current?.querySelector<HTMLElement>(
      `[data-platform="${next}"]`
    )
    if (nextTab) activePlatformTabRef.current = nextTab
    setCatalogPlatform(next)
    resetTabFilters()
  }

  function switchPlatform(next: ModelPlatform) {
    const leavingApi = apiTabActive
    setApiTabActive(false)
    if (next === catalogPlatform) {
      if (leavingApi) resetTabFilters()
      return
    }
    if (dirty) {
      activePlatformTabRef.current =
        platformTabsRef.current?.querySelector<HTMLElement>(
          '[role="tab"][aria-selected="true"]'
        ) ?? activePlatformTabRef.current
      setPendingConfirm({ kind: 'platform', next })
      return
    }
    applyPlatformSwitch(next)
  }

  function handleTabChange(value: string) {
    if (value === 'api') {
      if (!apiTabActive) {
        setApiTabActive(true)
        resetTabFilters()
      }
      return
    }
    if (value === 'anthropic' || value === 'openai' || value === 'google') {
      switchPlatform(value)
    }
  }

  const syncPending =
    pendingConfirm?.kind === 'sync' &&
    (pendingConfirm.platform === 'anthropic'
      ? sync.isPending
      : pendingConfirm.platform === 'openai'
        ? syncGpt.isPending
        : syncGemini.isPending)
  const confirmLoading =
    syncPending || (pendingConfirm?.kind === 'reset' && reset.isPending)

  const catalogTab: CatalogTab = apiTabActive ? 'api' : catalogPlatform
  const claudePool = !apiTabActive && catalogPlatform === 'anthropic'
  const openaiPool = !apiTabActive && catalogPlatform === 'openai'
  const googlePool = !apiTabActive && catalogPlatform === 'google'
  const imageTools = q.data?.image_tools || []
  // Mapping targets follow the saved policy: the server validates against it.
  const gptTargets = openaiPool ? mappingTargets(all) : []
  const imageIds = imageTools.flatMap((m) => [m.id, ...m.snapshots])
  const poolTitle = apiTabActive
    ? 'API 渠道模型矩阵'
    : claudePool
      ? 'Claude 官方模型矩阵'
      : openaiPool
        ? 'GPT / Codex 官方模型矩阵'
        : 'Google / Antigravity 模型矩阵'
  const poolHint = apiTabActive
    ? '外部 API 渠道接入的模型（如 DeepSeek、Qwen、其他中转）。直连不乘订阅账号倍率；开关、前缀与别名在「API」页面管理。'
    : claudePool
      ? 'Claude 号池。同一会话只占一个 VM session 窗口，不和 GPT 混调度。'
      : openaiPool
        ? 'GPT 号池。粘性独立，不占用 Claude 原生 session 槽。'
        : 'Gemini 号池。已统一抽象 Google 与 Antigravity 第三方模型（anti-claude-* / ag-gpt-*），按 Anthropic 同款支持思考等级与能力加载；请求未携带思考等级时默认补齐 medium（无 medium 档则取最低可用档，仅供 Gemini 系列槽位使用）。'

  return (
    <PageHeader
      title={VIEW_TITLES.models}
      description='对外模型目录、模型参数、覆写别名与官方计费配置。'
      fluid
      extra={
        pageTab === 'models' ? (
          apiTabActive ? (
            <div className='flex flex-wrap gap-2'>
              <Button
                variant='outline'
                className='cursor-pointer'
                onClick={() => void apiViewQ.refetch()}
                loading={apiViewQ.isFetching}
              >
                刷新渠道模型
              </Button>
            </div>
          ) : (
            <div className='flex flex-wrap gap-2'>
              {claudePool ? (
                <Button
                  variant='outline'
                  className='cursor-pointer'
                  onClick={() => {
                    const ask = syncConfirmText(dirty, ' Worker ')
                    if (ask) {
                      setPendingConfirm({
                        kind: 'sync',
                        platform: 'anthropic',
                        desc: ask,
                        requestId: ++confirmSeqRef.current,
                      })
                      return
                    }
                    sync.mutate(undefined)
                  }}
                  loading={sync.isPending}
                >
                  同步 Worker
                </Button>
              ) : openaiPool ? (
                <Button
                  variant='outline'
                  className='cursor-pointer'
                  onClick={() => {
                    const ask = syncConfirmText(dirty, ' GPT ')
                    if (ask) {
                      setPendingConfirm({
                        kind: 'sync',
                        platform: 'openai',
                        desc: ask,
                        requestId: ++confirmSeqRef.current,
                      })
                      return
                    }
                    syncGpt.mutate(undefined)
                  }}
                  loading={syncGpt.isPending}
                >
                  同步 GPT
                </Button>
              ) : (
                <Button
                  variant='outline'
                  className='cursor-pointer'
                  onClick={() => {
                    const ask = syncConfirmText(dirty, ' Google ')
                    if (ask) {
                      setPendingConfirm({
                        kind: 'sync',
                        platform: 'google',
                        desc: ask,
                        requestId: ++confirmSeqRef.current,
                      })
                      return
                    }
                    syncGemini.mutate(undefined)
                  }}
                  loading={syncGemini.isPending}
                >
                  同步 Google
                </Button>
              )}
              <Button
                variant='destructive-outline'
                className='cursor-pointer'
                onClick={() =>
                  setPendingConfirm({
                    kind: 'reset',
                    desc: resetConfirmText(dirty),
                    requestId: ++confirmSeqRef.current,
                  })
                }
                loading={reset.isPending}
              >
                恢复默认
              </Button>
              <Button
                variant={dirty ? 'default' : 'outline'}
                className='cursor-pointer'
                onClick={() => save.mutate()}
                loading={save.isPending}
                disabled={!dirty}
              >
                {dirty ? '保存更改' : '已保存'}
              </Button>
            </div>
          )
        ) : undefined
      }
    >
      <Tabs
        value={pageTab}
        onValueChange={(value) => {
          if (value === 'models' || value === 'pricing') setPageTab(value)
        }}
        className='gap-4'
      >
        <TabsList aria-label='模型页分区'>
          <TabsTrigger value='models' className='cursor-pointer px-4'>
            模型
          </TabsTrigger>
          <TabsTrigger value='pricing' className='cursor-pointer px-4'>
            计费
          </TabsTrigger>
        </TabsList>
        <TabsContent value='models' className='space-y-4'>
          <EntryStrip />
          <section className='rounded-2xl border border-border/70 bg-card p-4 shadow-sm'>
            <div className='grid gap-4 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-end'>
              <div className='min-w-0 space-y-3'>
                <Tabs value={catalogTab} onValueChange={handleTabChange}>
                  <TabsList
                    ref={platformTabsRef}
                    aria-label='模型平台'
                    className='h-auto max-w-full flex-wrap justify-start'
                  >
                    <TabsTrigger
                      value='anthropic'
                      data-platform='anthropic'
                      className='cursor-pointer px-3 sm:px-4'
                    >
                      Anthropic
                    </TabsTrigger>
                    <TabsTrigger
                      value='openai'
                      data-platform='openai'
                      className='cursor-pointer px-3 sm:px-4'
                    >
                      OpenAI
                    </TabsTrigger>
                    <TabsTrigger
                      value='google'
                      data-platform='google'
                      className='cursor-pointer px-3 sm:px-4'
                    >
                      Google
                    </TabsTrigger>
                    <TabsTrigger
                      value='api'
                      data-platform='api'
                      className='cursor-pointer px-3 sm:px-4'
                    >
                      API 渠道
                    </TabsTrigger>
                  </TabsList>
                </Tabs>
                <div className='max-w-3xl space-y-1'>
                  <h2 className='text-xl font-semibold tracking-tight'>
                    {poolTitle}
                  </h2>
                  <p className='text-sm leading-6 text-muted-foreground'>
                    {poolHint}
                  </p>
                  {!apiTabActive ? (
                    <CatalogSyncBar
                      claude={pricingQ.data?.catalog_sync?.claude ?? null}
                      codex={pricingQ.data?.catalog_sync?.codex ?? null}
                      gemini={pricingQ.data?.catalog_sync?.gemini ?? null}
                    />
                  ) : null}
                </div>
              </div>
              {apiTabActive && apiViewQ.data ? (
                <div className='grid grid-cols-2 gap-2 sm:grid-cols-4 lg:w-[28rem]'>
                  <PoolStat label='配置' value={apiStats.configured} />
                  <PoolStat label='启用' value={apiStats.enabled} />
                  <PoolStat label='对外' value={apiStats.live} />
                  <PoolStat label='未对外' value={apiStats.hidden} />
                </div>
              ) : !apiTabActive && q.data ? (
                <div className='grid grid-cols-2 gap-2 sm:grid-cols-4 lg:w-[28rem]'>
                  <PoolStat label='配置' value={stats.configured} />
                  <PoolStat label='启用' value={stats.enabled} />
                  <PoolStat label='对外' value={stats.live} />
                  <PoolStat
                    label='未对外'
                    value={all.filter((m) => !effectiveIds.has(m.id)).length}
                  />
                </div>
              ) : null}
            </div>
          </section>
          {pricingQ.error && !apiTabActive ? (
            <p
              role='status'
              className='flex flex-wrap items-center justify-between gap-2 rounded-xl border border-[color:var(--status-caution)]/40 bg-[color:var(--status-caution)]/10 px-3 py-2 text-sm text-foreground'
            >
              <span className='flex items-center gap-2'>
                <AlertTriangle
                  aria-hidden='true'
                  className='size-4 shrink-0 text-[color:var(--status-caution)]'
                />
                价格数据加载失败，暂显示未定价。
              </span>
              <Button
                size='sm'
                variant='outline'
                onClick={() => void pricingQ.refetch()}
              >
                重试
              </Button>
            </p>
          ) : null}
          {apiTabActive ? (
            <ApiChannelsTab
              items={apiViewQ.data?.items}
              isLoading={apiViewQ.isLoading}
              error={apiViewQ.error}
              onRetry={() => void apiViewQ.refetch()}
              qtext={qtext}
              onQtextChange={setQtext}
              onlyLive={onlyLive}
              onOnlyLiveChange={setOnlyLive}
            />
          ) : (
            <QueryGate
              loading={q.isLoading}
              error={q.error}
              onRetry={() => void q.refetch()}
              skeleton={
                <div className='grid gap-3 md:grid-cols-2 xl:grid-cols-3'>
                  {Array.from({ length: 6 }).map((_, i) => (
                    <div
                      key={i}
                      className='h-44 rounded-xl bg-muted motion-safe:animate-pulse'
                    />
                  ))}
                </div>
              }
            >
              <div className='space-y-4'>
                {openaiPool ? (
                  <ModelMappingCard targets={gptTargets} imageIds={imageIds} />
                ) : null}

                {googlePool ? (
                  <GoogleThirdPartyToggleCard
                    checked={draft.allow_third_party_models !== false}
                    onCheckedChange={(nextChecked) =>
                      setDraft((prev) =>
                        prev
                          ? {
                              ...prev,
                              allow_third_party_models: nextChecked,
                            }
                          : prev
                      )
                    }
                  />
                ) : null}

                {dirty ? (
                  <p
                    role='status'
                    className='flex items-center gap-2 rounded-xl border border-[color:var(--status-caution)]/40 bg-[color:var(--status-caution)]/10 px-3 py-2 text-sm text-foreground'
                  >
                    <AlertTriangle
                      aria-hidden='true'
                      className='size-4 shrink-0 text-[color:var(--status-caution)]'
                    />
                    有未保存更改。离开页面或切换平台前请先保存。
                  </p>
                ) : null}

                {claudePool ? (
                  <section className='rounded-2xl border border-primary/20 bg-primary/[0.035] p-4'>
                    <div className='grid gap-3 md:grid-cols-[minmax(0,1fr)_auto] md:items-center'>
                      <div className='space-y-1'>
                        <h3 className='font-semibold'>
                          Haiku 5.5 · 100K 实用模型
                        </h3>
                        <p className='text-sm leading-6 text-muted-foreground'>
                          默认策略把 claude-haiku-5-5 的上下文窗口、默认
                          max_tokens、输出上限统一收敛到 100K，避免超过官方
                          Haiku 5.5 长上下文计费阈值。
                        </p>
                      </div>
                      <Button
                        variant='outline'
                        onClick={() => {
                          setQtext('claude-haiku-5-5')
                          setFamily('all')
                          setBeta('all')
                          setExpanded('claude-haiku-5-5')
                        }}
                      >
                        打开 Haiku 5.5
                      </Button>
                    </div>
                  </section>
                ) : null}

                <section className='rounded-2xl border border-border/70 bg-card p-3 shadow-sm'>
                  <div className='grid gap-2 lg:grid-cols-[18rem_minmax(0,1fr)_auto] lg:items-center'>
                    <search>
                      <Input
                        className='w-full'
                        type='search'
                        placeholder='搜索模型 / 别名…'
                        aria-label='搜索模型'
                        value={qtext}
                        onChange={(e) => setQtext(e.target.value)}
                      />
                    </search>
                    <div className='flex flex-wrap gap-1.5'>
                      <div
                        role='group'
                        aria-label='按模型系列筛选'
                        className='flex flex-wrap gap-1.5'
                      >
                        {families.map((f) => (
                          <Button
                            key={f}
                            size='sm'
                            className='cursor-pointer'
                            variant={family === f ? 'default' : 'outline'}
                            aria-pressed={family === f}
                            onClick={() => setFamily(f)}
                          >
                            {f === 'all' ? '全部' : f}
                          </Button>
                        ))}
                      </div>
                      <Button
                        size='sm'
                        className='cursor-pointer'
                        variant={onlyLive ? 'secondary' : 'ghost'}
                        aria-pressed={onlyLive}
                        onClick={() => setOnlyLive((on) => !on)}
                      >
                        只看可用
                      </Button>
                      {missing > 0 ? (
                        <Button
                          size='sm'
                          className='cursor-pointer'
                          variant={showMissing ? 'secondary' : 'ghost'}
                          aria-pressed={showMissing}
                          onClick={() => setShowMissing((on) => !on)}
                        >
                          显示账号没有的模型（{missing}）
                        </Button>
                      ) : null}
                      {claudePool ? (
                        <div
                          role='group'
                          aria-label='按 1M beta 策略筛选'
                          className='flex flex-wrap gap-1.5 border-s border-border/70 ps-1.5'
                        >
                          {BETA_FILTERS.map(([id, lab]) => (
                            <Button
                              key={id}
                              size='sm'
                              className='cursor-pointer'
                              variant={beta === id ? 'secondary' : 'ghost'}
                              aria-pressed={beta === id}
                              onClick={() => setBeta(id)}
                            >
                              {lab}
                            </Button>
                          ))}
                        </div>
                      ) : null}
                    </div>
                    <div className='flex flex-wrap gap-1.5 lg:justify-end'>
                      <Button
                        size='sm'
                        variant='ghost'
                        aria-label='全开全部模型'
                        onClick={() => batch('enable')}
                      >
                        全开
                      </Button>
                      <Button
                        size='sm'
                        variant='ghost'
                        aria-label='全关全部模型'
                        onClick={() => batch('disable')}
                      >
                        全关
                      </Button>
                      <Button
                        size='sm'
                        variant='ghost'
                        aria-label='反选全部模型'
                        onClick={() => batch('invert')}
                      >
                        反选
                      </Button>
                    </div>
                  </div>
                </section>

                {visible.length === 0 ? (
                  <EmptyState
                    reason={
                      qtext || family !== 'all' || beta !== 'all' || onlyLive
                        ? '无匹配模型。改搜索或筛选条件。'
                        : claudePool
                          ? '暂无模型配置。可先同步 Worker 目录。'
                          : googlePool
                            ? '暂无 Gemini 模型。可先同步 Google 目录。'
                            : '暂无 GPT 模型。可先同步 GPT 目录。'
                    }
                  />
                ) : (
                  <div className='grid gap-3 md:grid-cols-2 xl:grid-cols-3'>
                    {visible.map((m) => (
                      <ModelRow
                        key={m.id}
                        model={m}
                        preset={q.data?.presets?.[m.id]}
                        live={effectiveIds.has(m.id)}
                        pol={draft}
                        pricing={
                          pricingQ.data?.policy?.[m.id] as
                            ExtendedPolicyPrice | null | undefined
                        }
                        mappings={
                          openaiPool ? mappingsByTarget.get(m.id) : undefined
                        }
                        open={expanded === m.id}
                        platform={catalogPlatform}
                        onToggleOpen={() => requestExpand(m.id)}
                        onToggleEnabled={(on) =>
                          patchModel(m.id, (rec) => {
                            rec.enabled = on
                          })
                        }
                        onModel={(fn) => patchModel(m.id, fn)}
                        onParam={(key, value) => setParam(m.id, key, value)}
                        onPass1m={(mode) => setPass1m(m.id, mode)}
                      />
                    ))}
                  </div>
                )}

                {claudePool ? (
                  <ModelAdvanced
                    pol={draft}
                    onCatalogMode={setCatalog}
                    onDefaults={patchDefaults}
                  />
                ) : openaiPool ? (
                  <ImageToolSection
                    models={imageTools}
                    enabled={draft.image_tools}
                    pricing={pricingQ.data?.policy}
                    onToggle={setImageTool}
                  />
                ) : null}
              </div>
            </QueryGate>
          )}
        </TabsContent>
        <TabsContent value='pricing'>
          <PricingTab />
        </TabsContent>
      </Tabs>
      {(() => {
        const leaveBlocked = leaveBlocker.status === 'blocked'
        const activeConfirm = leaveBlocked
          ? {
              title: '放弃未保存更改？',
              desc: '有未保存更改。离开模型页会丢弃这些改动，确认离开？',
              confirmText: '离开页面',
              cancelBtnText: '留在本页',
              destructive: true,
              isLoading: false,
              returnFocusRef: undefined,
              onCancel: () => leaveBlocker.reset(),
              onConfirm: () => leaveBlocker.proceed(),
            }
          : pendingConfirm
            ? {
                title:
                  pendingConfirm.kind === 'expand'
                    ? '切换模型？'
                    : pendingConfirm.kind === 'platform'
                      ? '切换号池？'
                      : pendingConfirm.kind === 'sync'
                        ? '同步模型目录？'
                        : '恢复官方默认模型矩阵？',
                desc:
                  pendingConfirm.kind === 'expand'
                    ? '有未保存更改。切换模型不会丢草稿，离开页面前请先保存。仍要切换？'
                    : pendingConfirm.kind === 'platform'
                      ? '有未保存更改。切换号池会丢弃这些改动，确认切换？'
                      : pendingConfirm.desc,
                confirmText:
                  pendingConfirm.kind === 'expand'
                    ? '切换模型'
                    : pendingConfirm.kind === 'platform'
                      ? '切换号池'
                      : pendingConfirm.kind === 'sync'
                        ? '同步目录'
                        : '恢复默认',
                cancelBtnText: '取消',
                destructive: pendingConfirm.kind !== 'expand',
                isLoading: confirmLoading,
                returnFocusRef:
                  pendingConfirm.kind === 'platform'
                    ? activePlatformTabRef
                    : undefined,
                onCancel: () => {
                  if (!confirmLoading) setPendingConfirm(null)
                },
                onConfirm: () => {
                  if (confirmLoading) return
                  if (pendingConfirm.kind === 'expand') {
                    const targetId = pendingConfirm.id
                    setExpanded((cur) => (cur === targetId ? null : targetId))
                    setPendingConfirm(null)
                    return
                  }
                  if (pendingConfirm.kind === 'platform') {
                    applyPlatformSwitch(pendingConfirm.next)
                    setPendingConfirm(null)
                    return
                  }
                  if (pendingConfirm.kind === 'sync') {
                    const reqId = pendingConfirm.requestId
                    if (pendingConfirm.platform === 'anthropic')
                      sync.mutate(reqId)
                    else if (pendingConfirm.platform === 'openai')
                      syncGpt.mutate(reqId)
                    else syncGemini.mutate(reqId)
                    return
                  }
                  reset.mutate(pendingConfirm.requestId)
                },
              }
            : null
        return (
          <ConfirmDialog
            open={activeConfirm !== null}
            onOpenChange={(open) => {
              if (!open) activeConfirm?.onCancel()
            }}
            returnFocusRef={activeConfirm?.returnFocusRef}
            title={activeConfirm?.title ?? ''}
            desc={activeConfirm?.desc ?? ''}
            confirmText={activeConfirm?.confirmText}
            cancelBtnText={activeConfirm?.cancelBtnText ?? '取消'}
            destructive={activeConfirm?.destructive}
            isLoading={activeConfirm?.isLoading}
            handleConfirm={() => activeConfirm?.onConfirm()}
          />
        )
      })()}
    </PageHeader>
  )
}

function PoolStat({ label, value }: { label: string; value: number }) {
  return (
    <div className='rounded-xl border border-border/70 bg-background/60 px-3 py-2'>
      <div className='text-[11px] font-medium tracking-wide text-muted-foreground'>
        {label}
      </div>
      <div className='field-count mt-1 text-lg font-semibold'>{value}</div>
    </div>
  )
}

function CatalogSyncBar({
  claude,
  codex,
  gemini,
}: {
  claude: SyncStatus | null
  codex: SyncStatus | null
  gemini: SyncStatus | null
}) {
  return (
    <div className='space-y-0.5 text-xs leading-5 text-muted-foreground'>
      <p>{formatCatalogSync('Claude', claude)}</p>
      <p>{formatCatalogSync('GPT', codex)}</p>
      <p>{formatCatalogSync('Google', gemini)}</p>
    </div>
  )
}

function formatCatalogSync(label: string, sync: SyncStatus | null): string {
  if (!sync) return `${label} 尚未自动同步`
  const when = fmtAgo(sync.at) || sync.at
  const added = sync.added || []
  const addedText = added.length
    ? `新增 ${added.length}：${added.slice(0, 8).join(', ')}${
        added.length > 8 ? '…' : ''
      }`
    : '无新增'
  if (sync.status === 'ok') return `${label} ${when} · 成功 · ${addedText}`
  if (sync.status === 'skipped') {
    return `${label} ${when} · 跳过${sync.error ? `：${sync.error}` : ''}`
  }
  return `${label} ${when} · 失败${sync.error ? `：${sync.error}` : ''}`
}
