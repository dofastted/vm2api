import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type {
  IntraTierStrategy,
  JevProfile,
  PoolRole,
  PromptMaskMode,
  ProviderScope,
  SchedulerPool,
  SchedulerPoolDraft,
  SchedulerPoolMemberInput,
  SessionOverflowPolicy,
  SystemPromptMode,
  SystemPromptPreset,
} from '@/types/panel-pools'
import { Lock, Plus, Search, Server, X } from 'lucide-react'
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
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { apiEndpointsQueryOptions } from '@/features/api-endpoints/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-environments'
import {
  ZeroInjectConfirmDialog,
  ZeroInjectNotice,
} from '@/features/system/zero-inject-warning'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { buildCandidates } from './members-tab'
import { PoolModelSelector } from './pool-model-selector'
import {
  buildPoolPayload,
  candidateMatchesProviderScope,
  CLIENT_SYSTEM_POLICY_LABELS,
  createDefaultPoolDraft,
  INTRA_TIER_STRATEGY_LABELS,
  isPromptLockedProvider,
  JEV_PROFILE_LABELS,
  MACHINE_TTL_MAX_SECONDS,
  MACHINE_TTL_MIN_SECONDS,
  NODE_TYPE_LABELS,
  POOL_LOCKED_DEFAULTS,
  POOL_ROLE_LABELS,
  PROMPT_MASK_MODE_LABELS,
  poolToDraft,
  PRESET_PLAN_TAGS,
  PROVIDER_SCOPE_LABELS,
  SESSION_OVERFLOW_POLICY_LABELS,
  SESSION_TTL_MAX_SECONDS,
  SESSION_TTL_MIN_SECONDS,
  slugifyPoolName,
  SYSTEM_PROMPT_MAX_BYTES,
  SYSTEM_PROMPT_MODE_LABELS,
  SYSTEM_PROMPT_PRESET_LABELS,
  utf8ByteLength,
  validatePoolPromptPolicy,
} from './pool-rules'
import { TtlDurationInput } from './ttl-input'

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
const PROMPT_MODES: SystemPromptMode[] = [
  'official',
  'zero_inject',
  'override',
  'append',
  'passthrough',
  'inherit_global',
]
const JEV_PROFILES: JevProfile[] = [
  'inherit_global',
  'enforce',
  'downgrade_only',
  'bypass_trusted',
]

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
  const [draft, setDraft] = useState<SchedulerPoolDraft>(() =>
    createDefaultPoolDraft(defaultOverrides)
  )
  const [slugTouched, setSlugTouched] = useState(false)
  const [customTag, setCustomTag] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [zeroConfirmOpen, setZeroConfirmOpen] = useState(false)
  const [selectedNodeKeys, setSelectedNodeKeys] = useState<string[]>([])
  const [membersTouched, setMembersTouched] = useState(false)
  const [memberSearch, setMemberSearch] = useState('')
  const [nameTouched, setNameTouched] = useState(false)
  const [promptTouched, setPromptTouched] = useState(false)
  const [submitted, setSubmitted] = useState(false)
  const nameInputRef = useRef<HTMLInputElement>(null)
  const promptTextRef = useRef<HTMLTextAreaElement>(null)
  const errorAlertRef = useRef<HTMLDivElement>(null)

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

  useEffect(() => {
    if (!open) return
    setError(null)
    setCustomTag('')
    setZeroConfirmOpen(false)
    setMemberSearch('')
    setMembersTouched(false)
    setNameTouched(false)
    setPromptTouched(false)
    setSubmitted(false)
    if (mode === 'edit' && initial) {
      setDraft(poolToDraft(initial))
      setSelectedNodeKeys(
        (initial.members || []).map((m) => `${m.node_type}:${m.node_id}`)
      )
      setSlugTouched(true)
    } else {
      setDraft(createDefaultPoolDraft(defaultOverridesRef.current))
      setSelectedNodeKeys([])
      setSlugTouched(false)
    }
  }, [open, mode, initial])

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
            allow_cross_prompt_fallback: false,
          }
        : prev.system_prompt_mode === 'passthrough' && mode === 'create'
          ? {
              system_prompt_mode: 'inherit_global',
              prompt_mask_mode: 'inherit',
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
    setMembersTouched(true)
    setSelectedNodeKeys((prev) =>
      prev.includes(nodeKey)
        ? prev.filter((k) => k !== nodeKey)
        : [...prev, nodeKey]
    )
  }

  const selectAllPlatformMembers = () => {
    const allKeys = platformCandidates.map((c) => c.node_key)
    setMembersTouched(true)
    setSelectedNodeKeys((prev) => [...new Set([...prev, ...allKeys])])
  }

  const clearSelectedMembers = () => {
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

  const submitPayload = () => {
    try {
      const payload = buildPoolPayload(draft)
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
      <Dialog open={open} onOpenChange={(v) => !pending && onOpenChange(v)}>
        <DialogContent className='flex max-h-[90dvh] flex-col overflow-hidden sm:max-w-2xl'>
          <DialogHeader>
            <DialogTitle>
              {mode === 'create'
                ? '新建分组池'
                : `编辑分组池 · ${initial?.name || initial?.id || ''}`}
            </DialogTitle>
            <DialogDescription>
              全 Provider
              分组池配置。默认启用「满了就换」（spill_immediately，零干等）与 1
              周设备粘性 + 24 小时会话粘性。
            </DialogDescription>
          </DialogHeader>

          <form
            noValidate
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

              <section className='grid gap-3 sm:grid-cols-2'>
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

                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-provider'>Provider 范围 *</Label>
                  <Select
                    value={draft.provider_scope}
                    disabled={pending}
                    onValueChange={(v) =>
                      handleProviderChange(v as ProviderScope)
                    }
                  >
                    <SelectTrigger id='pool-form-provider'>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {PROVIDERS.map((scope) => (
                        <SelectItem key={scope} value={scope}>
                          {PROVIDER_SCOPE_LABELS[scope]}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-role'>池角色</Label>
                  <Select
                    value={draft.pool_role}
                    disabled={pending}
                    onValueChange={(v) =>
                      setDraft((prev) => ({
                        ...prev,
                        pool_role: v as PoolRole,
                      }))
                    }
                  >
                    <SelectTrigger id='pool-form-role'>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {ROLES.map((role) => (
                        <SelectItem key={role} value={role}>
                          {POOL_ROLE_LABELS[role]}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-jev'>JEV 前置拦截策略</Label>
                  <Select
                    value={draft.jev_profile}
                    disabled={pending}
                    onValueChange={(v) =>
                      setDraft((prev) => ({
                        ...prev,
                        jev_profile: v as JevProfile,
                      }))
                    }
                  >
                    <SelectTrigger id='pool-form-jev'>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {JEV_PROFILES.map((profile) => (
                        <SelectItem key={profile} value={profile}>
                          {JEV_PROFILE_LABELS[profile]}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>

                <div className='space-y-1.5'>
                  <Label htmlFor='pool-form-sort'>展示排序号</Label>
                  <Input
                    id='pool-form-sort'
                    type='number'
                    value={draft.sort_order}
                    disabled={pending}
                    onChange={(e) =>
                      setDraft((prev) => ({
                        ...prev,
                        sort_order: Number(e.target.value) || 0,
                      }))
                    }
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
                <div className='flex flex-wrap items-center justify-between gap-2'>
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
                      已选 {selectedNodeKeys.length} /{' '}
                      {platformCandidates.length}
                    </Badge>
                  </legend>
                  <div className='flex items-center gap-1.5'>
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
                      清空
                    </Button>
                  </div>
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
                        className={`relative min-h-6 cursor-pointer rounded-md border px-2 py-0.5 font-mono text-xs transition-colors pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2 ${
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
                  <div className='flex flex-wrap gap-1.5 pt-1'>
                    {draft.plan_tags
                      .filter(
                        (t) =>
                          !(PRESET_PLAN_TAGS as readonly string[]).includes(t)
                      )
                      .map((tag) => (
                        <Badge key={tag} variant='secondary' className='gap-1'>
                          {tag}
                          <button
                            type='button'
                            aria-label={`移除标签 ${tag}`}
                            className='relative inline-flex size-4 cursor-pointer items-center justify-center rounded-xs after:absolute after:top-1/2 after:left-1/2 after:min-h-6 after:min-w-6 after:-translate-x-1/2 after:-translate-y-1/2 hover:text-destructive pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11'
                            onClick={() => toggleTag(tag)}
                          >
                            <X className='size-3' aria-hidden='true' />
                          </button>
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
                    添加
                  </Button>
                </div>
              </fieldset>

              {/* System Prompt 策略（OpenAI / Google 强锁 passthrough） */}
              <fieldset className='space-y-3 rounded-lg border p-3'>
                <div className='flex items-center justify-between gap-2'>
                  <legend className='text-xs font-medium'>
                    System Prompt 策略
                  </legend>
                  {promptLocked ? (
                    <Badge
                      variant='outline'
                      className='gap-1 text-muted-foreground'
                    >
                      <Lock className='size-3' />
                      已锁定透传
                    </Badge>
                  ) : null}
                </div>
                {promptLocked ? (
                  <Alert>
                    <Lock className='size-4' />
                    <AlertTitle>
                      OpenAI / Google 分组池不使用 System Prompt 注入（恒透传）
                    </AlertTitle>
                    <AlertDescription>
                      当前选择为 {PROVIDER_SCOPE_LABELS[draft.provider_scope]}
                      ，后端强制锁定{' '}
                      <code className='font-mono'>
                        system_prompt_mode = &apos;passthrough&apos;
                      </code>
                      ，不做池级 system 改写。
                    </AlertDescription>
                  </Alert>
                ) : (
                  <div className='space-y-3'>
                    {draft.provider_scope === 'mixed' ||
                    draft.provider_scope === 'api' ? (
                      <p className='text-xs text-muted-foreground'>
                        提示：混合 / API 池的 System Prompt 策略仅对路由至
                        Anthropic 节点的请求生效，OpenAI / Google
                        节点恒定原样透传。
                      </p>
                    ) : null}
                    <div className='grid gap-3 sm:grid-cols-2'>
                      <div className='space-y-1.5'>
                        <Label htmlFor='pool-form-prompt-mode'>策略模式</Label>
                        <Select
                          value={draft.system_prompt_mode}
                          disabled={pending}
                          onValueChange={(v) =>
                            setDraft((prev) => ({
                              ...prev,
                              system_prompt_mode: v as SystemPromptMode,
                            }))
                          }
                        >
                          <SelectTrigger id='pool-form-prompt-mode'>
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            {PROMPT_MODES.map((m) => (
                              <SelectItem key={m} value={m}>
                                {SYSTEM_PROMPT_MODE_LABELS[m]}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                        {draft.system_prompt_mode === 'inherit_global' ? (
                          <p className='text-[11px] text-muted-foreground'>
                            使用虚拟机/系统管理中的全局提示词版本；仅选显式池策略时才按本池配置覆写。
                          </p>
                        ) : null}
                      </div>
                      {draft.system_prompt_mode === 'official' ? (
                        <div className='space-y-1.5'>
                          <Label htmlFor='pool-form-prompt-preset'>
                            官方预设
                          </Label>
                          <Select
                            value={draft.system_prompt_preset}
                            disabled={pending}
                            onValueChange={(v) =>
                              setDraft((prev) => ({
                                ...prev,
                                system_prompt_preset: v as SystemPromptPreset,
                              }))
                            }
                          >
                            <SelectTrigger id='pool-form-prompt-preset'>
                              <SelectValue />
                            </SelectTrigger>
                            <SelectContent>
                              {(['official_full', 'official'] as const).map(
                                (preset) => (
                                  <SelectItem key={preset} value={preset}>
                                    {SYSTEM_PROMPT_PRESET_LABELS[preset]}
                                  </SelectItem>
                                )
                              )}
                            </SelectContent>
                          </Select>
                        </div>
                      ) : null}
                      {draft.system_prompt_mode === 'override' ? (
                        <div className='space-y-1.5'>
                          <Label htmlFor='pool-form-client-policy'>
                            客户端 system 合并方式
                          </Label>
                          <Select
                            value={draft.client_system_policy}
                            disabled={pending}
                            onValueChange={(v) =>
                              setDraft((prev) => ({
                                ...prev,
                                client_system_policy:
                                  v as SchedulerPoolDraft['client_system_policy'],
                              }))
                            }
                          >
                            <SelectTrigger id='pool-form-client-policy'>
                              <SelectValue />
                            </SelectTrigger>
                            <SelectContent>
                              {(
                                [
                                  'prepend_pool',
                                  'append_pool',
                                  'replace_client',
                                ] as const
                              ).map((pol) => (
                                <SelectItem key={pol} value={pol}>
                                  {CLIENT_SYSTEM_POLICY_LABELS[pol]}
                                </SelectItem>
                              ))}
                            </SelectContent>
                          </Select>
                        </div>
                      ) : null}
                      <div className='space-y-1.5 sm:col-span-2'>
                        <Label htmlFor='pool-form-prompt-mask'>
                          回包提示词遮蔽与计费扣除（池成员 &gt; 池级 &gt; 槽位
                          &gt; /system 全局）
                        </Label>
                        <Select
                          value={draft.prompt_mask_mode}
                          disabled={pending}
                          onValueChange={(v) =>
                            setDraft((prev) => ({
                              ...prev,
                              prompt_mask_mode: v as PromptMaskMode,
                            }))
                          }
                        >
                          <SelectTrigger id='pool-form-prompt-mask'>
                            <SelectValue />
                          </SelectTrigger>
                          <SelectContent>
                            {(['inherit', 'on', 'off'] as const).map((m) => (
                              <SelectItem key={m} value={m}>
                                {PROMPT_MASK_MODE_LABELS[m]}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                      </div>
                    </div>
                    {draft.system_prompt_mode === 'zero_inject' ? (
                      <ZeroInjectNotice />
                    ) : null}
                    {draft.system_prompt_mode === 'override' ||
                    draft.system_prompt_mode === 'append' ? (
                      <div className='space-y-1.5'>
                        <div className='flex items-center justify-between text-xs'>
                          <Label htmlFor='pool-form-prompt-text'>
                            提示词正文
                          </Label>
                          <span
                            className={`font-mono tabular-nums ${
                              promptBytes > SYSTEM_PROMPT_MAX_BYTES
                                ? 'font-semibold text-destructive'
                                : 'text-muted-foreground'
                            }`}
                          >
                            {promptBytes.toLocaleString()} /{' '}
                            {SYSTEM_PROMPT_MAX_BYTES.toLocaleString()} B (64
                            KiB)
                          </span>
                        </div>
                        <Textarea
                          ref={promptTextRef}
                          id='pool-form-prompt-text'
                          rows={4}
                          className='[field-sizing:content] max-h-64 min-h-24 w-full'
                          disabled={pending}
                          aria-invalid={showPromptError ? 'true' : 'false'}
                          aria-describedby={
                            showPromptError && promptValidation.message
                              ? 'pool-form-prompt-error'
                              : undefined
                          }
                          placeholder='输入作用于本池 Anthropic 节点的 System Prompt 正文…'
                          value={draft.system_prompt_text}
                          onBlur={() => setPromptTouched(true)}
                          onChange={(e) =>
                            setDraft((prev) => ({
                              ...prev,
                              system_prompt_text: e.target.value,
                            }))
                          }
                        />
                        {showPromptError && promptValidation.message ? (
                          <p
                            id='pool-form-prompt-error'
                            className='text-xs text-destructive'
                          >
                            {promptValidation.message}
                          </p>
                        ) : null}
                      </div>
                    ) : null}
                  </div>
                )}
              </fieldset>

              {/* 粘性、单会话门闩与溢出默认参数（v4 锁定基线） */}
              <section className='space-y-3 rounded-lg border p-3'>
                <div className='text-sm font-medium'>
                  粘性、溢出与成员独占参数（v4 锁定默认值）
                </div>
                <div className='grid gap-3 sm:grid-cols-2'>
                  <div className='space-y-1.5 sm:col-span-2'>
                    <Label htmlFor='pool-form-machine-ttl'>
                      设备粘性 TTL（默认 7 天）
                    </Label>
                    <TtlDurationInput
                      id='pool-form-machine-ttl'
                      seconds={draft.machine_ttl_seconds}
                      minSeconds={MACHINE_TTL_MIN_SECONDS}
                      maxSeconds={MACHINE_TTL_MAX_SECONDS}
                      preferredUnit='days'
                      presets={[86400, 259200, 604800, 1209600, 2592000]}
                      disabled={pending}
                      onChange={(machine_ttl_seconds) =>
                        setDraft((prev) => ({ ...prev, machine_ttl_seconds }))
                      }
                    />
                  </div>
                  <div className='space-y-1.5 sm:col-span-2'>
                    <Label htmlFor='pool-form-session-ttl'>
                      会话粘性 TTL（默认 24 小时）
                    </Label>
                    <TtlDurationInput
                      id='pool-form-session-ttl'
                      seconds={draft.session_ttl_seconds}
                      minSeconds={SESSION_TTL_MIN_SECONDS}
                      maxSeconds={SESSION_TTL_MAX_SECONDS}
                      preferredUnit='hours'
                      presets={[3600, 21600, 86400, 259200, 604800]}
                      disabled={pending}
                      onChange={(session_ttl_seconds) =>
                        setDraft((prev) => ({ ...prev, session_ttl_seconds }))
                      }
                    />
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='pool-form-intra-strategy'>
                      同优先级调度策略
                    </Label>
                    <Select
                      value={draft.intra_tier_strategy}
                      disabled={pending}
                      onValueChange={(v) =>
                        setDraft((prev) => ({
                          ...prev,
                          intra_tier_strategy: v as IntraTierStrategy,
                        }))
                      }
                    >
                      <SelectTrigger id='pool-form-intra-strategy'>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        {(
                          [
                            'inherit',
                            'balanced',
                            'fill',
                            'cache_first',
                            'ordered',
                            'least_inflight_swrr',
                          ] as const
                        ).map((s) => (
                          <SelectItem key={s} value={s}>
                            {INTRA_TIER_STRATEGY_LABELS[s]}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                  {draft.intra_tier_strategy === 'cache_first' ||
                  draft.intra_tier_strategy === 'inherit' ? (
                    <div className='space-y-1.5 sm:col-span-2'>
                      <Label htmlFor='pool-form-idle-first-window'>
                        无绑定会话空闲优先窗口（秒，0–86400，留空跟随全局；仅在生效策略为
                        cache_first 时生效，未设全局时 Claude / Google /
                        混合池默认 300、其他池为 0；0 关闭）
                      </Label>
                      <Input
                        id='pool-form-idle-first-window'
                        type='number'
                        min={0}
                        max={86400}
                        step={60}
                        disabled={pending}
                        placeholder='留空跟随全局（Claude / Google / 混合池默认 300）'
                        value={
                          draft.unbound_idle_first_window_seconds == null
                            ? ''
                            : String(draft.unbound_idle_first_window_seconds)
                        }
                        onChange={(e) => {
                          const raw = e.target.value.trim()
                          setDraft((prev) => ({
                            ...prev,
                            unbound_idle_first_window_seconds:
                              raw === ''
                                ? null
                                : Math.min(
                                    86400,
                                    Math.max(0, Math.trunc(Number(raw) || 0))
                                  ),
                          }))
                        }}
                      />
                    </div>
                  ) : null}
                  <div className='space-y-1.5'>
                    <Label htmlFor='pool-form-overflow'>
                      场景 C 单机占满溢出策略
                    </Label>
                    <Select
                      value={draft.session_overflow_policy}
                      disabled={pending}
                      onValueChange={(v) => {
                        const policy = v as SessionOverflowPolicy
                        setDraft((prev) => ({
                          ...prev,
                          session_overflow_policy: policy,
                          session_busy_wait_ms:
                            policy === 'spill_immediately'
                              ? 0
                              : prev.session_busy_wait_ms || 3000,
                        }))
                      }}
                    >
                      <SelectTrigger id='pool-form-overflow'>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        {(
                          [
                            'spill_immediately',
                            'wait_then_spill',
                            'strict',
                          ] as const
                        ).map((policy) => (
                          <SelectItem key={policy} value={policy}>
                            {SESSION_OVERFLOW_POLICY_LABELS[policy]}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='pool-form-busy-wait'>
                      单机占满等待上限 (ms)
                    </Label>
                    <Input
                      id='pool-form-busy-wait'
                      type='number'
                      min={0}
                      max={30000}
                      step={500}
                      disabled={
                        pending ||
                        draft.session_overflow_policy === 'spill_immediately'
                      }
                      value={
                        draft.session_overflow_policy === 'spill_immediately'
                          ? 0
                          : draft.session_busy_wait_ms
                      }
                      onChange={(e) =>
                        setDraft((prev) => ({
                          ...prev,
                          session_busy_wait_ms: Number(e.target.value) || 0,
                        }))
                      }
                    />
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='pool-form-gate-max'>
                      SessionGate 队列深度（默认{' '}
                      {POOL_LOCKED_DEFAULTS.session_queue_max}）
                    </Label>
                    <Input
                      id='pool-form-gate-max'
                      type='number'
                      min={1}
                      max={128}
                      disabled={pending}
                      value={draft.session_queue_max}
                      onChange={(e) =>
                        setDraft((prev) => ({
                          ...prev,
                          session_queue_max: Number(e.target.value) || 16,
                        }))
                      }
                    />
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='pool-form-gate-timeout'>
                      SessionGate 等待超时 ms（默认{' '}
                      {POOL_LOCKED_DEFAULTS.session_queue_timeout_ms}）
                    </Label>
                    <Input
                      id='pool-form-gate-timeout'
                      type='number'
                      min={1000}
                      max={300000}
                      step={1000}
                      disabled={pending}
                      value={draft.session_queue_timeout_ms}
                      onChange={(e) =>
                        setDraft((prev) => ({
                          ...prev,
                          session_queue_timeout_ms:
                            Number(e.target.value) || 60000,
                        }))
                      }
                    />
                  </div>
                </div>

                <div className='flex items-center justify-between gap-4 rounded-md border bg-muted/20 px-3 py-2.5'>
                  <div>
                    <Label htmlFor='pool-form-exclusive'>
                      成员独占（exclusive_members）
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      默认关闭（false），允许 Anthropic CRAG VM 跨不同 Prompt
                      池复用并在添加时给出风控警告（D1）；开启后本池成员不可再加入其他池。
                    </p>
                  </div>
                  <Switch
                    id='pool-form-exclusive'
                    checked={draft.exclusive_members}
                    disabled={pending}
                    onCheckedChange={(exclusive_members) =>
                      setDraft((prev) => ({ ...prev, exclusive_members }))
                    }
                  />
                </div>

                <div className='flex items-center justify-between gap-4 rounded-md border bg-muted/20 px-3 py-2.5'>
                  <div>
                    <Label htmlFor='pool-form-enabled'>启用该分组池</Label>
                    <p className='text-xs text-muted-foreground'>
                      停用后绑定该池的严格密钥将 Fail-Closed 返回
                      403，不会放宽到全局。
                    </p>
                  </div>
                  <Switch
                    id='pool-form-enabled'
                    checked={draft.enabled}
                    disabled={pending}
                    onCheckedChange={(enabled) =>
                      setDraft((prev) => ({ ...prev, enabled }))
                    }
                  />
                </div>
              </section>
            </div>

            <DialogFooter>
              <Button
                type='button'
                variant='outline'
                disabled={pending}
                onClick={() => onOpenChange(false)}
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
      <ZeroInjectConfirmDialog
        open={zeroConfirmOpen}
        onOpenChange={setZeroConfirmOpen}
        confirmLabel={
          mode === 'create' ? '已知晓风险，确认创建' : '已知晓风险，确认保存'
        }
        onConfirm={submitPayload}
      />
    </>
  )
}
