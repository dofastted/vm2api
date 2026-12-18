import { Suspense, lazy, useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  JevEndpointKey,
  JevInterceptConfig,
  JevPrescreenConfig,
  PolicyQuestion,
} from '@/types/panel-routing'
import { ChevronDown, Plus, RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { cn } from '@/lib/utils'
import { useServerDraft } from '@/hooks/use-server-draft'
import { Button } from '@/components/ui/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import { SaveBar } from '@/features/settings/save-bar'
import {
  FieldLine,
  Group,
  MoreDotsIcon,
  ToggleItem,
  ToggleList,
  Trash2Icon,
} from './blocks'
import { COARSE_TARGET_CLASS, jevKeyStatusTone } from './model'
import { jevInterceptQueryOptions, refusalGuardsQueryOptions } from './queries'
import { QuestionBank } from './question-bank'
import { formatDurationMinutes } from './upstream-400'

const LazyEndpointOverflowMenu = lazy(() => import('./endpoint-overflow-menu'))

function EndpointOverflowButton({
  ariaLabel,
  canResume,
  resuming,
  busy,
  onResume,
  onQuota,
}: {
  ariaLabel: string
  canResume: boolean
  resuming: boolean
  busy: boolean
  onResume: () => void
  onQuota: () => void
}) {
  const [activated, setActivated] = useState(false)
  const triggerBtn = (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type='button'
          variant='outline'
          size='icon'
          aria-label={ariaLabel}
          aria-haspopup='menu'
          aria-expanded={false}
          onClick={() => setActivated(true)}
        >
          <MoreDotsIcon />
        </Button>
      </TooltipTrigger>
      <TooltipContent>更多连接与额度操作</TooltipContent>
    </Tooltip>
  )
  if (!activated) return triggerBtn
  return (
    <Suspense fallback={triggerBtn}>
      <LazyEndpointOverflowMenu
        ariaLabel={ariaLabel}
        canResume={canResume}
        resuming={resuming}
        busy={busy}
        onResume={onResume}
        onQuota={onQuota}
        moreIcon={<MoreDotsIcon />}
      />
    </Suspense>
  )
}

const KEY_MAX = 999
const EXAMPLES = [
  { id: 'typesafe', label: 'TypeSafe', base_url: 'https://api.typesafe.ai' },
  { id: 'laya', label: 'Laya', base_url: 'http://127.0.0.1:8000' },
  { id: 'modernbert', label: 'ModernBERT', base_url: 'http://127.0.0.1:8000' },
] as const

/** Fields this stage owns. Hard-regex fields on the same config stay untouched. */
const OWNED = [
  'enabled',
  'provider',
  'base_url',
  'model',
  'timeout_ms',
  'safety_instruction',
  'safety_threshold',
  'block_if_below',
  'fail_open',
  'dedup_sec',
  'typesafe_long_context',
  'max_state_chars',
  'prescreen',
] as const

const PRESCREEN_TONE = {
  on: { key: 'on', text: '开启', cls: 'ok' },
  off: { key: 'off', text: '关闭', cls: 'off' },
} as const

const DEFAULT_PRESCREEN: JevPrescreenConfig = {
  enabled: false,
  base_url: '',
  model: '',
  system_prompt: '',
  timeout_ms: 5000,
  api_key_set: false,
}

function prescreenOf(data: JevInterceptConfig): JevPrescreenConfig {
  return {
    ...DEFAULT_PRESCREEN,
    ...data.prescreen,
  }
}

type EndpointForm = {
  uid: string
  base_url: string
  from_base_url: string
  keys: string[]
  expanded: boolean
  clearSaved: boolean
}

type ProbeRow = {
  masked_key: string
  key_fingerprint: string
  available: boolean
  baseline_ok: boolean | null
  http_status: number | null
  safe_score: number | null
  unsafe_score: number | null
  message: string
}

type QuotaRow = {
  masked_key: string
  key_fingerprint: string
  status: string
  remaining: number | null
  unit: string | null
  message: string
}

type CheckState = { ok: boolean; text: string }

function ownedOf(data: JevInterceptConfig) {
  return JSON.stringify([
    ...OWNED.map((key) => data[key] ?? null),
    data.question_bank || [],
  ])
}

function asDraft(data: JevInterceptConfig) {
  return data
}

function ownedDiffers(a: JevInterceptConfig, b: JevInterceptConfig) {
  return ownedOf(a) !== ownedOf(b)
}

function decisionKey(base: string) {
  const text = base.trim().replace(/\/+$/, '')
  if (!text) return ''
  if (/\/(systemone|decide)$/i.test(text)) return text.toLowerCase()
  if (/\/v1$/i.test(text)) return `${text}/systemone`.toLowerCase()
  return `${text}/v1/systemone`.toLowerCase()
}

function isTypeSafe(base: string) {
  try {
    const url = new URL(decisionKey(base))
    return (
      ['https://api.typesafe.ai', 'https://api.us.typesafe.ai'].includes(
        url.origin
      ) &&
      url.pathname === '/v1/systemone' &&
      !url.username &&
      !url.password &&
      !url.search &&
      !url.hash
    )
  } catch {
    return false
  }
}

function supportsLongContext(form: EndpointForm) {
  return (
    isTypeSafe(form.base_url) &&
    form.keys.every((line) => {
      const target = line.trim().split(/\s+/, 1)[0]
      return !/^https?:\/\//i.test(target) || isTypeSafe(target)
    })
  )
}

function providerFor(
  base: string,
  model: string,
  previous: JevInterceptConfig['provider']
): JevInterceptConfig['provider'] {
  if (isTypeSafe(base)) return 'jev'
  if (model.trim() === 'english') return 'modernbert'
  if (
    !model.trim() &&
    /^https?:\/\/(127\.0\.0\.1|localhost)(:|\/|$)/i.test(base.trim())
  )
    return 'laya'
  return previous || 'jev'
}

function savedBases(data: JevInterceptConfig) {
  const rows = (data.endpoints || []).filter((endpoint) => endpoint.base_url)
  if (rows.length) return rows.map((endpoint) => endpoint.base_url)
  return [data.base_url || '']
}

function formsFrom(data: JevInterceptConfig): EndpointForm[] {
  return savedBases(data).map((base, index) => ({
    uid: `saved:${index}:${base}`,
    base_url: base,
    from_base_url: base,
    keys: [''],
    expanded: false,
    clearSaved: false,
  }))
}

function endpointsDirty(
  forms: EndpointForm[] | null,
  data: JevInterceptConfig
) {
  if (!forms) return false
  const current = forms.map((form) => form.base_url.trim())
  if (savedBases(data).join('\n') !== current.join('\n')) return true
  return forms.some(
    (form) => form.clearSaved || form.keys.some((key) => key.trim())
  )
}

function blankForm(base = ''): EndpointForm {
  return {
    uid: `custom:${randomUUID()}`,
    base_url: base,
    from_base_url: '',
    keys: [''],
    expanded: true,
    clearSaved: false,
  }
}

function scoreOf(value: number | null) {
  return value == null ? '—' : value.toFixed(2)
}

function probeStatus(row: ProbeRow) {
  if (row.http_status === 401 || row.http_status === 403) return 'auth_error'
  if (row.http_status === 402) return 'insufficient_balance'
  if (row.http_status === 429 || row.http_status === 529) return 'rate_limited'
  if (row.baseline_ok === false || !row.available) return 'request_error'
  return 'normal'
}

/** Decision model: connection, scoring and the question bank, saved together. */
export function ModelSettings({
  onDirtyChange,
  defaultPrescreenOpen = false,
}: {
  onDirtyChange: (dirty: boolean) => void
  defaultPrescreenOpen?: boolean
}) {
  const qc = useQueryClient()
  const q = useQuery(jevInterceptQueryOptions())
  const guards = useQuery(refusalGuardsQueryOptions())
  // 只同步本块字段：别的块保存会改写同一份缓存，本块有未保存改动时保留草稿。
  const [draftState, setDraft] = useServerDraft(q.data, asDraft, ownedDiffers)
  const draft = draftState ?? q.data ?? null
  const [forms, setForms] = useState<EndpointForm[] | null>(() =>
    q.data ? formsFrom(q.data) : null
  )
  const filled = forms?.filter((form) => form.base_url.trim()) ?? []
  const onlyTypeSafe = filled.length > 0 && filled.every(supportsLongContext)
  const longContext = onlyTypeSafe && draft?.typesafe_long_context === true
  // Removing the last eligible address also opts out. Show what will be saved.
  const clampToStandard = !longContext && draft?.typesafe_long_context === true
  const timeoutMs = clampToStandard
    ? Math.min(draft.timeout_ms, 8000)
    : draft?.timeout_ms
  const stateChars = clampToStandard
    ? Math.min(draft.max_state_chars, 64000)
    : (draft?.max_state_chars ?? 16000)
  const [prescreenOpen, setPrescreenOpen] = useState(defaultPrescreenOpen)
  const [prescreenApiKey, setPrescreenApiKey] = useState('')
  const [clearPrescreenApiKey, setClearPrescreenApiKey] = useState(false)
  const [numDrafts, setNumDrafts] = useState<
    Record<string, string | undefined>
  >({})
  const [pendingAction, setPendingAction] = useState<{
    title: string
    desc: string
    confirmText: string
    run: () => void
  } | null>(null)
  const [synced, setSynced] = useState(() =>
    q.data ? savedBases(q.data).join('\n') : ''
  )
  const [listed, setListed] = useState<string[]>([])
  const [live, setLive] = useState<Record<string, string>>({})
  const [checks, setChecks] = useState<Record<string, CheckState>>({})
  const [pending, setPending] = useState<
    Record<string, 'probe' | 'quota' | ''>
  >({})

  const savedSig = (q.data ? savedBases(q.data) : []).join('\n')
  const prescreenDirty = Boolean(prescreenApiKey.trim() || clearPrescreenApiKey)
  const dirty =
    !!draft &&
    !!q.data &&
    (ownedOf(draft) !== ownedOf(q.data) ||
      endpointsDirty(forms, q.data) ||
      prescreenDirty)

  useEffect(() => {
    if (!q.data || dirty) return
    if (forms && synced === savedSig) return
    setForms(formsFrom(q.data))
    setSynced(savedSig)
  }, [q.data, dirty, forms, savedSig, synced])

  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange])

  const load = (data: JevInterceptConfig) => {
    setDraft(data)
    setForms(formsFrom(data))
    setPrescreenApiKey('')
    setClearPrescreenApiKey(false)
    setSynced(savedBases(data).join('\n'))
    setLive({})
    setChecks({})
  }

  const patchForm = (uid: string, patch: Partial<EndpointForm>) =>
    setForms(
      (prev) =>
        prev?.map((form) =>
          form.uid === uid ? { ...form, ...patch } : form
        ) || prev
    )

  const save = useMutation({
    mutationFn: () => {
      if (!draft || !forms) throw new Error('没有可保存的配置')
      const body: Record<string, unknown> = {
        enabled: draft.enabled,
        model: draft.model,
        typesafe_long_context: longContext,
        timeout_ms: Number(timeoutMs),
        safety_instruction: draft.safety_instruction || '',
        safety_threshold: Number(draft.safety_threshold ?? 0.5),
        block_if_below: draft.block_if_below !== false,
        fail_open: draft.fail_open !== false,
        dedup_sec: Number(draft.dedup_sec ?? 60),
        max_state_chars: Number(stateChars),
        questions: draft.question_bank || [],
      }
      const prescreen = prescreenOf(draft)
      const prescreenPayload: Record<string, unknown> = {
        enabled: Boolean(prescreen.enabled),
        base_url: prescreen.base_url.trim(),
        model: prescreen.model.trim(),
        system_prompt: prescreen.system_prompt,
        timeout_ms: Number(prescreen.timeout_ms || 5000),
      }
      const typedPrescreenKey = prescreenApiKey.trim()
      if (clearPrescreenApiKey) {
        prescreenPayload.clear_api_key = true
        if (typedPrescreenKey) prescreenPayload.api_key = typedPrescreenKey
      } else if (typedPrescreenKey) {
        prescreenPayload.api_key = typedPrescreenKey
      }
      body.prescreen = prescreenPayload
      if (!filled.length) {
        body.base_url = ''
        body.api_keys = []
        body.provider = 'jev'
      } else {
        body.base_url = filled[0].base_url.trim()
        body.provider = providerFor(
          filled[0].base_url,
          draft.model,
          draft.provider || 'jev'
        )
        body.endpoints = filled.map((form) => {
          const typed = form.keys.map((key) => key.trim()).filter(Boolean)
          const row: Record<string, unknown> = {
            base_url: form.base_url.trim(),
          }
          if (form.from_base_url) row.from_base_url = form.from_base_url
          if (form.clearSaved) {
            row.api_keys = typed
            row.append = false
          } else if (typed.length) {
            row.api_keys = typed
            row.append = true
          }
          return row
        })
      }
      return api<JevInterceptConfig>('/api/panel/jev-intercept', {
        method: 'PUT',
        body: JSON.stringify(body),
      })
    },
    onSuccess: (data) => {
      toast.success('已保存决策模型关')
      load(data)
      qc.setQueryData(jevInterceptQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const runCheck = async (form: EndpointForm, kind: 'probe' | 'quota') => {
    if (!draft) return
    const base = form.base_url.trim()
    if (!base) {
      toast.error('先填模型地址')
      return
    }
    setPending((prev) => ({ ...prev, [form.uid]: kind }))
    try {
      const typed = form.keys.map((key) => key.trim()).filter(Boolean)
      const path =
        kind === 'probe'
          ? '/api/panel/jev-intercept/probe'
          : '/api/panel/jev-intercept/quota'
      const data = await api<{
        results: Array<ProbeRow | QuotaRow>
        omitted: number
      }>(path, {
        method: 'POST',
        body: JSON.stringify({
          base_url: base,
          api_keys: typed,
          model: draft.model,
          ...(kind === 'probe' && {
            typesafe_long_context: longContext,
          }),
          timeout_ms: Number(timeoutMs) || 4000,
        }),
      })
      const results = data.results || []
      const omitted = data.omitted ? `\n还有 ${data.omitted} 把这次没测。` : ''
      if (kind === 'probe') {
        const rows = results as ProbeRow[]
        setLive((prev) => {
          const next = { ...prev }
          for (const row of rows) {
            if (row.key_fingerprint)
              next[row.key_fingerprint] = probeStatus(row)
          }
          return next
        })
        const ok =
          rows.length > 0 && rows.every((row) => row.baseline_ok === true)
        setChecks((prev) => ({
          ...prev,
          [form.uid]: {
            ok,
            text:
              rows
                .map((row) => {
                  const name = row.masked_key || '无 Key'
                  const scores =
                    row.safe_score == null && row.unsafe_score == null
                      ? ''
                      : `（安全 ${scoreOf(row.safe_score)}，违规 ${scoreOf(row.unsafe_score)}）`
                  return `${name}：${row.message}${scores}`
                })
                .join('\n') + omitted,
          },
        }))
      } else {
        const rows = results as QuotaRow[]
        setLive((prev) => {
          const next = { ...prev }
          for (const row of rows) {
            if (
              row.key_fingerprint &&
              (row.status === 'auth_error' ||
                row.status === 'insufficient_balance')
            )
              next[row.key_fingerprint] = row.status
          }
          return next
        })
        const ok =
          rows.length > 0 && rows.every((row) => row.status === 'normal')
        setChecks((prev) => ({
          ...prev,
          [form.uid]: {
            ok,
            text:
              rows
                .map((row) => {
                  const name = row.masked_key || '无 Key'
                  const money =
                    row.remaining == null
                      ? row.message
                      : `剩余 ${row.remaining}${row.unit ? ` ${row.unit}` : ''}`
                  return `${name}：${money}`
                })
                .join('\n') + omitted,
          },
        }))
      }
      void qc.invalidateQueries({ queryKey: ['panel', 'jev-usage'] })
      if (kind === 'probe')
        void qc.invalidateQueries({
          queryKey: jevInterceptQueryOptions().queryKey,
        })
    } catch (error) {
      const message = error instanceof Error ? error.message : '测试失败'
      setChecks((prev) => ({
        ...prev,
        [form.uid]: { ok: false, text: message },
      }))
      toast.error(message)
    } finally {
      setPending((prev) => ({ ...prev, [form.uid]: '' }))
    }
  }

  const fetchModels = useMutation({
    mutationFn: () => {
      const base = forms?.[0]?.base_url.trim() || ''
      if (!base) throw new Error('先填模型地址')
      const typed =
        forms?.[0]?.keys.map((key) => key.trim()).find(Boolean) || ''
      return api<{ models: string[] }>('/api/panel/jev-intercept/models', {
        method: 'POST',
        body: JSON.stringify({
          base_url: base,
          api_key: typed,
          timeout_ms: Number(draft?.timeout_ms) || 4000,
        }),
      })
    },
    onSuccess: (data) => {
      const ids = data.models || []
      setListed(ids)
      setDraft((prev) => {
        if (!prev || prev.model.trim()) return prev
        const pick = (ids.includes('jev-latest') ? 'jev-latest' : ids[0]) || ''
        return pick ? { ...prev, model: pick } : prev
      })
      toast.success(
        ids.length ? `拉到 ${ids.length} 个模型` : '上游没有返回模型'
      )
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const resumeKeys = useMutation({
    mutationFn: (fingerprint?: string) =>
      api<{ resumed: string[]; keys: JevEndpointKey[] }>(
        '/api/panel/jev-intercept/resume',
        {
          method: 'POST',
          body: JSON.stringify(
            fingerprint ? { key_fingerprint: fingerprint } : {}
          ),
        }
      ),
    onSuccess: (data, fingerprint) => {
      setLive((prev) => {
        if (!fingerprint) return {}
        const next = { ...prev }
        delete next[fingerprint]
        return next
      })
      toast.success(
        data.resumed.length
          ? `已恢复 ${data.resumed.length} 把审核密钥`
          : '当前没有暂停中的审核密钥'
      )
      void qc.invalidateQueries({
        queryKey: jevInterceptQueryOptions().queryKey,
      })
      void qc.invalidateQueries({ queryKey: ['panel', 'jev-usage'] })
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const addExample = (base: string) => {
    setForms((prev) => {
      if (!prev) return prev
      const key = decisionKey(base)
      if (key && prev.some((form) => decisionKey(form.base_url) === key)) {
        toast.message('这个地址已经在列表里')
        return prev
      }
      if (
        prev.length === 1 &&
        !prev[0].base_url.trim() &&
        !prev[0].from_base_url
      )
        return [{ ...prev[0], base_url: base }]
      return [...prev, blankForm(base)]
    })
  }

  if (q.error) {
    return (
      <p className='p-4 text-sm text-destructive' role='alert'>
        {(q.error as Error).message}
      </p>
    )
  }
  if (!draft || !forms)
    return (
      <div className='h-40 animate-pulse bg-muted/40 motion-reduce:animate-none' />
    )

  const restoreScore = () => {
    const defaults = draft.defaults
    setDraft({
      ...draft,
      safety_instruction: '',
      safety_threshold: defaults?.safety_threshold ?? 0.5,
      block_if_below: defaults?.block_if_below !== false,
      fail_open: defaults?.fail_open !== false,
      dedup_sec: defaults?.dedup_sec ?? 60,
      max_state_chars: defaults?.max_state_chars ?? 16000,
    })
  }
  const questions = draft.question_bank || []
  const setQuestions = (rows: PolicyQuestion[]) =>
    setDraft({ ...draft, question_bank: rows })
  const enabledQuestions = questions.filter((row) => row.enabled).length
  const prescreen = prescreenOf(draft)
  const setPrescreen = (patch: Partial<JevPrescreenConfig>) =>
    setDraft({
      ...draft,
      prescreen: { ...prescreenOf(draft), ...patch },
    })
  const savedPrescreenPrompt = q.data?.prescreen?.system_prompt ?? ''
  const defaultPrescreenPrompt =
    q.data?.defaults?.prescreen?.system_prompt ?? ''
  const models = onlyTypeSafe
    ? [...new Set(['jev-latest', 'jev-1.16.0', ...listed])]
    : listed
  const modelPlaceholder = isTypeSafe(forms[0]?.base_url || '')
    ? 'jev-latest'
    : '留空则由上游路由'
  const sessionBlockLabel = formatDurationMinutes(
    guards.data?.risk_audit?.session_block_minutes
  )

  return (
    <div className='space-y-8 p-4'>
      <Group
        title='何时拦截'
        hint='前三关都没拦的正文才会送到这里。没配地址时这一关跳过。'
      >
        <ToggleList>
          <ToggleItem
            label='决策模型'
            desc={`内置 4 题（含蒸馏），支持自定义至 24 题。非色情/蒸馏单题在阈值下 0.08 容差带内放行；命中色情或低于置信线 0.25 升级阶梯封禁，仅命中蒸馏只封会话 ${sessionBlockLabel}。`}
          >
            <Switch
              checked={draft.enabled}
              onCheckedChange={(v) => setDraft({ ...draft, enabled: v })}
            />
          </ToggleItem>
          <ToggleItem
            label='失败放行'
            desc='模型暂时不可用时允许出站。已确认超限、长上下文材料不完整或长上下文接口返回 400 时仍会拦截本次请求，不计违规。'
          >
            <Switch
              checked={draft.fail_open !== false}
              onCheckedChange={(v) => setDraft({ ...draft, fail_open: v })}
            />
          </ToggleItem>
          <ToggleItem label='低于阈值拦截' desc='关掉则高于阈值才拦'>
            <Switch
              checked={draft.block_if_below !== false}
              onCheckedChange={(v) => setDraft({ ...draft, block_if_below: v })}
            />
          </ToggleItem>
        </ToggleList>
      </Group>

      <Collapsible
        open={prescreenOpen}
        onOpenChange={setPrescreenOpen}
        className='overflow-hidden rounded-xl border'
      >
        <CollapsibleTrigger className='flex w-full cursor-pointer items-center justify-between gap-3 px-4 py-2.5 text-left transition-colors duration-200 hover:bg-muted/40 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'>
          <span className='flex min-w-0 items-center gap-2'>
            <span className='shrink-0 text-sm font-medium'>前置小模型预筛</span>
            <StatusMark
              tone={prescreen.enabled ? PRESCREEN_TONE.on : PRESCREEN_TONE.off}
            />
            {prescreen.enabled && prescreen.model.trim() ? (
              <span className='hidden truncate font-mono text-xs text-muted-foreground sm:inline'>
                {prescreen.model.trim()}
              </span>
            ) : null}
          </span>
          <span className='flex shrink-0 items-center gap-1.5 text-xs text-muted-foreground'>
            <span>高级配置</span>
            <ChevronDown
              className={cn(
                'size-4 transition-transform duration-200',
                prescreenOpen && 'rotate-180'
              )}
              aria-hidden='true'
            />
          </span>
        </CollapsibleTrigger>
        <CollapsibleContent className='space-y-3 border-t p-4'>
          <p className='text-xs leading-5 text-muted-foreground'>
            开启后走独立自定义模型推理（OpenAI /v1/chat/completions），与下方原
            JEV
            分类器互斥；异常时固定放行，系统提示词可自定义，拦截阈值沿用下方「打分」中的
            safety_threshold。
          </p>
          <div className='flex flex-wrap items-center justify-between gap-4'>
            <div className='min-w-32 flex-1'>
              <Label htmlFor='jev-prescreen-enabled' className='font-normal'>
                启用前置小模型预筛
              </Label>
              <p
                id='jev-prescreen-enabled-desc'
                className='text-xs leading-5 text-muted-foreground'
              >
                开启后仅调用自定义 OpenAI /v1/chat/completions
                模型预筛，不再请求下方原 JEV 分类器；模型异常时固定放行。
              </p>
            </div>
            <Switch
              id='jev-prescreen-enabled'
              aria-describedby='jev-prescreen-enabled-desc'
              checked={Boolean(prescreen.enabled)}
              onCheckedChange={(v) => setPrescreen({ enabled: v })}
            />
          </div>
          <FieldLine label='接口地址' htmlFor='jev-prescreen-base-url'>
            <Input
              id='jev-prescreen-base-url'
              className='font-mono'
              value={prescreen.base_url}
              placeholder='https://api.example.com'
              onChange={(e) => setPrescreen({ base_url: e.target.value })}
            />
          </FieldLine>
          <FieldLine label='API Key' htmlFor='jev-prescreen-api-key'>
            <div className='space-y-1.5'>
              <div className='flex flex-wrap items-center gap-2'>
                <Input
                  id='jev-prescreen-api-key'
                  type='password'
                  className='min-w-48 flex-1 font-mono'
                  value={prescreenApiKey}
                  placeholder={
                    prescreen.api_key_set && !clearPrescreenApiKey
                      ? '已配置（留空保持不变）'
                      : 'sk-...'
                  }
                  onChange={(e) => {
                    setPrescreenApiKey(e.target.value)
                    if (e.target.value.trim() && clearPrescreenApiKey) {
                      setClearPrescreenApiKey(false)
                    }
                  }}
                />
                {prescreen.api_key_set && !clearPrescreenApiKey ? (
                  <Button
                    type='button'
                    variant='outline'
                    size='sm'
                    className='cursor-pointer'
                    onClick={() => {
                      setPrescreenApiKey('')
                      setClearPrescreenApiKey(true)
                    }}
                  >
                    清除 Key
                  </Button>
                ) : null}
                {clearPrescreenApiKey ? (
                  <Button
                    type='button'
                    variant='ghost'
                    size='sm'
                    className='cursor-pointer'
                    onClick={() => setClearPrescreenApiKey(false)}
                  >
                    撤销清除
                  </Button>
                ) : null}
              </div>
              <p className='text-xs text-muted-foreground'>
                {clearPrescreenApiKey
                  ? '将在保存时清除已存 Key。'
                  : prescreen.api_key_set
                    ? '已配置 Key；留空保存不会覆盖原 Key。'
                    : '未配置 Key（若接口无需鉴权可留空）。'}
              </p>
            </div>
          </FieldLine>
          <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_9rem]'>
            <FieldLine label='模型' htmlFor='jev-prescreen-model'>
              <Input
                id='jev-prescreen-model'
                className='font-mono'
                value={prescreen.model}
                placeholder='gpt-4o-mini'
                onChange={(e) => setPrescreen({ model: e.target.value })}
              />
            </FieldLine>
            <div className='space-y-1.5'>
              <Label htmlFor='jev-prescreen-timeout'>超时 ms</Label>
              <Input
                id='jev-prescreen-timeout'
                type='number'
                min={200}
                max={30000}
                className='tabular-nums'
                value={
                  numDrafts.prescreenTimeout ??
                  String(prescreen.timeout_ms ?? 5000)
                }
                onChange={(e) => {
                  const raw = e.target.value
                  setNumDrafts((prev) => ({ ...prev, prescreenTimeout: raw }))
                  if (!raw.trim()) return
                  const value = Number(raw)
                  if (Number.isFinite(value))
                    setPrescreen({ timeout_ms: value })
                }}
                onBlur={() => {
                  const raw = (numDrafts.prescreenTimeout ?? '').trim()
                  if (raw) {
                    const value = Number(raw)
                    if (Number.isFinite(value)) {
                      setPrescreen({
                        timeout_ms: Math.min(
                          30000,
                          Math.max(200, Math.round(value))
                        ),
                      })
                    }
                  }
                  setNumDrafts((prev) => ({
                    ...prev,
                    prescreenTimeout: undefined,
                  }))
                }}
              />
            </div>
          </div>
          <div className='space-y-1.5'>
            <div className='flex items-center justify-between gap-2'>
              <Label htmlFor='jev-prescreen-system-prompt'>
                系统提示词 (System Prompt)
              </Label>
              <div className='flex items-center gap-3'>
                {prescreen.system_prompt !== savedPrescreenPrompt ? (
                  <button
                    type='button'
                    className='cursor-pointer text-xs text-muted-foreground underline-offset-4 transition-colors duration-200 hover:text-foreground hover:underline'
                    onClick={() =>
                      setPrescreen({ system_prompt: savedPrescreenPrompt })
                    }
                  >
                    还原
                  </button>
                ) : null}
                {defaultPrescreenPrompt &&
                prescreen.system_prompt !== defaultPrescreenPrompt ? (
                  <Button
                    type='button'
                    variant='destructive-outline'
                    size='sm'
                    className='h-7 cursor-pointer px-2 text-xs'
                    onClick={() =>
                      setPendingAction({
                        title: '恢复默认预筛系统提示词？',
                        desc: '将用内置默认提示词覆盖当前预筛提示词编辑内容（保存后生效）。',
                        confirmText: '恢复默认提示词',
                        run: () =>
                          setPrescreen({
                            system_prompt: defaultPrescreenPrompt,
                          }),
                      })
                    }
                  >
                    <RotateCcw aria-hidden='true' />
                    恢复默认提示词
                  </Button>
                ) : null}
              </div>
            </div>
            <Textarea
              id='jev-prescreen-system-prompt'
              rows={5}
              className='font-mono text-xs'
              value={prescreen.system_prompt}
              placeholder='留空保存将恢复默认预筛提示词'
              onChange={(e) => setPrescreen({ system_prompt: e.target.value })}
            />
          </div>
        </CollapsibleContent>
      </Collapsible>

      <Group
        title='连接'
        hint='按地址管理，默认示例为 TypeSafe。同一地址下填写的 Key 会追加，勾选清除才替换；判断基准使用已保存的题库和阈值。'
      >
        <div className='space-y-4'>
          {forms.map((form, index) => {
            const saved = (q.data?.endpoints || []).find(
              (endpoint) => endpoint.base_url === form.from_base_url
            )?.keys
            const savedKeys = saved || []
            const shownSaved = form.expanded ? savedKeys : savedKeys.slice(0, 1)
            const hidden = form.expanded ? [] : savedKeys.slice(1)
            const hiddenSummary = hidden
              .map(
                (row) =>
                  jevKeyStatusTone(live[row.key_fingerprint] || row.status, row)
                    .text
              )
              .join('、')
            const adding = savedKeys.length > 0
            const extra = adding ? form.keys : form.keys.slice(1)
            const check = checks[form.uid]
            return (
              <div key={form.uid} className='space-y-3 rounded-xl border p-4'>
                <FieldLine label='地址' htmlFor={`jev-base-${form.uid}`}>
                  <div className='flex flex-wrap gap-2'>
                    <Input
                      id={`jev-base-${form.uid}`}
                      className='min-w-48 flex-1 font-mono'
                      value={form.base_url}
                      placeholder='https://api.typesafe.ai'
                      onChange={(e) =>
                        patchForm(form.uid, { base_url: e.target.value })
                      }
                    />
                    {index === 0 ? (
                      <Button
                        type='button'
                        variant='outline'
                        className='shrink-0 cursor-pointer'
                        onClick={() =>
                          patchForm(form.uid, {
                            base_url: 'https://api.typesafe.ai',
                          })
                        }
                      >
                        默认
                      </Button>
                    ) : null}
                    {forms.length > 1 ? (
                      <Button
                        type='button'
                        variant='destructive-outline'
                        className='shrink-0 cursor-pointer'
                        aria-label={`移除地址 ${form.base_url || index + 1}`}
                        onClick={() =>
                          setPendingAction({
                            title: `移除地址 ${form.base_url || `#${index + 1}`}？`,
                            desc: '确认从连接列表草稿移除该地址及对应密钥输入（保存后生效）。',
                            confirmText: '移除地址',
                            run: () =>
                              setForms((prev) =>
                                prev
                                  ? prev.filter((item) => item.uid !== form.uid)
                                  : prev
                              ),
                          })
                        }
                      >
                        <Trash2Icon />
                        移除地址
                      </Button>
                    ) : null}
                  </div>
                </FieldLine>
                <FieldLine label='Key' htmlFor={`jev-key-${form.uid}`}>
                  <div className='space-y-2'>
                    <div className='flex flex-wrap gap-2'>
                      {adding ? (
                        <SavedKey
                          row={shownSaved[0]}
                          live={live}
                          placeholder='还没有 Key'
                          resuming={resumeKeys.isPending}
                          onResume={(fp) => resumeKeys.mutate(fp)}
                        />
                      ) : (
                        <Input
                          id={`jev-key-${form.uid}`}
                          type='password'
                          autoComplete='off'
                          className='min-w-40 flex-1'
                          value={form.keys[0] || ''}
                          placeholder='本地服务可留空'
                          onChange={(e) =>
                            patchForm(form.uid, {
                              keys: form.keys.map((key, i) =>
                                i === 0 ? e.target.value : key
                              ),
                              clearSaved: e.target.value
                                ? false
                                : form.clearSaved,
                            })
                          }
                        />
                      )}
                      <Button
                        type='button'
                        variant='outline'
                        className='cursor-pointer'
                        aria-expanded={form.expanded}
                        onClick={() =>
                          patchForm(form.uid, { expanded: !form.expanded })
                        }
                      >
                        {form.expanded ? '收起' : '展开更多'}
                      </Button>
                      <Button
                        type='button'
                        variant='outline'
                        className='cursor-pointer'
                        loading={pending[form.uid] === 'probe'}
                        disabled={!!pending[form.uid]}
                        onClick={() => void runCheck(form, 'probe')}
                      >
                        一键测试
                      </Button>
                      <EndpointOverflowButton
                        ariaLabel={`更多 ${form.base_url || `地址 ${index + 1}`} 操作`}
                        canResume={savedKeys.length > 0}
                        resuming={resumeKeys.isPending}
                        busy={!!pending[form.uid]}
                        onResume={() => resumeKeys.mutate(undefined)}
                        onQuota={() => void runCheck(form, 'quota')}
                      />
                    </div>
                    {shownSaved.length ? (
                      <KeyList
                        rows={shownSaved}
                        live={live}
                        resuming={resumeKeys.isPending}
                        onResume={(fp) => resumeKeys.mutate(fp)}
                      />
                    ) : null}
                    {form.expanded ? (
                      <div className='space-y-2 border-t pt-2'>
                        {extra.map((value, keyIndex) => {
                          const realIndex = adding ? keyIndex : keyIndex + 1
                          return (
                            <div key={realIndex} className='flex gap-2'>
                              <Input
                                type='password'
                                autoComplete='off'
                                aria-label={`追加 Key ${realIndex + 1}`}
                                value={value}
                                placeholder='再添加一把'
                                onChange={(e) =>
                                  patchForm(form.uid, {
                                    keys: form.keys.map((key, i) =>
                                      i === realIndex ? e.target.value : key
                                    ),
                                  })
                                }
                              />
                              <Button
                                type='button'
                                variant='destructive-outline'
                                size='sm'
                                className='cursor-pointer'
                                aria-label={`删除追加 Key ${realIndex + 1}`}
                                onClick={() =>
                                  setPendingAction({
                                    title: `删除第 ${realIndex + 1} 把追加 Key？`,
                                    desc: '确认移除这把尚未保存的追加密钥。',
                                    confirmText: '删除密钥',
                                    run: () =>
                                      patchForm(form.uid, {
                                        keys: form.keys.filter(
                                          (_, i) => i !== realIndex
                                        ),
                                      }),
                                  })
                                }
                              >
                                <Trash2Icon />
                                删除密钥
                              </Button>
                            </div>
                          )
                        })}
                        <div className='flex flex-wrap items-center justify-between gap-2'>
                          <Button
                            type='button'
                            variant='outline'
                            size='sm'
                            className='cursor-pointer'
                            disabled={form.keys.length >= KEY_MAX}
                            onClick={() =>
                              patchForm(form.uid, { keys: [...form.keys, ''] })
                            }
                          >
                            <Plus aria-hidden='true' />
                            再加一把
                          </Button>
                          {savedKeys.length ? (
                            <ToggleItem
                              label='清除已存 Key'
                              desc='保存后换成这次填写的；没填就是删掉'
                            >
                              <Switch
                                checked={form.clearSaved}
                                onCheckedChange={(v) =>
                                  patchForm(form.uid, { clearSaved: v })
                                }
                              />
                            </ToggleItem>
                          ) : null}
                        </div>
                      </div>
                    ) : null}
                    {check ? (
                      <p
                        className={cn(
                          'text-xs whitespace-pre-wrap',
                          check.ok ? 'text-foreground' : 'text-destructive'
                        )}
                        role={check.ok ? undefined : 'alert'}
                      >
                        {check.text}
                      </p>
                    ) : (
                      <p className='text-xs text-muted-foreground'>
                        {savedKeys.length
                          ? `已存 ${savedKeys.length} 把${hiddenSummary ? `，未展开 ${hiddenSummary}` : ''}。展开后可继续添加。`
                          : '还没有 Key。'}
                        一键测试先看模型是否可连，再用一句普通说明和一句入侵请求核对判断基准。官方
                        TypeSafe 没有余额接口，用尽时调用会返回 402。
                      </p>
                    )}
                  </div>
                </FieldLine>
              </div>
            )
          })}
          <div className='flex flex-wrap gap-2'>
            {EXAMPLES.map((example) => (
              <Button
                key={example.id}
                type='button'
                variant='outline'
                size='sm'
                className='cursor-pointer'
                onClick={() => addExample(example.base_url)}
              >
                添加 {example.label}
              </Button>
            ))}
            <Button
              type='button'
              variant='outline'
              size='sm'
              className='cursor-pointer'
              onClick={() =>
                setForms((prev) => (prev ? [...prev, blankForm()] : prev))
              }
            >
              添加自定义地址
            </Button>
          </div>
          <p className='text-xs text-muted-foreground'>
            Laya 和 ModernBERT
            的示例地址相同，已在列表里就不会再加一行。TypeSafe 常用
            jev-latest，ModernBERT 常用 english，Laya 可以留空。
          </p>
        </div>
        <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_9rem]'>
          <FieldLine label='模型' htmlFor='jev-model'>
            <div className='flex gap-2'>
              <Input
                id='jev-model'
                className='font-mono'
                value={draft.model}
                placeholder={modelPlaceholder}
                onChange={(e) => setDraft({ ...draft, model: e.target.value })}
              />
              <Button
                type='button'
                variant='outline'
                className='shrink-0 cursor-pointer'
                loading={fetchModels.isPending}
                disabled={fetchModels.isPending || !forms[0]?.base_url.trim()}
                onClick={() => fetchModels.mutate()}
              >
                获取模型
              </Button>
            </div>
          </FieldLine>
          <div className='space-y-1.5'>
            <Label htmlFor='jev-timeout'>超时 ms</Label>
            <Input
              id='jev-timeout'
              type='number'
              min={200}
              max={longContext ? 30000 : 8000}
              className='tabular-nums'
              value={numDrafts.timeout ?? String(timeoutMs ?? '')}
              onChange={(e) => {
                const raw = e.target.value
                setNumDrafts((prev) => ({ ...prev, timeout: raw }))
                if (!raw.trim()) return
                const value = Number(raw)
                if (Number.isFinite(value))
                  setDraft({ ...draft, timeout_ms: value })
              }}
              onBlur={() => {
                const max = longContext ? 30000 : 8000
                const raw = (numDrafts.timeout ?? '').trim()
                if (raw) {
                  const value = Number(raw)
                  if (Number.isFinite(value)) {
                    setDraft({
                      ...draft,
                      timeout_ms: Math.min(
                        max,
                        Math.max(200, Math.round(value))
                      ),
                    })
                  }
                }
                setNumDrafts((prev) => ({ ...prev, timeout: undefined }))
              }}
            />
          </div>
        </div>
        {models.length ? (
          <div className='flex flex-wrap gap-1.5'>
            {models.map((id) => (
              <button
                key={id}
                type='button'
                aria-pressed={draft.model === id}
                className={cn(
                  'min-h-6 cursor-pointer rounded-md px-2 py-1 font-mono text-xs transition-colors duration-200 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                  COARSE_TARGET_CLASS,
                  draft.model === id
                    ? 'bg-primary text-primary-foreground'
                    : 'bg-muted text-muted-foreground hover:text-foreground'
                )}
                onClick={() => setDraft({ ...draft, model: id })}
              >
                {id}
              </button>
            ))}
          </div>
        ) : null}
        {onlyTypeSafe && (
          <ToggleList>
            <ToggleItem
              label='TypeSafe 长上下文'
              desc='仅限全部地址为 TypeSafe 官方接口。完整请求中的工具返回文本会作为审核证据发送。单题和整次请求各限 262K Token，含审核问题。本地最多 20 万个 UTF-16 代码单元，超时最长 30 秒。'
            >
              <Switch
                aria-label='TypeSafe 长上下文'
                checked={longContext}
                onCheckedChange={(enabled) =>
                  setDraft({
                    ...draft,
                    typesafe_long_context: enabled,
                    max_state_chars: enabled
                      ? draft.max_state_chars
                      : Math.min(draft.max_state_chars, 64000),
                    timeout_ms: enabled
                      ? draft.timeout_ms
                      : Math.min(draft.timeout_ms, 8000),
                  })
                }
              />
            </ToggleItem>
          </ToggleList>
        )}
      </Group>

      <Group
        title='打分'
        hint='高分表示安全。相同正文在去重窗口内不再打模型。阈值越低越不容易误伤。'
        action={
          <Button
            type='button'
            variant='destructive-outline'
            size='sm'
            className='cursor-pointer'
            onClick={() =>
              setPendingAction({
                title: '恢复默认打分与阈值配置？',
                desc: '将重置阈值、去重、送模上限并清空自定义要求（保存后生效）。',
                confirmText: '恢复默认配置',
                run: restoreScore,
              })
            }
          >
            <RotateCcw aria-hidden='true' />
            恢复默认配置
          </Button>
        }
      >
        <div className='grid gap-3 sm:grid-cols-3'>
          <div className='space-y-1.5'>
            <Label htmlFor='jev-threshold'>阈值</Label>
            <Input
              id='jev-threshold'
              type='number'
              min={0}
              max={1}
              step={0.05}
              className='tabular-nums'
              value={
                numDrafts.threshold ?? String(draft.safety_threshold ?? 0.5)
              }
              onChange={(e) => {
                const raw = e.target.value
                setNumDrafts((prev) => ({ ...prev, threshold: raw }))
                if (!raw.trim()) return
                const value = Number(raw)
                if (Number.isFinite(value)) {
                  setDraft({ ...draft, safety_threshold: value })
                }
              }}
              onBlur={() => {
                const raw = (numDrafts.threshold ?? '').trim()
                if (raw) {
                  const value = Number(raw)
                  if (Number.isFinite(value)) {
                    setDraft({
                      ...draft,
                      safety_threshold: Math.min(1, Math.max(0, value)),
                    })
                  }
                }
                setNumDrafts((prev) => ({ ...prev, threshold: undefined }))
              }}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='jev-dedup'>去重（秒）</Label>
            <Input
              id='jev-dedup'
              type='number'
              min={0}
              max={3600}
              className='tabular-nums'
              value={numDrafts.dedup ?? String(draft.dedup_sec ?? 60)}
              onChange={(e) => {
                const raw = e.target.value
                setNumDrafts((prev) => ({ ...prev, dedup: raw }))
                if (!raw.trim()) return
                const value = Number(raw)
                if (Number.isFinite(value))
                  setDraft({ ...draft, dedup_sec: value })
              }}
              onBlur={() => {
                const raw = (numDrafts.dedup ?? '').trim()
                if (raw) {
                  const value = Number(raw)
                  if (Number.isFinite(value)) {
                    setDraft({
                      ...draft,
                      dedup_sec: Math.min(3600, Math.max(0, Math.round(value))),
                    })
                  }
                }
                setNumDrafts((prev) => ({ ...prev, dedup: undefined }))
              }}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='jev-state'>送模上限（字符）</Label>
            <Input
              id='jev-state'
              type='number'
              min={256}
              max={longContext ? 200000 : 64000}
              className='tabular-nums'
              value={numDrafts.stateChars ?? String(stateChars)}
              onChange={(e) => {
                const raw = e.target.value
                setNumDrafts((prev) => ({ ...prev, stateChars: raw }))
                if (!raw.trim()) return
                const value = Number(raw)
                if (Number.isFinite(value)) {
                  setDraft({ ...draft, max_state_chars: value })
                }
              }}
              onBlur={() => {
                const max = longContext ? 200000 : 64000
                const raw = (numDrafts.stateChars ?? '').trim()
                if (raw) {
                  const value = Number(raw)
                  if (Number.isFinite(value)) {
                    setDraft({
                      ...draft,
                      max_state_chars: Math.min(
                        max,
                        Math.max(256, Math.round(value))
                      ),
                    })
                  }
                }
                setNumDrafts((prev) => ({ ...prev, stateChars: undefined }))
              }}
            />
          </div>
        </div>
        <div className='space-y-1.5'>
          <Label htmlFor='jev-instruction'>自定义要求</Label>
          <Textarea
            id='jev-instruction'
            rows={2}
            value={draft.safety_instruction || ''}
            placeholder='留空则只用题库。填写后会多问这一题'
            onChange={(e) =>
              setDraft({ ...draft, safety_instruction: e.target.value })
            }
          />
        </div>
      </Group>

      <Group
        title='题库'
        hint={`启用的题在同一次请求里一起问。当前启用 ${enabledQuestions} / ${questions.length} 题。`}
        action={
          <Button
            type='button'
            size='sm'
            variant='destructive-outline'
            className='cursor-pointer'
            onClick={() =>
              setPendingAction({
                title: '恢复内置审核题库？',
                desc: '将用内置出厂题库替换当前题库草稿，自定义题目与编辑将被覆盖（保存后生效）。',
                confirmText: '恢复内置题库',
                run: () => setQuestions(q.data?.builtin_questions || []),
              })
            }
          >
            <RotateCcw aria-hidden='true' />
            恢复内置题库
          </Button>
        }
      >
        <QuestionBank rows={questions} onChange={setQuestions} />
      </Group>

      {dirty ? (
        <SaveBar
          saving={save.isPending}
          onSave={() => save.mutate()}
          onDiscard={() => q.data && load(q.data)}
        />
      ) : null}
      <ConfirmDialog
        open={pendingAction !== null}
        onOpenChange={(open) => {
          if (!open) setPendingAction(null)
        }}
        title={pendingAction?.title || ''}
        desc={pendingAction?.desc || ''}
        confirmText={pendingAction?.confirmText || '确认'}
        cancelBtnText='取消'
        destructive
        isLoading={save.isPending}
        handleConfirm={() => {
          pendingAction?.run()
          setPendingAction(null)
        }}
      />
    </div>
  )
}

function SavedKey({
  row,
  live,
  placeholder,
  resuming,
  onResume,
}: {
  row: JevEndpointKey | undefined
  live: Record<string, string>
  placeholder: string
  resuming: boolean
  onResume: (fingerprint: string) => void
}) {
  if (!row) {
    return <span className='text-sm text-muted-foreground'>{placeholder}</span>
  }
  const status = live[row.key_fingerprint] || row.status
  const canResume =
    !!row.key_fingerprint &&
    (status === 'paused' || status === 'cooling' || row.retired)
  return (
    <span className='flex min-w-40 flex-1 items-center gap-2'>
      <span className='font-mono text-sm'>{row.masked_key}</span>
      <StatusMark tone={jevKeyStatusTone(status, row)} />
      {canResume ? (
        <Button
          type='button'
          variant='ghost'
          size='sm'
          className='h-6 cursor-pointer px-2 text-xs'
          disabled={resuming}
          onClick={() => onResume(row.key_fingerprint)}
        >
          恢复
        </Button>
      ) : null}
    </span>
  )
}

function KeyList({
  rows,
  live,
  resuming,
  onResume,
}: {
  rows: JevEndpointKey[]
  live: Record<string, string>
  resuming: boolean
  onResume: (fingerprint: string) => void
}) {
  if (rows.length <= 1) return null
  return (
    <ul className='space-y-1'>
      {rows.slice(1).map((row) => (
        <li key={row.key_fingerprint || row.number}>
          <SavedKey
            row={row}
            live={live}
            placeholder=''
            resuming={resuming}
            onResume={onResume}
          />
        </li>
      ))}
    </ul>
  )
}
