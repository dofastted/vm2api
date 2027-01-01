import { type ComponentProps, useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  JevEndpoint,
  JevEndpointKey,
  JevInterceptConfig,
  JevProviderId,
  PolicyQuestion,
  SafeJevConfig,
} from '@/types/panel-routing'
import { AlertTriangle, Plus } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { randomUUID } from '@/lib/random-uuid'
import { cn } from '@/lib/utils'
import { useServerDraft } from '@/hooks/use-server-draft'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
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
  nextRadioIndex,
} from './blocks'
import {
  JEV_PROVIDER_OPTIONS,
  buildSafeJevSavePayload,
  defaultBaseUrlForProvider,
  defaultModelForProvider,
  hasValidSafeJevConsent,
  jevKeyStatusTone,
  jevProviderLabel,
  validateJevProviderEndpoints,
} from './model'
import { jevInterceptQueryOptions, refusalGuardsQueryOptions } from './queries'
import { QuestionBank } from './question-bank'
import { formatDurationMinutes } from './upstream-400'

const KEY_MAX = 999
const SAFE_JEV_DEFAULT_MODEL = 'M84'
const SAFE_JEV_MAX_QUESTIONS = 16
const SAFE_JEV_DEFAULT_CONSENT_VERSION = 'safe-jev-test-v2'
const SAFE_JEV_DEFAULT_CONSENT_TEXT =
  'Safe-JEV 为内置密钥的免费第三方测试判定服务，启用前请确认：\n' +
  '1. 判定时，待审核文本将发送至 jevtest.tersemind.cn。\n' +
  '2. 启用后自动生效：经 Safe-JEV 放行、随后被 Anthropic 以内容策略拒绝的请求，会自动上传脱敏后的完整对话、系统提示、工具内容与上游报错，对方会保存并用于模型训练。\n' +
  '3. 数据回传是免费使用 Safe-JEV 的必要条件，不能单独关闭；不同意请勿启用。\n' +
  '4. 以上条款适用于审核范围内的所有请求（含下游用户请求），数据一旦发出无法撤回。'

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
  'auto_probe',
  'dedup_sec',
  'typesafe_long_context',
  'max_state_chars',
  'safe_jev',
] as const

function safeJevOf(data: JevInterceptConfig): SafeJevConfig {
  const raw = data.safe_jev
  return {
    consent_accepted: Boolean(raw?.consent_accepted),
    consent_version: raw?.consent_version ?? '',
    consent_required_version:
      raw?.consent_required_version || SAFE_JEV_DEFAULT_CONSENT_VERSION,
    consent_reconfirm_required: Boolean(raw?.consent_reconfirm_required),
    consent_text: raw?.consent_text || SAFE_JEV_DEFAULT_CONSENT_TEXT,
    feedback_active: Boolean(raw?.feedback_active),
    builtin_key_configured: raw?.builtin_key_configured ?? true,
    builtin_key_invalid: Boolean(raw?.builtin_key_invalid),
    builtin_key_http_status: raw?.builtin_key_http_status ?? null,
    builtin_key_error_message: raw?.builtin_key_error_message ?? null,
    stats: raw?.stats ?? { sent: 0, failed: 0, dropped: 0, queued: 0 },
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

type ProviderDraft = {
  forms: EndpointForm[]
  model: string
  typesafe_long_context?: boolean
}

function providerDraftDiffers(
  pid: JevProviderId,
  cached: ProviderDraft,
  data: JevInterceptConfig | undefined
) {
  if (!data) return true
  const isSavedActive = (data.provider || 'jev') === pid
  const savedBaseList = savedBasesForProvider(data, pid)
  const currentBases = cached.forms
    .map((form) => form.base_url.trim())
    .filter(Boolean)
  if (
    savedBaseList.filter((b) => b.trim()).join('\n') !== currentBases.join('\n')
  ) {
    return true
  }
  if (
    cached.forms.some(
      (form) => form.clearSaved || form.keys.some((key) => key.trim())
    )
  ) {
    return true
  }
  const savedModel = isSavedActive
    ? data.model || ''
    : data.provider_profiles?.[pid]?.model || ''
  if ((cached.model || '') !== savedModel) return true
  if (
    pid === 'jev' &&
    isSavedActive &&
    cached.typesafe_long_context !== (data.typesafe_long_context === true)
  ) {
    return true
  }
  return false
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

function savedEndpointsForProvider(
  data: JevInterceptConfig | undefined,
  provider: JevProviderId
): JevEndpoint[] {
  if (!data) return []
  if ((data.provider || 'jev') === provider) {
    return data.endpoints || []
  }
  return data.provider_profiles?.[provider]?.endpoints || []
}

function savedBasesForProvider(
  data: JevInterceptConfig,
  provider: JevProviderId
): string[] {
  const rows = savedEndpointsForProvider(data, provider).filter(
    (endpoint) => endpoint.base_url
  )
  if (rows.length) return rows.map((endpoint) => endpoint.base_url)
  if ((data.provider || 'jev') === provider) {
    return [data.base_url || '']
  }
  const savedBase = data.provider_profiles?.[provider]?.base_url || ''
  return savedBase ? [savedBase] : []
}

function savedBases(data: JevInterceptConfig) {
  return savedBasesForProvider(data, data.provider || 'jev')
}

function formsFromBases(bases: string[], prefix: string): EndpointForm[] {
  return bases.map((base, index) => ({
    uid: `${prefix}:${index}:${base}`,
    base_url: base,
    from_base_url: base,
    keys: [''],
    expanded: false,
    clearSaved: false,
  }))
}

function formsFrom(data: JevInterceptConfig): EndpointForm[] {
  return formsFromBases(savedBases(data), `saved:${data.provider || 'jev'}`)
}

function formsForProvider(
  data: JevInterceptConfig | undefined,
  provider: JevProviderId
): EndpointForm[] {
  if (!data) return [blankForm(defaultBaseUrlForProvider(provider))]
  const bases = savedBasesForProvider(data, provider)
  if (bases.length && bases.some((b) => b.trim())) {
    return formsFromBases(bases, `saved:${provider}`)
  }
  if ((data.provider || 'jev') === provider) {
    return formsFrom(data)
  }
  return [blankForm(defaultBaseUrlForProvider(provider))]
}

function endpointsDirty(
  forms: EndpointForm[] | null,
  data: JevInterceptConfig,
  activeProvider: JevProviderId
) {
  if (!forms) return false
  if ((data.provider || 'jev') !== activeProvider) return true
  if (activeProvider === 'safe_jev') return false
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
}: {
  onDirtyChange: (dirty: boolean) => void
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
  const [providerDrafts, setProviderDrafts] = useState<
    Partial<Record<JevProviderId, ProviderDraft>>
  >({})
  const activeProvider: JevProviderId = draft?.provider || 'jev'
  const filled = forms?.filter((form) => form.base_url.trim()) ?? []
  const onlyTypeSafe =
    activeProvider === 'jev' &&
    filled.length > 0 &&
    filled.every(supportsLongContext)
  const longContext = onlyTypeSafe && draft?.typesafe_long_context === true
  // Removing the last eligible address also opts out. Show what will be saved.
  const clampToStandard = !longContext && draft?.typesafe_long_context === true
  const timeoutMs = clampToStandard
    ? Math.min(draft.timeout_ms, 8000)
    : draft?.timeout_ms
  const stateChars = clampToStandard
    ? Math.min(draft.max_state_chars, 64000)
    : (draft?.max_state_chars ?? 16000)
  const [pendingAction, setPendingAction] = useState<PendingRiskAction | null>(
    null
  )
  const [synced, setSynced] = useState(() =>
    q.data ? savedBases(q.data).join('\n') : ''
  )
  const [listed, setListed] = useState<string[]>([])
  const [live, setLive] = useState<Record<string, string>>({})
  const [checks, setChecks] = useState<Record<string, CheckState>>({})
  const [safeJevProbeCheck, setSafeJevProbeCheck] = useState<CheckState | null>(
    null
  )
  const [safeJevProbing, setSafeJevProbing] = useState(false)
  const [pending, setPending] = useState<
    Record<string, 'probe' | 'quota' | ''>
  >({})

  const savedSig = (q.data ? savedBases(q.data) : []).join('\n')
  const dirty =
    !!draft &&
    !!q.data &&
    (ownedOf(draft) !== ownedOf(q.data) ||
      endpointsDirty(forms, q.data, activeProvider))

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
    setProviderDrafts({})
    setSynced(savedBases(data).join('\n'))
    setLive({})
    setChecks({})
    setSafeJevProbeCheck(null)
  }

  const selectProvider = (nextProvider: JevProviderId) => {
    if (!draft || !forms || nextProvider === activeProvider) return
    const nextDrafts: Partial<Record<JevProviderId, ProviderDraft>> = {
      ...providerDrafts,
      [activeProvider]: {
        forms,
        model: draft.model || '',
        ...(activeProvider === 'jev'
          ? { typesafe_long_context: draft.typesafe_long_context === true }
          : {}),
      },
    }
    setProviderDrafts(nextDrafts)
    const cached = nextDrafts[nextProvider]
    const savedProfile =
      (q.data?.provider || 'jev') === nextProvider
        ? {
            model: q.data?.model || '',
          }
        : q.data?.provider_profiles?.[nextProvider]
    const nextForms = cached?.forms ?? formsForProvider(q.data, nextProvider)
    const nextModel =
      cached?.model ??
      (savedProfile?.model || defaultModelForProvider(nextProvider))
    const nextLongContext =
      nextProvider === 'jev'
        ? (cached?.typesafe_long_context ??
          ((q.data?.provider || 'jev') === 'jev'
            ? q.data?.typesafe_long_context === true
            : false))
        : false
    setForms(nextForms)
    setDraft({
      ...draft,
      provider: nextProvider,
      model: nextModel,
      typesafe_long_context: nextLongContext,
    })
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
      const usesSafeJev = activeProvider === 'safe_jev'
      const mixError = validateJevProviderEndpoints(activeProvider, forms)
      if (mixError) throw new Error(mixError)
      const sj = safeJevOf(draft)
      const consentValid = hasValidSafeJevConsent(sj)
      if (usesSafeJev && draft.enabled && sj.builtin_key_configured === false) {
        throw new Error('当前版本未内置 Safe-JEV 密钥，无法启用 Safe-JEV')
      }
      if (usesSafeJev && draft.enabled && !consentValid) {
        throw new Error('启用 Safe-JEV 前，请先阅读并勾选确认条款')
      }
      const body: Record<string, unknown> = {
        enabled: draft.enabled,
        provider: activeProvider,
        typesafe_long_context: longContext,
        timeout_ms: Number(timeoutMs),
        safety_instruction: draft.safety_instruction || '',
        safety_threshold: Number(draft.safety_threshold ?? 0.5),
        block_if_below: draft.block_if_below !== false,
        fail_open: draft.fail_open !== false,
        auto_probe: draft.auto_probe === true,
        dedup_sec: Number(draft.dedup_sec ?? 60),
        max_state_chars: Number(stateChars),
        questions: draft.question_bank || [],
        safe_jev: buildSafeJevSavePayload(sj),
      }
      if (!usesSafeJev) {
        body.model = draft.model
        if (!filled.length) {
          body.base_url = ''
          body.api_keys = []
          body.endpoints = []
        } else {
          body.base_url = filled[0].base_url.trim()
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

  const runSafeJevProbe = async () => {
    if (!draft) return
    setSafeJevProbing(true)
    try {
      const data = await api<{ results: ProbeRow[]; omitted: number }>(
        '/api/panel/jev-intercept/probe',
        {
          method: 'POST',
          body: JSON.stringify({
            provider: 'safe_jev',
            timeout_ms: Number(timeoutMs) || 4000,
          }),
        }
      )
      const results = data.results || []
      const lines = results.map((r) => {
        const name = r.masked_key || '内置密钥'
        const scores =
          r.safe_score == null && r.unsafe_score == null
            ? ''
            : `（安全 ${scoreOf(r.safe_score)}，违规 ${scoreOf(r.unsafe_score)}）`
        return `${name}：${r.message}${scores}`
      })
      const ok =
        results.length > 0 && results.every((row) => row.baseline_ok === true)
      setSafeJevProbeCheck({
        ok,
        text: lines.join('\n') || '未返回测试结果',
      })
      void qc.invalidateQueries({ queryKey: ['panel', 'jev-usage'] })
      void qc.invalidateQueries({
        queryKey: jevInterceptQueryOptions().queryKey,
      })
    } catch (error) {
      const message = error instanceof Error ? error.message : '测试失败'
      setSafeJevProbeCheck({ ok: false, text: message })
      toast.error(message)
    } finally {
      setSafeJevProbing(false)
    }
  }

  const runCheck = async (form: EndpointForm, kind: 'probe' | 'quota') => {
    if (!draft) return
    const base = form.base_url.trim()
    if (!base) return toast.error('先填模型地址')
    const mixError = validateJevProviderEndpoints(activeProvider, [form])
    if (mixError) {
      setChecks((prev) => ({
        ...prev,
        [form.uid]: { ok: false, text: mixError },
      }))
      return toast.error(mixError)
    }
    setPending((prev) => ({ ...prev, [form.uid]: kind }))
    try {
      const data = await api<{
        results: Array<ProbeRow | QuotaRow>
        omitted: number
      }>(`/api/panel/jev-intercept/${kind}`, {
        method: 'POST',
        body: JSON.stringify({
          provider: activeProvider,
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
      const firstForm = forms?.[0]
      const base = firstForm?.base_url.trim() || ''
      if (!base || !firstForm) throw new Error('先填模型地址')
      const mixError = validateJevProviderEndpoints(activeProvider, [firstForm])
      if (mixError) throw new Error(mixError)
      const typed = firstForm.keys.map((key) => key.trim()).find(Boolean) || ''
      return api<{ models: string[] }>('/api/panel/jev-intercept/models', {
        method: 'POST',
        body: JSON.stringify({
          provider: activeProvider,
          base_url: base,
          api_key: typed,
          timeout_ms: Number(timeoutMs) || 4000,
        }),
      })
    },
    onSuccess: (data) => {
      const ids = data.models || []
      setListed(ids)
      setDraft((prev) => {
        if (!prev || prev.model.trim()) return prev
        const preferred = defaultModelForProvider(prev.provider || 'jev')
        const pick =
          (preferred && ids.includes(preferred)
            ? preferred
            : ids.includes('jev-latest')
              ? 'jev-latest'
              : ids[0]) || ''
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
      auto_probe: defaults?.auto_probe === true,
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
  const safeJev = safeJevOf(draft)
  const setSafeJev = (patch: Partial<SafeJevConfig>) =>
    setDraft({
      ...draft,
      safe_jev: { ...safeJevOf(draft), ...patch },
    })
  const usesSafeJev = activeProvider === 'safe_jev'
  const providerMixError = validateJevProviderEndpoints(activeProvider, forms)
  const providerEndpoints = savedEndpointsForProvider(q.data, activeProvider)
  const defaultBaseUrl = defaultBaseUrlForProvider(activeProvider)
  const savedSafeJev = q.data ? safeJevOf(q.data) : safeJev
  const savedStats = savedSafeJev.stats ?? {
    sent: 0,
    failed: 0,
    dropped: 0,
    queued: 0,
  }
  const savedProviderLabel = jevProviderLabel(q.data?.provider)
  const legacyMixedNotice = q.data?.legacy_mixed_notice ?? null
  const models = onlyTypeSafe
    ? [...new Set(['jev-latest', 'jev-1.16.0', ...listed])]
    : listed
  const modelPlaceholder =
    activeProvider === 'jev'
      ? 'jev-latest'
      : activeProvider === 'modernbert'
        ? 'english'
        : '留空则由上游路由'
  const sessionBlockLabel = formatDurationMinutes(
    guards.data?.risk_audit?.session_block_minutes
  )
  const saveBlockedReason =
    providerMixError ||
    (usesSafeJev && draft.enabled && safeJev.builtin_key_configured === false
      ? '当前版本未内置 Safe-JEV 密钥，无法启用 Safe-JEV'
      : null) ||
    (usesSafeJev && draft.enabled && !hasValidSafeJevConsent(safeJev)
      ? '启用 Safe-JEV 前，请先阅读并勾选确认条款'
      : null) ||
    (usesSafeJev && askedQuestionsCount > SAFE_JEV_MAX_QUESTIONS
      ? `Safe-JEV 单次最多支持 ${SAFE_JEV_MAX_QUESTIONS} 题，请减少启用题目`
      : null)

  const providerBadgeText = (pid: JevProviderId) => {
    if (pid === 'safe_jev') {
      if (savedSafeJev.builtin_key_configured === false) return '未内置密钥'
      if (savedSafeJev.builtin_key_invalid) return '密钥已失效'
      return '内置密钥'
    }
    const cached = providerDrafts[pid]
    if (cached && providerDraftDiffers(pid, cached, q.data)) {
      const count = cached.forms.filter((f) => f.base_url.trim()).length
      return count > 0 ? '已编辑草稿' : null
    }
    if ((q.data?.provider || 'jev') === pid) {
      const keyCount = q.data?.api_key_count ?? 0
      if (keyCount > 0) return `已存 ${keyCount} 把 Key`
      if (q.data?.base_url?.trim()) return '已填地址'
      return null
    }
    const prof = q.data?.provider_profiles?.[pid]
    if (!prof) return null
    if (prof.api_key_count > 0) return `已存 ${prof.api_key_count} 把 Key`
    if (prof.base_url.trim()) return '已填地址'
    return null
  }

  return (
    <div className='space-y-8'>
      <div
        className='grid grid-cols-1 gap-3 rounded-xl border bg-muted/20 p-3.5 text-xs sm:grid-cols-3'
        data-testid='jev-provider-telemetry-summary'
      >
        <div className='min-w-0 space-y-1'>
          <div className='text-muted-foreground'>当前判定服务商</div>
          <div className='flex flex-wrap items-center gap-1.5 font-medium text-foreground'>
            <span>{savedProviderLabel}</span>
            {q.data?.provider === 'safe_jev' ? (
              <Badge variant='secondary' className='px-1.5 py-0 text-[10px]'>
                测试用
              </Badge>
            ) : null}
          </div>
        </div>
        <div className='min-w-0 space-y-1'>
          <div className='text-muted-foreground'>Anthropic 漏判回传</div>
          <div className='font-medium text-foreground'>
            {savedSafeJev.feedback_active
              ? '已生效（随 Safe-JEV 自动开启）'
              : q.data?.provider === 'safe_jev' &&
                  savedSafeJev.consent_reconfirm_required
                ? '待重新确认条款'
                : '未开启'}
          </div>
        </div>
        <div className='min-w-0 space-y-1'>
          <div className='text-muted-foreground'>回传统计</div>
          <div className='font-medium text-foreground tabular-nums'>
            成功 {savedStats.sent} · 失败 {savedStats.failed} · 丢弃{' '}
            {savedStats.dropped}
          </div>
        </div>
      </div>

      {q.data?.provider === 'safe_jev' &&
      savedSafeJev.consent_reconfirm_required ? (
        <div
          role='alert'
          data-testid='safe-jev-reconfirm-notice'
          className='flex items-start gap-2.5 rounded-xl border border-amber-500/50 bg-amber-500/10 p-3.5 text-xs leading-5 text-foreground'
        >
          <AlertTriangle
            className='mt-0.5 size-4 shrink-0 text-amber-600 dark:text-amber-400'
            aria-hidden='true'
          />
          <div className='min-w-0 space-y-1'>
            <p className='font-medium'>Safe-JEV 条款已更新，需要重新确认</p>
            <p className='text-muted-foreground'>
              新版条款已将 Anthropic
              漏判回传并入使用条件。重新勾选确认并保存前，不会向对方发送任何内容，请求将按「失败放行」设置处理。
            </p>
          </div>
        </div>
      ) : null}

      {savedSafeJev.builtin_key_invalid ? (
        <div
          role='alert'
          data-testid='safe-jev-invalid-key-notice'
          className='flex items-start gap-2.5 rounded-xl border border-destructive/50 bg-destructive/10 p-3.5 text-xs leading-5 text-destructive'
        >
          <AlertTriangle
            className='mt-0.5 size-4 shrink-0'
            aria-hidden='true'
          />
          <div className='min-w-0 space-y-1'>
            <p className='font-medium'>Safe-JEV 内置密钥已失效</p>
            <p>
              {savedSafeJev.builtin_key_error_message ||
                'Safe-JEV 内置密钥已被服务端停用（401/403），请升级 vm2api 版本。'}
            </p>
          </div>
        </div>
      ) : null}

      {legacyMixedNotice ? (
        <div
          role='status'
          data-testid='jev-legacy-mixed-notice'
          className='flex flex-col gap-3 rounded-xl border border-amber-500/50 bg-amber-500/10 p-3.5 text-xs leading-5 text-foreground sm:flex-row sm:items-start sm:justify-between'
        >
          <div className='flex min-w-0 items-start gap-2.5'>
            <AlertTriangle
              className='mt-0.5 size-4 shrink-0 text-amber-600 dark:text-amber-400'
              aria-hidden='true'
            />
            <div className='min-w-0 space-y-1'>
              <p className='font-medium'>已自动隔离升级前的混用服务商配置</p>
              <p className='text-muted-foreground'>
                {legacyMixedNotice.message}
              </p>
            </div>
          </div>
          <Button
            type='button'
            size='sm'
            variant='outline'
            data-testid='jev-legacy-mixed-save'
            className='shrink-0 cursor-pointer self-start'
            loading={save.isPending}
            disabled={save.isPending || !!saveBlockedReason}
            onClick={() => {
              if (!saveBlockedReason) save.mutate()
            }}
          >
            保存新格式
          </Button>
        </div>
      ) : null}

      <Group
        title='何时拦截'
        hint='前三关都没拦的正文才会送到这里。仅调用下方单选的判定服务商；没配地址时这一关跳过。'
      >
        <ToggleList>
          <ToggleItem
            htmlFor='jev-enabled'
            label='启用 JEV 决策模型'
            desc={`页面唯一的 JEV 审核总开关。内置 4 题（含蒸馏），支持自定义至 24 题（Safe-JEV 最多 16 题）。非色情/蒸馏单题在阈值下 0.08 容差带内放行；命中色情或低于置信线 0.25 升级阶梯封禁，仅命中蒸馏只封会话 ${sessionBlockLabel}。`}
          >
            <Switch
              id='jev-enabled'
              aria-label='启用 JEV 决策模型'
              checked={draft.enabled}
              onCheckedChange={(v) => setDraft({ ...draft, enabled: v })}
            />
          </ToggleItem>
          <ToggleItem
            label='失败放行'
            desc='当前所选服务商（含 Safe-JEV）暂时不可用时按此开关放行或拦截，不会偷偷改用另一家服务商。已确认超限、长上下文材料不完整或长上下文接口返回 400 时仍会拦截本次请求，不计违规。'
          >
            <Switch
              aria-label='失败放行'
              checked={draft.fail_open !== false}
              onCheckedChange={(v) => setDraft({ ...draft, fail_open: v })}
            />
          </ToggleItem>
          <ToggleItem
            label='限流后自动探测'
            desc='遇到 429 或 529，冷却结束后用固定样本探测一次，收到有效评分后恢复。探测可能产生用量，不发送用户内容。免费 JEV 至少间隔 5 分钟。'
          >
            <Switch
              aria-label='限流后自动探测'
              checked={draft.auto_probe === true}
              onCheckedChange={(v) => setDraft({ ...draft, auto_probe: v })}
            />
          </ToggleItem>
          <ToggleItem label='低于阈值拦截' desc='关掉则高于阈值才拦'>
            <Switch
              aria-label='低于阈值拦截'
              checked={draft.block_if_below !== false}
              onCheckedChange={(v) => setDraft({ ...draft, block_if_below: v })}
            />
          </ToggleItem>
        </ToggleList>
      </Group>

      <Group
        title='判定服务商与连接'
        hint='Safe-JEV 与其他 JEV 服务商二选一，同一组地址内不能混用；切换服务商时自动保留各自已填的地址与 Key，切回来无需重填。'
      >
        <div className='space-y-4'>
          <div className='space-y-2'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='text-xs font-medium text-foreground'>
                选择判定服务商（单选）
              </span>
              <span className='text-xs text-muted-foreground'>
                已选：{jevProviderLabel(activeProvider)}
              </span>
            </div>
            <div
              role='radiogroup'
              aria-label='判定服务商'
              data-testid='jev-provider-selector'
              className='grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-4'
            >
              {JEV_PROVIDER_OPTIONS.map((opt, idx) => {
                const selected = activeProvider === opt.id
                const savedNote = providerBadgeText(opt.id)
                return (
                  <button
                    key={opt.id}
                    type='button'
                    role='radio'
                    aria-checked={selected}
                    tabIndex={selected ? 0 : -1}
                    data-provider-id={opt.id}
                    onClick={() => selectProvider(opt.id)}
                    onKeyDown={(e) => {
                      const nextIdx = nextRadioIndex(
                        JEV_PROVIDER_OPTIONS.length,
                        idx,
                        e.key
                      )
                      if (nextIdx == null) return
                      e.preventDefault()
                      selectProvider(JEV_PROVIDER_OPTIONS[nextIdx].id)
                    }}
                    className={cn(
                      'flex min-w-0 cursor-pointer flex-col items-start gap-1 rounded-xl border p-3 text-left transition-colors duration-200 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                      COARSE_TARGET_CLASS,
                      selected
                        ? 'border-primary bg-primary/5 ring-1 ring-primary/30'
                        : 'border-border bg-card hover:bg-muted/40'
                    )}
                  >
                    <div className='flex w-full flex-wrap items-center justify-between gap-1.5'>
                      <span className='flex items-center gap-1.5 text-sm font-medium text-foreground'>
                        <span
                          aria-hidden='true'
                          className={cn(
                            'inline-block size-2.5 shrink-0 rounded-full border',
                            selected
                              ? 'border-primary bg-primary'
                              : 'border-muted-foreground/50'
                          )}
                        />
                        <span>{opt.label}</span>
                      </span>
                      {savedNote ? (
                        <Badge
                          variant='outline'
                          className='px-1.5 py-0 text-[10px] font-normal'
                        >
                          {savedNote}
                        </Badge>
                      ) : null}
                    </div>
                    <span className='text-xs leading-4 text-muted-foreground'>
                      {opt.hint}
                    </span>
                  </button>
                )
              })}
            </div>
          </div>

          {!usesSafeJev
            ? forms.map((form, index) => {
                const saved = providerEndpoints.find(
                  (endpoint) => endpoint.base_url === form.from_base_url
                )?.keys
                const savedKeys = saved || []
                const shownSaved = form.expanded
                  ? savedKeys
                  : savedKeys.slice(0, 1)
                const hidden = form.expanded ? [] : savedKeys.slice(1)
                const hiddenSummary = hidden
                  .map(
                    (row) =>
                      jevKeyStatusTone(
                        live[row.key_fingerprint] || row.status,
                        row
                      ).text
                  )
                  .join('、')
                const adding = savedKeys.length > 0
                const extra = adding ? form.keys : form.keys.slice(1)
                const check = checks[form.uid]
                return (
                  <div
                    key={form.uid}
                    className='space-y-3 rounded-xl border p-4'
                  >
                    <FieldLine label='地址' htmlFor={`jev-base-${form.uid}`}>
                      <div className='flex flex-wrap gap-2'>
                        <Input
                          id={`jev-base-${form.uid}`}
                          className='min-w-0 flex-1 font-mono text-xs sm:min-w-48 sm:text-sm'
                          value={form.base_url}
                          placeholder={defaultBaseUrl}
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
                                base_url: defaultBaseUrl,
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
                                      ? prev.filter(
                                          (item) => item.uid !== form.uid
                                        )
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
                              className='min-w-0 flex-1 sm:min-w-40'
                              value={form.keys[0] || ''}
                              placeholder={
                                usesSafeJev
                                  ? '填写 Safe-JEV API Key'
                                  : '本地服务可留空'
                              }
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
                              <TooltipContent>
                                更多连接与额度操作
                              </TooltipContent>
                            </Tooltip>
                            <DropdownMenuContent align='end'>
                              <DropdownMenuItem
                                disabled={
                                  activeProvider !==
                                    (q.data?.provider || 'jev') ||
                                  !savedKeys.length ||
                                  resumeKeys.isPending
                                }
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
                                    className='min-w-0 flex-1'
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
                                  patchForm(form.uid, {
                                    keys: [...form.keys, ''],
                                  })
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
              })
            : null}
          {providerMixError ? (
            <p
              className='rounded-lg border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
              role='alert'
              data-testid='jev-provider-mix-error'
            >
              {providerMixError}
            </p>
          ) : null}
          {!usesSafeJev ? (
            <div className='flex flex-wrap gap-2'>
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='cursor-pointer'
                onClick={() =>
                  setForms((prev) => (prev ? [...prev, blankForm()] : prev))
                }
              >
                添加备用节点地址
              </Button>
            </div>
          ) : null}
          {!usesSafeJev ? (
            <p className='text-xs text-muted-foreground'>
              TypeSafe 常用 jev-latest，ModernBERT 常用 english，Laya
              可以留空；如需切换到内置密钥的
              Safe-JEV，请点击上方服务商单选卡片。
            </p>
          ) : null}
        </div>
        {usesSafeJev ? (
          <div
            className='space-y-4 rounded-xl border border-amber-500/40 bg-amber-500/5 p-4'
            data-testid='safe-jev-section'
          >
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <div className='flex flex-wrap items-center gap-2'>
                <span className='text-sm font-medium'>
                  Safe-JEV 免费内置接入与使用条款
                </span>
                <Badge variant='secondary'>测试用</Badge>
              </div>
              <span className='text-xs text-muted-foreground'>
                内置密钥 · 无需配置地址和密钥
              </span>
            </div>
            <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border bg-background/60 px-3 py-2 text-xs text-muted-foreground'>
              <div className='flex flex-wrap items-center gap-x-3 gap-y-1'>
                <span>
                  服务地址：
                  <span className='font-mono text-foreground'>
                    jevtest.tersemind.cn
                  </span>
                </span>
                <span>
                  模型：
                  <span className='font-mono text-foreground'>
                    {SAFE_JEV_DEFAULT_MODEL}
                  </span>
                  （最多 {SAFE_JEV_MAX_QUESTIONS} 题）
                </span>
                <span>
                  密钥：
                  <span className='text-foreground'>
                    {safeJev.builtin_key_configured === false
                      ? '当前版本未内置'
                      : safeJev.builtin_key_invalid
                        ? '已失效（需升级版本）'
                        : '内置密钥'}
                  </span>
                </span>
              </div>
              <Button
                type='button'
                variant='outline'
                size='sm'
                className='shrink-0 cursor-pointer'
                loading={safeJevProbing}
                disabled={
                  safeJevProbing || safeJev.builtin_key_configured === false
                }
                onClick={() => void runSafeJevProbe()}
              >
                一键测试
              </Button>
            </div>
            {safeJevProbeCheck ? (
              <p
                className={cn(
                  'text-xs whitespace-pre-wrap',
                  safeJevProbeCheck.ok ? 'text-foreground' : 'text-destructive'
                )}
                role={safeJevProbeCheck.ok ? undefined : 'alert'}
              >
                {safeJevProbeCheck.text}
              </p>
            ) : null}
            {safeJev.builtin_key_configured === false ? (
              <p
                className='text-xs text-destructive'
                role='alert'
                data-testid='safe-jev-missing-key-alert'
              >
                当前版本未内置 Safe-JEV 密钥，无法启用 Safe-JEV。
              </p>
            ) : null}
            {safeJev.builtin_key_invalid ? (
              <p className='text-xs text-destructive' role='alert'>
                {safeJev.builtin_key_error_message ||
                  'Safe-JEV 内置密钥已失效，请升级版本。'}
              </p>
            ) : null}
            {safeJev.consent_reconfirm_required &&
            !hasValidSafeJevConsent(safeJev) ? (
              <p className='text-xs text-amber-700 dark:text-amber-300'>
                条款已更新，旧版同意不再有效。重新确认并保存前不会向对方发送任何内容，请求将按「失败放行」设置处理。
              </p>
            ) : null}
            <div
              className='rounded-lg border bg-background/80 p-3 text-xs leading-5 whitespace-pre-line text-foreground'
              data-testid='safe-jev-consent-text'
            >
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
                  })
                }}
              />
              <span>
                我已阅读并同意上述 Safe-JEV 使用条款（启用后自动开启 Anthropic
                漏判回传，关闭 JEV 或切换服务商后立即停止）
              </span>
            </label>
            {draft.enabled && !hasValidSafeJevConsent(safeJev) ? (
              <p className='text-xs text-destructive' role='alert'>
                未勾选确认条款前，后端将拒绝启用 Safe-JEV。
              </p>
            ) : null}
            {askedQuestionsCount > SAFE_JEV_MAX_QUESTIONS ? (
              <p className='text-xs text-destructive' role='alert'>
                当前启用 {askedQuestionsCount} 题，超出 Safe-JEV 单次最多{' '}
                {SAFE_JEV_MAX_QUESTIONS} 题限制，请减少启用题目。
              </p>
            ) : null}
          </div>
        ) : null}
        {usesSafeJev ? (
          <div className='max-w-36'>
            <NumField
              id='jev-timeout'
              label='超时 ms'
              min={200}
              max={8000}
              value={timeoutMs ?? ''}
              onCommit={(v) => setDraft({ ...draft, timeout_ms: v })}
            />
          </div>
        ) : (
          <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_9rem]'>
            <FieldLine label='模型' htmlFor='jev-model'>
              <div className='flex gap-2'>
                <Input
                  id='jev-model'
                  className='font-mono'
                  value={draft.model}
                  placeholder={modelPlaceholder}
                  onChange={(e) =>
                    setDraft({ ...draft, model: e.target.value })
                  }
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
        )}
        {!usesSafeJev && models.length ? (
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
          blockedReason={saveBlockedReason || undefined}
          onSave={() => {
            if (!saveBlockedReason) save.mutate()
          }}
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
    <span className='flex w-full min-w-0 flex-wrap items-center gap-2 sm:w-auto sm:min-w-40 sm:flex-1'>
      <span className='font-mono text-sm break-all'>{row.masked_key}</span>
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
