import { useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { VIEW_TITLES } from '@/config/nav'
import Anthropic from '@lobehub/icons/es/Anthropic/components/Mono'
import GoogleColor from '@lobehub/icons/es/Google/components/Color'
import { ArrowUpRight, Info } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { PageHeader } from '@/components/page-header'
import { QueryGate } from '@/components/query-gate'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import { SaveBar } from '@/features/settings/save-bar'
import { SettingsSkeleton } from '@/features/settings/settings-skeleton'
import {
  anthropicBrandCatalogFromRouting,
  anthropicBrandConfigFromRouting,
  anthropicBrandConfigProblem,
  anthropicBrandRawConfigFromRouting,
  normalizeAnthropicBrandConfig,
  type AnthropicBrandSanitizerConfig,
} from '@/features/system/anthropic-brand'
import { AnthropicBrandSanitizerPanel } from '@/features/system/anthropic-brand-panel'
import { CragGeminiPanel } from '@/features/system/craggemini-panel'
import {
  cragGeminiPromptProblem,
  geminiWafCatalogFromRouting,
  geminiWafConfigFromRouting,
  geminiWafConfigProblem,
  geminiWafRawConfigFromRouting,
  normalizeGeminiWafConfig,
  type GeminiWafSanitizerConfig,
} from '@/features/system/google-prompt'
import { SystemPromptWorkspace } from '@/features/system/prompt-workspace'
import {
  mergeRoutingDraftFromServer,
  systemPromptSaveBody,
  systemPromptSaveToast,
  type SystemPromptBrand,
} from './compat-patch'
import { SlidingTabs } from './sliding-tabs'

type RoutingSaveResult = {
  compatibility?: Record<string, unknown>
  kernel_persona?: { updated?: number; skipped?: number } | null
}

function followError(message: string) {
  if (/config_missing|kernel_start_failed|wrap_cli_missing/i.test(message)) {
    return '运行组件尚未就绪，请先在内核页完成拉取后再同步'
  }
  return message
}

const BRAND_TABS = [
  {
    value: 'anthropic' as const,
    label: 'Anthropic',
    icon: <Anthropic className='size-4 shrink-0' aria-hidden />,
  },
  {
    value: 'google' as const,
    label: 'Google',
    icon: <GoogleColor className='size-4 shrink-0' aria-hidden />,
  },
]

export function SystemPromptPage() {
  const routing = useQuery(routingQueryOptions())
  const qc = useQueryClient()
  const [draft, setDraft] = useState<Record<string, unknown>>({})
  const [personaProblems, setPersonaProblems] = useState<string[]>([])
  const [discardKey, setDiscardKey] = useState(0)
  const [brand, setBrand] = useState<SystemPromptBrand>('anthropic')
  const prevServerRef = useRef<Record<string, unknown> | undefined>(undefined)
  const pendingSaveRef = useRef<Record<string, unknown> | null>(null)

  useEffect(() => {
    if (!routing.data) return
    const nextServer = routing.data
    const prevServer = prevServerRef.current
    const submittedDraft = pendingSaveRef.current
    prevServerRef.current = nextServer
    pendingSaveRef.current = null
    setDraft((prev) =>
      mergeRoutingDraftFromServer({
        prevDraft: prev,
        prevServer,
        nextServer,
        submittedDraft,
      })
    )
  }, [routing.data])

  const save = useMutation({
    mutationFn: () => {
      const submittedDraft = draft
      const body = systemPromptSaveBody(submittedDraft, routing.data)
      return api<RoutingSaveResult>('/api/panel/routing', {
        method: 'PUT',
        body: JSON.stringify(body),
      }).then((saved) => ({ saved, submittedDraft }))
    },
    onSuccess: async ({ saved, submittedDraft }) => {
      const compat =
        saved?.compatibility ||
        (submittedDraft.compatibility as Record<string, unknown> | undefined)
      toast.success(systemPromptSaveToast(brand, compat, saved?.kernel_persona))
      pendingSaveRef.current = submittedDraft
      if (saved?.compatibility) {
        const curServer =
          qc.getQueryData<Record<string, unknown>>(
            routingQueryOptions().queryKey
          ) ?? routing.data
        const patchedServer = curServer
          ? {
              ...curServer,
              compatibility: {
                ...(curServer.compatibility &&
                typeof curServer.compatibility === 'object' &&
                !Array.isArray(curServer.compatibility)
                  ? (curServer.compatibility as Record<string, unknown>)
                  : {}),
                ...saved.compatibility,
              },
            }
          : undefined
        if (patchedServer) {
          setDraft((prev) =>
            mergeRoutingDraftFromServer({
              prevDraft: prev,
              prevServer: prevServerRef.current,
              nextServer: patchedServer,
              submittedDraft,
            })
          )
        }
      }
      await Promise.all([
        qc.invalidateQueries({ queryKey: routingQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
      if (pendingSaveRef.current) {
        const latestServer =
          qc.getQueryData<Record<string, unknown>>(
            routingQueryOptions().queryKey
          ) ?? routing.data
        const pending = pendingSaveRef.current
        pendingSaveRef.current = null
        if (latestServer) {
          setDraft((prev) =>
            mergeRoutingDraftFromServer({
              prevDraft: prev,
              prevServer: prevServerRef.current,
              nextServer: latestServer,
              submittedDraft: pending,
            })
          )
        }
      }
    },
    onError: (error: Error) => toast.error(followError(error.message)),
  })

  const serverJson = routing.data ? JSON.stringify(routing.data) : null
  const dirty =
    serverJson !== null &&
    Object.keys(draft).length > 0 &&
    JSON.stringify(draft) !== serverJson
  const anthropicBrandCatalog = anthropicBrandCatalogFromRouting(routing.data)
  const anthropicBrandConfig = anthropicBrandConfigFromRouting(draft)
  const wafCatalog = geminiWafCatalogFromRouting(routing.data)
  const wafConfig = geminiWafConfigFromRouting(draft)
  const googleProblem = cragGeminiPromptProblem(
    draft.compatibility as Record<string, unknown> | undefined
  )
  const anthropicBrandProblem = anthropicBrandConfigProblem(
    anthropicBrandRawConfigFromRouting(draft),
    anthropicBrandCatalog
  )
  const wafProblem = geminiWafConfigProblem(
    geminiWafRawConfigFromRouting(draft),
    wafCatalog
  )
  const problems = [
    ...personaProblems,
    ...(anthropicBrandProblem ? [anthropicBrandProblem] : []),
    ...(googleProblem ? [googleProblem] : []),
    ...(wafProblem ? [wafProblem] : []),
  ]
  const blocked = problems.length > 0

  const updateAnthropicBrandConfig = (
    nextBrand: AnthropicBrandSanitizerConfig
  ) => {
    setDraft((prev) => {
      const serverAnthropic =
        routing.data?.anthropic &&
        typeof routing.data.anthropic === 'object' &&
        !Array.isArray(routing.data.anthropic)
          ? (routing.data.anthropic as Record<string, unknown>)
          : undefined
      const prevAnthropic =
        prev.anthropic &&
        typeof prev.anthropic === 'object' &&
        !Array.isArray(prev.anthropic)
          ? (prev.anthropic as Record<string, unknown>)
          : {}
      const normalizedNext = normalizeAnthropicBrandConfig(nextBrand)
      const normalizedServer = anthropicBrandConfigFromRouting(routing.data)
      if (JSON.stringify(normalizedNext) === JSON.stringify(normalizedServer)) {
        if (serverAnthropic) {
          return { ...prev, anthropic: serverAnthropic }
        }
        const rest = { ...prev }
        delete rest.anthropic
        return rest
      }
      return {
        ...prev,
        anthropic: {
          ...prevAnthropic,
          brand_sanitizer: nextBrand,
        },
      }
    })
  }

  const updateWafConfig = (nextWaf: GeminiWafSanitizerConfig) => {
    setDraft((prev) => {
      const serverGemini =
        routing.data?.gemini &&
        typeof routing.data.gemini === 'object' &&
        !Array.isArray(routing.data.gemini)
          ? (routing.data.gemini as Record<string, unknown>)
          : undefined
      const prevGemini =
        prev.gemini &&
        typeof prev.gemini === 'object' &&
        !Array.isArray(prev.gemini)
          ? (prev.gemini as Record<string, unknown>)
          : {}
      const normalizedNext = normalizeGeminiWafConfig(nextWaf)
      const normalizedServer = geminiWafConfigFromRouting(routing.data)
      if (JSON.stringify(normalizedNext) === JSON.stringify(normalizedServer)) {
        if (serverGemini) {
          return { ...prev, gemini: serverGemini }
        }
        const rest = { ...prev }
        delete rest.gemini
        return rest
      }
      return {
        ...prev,
        gemini: {
          ...prevGemini,
          waf_sanitizer: nextWaf,
        },
      }
    })
  }

  const discard = () => {
    pendingSaveRef.current = null
    setDraft(routing.data ?? {})
    setPersonaProblems([])
    setDiscardKey((k) => k + 1)
  }

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.key !== 's') return
      e.preventDefault()
      if (!dirty || save.isPending) return
      if (blocked) {
        toast.error(problems[0])
        return
      }
      save.mutate()
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  })

  return (
    <PageHeader
      title={VIEW_TITLES.system}
      extra={
        <SlidingTabs
          variant='segmented'
          idPrefix='system-brand'
          ariaLabel='服务商'
          items={BRAND_TABS}
          value={brand}
          onChange={setBrand}
        />
      }
    >
      <div className={cn('space-y-5', dirty && 'pb-16')}>
        <div className='flex flex-wrap items-center gap-x-2 gap-y-1 rounded-xl bg-muted/45 px-3.5 py-2 text-xs text-muted-foreground'>
          <Info className='size-3.5 shrink-0 text-primary' aria-hidden />
          {brand === 'anthropic' ? (
            <>
              <span>
                全局默认策略，作用于选择「继承全局」的 Anthropic
                分组池；池级独立策略优先。
              </span>
              <Link
                to='/pools'
                className='ml-auto inline-flex items-center gap-0.5 font-medium text-primary underline-offset-4 hover:underline'
              >
                分组池策略
                <ArrowUpRight className='size-3.5' aria-hidden />
              </Link>
            </>
          ) : (
            <span>作用于 Google 请求的全局系统提示词策略。</span>
          )}
        </div>

        <QueryGate
          loading={routing.isLoading}
          error={routing.error}
          skeleton={<SettingsSkeleton />}
        >
          <div
            role='tabpanel'
            id='system-brand-panel-anthropic'
            aria-labelledby='system-brand-tab-anthropic'
            hidden={brand !== 'anthropic'}
            className={
              brand === 'anthropic'
                ? 'animate-prompt-pane-in space-y-5'
                : 'hidden'
            }
          >
            <SystemPromptWorkspace
              key={discardKey}
              compat={
                (draft.compatibility as Record<string, unknown> | undefined) ||
                {}
              }
              server={
                routing.data?.compatibility as
                  Record<string, unknown> | undefined
              }
              onChange={(next) =>
                setDraft((prev) => ({ ...prev, compatibility: next }))
              }
              onProblemsChange={setPersonaProblems}
            />
            <AnthropicBrandSanitizerPanel
              config={anthropicBrandConfig}
              catalog={anthropicBrandCatalog}
              onChange={updateAnthropicBrandConfig}
            />
          </div>
          <div
            role='tabpanel'
            id='system-brand-panel-google'
            aria-labelledby='system-brand-tab-google'
            hidden={brand !== 'google'}
            className={brand === 'google' ? 'animate-prompt-pane-in' : 'hidden'}
          >
            <CragGeminiPanel
              compat={
                (draft.compatibility as Record<string, unknown> | undefined) ||
                {}
              }
              onChange={(next) =>
                setDraft((prev) => ({ ...prev, compatibility: next }))
              }
              wafConfig={wafConfig}
              wafCatalog={wafCatalog}
              onWafConfigChange={updateWafConfig}
            />
          </div>
        </QueryGate>
      </div>
      {dirty ? (
        <SaveBar
          blockedReason={blocked ? problems[0] : undefined}
          saving={save.isPending}
          onSave={() => save.mutate()}
          onDiscard={discard}
        />
      ) : null}
    </PageHeader>
  )
}
