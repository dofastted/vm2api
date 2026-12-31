import { Suspense, lazy, useEffect, useMemo, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  JevProfile,
  PoolRole,
  ProviderScope,
  SchedulerPool,
  SchedulerPoolDraft,
  SchedulerPoolMemberInput,
} from '@/types/panel-pools'
import { Lock, Plus, RotateCcw, Search, Server, X } from 'lucide-react'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { apiEndpointsQueryOptions } from '@/features/api-endpoints/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { buildCandidates } from './members-tab'
import { PoolModelSelector } from './pool-model-selector'
import {
  buildPoolPayload,
  candidateMatchesProviderScope,
  createDefaultPoolDraft,
  isPromptLockedProvider,
  JEV_PROFILE_LABELS,
  NODE_TYPE_LABELS,
  POOL_LOCKED_DEFAULTS,
  POOL_ROLE_LABELS,
  poolToDraft,
  PRESET_PLAN_TAGS,
  PROVIDER_SCOPE_LABELS,
  slugifyPoolName,
  utf8ByteLength,
  validatePoolPromptPolicy,
} from './pool-rules'

const LazyPoolFormTail = lazy(() =>
  import('./pool-form-tail').then((m) => ({ default: m.PoolFormTail }))
)

const PROVIDERS: ProviderScope[] = [
  'anthropic',
  'openai',
  'google',
  'api',
  'mixed',
]
const ROLES: PoolRole[] = [
  'primary',
  'standard',
  'overflow',
  'downgrade',
  'dedicated',
]
const JEV_PROFILES: JevProfile[] = [
  'inherit_global',
  'enforce',
  'downgrade_only',
  'bypass_trusted',
]

const COARSE_HIT =
  'pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

const NUM_SPECS = {
  sort_order: [-10000, 10000, 0],
  session_busy_wait_ms: [0, 30000, POOL_LOCKED_DEFAULTS.session_busy_wait_ms],
  session_queue_max: [1, 128, POOL_LOCKED_DEFAULTS.session_queue_max],
  session_queue_timeout_ms: [
    1000,
    300000,
    POOL_LOCKED_DEFAULTS.session_queue_timeout_ms,
  ],
} as const

type NumFieldKey = keyof typeof NUM_SPECS
type NumTexts = Record<NumFieldKey, string>

function parseClampedInt(
  raw: string,
  [min, max, def]: readonly [number, number, number]
): number {
  const s = raw.trim()
  const n = Number(s)
  return s && Number.isFinite(n)
    ? Math.min(max, Math.max(min, Math.trunc(n)))
    : def
}

function numTextsFromDraft(d: SchedulerPoolDraft): NumTexts {
  return {
    sort_order: String(d.sort_order),
    session_busy_wait_ms: String(d.session_busy_wait_ms),
    session_queue_max: String(d.session_queue_max),
    session_queue_timeout_ms: String(d.session_queue_timeout_ms),
  }
}

function SelectField<T extends string>({
  id,
  label,
  value,
  disabled,
  options,
  labels,
  onValueChange,
  className,
}: {
  id: string
  label: string
  value: T
  disabled?: boolean
  options: readonly T[]
  labels: Record<T, string>
  onValueChange: (v: T) => void
  className?: string
}) {
  return (
    <div className={className ? `space-y-1.5 ${className}` : 'space-y-1.5'}>
      <Label htmlFor={id}>{label}</Label>
      <Select
        value={value}
        disabled={disabled}
        onValueChange={(v) => onValueChange(v as T)}
      >
        <SelectTrigger id={id}>
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {options.map((opt) => (
            <SelectItem key={opt} value={opt}>
              {labels[opt]}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
    </div>
  )
}

export function PoolFormDialog({
  mode,
  open,
  onOpenChange,
  initial,
  defaultOverrides,
  pending,
  onSubmit,
}: {
  mode: 'create' | 'edit'
  open: boolean
  onOpenChange: (open: boolean) => void
  initial?: SchedulerPool | null
  defaultOverrides?: Partial<SchedulerPoolDraft>
  pending: boolean
  onSubmit: (payload: Record<string, unknown>) => void
}) {
  const defaultOverridesRef = useRef(defaultOverrides)
  defaultOverridesRef.current = defaultOverrides
  const [draft, setDraftRaw] = useState<SchedulerPoolDraft>(() =>
    createDefaultPoolDraft(defaultOverrides)
  )
  const [slugTouched, setSlugTouched] = useState(false)
  const [customTag, setCustomTag] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [zeroConfirmOpen, setZeroConfirmOpen] = useState(false)
  const [discardOpen, setDiscardOpen] = useState(false)
  const [selectedNodeKeys, setSelectedNodeKeys] = useState<string[]>([])
  const [membersTouched, setMembersTouched] = useState(false)
  const [memberSearch, setMemberSearch] = useState('')
  const [nameTouched, setNameTouched] = useState(false)
  const [promptTouched, setPromptTouched] = useState(false)
  const [submitted, setSubmitted] = useState(false)
  const [dirty, setDirty] = useState(false)
  const [numTexts, setNumTexts] = useState<NumTexts>(() =>
    numTextsFromDraft(createDefaultPoolDraft(defaultOverrides))
  )
  const nameInputRef = useRef<HTMLInputElement>(null)
  const promptTextRef = useRef<HTMLTextAreaElement>(null)
  const errorAlertRef = useRef<HTMLDivElement>(null)
  const initSessionKeyRef = useRef<string | null>(null)

  const vmsQ = useQuery({ ...vmsListQueryOptions(), enabled: open })
  const geminiQ = useQuery({ ...geminiInventoryOptions(), enabled: open })
  const endpointsQ = useQuery({
    ...apiEndpointsQueryOptions(),
    enabled: open,
  })

  const candidates = useMemo(
    () =>
      buildCandidates(
        vmsQ.data?.items || [],
        geminiQ.data?.environments || [],
        endpointsQ.data?.items || []
      ),
    [vmsQ.data?.items, geminiQ.data?.environments, endpointsQ.data?.items]
  )

  const platformCandidates = useMemo(
    () =>
      candidates.filter((c) =>
        candidateMatchesProviderScope(c, draft.provider_scope)
      ),
    [candidates, draft.provider_scope]
  )

  const filteredCandidates = useMemo(() => {
    const q = memberSearch.trim().toLowerCase()
    if (!q) return platformCandidates
    return platformCandidates.filter((c) =>
      `${c.name} ${c.node_id} ${c.email || ''}`.toLowerCase().includes(q)
    )
  }, [platformCandidates, memberSearch])

  const targetSessionKey = !open
    ? null
    : mode === 'edit'
      ? initial
        ? `edit:${initial.id}`
        : null
      : 'create'

  useEffect(() => {
    if (!targetSessionKey) {
      if (!open) initSessionKeyRef.current = null
      return
    }
    if (initSessionKeyRef.current === targetSessionKey) return
    initSessionKeyRef.current = targetSessionKey
    setError(null)
    setCustomTag('')
    setZeroConfirmOpen(false)
    setDiscardOpen(false)
    setMemberSearch('')
    setMembersTouched(false)
    setNameTouched(false)
    setPromptTouched(false)
    setSubmitted(false)
    setDirty(false)
    const nextDraft =
      mode === 'edit' && initial
        ? poolToDraft(initial)
        : createDefaultPoolDraft(defaultOverridesRef.current)
    const nextKeys =
      mode === 'edit' && initial
        ? (initial.members || []).map((m) => `${m.node_type}:${m.node_id}`)
        : []
    setDraftRaw(nextDraft)
    setSelectedNodeKeys(nextKeys)
    setSlugTouched(mode === 'edit' && !!initial)
    setNumTexts(numTextsFromDraft(nextDraft))
  }, [open, targetSessionKey, mode, initial])

  const setDraft: typeof setDraftRaw = (next) => {
    setDirty(true)
    setDraftRaw(next)
  }

  const numInputProps = (key: NumFieldKey) => ({
    value: numTexts[key],
    onChange: (e: { target: { value: string } }) => {
      setDirty(true)
      setNumTexts((prev) => ({ ...prev, [key]: e.target.value }))
    },
    onBlur: () => {
      const next =
        key === 'session_busy_wait_ms' &&
        draft.session_overflow_policy === 'spill_immediately'
          ? 0
          : parseClampedInt(numTexts[key], NUM_SPECS[key])
      setNumTexts((prev) => ({ ...prev, [key]: String(next) }))
      setDraftRaw((prev) => ({ ...prev, [key]: next }))
    },
  })

  const requestClose = () => {
    if (pending) return
    if (dirty) {
      setDiscardOpen(true)
      return
    }
    onOpenChange(false)
  }

  const promptLocked = isPromptLockedProvider(draft.provider_scope)
  const promptValidation = validatePoolPromptPolicy({
    provider_scope: draft.provider_scope,
    system_prompt_mode: draft.system_prompt_mode,
    system_prompt_text: draft.system_prompt_text,
  })
  const promptBytes = utf8ByteLength(draft.system_prompt_text)

  const handleProviderChange = (next: ProviderScope) => {
    const locked = isPromptLockedProvider(next)
    setDraft((prev) => ({
      ...prev,
      provider_scope: next,
      ...(locked
        ? {
            system_prompt_mode: 'passthrough',
            system_prompt_text: '',
            prompt_mask_mode: 'off',
            thinking_signature_replace_mode: 'inherit',
            allow_cross_prompt_fallback: false,
          }
        : prev.system_prompt_mode === 'passthrough' && mode === 'create'
          ? {
              system_prompt_mode: 'inherit_global',
              prompt_mask_mode: 'inherit',
              thinking_signature_replace_mode: 'inherit',
            }
          : {}),
    }))
    if (candidates.length > 0 && selectedNodeKeys.length > 0) {
      const validKeys = new Set(
        candidates
          .filter((c) => candidateMatchesProviderScope(c, next))
          .map((c) => c.node_key)
      )
      const pruned = selectedNodeKeys.filter((k) => validKeys.has(k))
      if (pruned.length !== selectedNodeKeys.length) {
        setSelectedNodeKeys(pruned)
        setMembersTouched(true)
      }
    }
  }

  const toggleMemberKey = (nodeKey: string) => {
    setDirty(true)
    setMembersTouched(true)
    setSelectedNodeKeys((prev) =>
      prev.includes(nodeKey)
        ? prev.filter((k) => k !== nodeKey)
        : [...prev, nodeKey]
    )
  }

  const selectAllPlatformMembers = () => {
    const allKeys = platformCandidates.map((c) => c.node_key)
    setDirty(true)
    setMembersTouched(true)
    setSelectedNodeKeys((prev) => [...new Set([...prev, ...allKeys])])
  }

  const clearSelectedMembers = () => {
    setDirty(true)
    setMembersTouched(true)
    setSelectedNodeKeys([])
  }

  const toggleTag = (tag: string) => {
    const clean = tag.trim()
    if (!clean) return
    setDraft((prev) => ({
      ...prev,
      plan_tags: prev.plan_tags.includes(clean)
        ? prev.plan_tags.filter((t) => t !== clean)
        : [...prev.plan_tags, clean],
    }))
  }

  const addCustomTag = () => {
    const clean = customTag.trim()
    if (!clean) return
    if (!draft.plan_tags.includes(clean)) {
      setDraft((prev) => ({ ...prev, plan_tags: [...prev.plan_tags, clean] }))
    }
    setCustomTag('')
  }

  const resolveNumericDraft = (): SchedulerPoolDraft => ({
    ...draft,
    sort_order: parseClampedInt(numTexts.sort_order, NUM_SPECS.sort_order),
    session_busy_wait_ms:
      draft.session_overflow_policy === 'spill_immediately'
        ? 0
        : parseClampedInt(
            numTexts.session_busy_wait_ms,
            NUM_SPECS.session_busy_wait_ms
          ),
    session_queue_max: parseClampedInt(
      numTexts.session_queue_max,
      NUM_SPECS.session_queue_max
    ),
    session_queue_timeout_ms: parseClampedInt(
      numTexts.session_queue_timeout_ms,
      NUM_SPECS.session_queue_timeout_ms
    ),
  })

  const submitPayload = () => {
    try {
      const normalizedDraft = resolveNumericDraft()
      setDraftRaw(normalizedDraft)
      setNumTexts(numTextsFromDraft(normalizedDraft))
      const payload = buildPoolPayload(normalizedDraft)
      if (mode === 'create' ? selectedNodeKeys.length > 0 : membersTouched) {
        const existingMap = new Map(
          (initial?.members || []).map((m) => [
            `${m.node_type}:${m.node_id}`,
            m,
          ])
        )
        const candByKey = new Map(candidates.map((c) => [c.node_key, c]))
        const members: SchedulerPoolMemberInput[] = selectedNodeKeys.map(
          (key, idx) => {
            const existing = existingMap.get(key)
            if (existing) {
              return {
                node_type: existing.node_type,
                node_id: existing.node_id,
                enabled: existing.enabled !== false,
                member_role: existing.member_role,
                weight_tier_override: existing.weight_tier_override ?? null,
                sub_weight_override: existing.sub_weight_override ?? null,
                prompt_mask_override: existing.prompt_mask_override ?? null,
                member_order: idx,
              }
            }
            const cand = candByKey.get(key)
            const [fallbackType, ...rest] = key.split(':')
            return {
              node_type: (cand?.node_type ||
                fallbackType) as SchedulerPoolMemberInput['node_type'],
              node_id: cand?.node_id || rest.join(':'),
              enabled: true,
              member_role: 'active',
              weight_tier_override: null,
              sub_weight_override: null,
              prompt_mask_override: null,
              member_order: idx,
            }
          }
        )
        payload.members = members
      }
      setError(null)
      onSubmit(payload)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    }
  }

  const handleSave = () => {
    setSubmitted(true)
    if (!draft.name.trim()) {
      setError('分组池名称不能为空')
      nameInputRef.current?.focus()
      return
    }
    if (!promptValidation.ok) {
      setError(promptValidation.message || 'Prompt 策略无效')
      if (promptTextRef.current) promptTextRef.current.focus()
      else errorAlertRef.current?.focus()
      return
    }
    const enablingZero =
      !promptLocked &&
      draft.system_prompt_mode === 'zero_inject' &&
      (mode === 'create' || initial?.system_prompt_mode !== 'zero_inject')
    if (enablingZero) {
      setZeroConfirmOpen(true)
      return
    }
    submitPayload()
  }

  const showNameError = (nameTouched || submitted) && !draft.name.trim()
  const showPromptError = (promptTouched || submitted) && !promptValidation.ok

  return (
    <>
      <Dialog
        open={open}
        onOpenChange={(v) => {
          if (v) {
            if (!pending) onOpenChange(true)
            return
          }
          requestClose()
        }}
      >
        <DialogContent className='flex max-h-[90dvh] flex-col overflow-hidden sm:max-w-2xl'>
          <DialogHeader>
            <DialogTitle>
              {mode === 'create'
                ? '新建分组池'
                : `编辑分组池 · ${initial?.name || initial?.id || ''}`}
            </DialogTitle>
            <DialogDescription>
              全 Provider
              分组池配置。默认启用「短等后切」（wait_then_spill，5000ms）与 1
              周设备粘性 + 24 小时会话粘性。
            </DialogDescription>
          </DialogHeader>

          <form
            noValidate
            autoComplete='off'
            onSubmit={(e) => {
              e.preventDefault()
              if (!pending) handleSave()
            }}
            className='flex min-h-0 flex-1 flex-col gap-4 overflow-hidden'
          >
            <div className='min-h-0 flex-1 space-y-5 overflow-y-auto pr-1'>
              {error ? (
                <Alert
                  ref={errorAlertRef}
                  tabIndex={-1}
                  variant='destructive'
                  role='alert'
                >
                  <AlertTitle>校验未通过</AlertTitle>
                  <AlertDescription>{error}</AlertDescription>
                </Alert>
              ) : null}

              <section className='grid gap-3 max-md:grid-cols-[minmax(0,1fr)] sm:grid-cols-2'>
                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-name'>名称 *</Label>
                  <Input
                    ref={nameInputRef}
                    id='pool-form-name'
                    required
                    aria-invalid={showNameError ? 'true' : 'false'}
                    aria-describedby={
                      showNameError ? 'pool-form-name-error' : undefined
                    }
                    placeholder='例如：Anthropic 官方提示词首选池'
                    value={draft.name}
                    disabled={pending}
                    onBlur={() => setNameTouched(true)}
                    onChange={(e) => {
                      const name = e.target.value
                      setDraft((prev) => ({
                        ...prev,
                        name,
                        ...(slugTouched ? {} : { slug: slugifyPoolName(name) }),
                      }))
                    }}
                  />
                  {showNameError ? (
                    <p
                      id='pool-form-name-error'
                      className='text-xs text-destructive'
                    >
                      分组池名称不能为空
                    </p>
                  ) : null}
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-slug'>Slug 标识</Label>
                  <Input
                    id='pool-form-slug'
                    placeholder='anthropic-official-primary'
                    className='font-mono text-xs'
                    value={draft.slug}
                    disabled={pending}
                    onChange={(e) => {
                      setSlugTouched(true)
                      setDraft((prev) => ({ ...prev, slug: e.target.value }))
                    }}
                  />
                </div>

                <SelectField
                  id='pool-form-provider'
                  label='Provider 范围 *'
                  value={draft.provider_scope}
                  disabled={pending}
                  options={PROVIDERS}
                  labels={PROVIDER_SCOPE_LABELS}
                  onValueChange={handleProviderChange}
                />

                <SelectField
                  id='pool-form-role'
                  label='池角色'
                  value={draft.pool_role}
                  disabled={pending}
                  options={ROLES}
                  labels={POOL_ROLE_LABELS}
                  onValueChange={(pool_role) =>
                    setDraft((prev) => ({ ...prev, pool_role }))
                  }
                />

                <SelectField
                  id='pool-form-jev'
                  label='JEV 前置拦截策略'
                  value={draft.jev_profile}
                  disabled={pending}
                  options={JEV_PROFILES}
                  labels={JEV_PROFILE_LABELS}
                  onValueChange={(jev_profile) =>
                    setDraft((prev) => ({ ...prev, jev_profile }))
                  }
                />

                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-sort'>展示排序号</Label>
                  <Input
                    id='pool-form-sort'
                    type='number'
                    min={-10000}
                    max={10000}
                    disabled={pending}
                    {...numInputProps('sort_order')}
                  />
                </div>

                <div className='space-y-1.5 sm:col-span-2'>
                  <Label htmlFor='pool-form-desc'>说明</Label>
                  <Input
                    id='pool-form-desc'
                    placeholder='描述该分组池的业务用途、套餐归属或客户群体'
                    value={draft.description}
                    disabled={pending}
                    onChange={(e) =>
                      setDraft((prev) => ({
                        ...prev,
                        description: e.target.value,
                      }))
                    }
                  />
                </div>
              </section>

              {/* 平台入池账号与可用模型范围 */}
              <fieldset className='space-y-2.5 rounded-lg border p-3'>
                <legend className='flex items-center gap-1.5 text-xs font-medium'>
                  <Server
                    className='size-3.5 text-muted-foreground'
                    aria-hidden='true'
                  />
                  入池账号 / 槽位选择（
                  {PROVIDER_SCOPE_LABELS[draft.provider_scope]}）
                  <Badge
                    variant='secondary'
                    className='font-mono text-[10px] tabular-nums'
                  >
                    已选 {selectedNodeKeys.length} / {platformCandidates.length}
                  </Badge>
                </legend>
                <div className='flex flex-wrap items-center justify-end gap-1.5'>
                  <Button
                    type='button'
                    size='sm'
                    variant='outline'
                    className='h-6 px-2 text-[11px]'
                    disabled={pending || platformCandidates.length === 0}
                    onClick={selectAllPlatformMembers}
                  >
                    全选当前平台
                  </Button>
                  <Button
                    type='button'
                    size='sm'
                    variant='ghost'
                    className='h-6 px-2 text-[11px]'
                    disabled={pending || selectedNodeKeys.length === 0}
                    onClick={clearSelectedMembers}
                  >
                    <RotateCcw className='size-3' aria-hidden='true' />
                    清空已选
                  </Button>
                </div>

                <div className='relative'>
                  <Search
                    className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
                    aria-hidden='true'
                  />
                  <Input
                    type='search'
                    aria-label='搜索入池账号或槽位'
                    value={memberSearch}
                    placeholder='搜索账号名称、邮箱或槽位 ID…'
                    className='h-7 pl-8 text-xs'
                    disabled={pending}
                    onChange={(e) => setMemberSearch(e.target.value)}
                    onKeyDown={(event) => {
                      if (
                        event.key === 'Enter' &&
                        !event.nativeEvent.isComposing &&
                        event.keyCode !== 229
                      ) {
                        event.preventDefault()
                      }
                    }}
                  />
                </div>

                <div className='max-h-40 space-y-1 overflow-y-auto rounded-md border bg-muted/20 p-1.5'>
                  {filteredCandidates.length === 0 ? (
                    <p className='py-2 text-center text-xs text-muted-foreground'>
                      {vmsQ.isPending ||
                      geminiQ.isPending ||
                      endpointsQ.isPending
                        ? '加载当前平台可用账号中…'
                        : '当前平台下暂无可入池账号（可先创建池后再于详情页加入）。'}
                    </p>
                  ) : (
                    filteredCandidates.map((c) => {
                      const checked = selectedNodeKeys.includes(c.node_key)
                      return (
                        <label
                          key={c.node_key}
                          className='flex cursor-pointer items-center justify-between gap-2 rounded px-2 py-1 text-xs hover:bg-background/80'
                        >
                          <span className='flex min-w-0 items-center gap-2'>
                            <Checkbox
                              checked={checked}
                              disabled={pending}
                              onCheckedChange={() =>
                                toggleMemberKey(c.node_key)
                              }
                            />
                            <span className='truncate font-medium'>
                              {c.name}
                            </span>
                            {c.email ? (
                              <span className='hidden truncate text-[11px] text-muted-foreground sm:inline'>
                                {c.email}
                              </span>
                            ) : null}
                          </span>
                          <span className='flex shrink-0 items-center gap-1.5'>
                            <Badge
                              variant='outline'
                              className='px-1.5 py-0 text-[10px]'
                            >
                              {NODE_TYPE_LABELS[c.node_type]}
                            </Badge>
                            <span
                              className={`text-[10px] ${
                                c.healthy
                                  ? 'text-[color:var(--status-ok)]'
                                  : 'text-muted-foreground'
                              }`}
                            >
                              {c.healthy ? '可用' : '受限'}
                            </span>
                          </span>
                        </label>
                      )
                    })
                  )}
                </div>
                <p className='text-[11px] text-muted-foreground'>
                  同一账号可按需复用到不同提示词 /
                  模型策略分组池；更细的权重覆写与主备编排可在创建后于详情页调整。
                </p>
              </fieldset>

              <PoolModelSelector
                value={draft.allowed_models}
                onChange={(allowed_models) =>
                  setDraft((prev) => ({ ...prev, allowed_models }))
                }
                providerScope={draft.provider_scope}
                disabled={pending}
              />

              {/* 套餐标签 */}
              <fieldset className='space-y-2 rounded-lg border p-3'>
                <legend className='text-xs font-medium'>
                  套餐标签（plan_tags）
                </legend>
                <div className='flex flex-wrap gap-1.5'>
                  {PRESET_PLAN_TAGS.map((tag) => {
                    const active = draft.plan_tags.includes(tag)
                    return (
                      <button
                        key={tag}
                        type='button'
                        aria-pressed={active}
                        disabled={pending}
                        onClick={() => toggleTag(tag)}
                        className={`relative min-h-6 cursor-pointer rounded-md border px-2 py-0.5 font-mono text-xs transition-colors max-md:min-h-11 max-md:min-w-11 max-md:px-3 ${COARSE_HIT} ${
                          active
                            ? 'border-primary bg-primary text-primary-foreground'
                            : 'border-border bg-background text-muted-foreground hover:border-primary/50 hover:text-foreground'
                        }`}
                      >
                        {tag}
                      </button>
                    )
                  })}
                </div>
                {draft.plan_tags.filter(
                  (t) => !(PRESET_PLAN_TAGS as readonly string[]).includes(t)
                ).length > 0 ? (
                  <div className='flex flex-wrap gap-2.5 gap-y-2 pt-1 pointer-coarse:gap-3.5 pointer-coarse:gap-y-3'>
                    {draft.plan_tags
                      .filter(
                        (t) =>
                          !(PRESET_PLAN_TAGS as readonly string[]).includes(t)
                      )
                      .map((tag) => (
                        <Badge
                          key={tag}
                          variant='secondary'
                          className='h-6 gap-1 overflow-visible py-0 ps-2 pe-0.5 max-md:h-11 max-md:ps-3'
                        >
                          {tag}
                          <Tooltip>
                            <TooltipTrigger asChild>
                              <button
                                type='button'
                                aria-label={`移除标签 ${tag}`}
                                className={`relative inline-flex size-6 cursor-pointer items-center justify-center rounded-xs text-muted-foreground transition-colors hover:text-destructive ${COARSE_HIT}`}
                                onClick={() => toggleTag(tag)}
                              >
                                <X className='size-3' aria-hidden='true' />
                              </button>
                            </TooltipTrigger>
                            <TooltipContent>移除标签</TooltipContent>
                          </Tooltip>
                        </Badge>
                      ))}
                  </div>
                ) : null}
                <div className='flex items-center gap-2 pt-1'>
                  <Input
                    aria-label='自定义套餐标签'
                    value={customTag}
                    placeholder='添加自定义套餐标签，如 vip_tier1'
                    className='h-8 max-w-xs text-xs'
                    disabled={pending}
                    onChange={(e) => setCustomTag(e.target.value)}
                    onKeyDown={(event) => {
                      if (consumeSubmitEnter(event)) {
                        addCustomTag()
                      }
                    }}
                  />
                  <Button
                    type='button'
                    size='sm'
                    variant='outline'
                    disabled={pending || !customTag.trim()}
                    onClick={addCustomTag}
                  >
                    <Plus className='size-3.5' aria-hidden='true' />
                    添加标签
                  </Button>
                </div>
              </fieldset>

              {open ? (
                <Suspense fallback={null}>
                  <LazyPoolFormTail
                    mode={mode}
                    draft={draft}
                    pending={pending}
                    promptLocked={promptLocked}
                    promptValidation={promptValidation}
                    promptBytes={promptBytes}
                    showPromptError={showPromptError}
                    promptTextRef={promptTextRef}
                    lockIcon={<Lock className='size-3.5 shrink-0' />}
                    SelectField={SelectField}
                    setPromptTouched={setPromptTouched}
                    setDraft={setDraft}
                    numTexts={numTexts}
                    setNumTexts={setNumTexts}
                    numInputProps={numInputProps}
                    parseClampedInt={parseClampedInt}
                    zeroConfirmOpen={zeroConfirmOpen}
                    setZeroConfirmOpen={setZeroConfirmOpen}
                    onZeroConfirm={submitPayload}
                  />
                </Suspense>
              ) : null}
            </div>

            <DialogFooter>
              <Button
                type='button'
                variant='outline'
                disabled={pending}
                onClick={requestClose}
              >
                取消
              </Button>
              <Button type='submit' disabled={pending} loading={pending}>
                {mode === 'create' ? '创建分组池' : '保存修改'}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
      <ConfirmDialog
        open={discardOpen}
        onOpenChange={setDiscardOpen}
        title='放弃未保存的改动？'
        desc='分组池表单里有改动尚未保存，关闭后修改将丢失。'
        confirmText='放弃并关闭'
        cancelBtnText='继续编辑'
        destructive
        handleConfirm={() => {
          setDiscardOpen(false)
          onOpenChange(false)
        }}
      />
    </>
  )
}
