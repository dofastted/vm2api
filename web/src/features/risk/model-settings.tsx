import { type ComponentProps, useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  JevEndpointKey,
  JevInterceptConfig,
  JevPrescreenConfig,
  PolicyQuestion,
  SafeJevConfig,
} from '@/types/panel-routing'
import { ChevronDown, Plus } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { cn } from '@/lib/utils'
import { useServerDraft } from '@/hooks/use-server-draft'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { StatusMark } from '@/components/status-mark'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { SaveBar } from '@/features/settings/save-bar'
import {
  ActionConfirm,
  COARSE_TARGET_CLASS,
  FieldLine,
  Group,
  LoadError,
  LoadingPulse,
  MoreDotsIcon,
  NumericDraftInput,
  type PendingRiskAction,
  ResetButton,
  ToggleItem,
  ToggleList,
  TrashButton,
} from './blocks'
import {
  buildSafeJevSavePayload,
  hasValidSafeJevConsent,
  jevKeyStatusTone,
  jevProviderLabel,
} from './model'
import { jevInterceptQueryOptions, refusalGuardsQueryOptions } from './queries'
import { QuestionBank } from './question-bank'
import { formatDurationMinutes } from './upstream-400'

const KEY_MAX = 999
const SAFE_JEV_BASE_URL = 'https://jevtest.tersemind.cn'
const SAFE_JEV_DEFAULT_MODEL = 'M84'
const SAFE_JEV_MAX_QUESTIONS = 16
const SAFE_JEV_DEFAULT_CONSENT_VERSION = 'safe-jev-test-v1'
const SAFE_JEV_DEFAULT_CONSENT_TEXT =
  'Safe-JEV 为第三方测试判定服务，启用前请确认：\n' +
  '1. 判定时，待审核文本将发送至 jevtest.tersemind.cn。\n' +
  '2. 开启回传后，Safe-JEV 判定放行但被上游因内容策略拒绝的请求，会将脱敏后的完整对话、系统提示、工具内容与上游报错发送给对方，对方会保存并用于模型训练。\n' +
  '3. 已发送的数据无法撤回。'

const EXAMPLES = [
  { id: 'typesafe', label: 'TypeSafe', base_url: 'https://api.typesafe.ai' },
  { id: 'laya', label: 'Laya', base_url: 'http://127.0.0.1:8000' },
  { id: 'modernbert', label: 'ModernBERT', base_url: 'http://127.0.0.1:8000' },
  { id: 'safe_jev', label: 'Safe-JEV（测试用）', base_url: SAFE_JEV_BASE_URL },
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
  'safe_jev',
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

function safeJevOf(data: JevInterceptConfig): SafeJevConfig {
  const raw = data.safe_jev
  const ids = raw?.feedback_api_key_ids ?? []
  return {
    consent_accepted: Boolean(raw?.consent_accepted),
    consent_version: raw?.consent_version ?? '',
    consent_required_version:
      raw?.consent_required_version || SAFE_JEV_DEFAULT_CONSENT_VERSION,
    consent_text: raw?.consent_text || SAFE_JEV_DEFAULT_CONSENT_TEXT,
    feedback_enabled: Boolean(raw?.feedback_enabled),
    feedback_api_key_ids: ids,
    feedback_api_key_count: raw?.feedback_api_key_count ?? ids.length,
    stats: raw?.stats ?? { sent: 0, failed: 0, dropped: 0, queued: 0 },
  }
}

function isSafeJevHost(base: string) {
  try {
    const url = new URL(base.trim())
    return (
      (url.protocol === 'https:' || url.protocol === 'http:') &&
      url.hostname.toLowerCase() === 'jevtest.tersemind.cn'
    )
  } catch {
    return false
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
  const sj = safeJevOf(data)
  return JSON.stringify([
    ...OWNED.filter((key) => key !== 'safe_jev').map(
      (key) => data[key] ?? null
    ),
    {
      consent_accepted: sj.consent_accepted,
      consent_version: sj.consent_version,
      feedback_enabled: sj.feedback_enabled,
      feedback_api_key_ids: sj.feedback_api_key_ids,
    },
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
  if (isSafeJevHost(base)) return 'safe_jev'
  if (isTypeSafe(base)) return 'jev'
  if (model.trim() === 'english') return 'modernbert'
  if (
    !model.trim() &&
    /^https?:\/\/(127\.0\.0\.1|localhost)(:|\/|$)/i.test(base.trim())
  )
    return 'laya'
  return previous === 'safe_jev' ? 'jev' : previous || 'jev'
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
  const apiKeys = useQuery(apiKeysQueryOptions())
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
  const [pendingAction, setPendingAction] = useState<PendingRiskAction | null>(
    null
  )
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
      const nextProvider = !filled.length
        ? 'jev'
        : providerFor(filled[0].base_url, draft.model, draft.provider || 'jev')
      const targetsSafeJev = filled.some(
        (form) =>
          isSafeJevHost(form.base_url) ||
          form.keys.some((line) =>
            isSafeJevHost(line.trim().split(/\s+/, 1)[0] || '')
          )
      )
      const usesSafeJev = nextProvider === 'safe_jev' || targetsSafeJev
      const sj = safeJevOf(draft)
      const consentValid = hasValidSafeJevConsent(sj)
      if (
        usesSafeJev &&
        (draft.enabled || sj.feedback_enabled) &&
        !consentValid
      ) {
        throw new Error('启用 Safe-JEV 或开启回传前，请先阅读并勾选确认说明')
      }
      body.safe_jev = buildSafeJevSavePayload(sj, targetsSafeJev)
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
        body.provider = nextProvider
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
    if (!base) return toast.error('先填模型地址')
    setPending((prev) => ({ ...prev, [form.uid]: kind }))
    try {
      const data = await api<{
        results: Array<ProbeRow | QuotaRow>
        omitted: number
      }>(`/api/panel/jev-intercept/${kind}`, {
        method: 'POST',
        body: JSON.stringify({
          base_url: base,
          api_keys: form.keys.map((key) => key.trim()).filter(Boolean),
          model: draft.model,
          ...(kind === 'probe' && { typesafe_long_context: longContext }),
          timeout_ms: Number(timeoutMs) || 4000,
        }),
      })
      const results = data.results || []
      const omitted = data.omitted ? `\n还有 ${data.omitted} 把这次没测。` : ''
      const updates: Record<string, string> = {}
      const lines = results.map((row) => {
        const name = row.masked_key || '无 Key'
        if (kind === 'probe') {
          const r = row as ProbeRow
          if (r.key_fingerprint) updates[r.key_fingerprint] = probeStatus(r)
          const scores =
            r.safe_score == null && r.unsafe_score == null
              ? ''
              : `（安全 ${scoreOf(r.safe_score)}，违规 ${scoreOf(r.unsafe_score)}）`
          return `${name}：${r.message}${scores}`
        }
        const r = row as QuotaRow
        if (
          r.key_fingerprint &&
          (r.status === 'auth_error' || r.status === 'insufficient_balance')
        ) {
          updates[r.key_fingerprint] = r.status
        }
        return `${name}：${
          r.remaining == null
            ? r.message
            : `剩余 ${r.remaining}${r.unit ? ` ${r.unit}` : ''}`
        }`
      })
      if (Object.keys(updates).length) setLive((p) => ({ ...p, ...updates }))
      const ok =
        results.length > 0 &&
        results.every((row) =>
          kind === 'probe'
            ? (row as ProbeRow).baseline_ok === true
            : (row as QuotaRow).status === 'normal'
        )
      setChecks((prev) => ({
        ...prev,
        [form.uid]: { ok, text: lines.join('\n') + omitted },
      }))
      void qc.invalidateQueries({ queryKey: ['panel', 'jev-usage'] })
      if (kind === 'probe') {
        void qc.invalidateQueries({
          queryKey: jevInterceptQueryOptions().queryKey,
        })
      }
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

  const addExample = (base: string, exampleId?: string) => {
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
    if (exampleId === 'safe_jev') {
      setDraft((prev) =>
        prev
          ? {
              ...prev,
              provider: 'safe_jev',
              model:
                !prev.model.trim() || prev.model.trim() === 'jev-latest'
                  ? SAFE_JEV_DEFAULT_MODEL
                  : prev.model,
            }
          : prev
      )
    }
  }

  if (q.error) return <LoadError error={q.error} />
  if (!draft || !forms) return <LoadingPulse />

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
  const askedQuestionsCount =
    enabledQuestions + ((draft.safety_instruction || '').trim() ? 1 : 0)
  const prescreen = prescreenOf(draft)
  const setPrescreen = (patch: Partial<JevPrescreenConfig>) =>
    setDraft({
      ...draft,
      prescreen: { ...prescreenOf(draft), ...patch },
    })
  const safeJev = safeJevOf(draft)
  const setSafeJev = (patch: Partial<SafeJevConfig>) =>
    setDraft({
      ...draft,
      safe_jev: { ...safeJevOf(draft), ...patch },
    })
  const effectiveProvider = !filled.length
    ? draft.provider || 'jev'
    : providerFor(filled[0].base_url, draft.model, draft.provider || 'jev')
  const usesSafeJev =
    effectiveProvider === 'safe_jev' ||
    filled.some(
      (form) =>
        isSafeJevHost(form.base_url) ||
        form.keys.some((line) =>
          isSafeJevHost(line.trim().split(/\s+/, 1)[0] || '')
        )
    )
  const savedSafeJev = q.data ? safeJevOf(q.data) : safeJev
  const savedStats = savedSafeJev.stats ?? {
    sent: 0,
    failed: 0,
    dropped: 0,
    queued: 0,
  }
  const savedProviderLabel = jevProviderLabel(q.data?.provider)
  const savedPrescreenPrompt = q.data?.prescreen?.system_prompt ?? ''
  const defaultPrescreenPrompt =
    q.data?.defaults?.prescreen?.system_prompt ?? ''
  const models = onlyTypeSafe
    ? [...new Set(['jev-latest', 'jev-1.16.0', ...listed])]
    : usesSafeJev
      ? [...new Set([SAFE_JEV_DEFAULT_MODEL, 'jev-latest', ...listed])]
      : listed
  const modelPlaceholder = isTypeSafe(forms[0]?.base_url || '')
    ? 'jev-latest'
    : usesSafeJev
      ? SAFE_JEV_DEFAULT_MODEL
      : '留空则由上游路由'
  const sessionBlockLabel = formatDurationMinutes(
    guards.data?.risk_audit?.session_block_minutes
  )

  const toggleFeedbackKey = (keyId: string) => {
    const exists = safeJev.feedback_api_key_ids.includes(keyId)
    const next = exists
      ? safeJev.feedback_api_key_ids.filter((id) => id !== keyId)
      : [...safeJev.feedback_api_key_ids, keyId]
    setSafeJev({
      feedback_api_key_ids: next,
      feedback_api_key_count: next.length,
    })
  }

  return (
    <div className='space-y-8 p-4'>
      <div
        className='grid gap-3 rounded-xl border bg-muted/20 p-3.5 text-xs sm:grid-cols-4'
        data-testid='jev-provider-telemetry-summary'
      >
        <div className='space-y-1'>
          <div className='text-muted-foreground'>当前判定服务商</div>
          <div className='flex items-center gap-1.5 font-medium text-foreground'>
            <span>{savedProviderLabel}</span>
            {q.data?.provider === 'safe_jev' ? (
              <Badge variant='secondary' className='px-1.5 py-0 text-[10px]'>
                测试用
              </Badge>
            ) : null}
          </div>
        </div>
        <div className='space-y-1'>
          <div className='text-muted-foreground'>遥测回传</div>
          <div className='font-medium text-foreground'>
            {savedSafeJev.feedback_enabled ? '已开启' : '已关闭'}
          </div>
        </div>
        <div className='space-y-1'>
          <div className='text-muted-foreground'>回传生效 Key 数</div>
          <div className='font-medium text-foreground tabular-nums'>
            {savedSafeJev.feedback_api_key_count} 把
            {savedSafeJev.feedback_enabled &&
            savedSafeJev.feedback_api_key_count === 0 ? (
              <span className='ml-1 text-amber-600 dark:text-amber-400'>
                （未选 Key，不回传）
              </span>
            ) : null}
          </div>
        </div>
        <div className='space-y-1'>
          <div className='text-muted-foreground'>回传统计</div>
          <div className='font-medium text-foreground tabular-nums'>
            成功 {savedStats.sent} · 失败 {savedStats.failed} · 丢弃{' '}
            {savedStats.dropped}
          </div>
        </div>
      </div>
      <Group
        title='何时拦截'
        hint='前三关都没拦的正文才会送到这里。没配地址时这一关跳过。'
      >
        <ToggleList>
          {(
            [
              [
                '决策模型',
                `内置 4 题（含蒸馏），支持自定义至 24 题。非色情/蒸馏单题在阈值下 0.08 容差带内放行；命中色情或低于置信线 0.25 升级阶梯封禁，仅命中蒸馏只封会话 ${sessionBlockLabel}。`,
                draft.enabled,
                (v: boolean) => setDraft({ ...draft, enabled: v }),
              ],
              [
                '失败放行',
                '模型暂时不可用时允许出站。已确认超限、长上下文材料不完整或长上下文接口返回 400 时仍会拦截本次请求，不计违规。',
                draft.fail_open !== false,
                (v: boolean) => setDraft({ ...draft, fail_open: v }),
              ],
              [
                '低于阈值拦截',
                '关掉则高于阈值才拦',
                draft.block_if_below !== false,
                (v: boolean) => setDraft({ ...draft, block_if_below: v }),
              ],
            ] as const
          ).map(([label, desc, checked, onChange]) => (
            <ToggleItem key={label} label={label} desc={desc}>
              <Switch checked={checked} onCheckedChange={onChange} />
            </ToggleItem>
          ))}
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
          <ToggleItem
            className='p-0'
            htmlFor='jev-prescreen-enabled'
            label='启用前置小模型预筛'
            desc='开启后仅调用自定义 OpenAI /v1/chat/completions 模型预筛，不再请求下方原 JEV 分类器；模型异常时固定放行。'
          >
            <Switch
              checked={Boolean(prescreen.enabled)}
              onCheckedChange={(v) => setPrescreen({ enabled: v })}
            />
          </ToggleItem>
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
            <NumField
              id='jev-prescreen-timeout'
              label='超时 ms'
              min={200}
              max={30000}
              value={prescreen.timeout_ms ?? 5000}
              onCommit={(v) => setPrescreen({ timeout_ms: v })}
            />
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
                  <ResetButton
                    label='恢复默认提示词'
                    className='h-7 px-2 text-xs'
                    onClick={() =>
                      setPendingAction({
                        title: '恢复默认预筛提示词？',
                        desc: '将用内置默认值覆盖草稿（保存后生效）。',
                        confirmText: '恢复默认提示词',
                        run: () =>
                          setPrescreen({
                            system_prompt: defaultPrescreenPrompt,
                          }),
                      })
                    }
                  />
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
                      <TrashButton
                        size='default'
                        className='shrink-0'
                        aria-label={`移除地址 ${form.base_url || index + 1}`}
                        onClick={() =>
                          setPendingAction({
                            title: `移除地址 ${form.base_url || `#${index + 1}`}？`,
                            desc: '将从草稿移除该地址及密钥（保存后生效）。',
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
                        移除地址
                      </TrashButton>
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
                      <DropdownMenu>
                        <Tooltip>
                          <TooltipTrigger asChild>
                            <DropdownMenuTrigger asChild>
                              <Button
                                type='button'
                                variant='outline'
                                size='icon'
                                aria-label={`更多 ${form.base_url || `地址 ${index + 1}`} 操作`}
                              >
                                <MoreDotsIcon />
                              </Button>
                            </DropdownMenuTrigger>
                          </TooltipTrigger>
                          <TooltipContent>更多连接与额度操作</TooltipContent>
                        </Tooltip>
                        <DropdownMenuContent align='end'>
                          <DropdownMenuItem
                            disabled={!savedKeys.length || resumeKeys.isPending}
                            onSelect={() => resumeKeys.mutate(undefined)}
                          >
                            恢复调用
                          </DropdownMenuItem>
                          <DropdownMenuItem
                            disabled={!!pending[form.uid]}
                            onSelect={() => void runCheck(form, 'quota')}
                          >
                            检查剩余额度
                          </DropdownMenuItem>
                        </DropdownMenuContent>
                      </DropdownMenu>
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
                              <TrashButton
                                aria-label={`删除追加 Key ${realIndex + 1}`}
                                onClick={() =>
                                  setPendingAction({
                                    title: `删除第 ${realIndex + 1} 把追加 Key？`,
                                    desc: '将移除未保存的追加密钥。',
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
                                删除密钥
                              </TrashButton>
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
                onClick={() => addExample(example.base_url, example.id)}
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
            jev-latest，ModernBERT 常用 english，Laya
            可以留空，Safe-JEV（测试用） 默认使用 M84（单次最多 16 题）。
          </p>
        </div>
        {usesSafeJev ? (
          <div
            className='space-y-4 rounded-xl border border-amber-500/40 bg-amber-500/5 p-4'
            data-testid='safe-jev-section'
          >
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <div className='flex items-center gap-2'>
                <span className='text-sm font-medium'>
                  Safe-JEV 接入确认与漏判回传
                </span>
                <Badge variant='secondary'>测试用</Badge>
              </div>
              <span className='text-xs text-muted-foreground'>
                默认不切换，需手动确认后才可启用
              </span>
            </div>
            <div className='rounded-lg border bg-background/80 p-3 text-xs leading-5 whitespace-pre-line text-foreground'>
              {safeJev.consent_text}
            </div>
            <label className='flex cursor-pointer items-start gap-2.5 text-xs leading-5'>
              <Checkbox
                id='safe-jev-consent'
                checked={hasValidSafeJevConsent(safeJev)}
                onCheckedChange={(checked) => {
                  const accepted = checked === true
                  setSafeJev({
                    consent_accepted: accepted,
                    consent_version: accepted
                      ? safeJev.consent_required_version
                      : '',
                    feedback_enabled: accepted
                      ? safeJev.feedback_enabled
                      : false,
                  })
                }}
              />
              <span>
                我已阅读上述说明，确认允许按上述规则使用 Safe-JEV（测试用）
              </span>
            </label>
            {draft.enabled && !hasValidSafeJevConsent(safeJev) ? (
              <p className='text-xs text-destructive' role='alert'>
                未勾选确认说明前，后端将拒绝启用 Safe-JEV。
              </p>
            ) : null}
            {askedQuestionsCount > SAFE_JEV_MAX_QUESTIONS ? (
              <p className='text-xs text-destructive' role='alert'>
                当前启用 {askedQuestionsCount} 题，超出 Safe-JEV 单次最多{' '}
                {SAFE_JEV_MAX_QUESTIONS} 题限制，请减少启用题目。
              </p>
            ) : null}
            <div className='space-y-3 border-t pt-3'>
              <ToggleList>
                <ToggleItem
                  label='开启上游内容策略拒绝回传（/v1/feedbacks）'
                  desc='默认关闭。仅在 Safe-JEV 判定放行、随后上游因内容策略拒绝时异步脱敏 gzip 回传；关闭后立即停止并丢弃队列中未发送数据。'
                >
                  <Switch
                    aria-label='开启 Safe-JEV 漏判回传'
                    checked={safeJev.feedback_enabled}
                    disabled={!hasValidSafeJevConsent(safeJev)}
                    onCheckedChange={(checked) =>
                      setSafeJev({ feedback_enabled: checked })
                    }
                  />
                </ToggleItem>
              </ToggleList>
              <div className='space-y-2'>
                <div className='flex items-center justify-between gap-2'>
                  <span className='text-xs font-medium'>
                    允许回传的 API Key（仅对勾选的 Key 生效，未选则不回传）
                  </span>
                  <span className='text-xs text-muted-foreground tabular-nums'>
                    已选 {safeJev.feedback_api_key_ids.length} 把
                  </span>
                </div>
                {(apiKeys.data?.keys || []).length === 0 ? (
                  <p className='text-xs text-muted-foreground'>
                    暂无可选 API Key。未选择任何 Key 时不会发送回传。
                  </p>
                ) : (
                  <div className='grid max-h-40 gap-1.5 overflow-y-auto rounded-lg border bg-background p-2.5 sm:grid-cols-2'>
                    {(apiKeys.data?.keys || []).map((key) => {
                      const checked = safeJev.feedback_api_key_ids.includes(
                        key.id
                      )
                      return (
                        <label
                          key={key.id}
                          className='flex cursor-pointer items-center gap-2 rounded px-1.5 py-1 text-xs hover:bg-muted/50'
                        >
                          <Checkbox
                            checked={checked}
                            onCheckedChange={() => toggleFeedbackKey(key.id)}
                          />
                          <span className='truncate font-mono'>
                            {key.name || key.id}
                          </span>
                        </label>
                      )
                    })}
                  </div>
                )}
                {safeJev.feedback_enabled &&
                safeJev.feedback_api_key_ids.length === 0 ? (
                  <p className='text-xs text-amber-600 dark:text-amber-400'>
                    当前未选择任何 API Key，不会发送回传数据。
                  </p>
                ) : null}
              </div>
            </div>
          </div>
        ) : null}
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
          <NumField
            id='jev-timeout'
            label='超时 ms'
            min={200}
            max={longContext ? 30000 : 8000}
            value={timeoutMs ?? ''}
            onCommit={(v) => setDraft({ ...draft, timeout_ms: v })}
          />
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
          <ResetButton
            label='恢复默认配置'
            onClick={() =>
              setPendingAction({
                title: '恢复默认打分与阈值？',
                desc: '将重置阈值、去重与送模上限（保存后生效）。',
                confirmText: '恢复默认配置',
                run: restoreScore,
              })
            }
          />
        }
      >
        <div className='grid gap-3 sm:grid-cols-3'>
          <NumField
            id='jev-threshold'
            label='阈值'
            min={0}
            max={1}
            step={0.05}
            integer={undefined}
            value={draft.safety_threshold ?? 0.5}
            onCommit={(v) => setDraft({ ...draft, safety_threshold: v })}
          />
          <NumField
            id='jev-dedup'
            label='去重（秒）'
            min={0}
            max={3600}
            value={draft.dedup_sec ?? 60}
            onCommit={(v) => setDraft({ ...draft, dedup_sec: v })}
          />
          <NumField
            id='jev-state'
            label='送模上限（字符）'
            min={256}
            max={longContext ? 200000 : 64000}
            value={stateChars}
            onCommit={(v) => setDraft({ ...draft, max_state_chars: v })}
          />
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
          <ResetButton
            label='恢复内置题库'
            onClick={() =>
              setPendingAction({
                title: '恢复内置审核题库？',
                desc: '将用出厂题库覆盖草稿（保存后生效）。',
                confirmText: '恢复内置题库',
                run: () => setQuestions(q.data?.builtin_questions || []),
              })
            }
          />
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
      <ActionConfirm
        action={pendingAction}
        onClose={() => setPendingAction(null)}
      />
    </div>
  )
}

function NumField({
  id,
  label,
  integer = 'round',
  ...rest
}: {
  id: string
  label: string
} & ComponentProps<typeof NumericDraftInput>) {
  return (
    <div className='space-y-1.5'>
      <Label htmlFor={id}>{label}</Label>
      <NumericDraftInput
        id={id}
        integer={integer}
        className='tabular-nums'
        {...rest}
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
