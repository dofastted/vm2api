import {
  lazy,
  Suspense,
  useEffect,
  useId,
  useRef,
  useState,
  type ReactNode,
} from 'react'
import type { ApiEndpoint } from '@/types/panel-api-endpoints'
import type { ApiKeyItem, ImagePolicy } from '@/types/panel-keys'
import type { PoolBindingMode, SchedulerPool } from '@/types/panel-pools'
import type { PanelUser } from '@/types/panel-users'
import type { Vm } from '@/types/panel-vm'
import {
  platformLabel,
  slotCodeOf,
  slotDisplayTitle,
  slotRawEmail,
} from '@/lib/vm-kind'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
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
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  PoolModelsBadge,
  PromptModeBadge,
  ProviderScopeBadge,
} from '@/features/pools/pool-badges'
import {
  isPromptLockedProvider,
  poolModelsSummaryLabel,
  PROVIDER_SCOPE_LABELS,
  SYSTEM_PROMPT_MODE_LABELS,
} from '@/features/pools/pool-rules'
import type { KeyGroupType, KeyLimitsDraft } from './key-payload'
import { keyVmSelection, vmsInScope } from './key-vm-selection'

const ImageKeyFields = lazy(() => import('./image-key-fields'))

const CONC = [0, 1, 2, 4, 8, 16, 20, 32, 64]
const QUOTA_CREATE = [0, 1000, 5000, 10000, 50000]
const QUOTA_EDIT = [0, 1000, 5000, 10000, 50000, 100000]
const RPM_CREATE = [0, 30, 60, 120, 600]
const RPM_EDIT = [0, 30, 60, 120, 300, 600]
const DAYS = [0, 7, 30, 90, 365]

export type { KeyLimitsDraft } from './key-payload'

export const QUOTA_USD_ERROR = 'USD 额度必须是 ≥ 0 的数字'
export const QUOTA_USD_EMPTY_ERROR = '请填写 USD 额度'
const CHK_SM =
  'flex min-h-6 cursor-pointer items-center gap-2 text-sm pointer-coarse:min-h-11'
const CHK_XS =
  'flex min-h-6 cursor-pointer items-center gap-1.5 text-xs pointer-coarse:min-h-11'

export function parseQuotaUsdText(
  raw: string,
  badInput = false
):
  | { ok: true; value: number; formatted: string }
  | { ok: false; message: string } {
  if (badInput) return { ok: false, message: QUOTA_USD_ERROR }
  const trimmed = raw.trim()
  if (trimmed === '') return { ok: false, message: QUOTA_USD_EMPTY_ERROR }
  const n = Number(trimmed)
  if (!Number.isFinite(n) || n < 0) {
    return { ok: false, message: QUOTA_USD_ERROR }
  }
  return { ok: true, value: n, formatted: trimmed }
}

function withCurrent(opts: number[], current: number): number[] {
  if (opts.includes(current)) return opts
  return [...opts, current].sort((a, b) => a - b)
}

function optLabel(kind: 'conc' | 'quota' | 'rpm' | 'days', n: number): string {
  if (n === 0) {
    if (kind === 'days') return '永久'
    return '不限'
  }
  if (kind === 'quota') {
    if (n >= 1000) return `${n / 1000}k`
    return String(n)
  }
  if (kind === 'days') return n === 365 ? '一年' : `${n} 天`
  return String(n)
}

function poolOptionMeta(pool: SchedulerPool): string {
  const provider =
    PROVIDER_SCOPE_LABELS[pool.provider_scope] || pool.provider_scope
  const prompt = isPromptLockedProvider(pool.provider_scope)
    ? '透传'
    : SYSTEM_PROMPT_MODE_LABELS[pool.system_prompt_mode] ||
      pool.system_prompt_mode
  const models = poolModelsSummaryLabel(pool.allowed_models, { compact: true })
  const modelPart =
    pool.allowed_models && pool.allowed_models.length > 0 ? ` · ${models}` : ''
  return `${provider} · ${prompt}${modelPart}${pool.enabled ? '' : ' · 已停用'}`
}

function toggleInList(
  list: string[] | undefined,
  id: string,
  on: boolean
): string[] {
  const cur = list || []
  return on ? [...cur, id] : cur.filter((x) => x !== id)
}

function Field({
  label,
  htmlFor,
  children,
}: {
  label: string
  htmlFor?: string
  children: ReactNode
}) {
  return (
    <div className='space-y-1'>
      <Label htmlFor={htmlFor}>{label}</Label>
      {children}
    </div>
  )
}

function NumSelect({
  id,
  value,
  options,
  onChange,
  kind,
}: {
  id?: string
  value: number
  options: number[]
  onChange: (n: number) => void
  kind: 'conc' | 'quota' | 'rpm' | 'days'
}) {
  const opts = withCurrent(options, value)
  return (
    <Select value={String(value)} onValueChange={(v) => onChange(Number(v))}>
      <SelectTrigger id={id}>
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        {opts.map((n) => (
          <SelectItem key={n} value={String(n)}>
            {optLabel(kind, n)}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )
}

export type KeyLimitsDialogProps = {
  isAdmin?: boolean
  startImage?: boolean
  onReissue?: () => void
  saveError?: Error | null
  mode: 'create' | 'edit'
  open: boolean
  onOpenChange: (open: boolean) => void
  initial?: ApiKeyItem | null
  pending: boolean
  onSubmit: (draft: KeyLimitsDraft) => void
  vms?: Vm[]
  vmsReady?: boolean
  vmsError?: boolean
  pools?: SchedulerPool[]
  poolsLoading?: boolean
  poolsError?: boolean
  channels?: ApiEndpoint[]
  channelsLoading?: boolean
  channelsError?: boolean
  users?: PanelUser[]
  geminiEnvs?: GeminiEnvironment[]
}

export function KeyLimitsDialog({
  isAdmin = false,
  startImage = false,
  onReissue,
  saveError,
  mode,
  open,
  onOpenChange,
  initial,
  pending,
  onSubmit,
  vms = [],
  vmsReady = false,
  vmsError = false,
  pools,
  poolsLoading = false,
  poolsError = false,
  channels,
  channelsLoading,
  channelsError,
  users,
  geminiEnvs,
}: KeyLimitsDialogProps) {
  const uid = useId()
  const [draft, setDraft] = useState<KeyLimitsDraft>(() =>
    buildDraftFor(mode, initial, isAdmin)
  )
  const [quotaUsdText, setQuotaUsdText] = useState(() =>
    String(draft.quota_usd)
  )
  const [quotaUsdBadInput, setQuotaUsdBadInput] = useState(false)
  const [submitError, setSubmitError] = useState<{
    fieldId: string
    message: string
  } | null>(null)
  const [image, setImage] = useState(
    initial?.key_mode === 'image_only' || startImage
  )
  const [policy, setPolicy] = useState<ImagePolicy | null>(null)
  const [discard, setDiscard] = useState(false)
  const dirty = useRef(false)
  const conflict =
    saveError &&
    'code' in saveError &&
    saveError.code === 'image_config_conflict'
  function close() {
    if (pending) return
    if (image && dirty.current) {
      setDiscard(true)
      return
    }
    onOpenChange(false)
  }
  const submitting = useRef(false)
  useEffect(() => {
    if (!pending) submitting.current = false
  }, [pending, saveError])

  useEffect(() => {
    setSubmitError(null)
    setQuotaUsdBadInput(false)
    if (!open) return
    dirty.current = false
    setDiscard(false)
    setImage(initial?.key_mode === 'image_only' || startImage)
    setPolicy(null)
    const next = buildDraftFor(mode, initial, isAdmin)
    setQuotaUsdText(String(next.quota_usd))
    setDraft(next)
  }, [open, mode, initial, isAdmin, startImage])

  const quotaOpts = mode === 'edit' ? QUOTA_EDIT : QUOTA_CREATE
  const rpmOpts = mode === 'edit' ? RPM_EDIT : RPM_CREATE
  const isStrictPool = isAdmin && draft.pool_binding_mode === 'strict_pool'
  const isApi = draft.category === 'api'
  const enabledChannels = (channels || []).filter(
    (channel) => !channel.disabled
  )
  const selectedChannel = enabledChannels.find(
    (channel) => channel.id === draft.api_endpoint_id
  )
  const legacyApi =
    mode === 'edit' && initial?.category === 'api' && !initial.api_endpoint_id
  const unchangedChannel =
    !!draft.api_endpoint_id &&
    initial?.api_endpoint_id === draft.api_endpoint_id
  const listed = vmsInScope(vms || [], draft.group_type, {
    permissionTier: draft.permission_tier,
    ownerId: draft.owner_id,
    filterByOwner: isAdmin,
  })
  const selection = image
    ? null
    : keyVmSelection(draft, vms, vmsReady, { isAdmin })
  const showEndpointPicker =
    !isStrictPool &&
    (draft.category === 'api' || draft.category === 'all') &&
    draft.group_type !== 'gemini'
  const showGeminiEnvPicker =
    !isStrictPool &&
    !isApi &&
    (draft.group_type === 'gemini' || draft.group_type === 'all')
  const showVmPicker =
    !isApi &&
    (draft.group_type === 'anthropic' ||
      draft.group_type === 'openai' ||
      (draft.group_type === 'all' && draft.permission_tier === 'resource'))
  const effectiveAllowedPools = [
    ...new Set([
      ...(draft.allowed_pool_ids || []),
      ...(draft.default_pool_id ? [draft.default_pool_id] : []),
    ]),
  ]
  const apiBlocked =
    !selectedChannel &&
    !unchangedChannel &&
    !(legacyApi && !draft.api_endpoint_id)

  const errorMsgId = `${uid}e`

  function fail(suffix: string, message: string) {
    const fieldId = `${uid}-${suffix}`
    setSubmitError({ fieldId, message })
    if (typeof requestAnimationFrame === 'function')
      requestAnimationFrame(() => document?.getElementById(fieldId)?.focus())
  }

  function updateDraft(fn: (d: KeyLimitsDraft) => KeyLimitsDraft) {
    setSubmitError(null)
    setDraft(fn)
  }

  const errProps = (suffix: string) =>
    submitError?.fieldId === `${uid}-${suffix}`
      ? { 'aria-invalid': true, 'aria-describedby': errorMsgId }
      : undefined

  function applyQuota(raw: string, badInput: boolean, format = false) {
    setQuotaUsdBadInput(badInput)
    const parsed = parseQuotaUsdText(raw, badInput)
    const fieldId = `${uid}-quota-usd`
    if (!parsed.ok) {
      setSubmitError({ fieldId, message: parsed.message })
      return
    }
    if (format) setQuotaUsdText(parsed.formatted)
    setDraft((d) => ({ ...d, quota_usd: parsed.value }))
    if (submitError?.fieldId === fieldId) setSubmitError(null)
  }

  function handleSubmit() {
    if (pending || submitting.current || conflict) return
    if (mode === 'create' && !draft.name.trim()) {
      fail('name', '请填写密钥名称')
      return
    }
    const parsedUsd = parseQuotaUsdText(quotaUsdText, quotaUsdBadInput)
    if (!parsedUsd.ok) {
      fail('quota-usd', parsedUsd.message)
      return
    }
    if (image) {
      if (!isAdmin || !policy || poolsLoading || poolsError) return
      submitting.current = true
      onSubmit({
        ...draft,
        quota_usd: parsedUsd.value,
        image: policy,
        imageVersion: initial?.image_config_version,
      })
      return
    }
    if (!selection) return
    if (isStrictPool && effectiveAllowedPools.length === 0) {
      fail('default-pool', '至少选择 1 个分组池')
      return
    }
    if (!isStrictPool && isApi && apiBlocked) {
      fail(
        'api-endpoint',
        !enabledChannels.length
          ? '请先到 API 页启用渠道'
          : '请先选择已启用的 API 渠道'
      )
      return
    }
    if (
      !isStrictPool &&
      !isApi &&
      draft.group_type !== 'all' &&
      draft.group_type !== 'gemini' &&
      selection.blocked
    ) {
      fail(
        'group-type',
        vmsError
          ? '无法加载可用 VM，请刷新后重试'
          : !vmsReady
            ? 'VM 列表加载中，请稍候'
            : '请先勾选可用 VM'
      )
      return
    }
    setSubmitError(null)
    submitting.current = true
    onSubmit({ ...selection.draft, quota_usd: parsedUsd.value })
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) close()
      }}
    >
      <DialogContent className='flex max-h-[90dvh] flex-col overflow-hidden sm:max-w-2xl'>
        <DialogHeader>
          <DialogTitle>
            {mode === 'create'
              ? '生成密钥'
              : `编辑 · ${initial?.name || initial?.id || ''}`}
          </DialogTitle>
          <DialogDescription className='sr-only'>
            配置 API 密钥的名称、配额、限流与调度范围
          </DialogDescription>
        </DialogHeader>
        {mode === 'edit' && initial ? (
          <p className='text-xs text-muted-foreground'>
            <span className='font-mono'>
              {initial.key_prefix || initial.prefix || initial.id}
            </span>
            {initial.inflight ? ` · 进行中 ${initial.inflight}` : ''}
          </p>
        ) : null}

        <form
          noValidate
          autoComplete='off'
          onChange={() => {
            dirty.current = true
          }}
          className='flex min-h-0 flex-1 flex-col gap-4'
          onSubmit={(e) => {
            e.preventDefault()
            handleSubmit()
          }}
        >
          <div className='min-h-0 flex-1 space-y-4 overflow-y-auto pr-1'>
            {isAdmin &&
              (mode === 'create' ? (
                <fieldset
                  className='flex flex-wrap gap-x-5 text-sm'
                  disabled={pending}
                >
                  <legend className='mb-1 font-medium'>密钥用途</legend>
                  {[false, true].map((only) => (
                    <label key={String(only)} className={CHK_SM}>
                      <input
                        type='radio'
                        name={`${uid}-purpose`}
                        checked={only === image}
                        onChange={() => {
                          setImage(only)
                          setPolicy(null)
                          updateDraft((d) => ({
                            ...blankDraft(true),
                            name: d.name,
                            quota_usd: d.quota_usd,
                            quota_requests: d.quota_requests,
                            max_concurrency: d.max_concurrency,
                            rpm: d.rpm,
                            expires_in_days: d.expires_in_days,
                          }))
                        }}
                      />
                      {only ? '生图专属密钥' : '普通密钥'}
                    </label>
                  ))}
                </fieldset>
              ) : (
                <div className='flex items-center gap-3 text-sm'>
                  用途 · {image ? '生图专属密钥' : '普通密钥'}
                  {onReissue && (
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      disabled={pending}
                      onClick={onReissue}
                    >
                      更换用途并新建
                    </Button>
                  )}
                </div>
              ))}
            <div className='grid gap-3 sm:grid-cols-2'>
              {mode === 'create' || image ? (
                <Field label='名称' htmlFor={`${uid}-name`}>
                  <Input
                    id={`${uid}-name`}
                    required
                    {...errProps('name')}
                    value={draft.name}
                    placeholder='client-a'
                    onChange={(e) =>
                      updateDraft((d) => ({ ...d, name: e.target.value }))
                    }
                  />
                </Field>
              ) : null}
              {isAdmin && !image ? (
                <Field label='分类' htmlFor={`${uid}-category`}>
                  <Select
                    value={draft.category}
                    onValueChange={(v) =>
                      updateDraft((d) => {
                        const nextCategory =
                          v === 'api' ? 'api' : v === 'all' ? 'all' : 'oauth'
                        const nextGroup =
                          nextCategory === 'api' && d.group_type === 'gemini'
                            ? 'all'
                            : d.group_type
                        return {
                          ...d,
                          category: nextCategory,
                          api_endpoint_id:
                            nextCategory === 'api' || nextCategory === 'all'
                              ? d.api_endpoint_id
                              : '',
                          allowed_endpoints:
                            nextCategory === 'oauth' ? [] : d.allowed_endpoints,
                          allowed_gemini_envs:
                            nextCategory === 'api' ? [] : d.allowed_gemini_envs,
                          group_type: nextGroup,
                          allowed_vms:
                            nextCategory === 'api' ? [] : d.allowed_vms,
                        }
                      })
                    }
                  >
                    <SelectTrigger id={`${uid}-category`}>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value='oauth'>OAuth 槽位</SelectItem>
                      <SelectItem value='api'>API 直连</SelectItem>
                      <SelectItem value='all'>全部（OAuth + API）</SelectItem>
                    </SelectContent>
                  </Select>
                </Field>
              ) : null}
              <Field label='并发' htmlFor={`${uid}-conc`}>
                <NumSelect
                  id={`${uid}-conc`}
                  kind='conc'
                  value={draft.max_concurrency}
                  options={CONC}
                  onChange={(n) =>
                    setDraft((d) => ({ ...d, max_concurrency: n }))
                  }
                />
              </Field>
              <Field label='请求额度' htmlFor={`${uid}-quota`}>
                <NumSelect
                  id={`${uid}-quota`}
                  kind='quota'
                  value={draft.quota_requests}
                  options={quotaOpts}
                  onChange={(n) =>
                    setDraft((d) => ({ ...d, quota_requests: n }))
                  }
                />
              </Field>
              <Field label='USD 额度' htmlFor={`${uid}-quota-usd`}>
                <Input
                  id={`${uid}-quota-usd`}
                  type='number'
                  min={0}
                  step='0.01'
                  aria-invalid={submitError?.fieldId === `${uid}-quota-usd`}
                  aria-describedby={
                    submitError?.fieldId === `${uid}-quota-usd`
                      ? `${errorMsgId} ${uid}h`
                      : `${uid}h`
                  }
                  value={quotaUsdText}
                  onChange={(e) => {
                    const next = e.target.value
                    setQuotaUsdText(next)
                    applyQuota(
                      next,
                      Boolean(e.currentTarget?.validity?.badInput)
                    )
                  }}
                  onBlur={(e) =>
                    applyQuota(
                      quotaUsdText,
                      Boolean(
                        e.currentTarget?.validity?.badInput ?? quotaUsdBadInput
                      ),
                      true
                    )
                  }
                />
                <p
                  id={`${uid}h`}
                  className='mt-1 text-xs text-muted-foreground'
                >
                  填 0 表示不限制
                </p>
              </Field>
              <Field label='RPM' htmlFor={`${uid}-rpm`}>
                <NumSelect
                  id={`${uid}-rpm`}
                  kind='rpm'
                  value={draft.rpm}
                  options={rpmOpts}
                  onChange={(n) => setDraft((d) => ({ ...d, rpm: n }))}
                />
              </Field>
              {mode === 'create' ? (
                <Field label='有效期' htmlFor={`${uid}-days`}>
                  <NumSelect
                    id={`${uid}-days`}
                    kind='days'
                    value={draft.expires_in_days}
                    options={DAYS}
                    onChange={(n) =>
                      setDraft((d) => ({ ...d, expires_in_days: n }))
                    }
                  />
                </Field>
              ) : null}
            </div>

            {image && isAdmin && open && (
              <Suspense fallback={<Skeleton className='h-32' />}>
                <ImageKeyFields
                  initial={initial}
                  pools={pools}
                  poolsLoading={poolsLoading}
                  poolsError={poolsError}
                  users={users}
                  onPolicy={setPolicy}
                />
              </Suspense>
            )}
            {/* 管理员：统一分组池绑定（取代废弃的虚拟 group_type='pool'） */}
            {isAdmin && !image ? (
              <section className='space-y-3 rounded-lg border bg-muted/20 p-3'>
                <div className='grid gap-3 sm:grid-cols-2'>
                  <Field
                    label='分组池绑定模式（pool_binding_mode）'
                    htmlFor={`${uid}-pool-mode`}
                  >
                    <Select
                      value={draft.pool_binding_mode || 'legacy_scope'}
                      onValueChange={(v) => {
                        const nextMode = v as PoolBindingMode
                        updateDraft((d) => ({
                          ...d,
                          pool_binding_mode: nextMode,
                          ...(nextMode === 'strict_pool'
                            ? { group_type: 'all', allowed_vms: [] }
                            : {
                                default_pool_id: '',
                                vm_pool_id: '',
                                allowed_pool_ids: [],
                              }),
                        }))
                      }}
                    >
                      <SelectTrigger id={`${uid}-pool-mode`}>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='strict_pool'>
                          strict_pool · 严格分组池（Fail-Closed）
                        </SelectItem>
                        <SelectItem value='legacy_scope'>
                          legacy_scope · 兼容作用域
                        </SelectItem>
                      </SelectContent>
                    </Select>
                  </Field>

                  <Field
                    label='默认分组池（default_pool_id）'
                    htmlFor={`${uid}-default-pool`}
                  >
                    <Select
                      value={draft.default_pool_id || '__none__'}
                      disabled={poolsLoading && (pools || []).length === 0}
                      onValueChange={(id) => {
                        const nextId = id === '__none__' ? '' : id
                        if (!nextId) {
                          updateDraft((d) => ({
                            ...d,
                            pool_binding_mode: 'legacy_scope',
                            default_pool_id: '',
                            vm_pool_id: '',
                            allowed_pool_ids: [],
                          }))
                          return
                        }
                        updateDraft((d) => {
                          const prevAllowed = d.allowed_pool_ids || []
                          const prevDefault = d.default_pool_id || ''
                          const onlyPrevDefault =
                            prevAllowed.length === 0 ||
                            (prevAllowed.length === 1 &&
                              prevDefault &&
                              prevAllowed[0] === prevDefault)
                          const nextAllowed = onlyPrevDefault
                            ? [nextId]
                            : prevAllowed.includes(nextId)
                              ? prevAllowed
                              : [nextId, ...prevAllowed]
                          return {
                            ...d,
                            pool_binding_mode: 'strict_pool',
                            group_type: 'all',
                            allowed_vms: [],
                            default_pool_id: nextId,
                            vm_pool_id: nextId,
                            allowed_pool_ids: nextAllowed,
                          }
                        })
                      }}
                    >
                      <SelectTrigger
                        id={`${uid}-default-pool`}
                        {...errProps('default-pool')}
                      >
                        <SelectValue placeholder='未指定默认池' />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='__none__'>不指定默认池</SelectItem>
                        {(pools || []).map((pool) => (
                          <SelectItem key={pool.id} value={pool.id}>
                            {pool.name} · {poolOptionMeta(pool)}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </Field>
                </div>

                <fieldset className='space-y-1.5'>
                  <legend className='text-sm leading-none font-medium'>
                    允许访问的分组池（allowed_pool_ids）
                  </legend>
                  {poolsLoading && (pools || []).length === 0 ? (
                    <p className='text-xs text-muted-foreground'>
                      加载分组池列表中…
                    </p>
                  ) : poolsError && (pools || []).length === 0 ? (
                    <p role='alert' className='text-xs text-destructive'>
                      分组池列表加载失败，请刷新或关闭重开后再试。
                    </p>
                  ) : (pools || []).length === 0 ? (
                    <p className='text-xs text-muted-foreground'>
                      暂无分组池，请先在「分组池」页面创建。
                    </p>
                  ) : (
                    <div className='max-h-40 space-y-1.5 overflow-y-auto rounded-md border bg-background p-2'>
                      {(pools || []).map((pool) => {
                        const checked = effectiveAllowedPools.includes(pool.id)
                        const isDef = draft.default_pool_id === pool.id
                        const cbId = `${uid}-pool-${pool.id}`
                        return (
                          <label
                            key={pool.id}
                            htmlFor={cbId}
                            className='flex min-h-6 cursor-pointer flex-wrap items-center gap-2 rounded px-1.5 py-1 text-xs hover:bg-muted/50 pointer-coarse:min-h-11'
                          >
                            <input
                              id={cbId}
                              type='checkbox'
                              className='size-3.5'
                              checked={checked}
                              onChange={(e) => {
                                const on = e.target.checked
                                updateDraft((d) => {
                                  const current = new Set(
                                    d.allowed_pool_ids || []
                                  )
                                  if (on) current.add(pool.id)
                                  else current.delete(pool.id)
                                  const nextAllowed = [...current]
                                  if (nextAllowed.length === 0) {
                                    return {
                                      ...d,
                                      pool_binding_mode: 'legacy_scope',
                                      default_pool_id: '',
                                      vm_pool_id: '',
                                      allowed_pool_ids: [],
                                    }
                                  }
                                  const nextDefault =
                                    !on && d.default_pool_id === pool.id
                                      ? nextAllowed[0]
                                      : d.default_pool_id ||
                                        (on ? pool.id : nextAllowed[0])
                                  return {
                                    ...d,
                                    ...(on
                                      ? {
                                          pool_binding_mode: 'strict_pool',
                                          group_type: 'all',
                                          allowed_vms: [],
                                        }
                                      : {}),
                                    default_pool_id: nextDefault,
                                    vm_pool_id: nextDefault,
                                    allowed_pool_ids: nextAllowed,
                                  }
                                })
                              }}
                            />
                            <span className='font-medium'>{pool.name}</span>
                            <ProviderScopeBadge
                              scope={pool.provider_scope}
                              className='px-1.5 py-0 text-[10px]'
                            />
                            <PromptModeBadge
                              providerScope={pool.provider_scope}
                              mode={pool.system_prompt_mode}
                              compact
                              className='px-1.5 py-0 text-[10px]'
                            />
                            <PoolModelsBadge
                              allowedModels={pool.allowed_models}
                              hideWhenAll
                              className='px-1.5 py-0 text-[10px]'
                            />
                            {isDef ? (
                              <Badge
                                variant='secondary'
                                className='px-1 py-0 text-[10px]'
                              >
                                默认
                              </Badge>
                            ) : null}
                            {!pool.enabled ? (
                              <span className='text-[10px] text-destructive'>
                                已停用
                              </span>
                            ) : null}
                          </label>
                        )
                      })}
                    </div>
                  )}
                  {isStrictPool && effectiveAllowedPools.length === 0 ? (
                    <p role='alert' className='text-xs text-destructive'>
                      严格分组池模式下至少需勾选 1 个分组池（Fail-Closed，空池返
                      403）。
                    </p>
                  ) : (
                    <p className='text-[11px] text-muted-foreground'>
                      请求头 <code className='font-mono'>X-VM2API-Pool</code>{' '}
                      仅在已勾选的允许池内生效，越界或目标池停用/无启用成员将直接返回
                      403。
                    </p>
                  )}
                </fieldset>
              </section>
            ) : null}

            {/* 管理员：权限层级、属主、允许 API 渠道与允许 Gemini 环境 */}
            {isAdmin && !image ? (
              <section className='space-y-3 rounded-lg border p-3'>
                <div className='grid gap-3 sm:grid-cols-2'>
                  <Field
                    label='权限层级（permission_tier）'
                    htmlFor={`${uid}-tier`}
                  >
                    <Select
                      value={draft.permission_tier || 'platform'}
                      onValueChange={(v) =>
                        updateDraft((d) => {
                          const nextTier = v as
                            'platform' | 'tenant' | 'resource'
                          const nextOwner =
                            nextTier === 'platform' ? '' : d.owner_id
                          const keep = new Set(
                            vmsInScope(vms || [], d.group_type, {
                              permissionTier: nextTier,
                              ownerId: nextOwner,
                              filterByOwner: isAdmin,
                            }).map((vm) => vm.id)
                          )
                          return {
                            ...d,
                            permission_tier: nextTier,
                            owner_id: nextOwner,
                            allowed_vms:
                              d.group_type === 'all' && nextTier !== 'resource'
                                ? []
                                : d.allowed_vms.filter((id) => keep.has(id)),
                          }
                        })
                      }
                    >
                      <SelectTrigger id={`${uid}-tier`}>
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='platform'>
                          platform · 平台级
                        </SelectItem>
                        <SelectItem value='tenant'>tenant · 租户级</SelectItem>
                        <SelectItem value='resource'>
                          resource · 资源级
                        </SelectItem>
                      </SelectContent>
                    </Select>
                  </Field>
                  <Field label='归属租户（owner_id）' htmlFor={`${uid}-owner`}>
                    {users && users.length > 0 ? (
                      <Select
                        value={draft.owner_id || '__none__'}
                        onValueChange={(v) =>
                          updateDraft((d) => {
                            const nextOwner = v === '__none__' ? '' : v
                            const nextTier =
                              nextOwner &&
                              (!d.permission_tier ||
                                d.permission_tier === 'platform')
                                ? 'tenant'
                                : d.permission_tier
                            const keep = new Set(
                              vmsInScope(vms || [], d.group_type, {
                                permissionTier: nextTier,
                                ownerId: nextOwner,
                                filterByOwner: isAdmin,
                              }).map((vm) => vm.id)
                            )
                            return {
                              ...d,
                              owner_id: nextOwner,
                              permission_tier: nextTier,
                              allowed_vms: d.allowed_vms.filter((id) =>
                                keep.has(id)
                              ),
                            }
                          })
                        }
                      >
                        <SelectTrigger id={`${uid}-owner`}>
                          <SelectValue placeholder='无（平台归属）' />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value='__none__'>
                            无（平台归属）
                          </SelectItem>
                          {users.map((u) => (
                            <SelectItem key={u.id} value={u.id}>
                              {u.username} ({u.role}) · {u.id}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                    ) : (
                      <Input
                        id={`${uid}-owner`}
                        value={draft.owner_id || ''}
                        placeholder='留空为平台归属，或填写 user_id'
                        onChange={(e) =>
                          setDraft((d) => ({ ...d, owner_id: e.target.value }))
                        }
                      />
                    )}
                  </Field>
                </div>

                <div className='space-y-1'>
                  <label htmlFor={`${uid}-device-trust`} className={CHK_SM}>
                    <input
                      id={`${uid}-device-trust`}
                      type='checkbox'
                      className='size-3.5'
                      checked={draft.device_id_trust === 'untrusted'}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          device_id_trust: e.target.checked
                            ? 'untrusted'
                            : 'trusted',
                        }))
                      }
                    />
                    <span>
                      中转 Key：不信任入站 device_id（device_id_trust）
                    </span>
                  </label>
                  <p className='text-[11px] text-muted-foreground'>
                    勾选后，这把 Key
                    后面的请求不按设备身份封禁：拒答不写设备封禁，也不按已有设备封禁拦截；会话封禁、拒答指纹与相似拦截照常。用于
                    new-api 一类把多个终端用户经同一把 Key 转发进来、共用同一个
                    device_id 的中转站。默认不勾选。
                  </p>
                </div>

                {showEndpointPicker && channels && channels.length > 0 ? (
                  <fieldset className='space-y-1'>
                    <legend className='text-sm leading-none font-medium'>
                      允许的 API 渠道（allowed_endpoints · 留空按池/默认）
                    </legend>
                    <div className='flex max-h-24 flex-wrap gap-x-3 gap-y-1 overflow-y-auto rounded-md border p-2'>
                      {channels.map((ep) => {
                        const checked = (
                          draft.allowed_endpoints || []
                        ).includes(ep.id)
                        const epCbId = `${uid}-ep-${ep.id}`
                        return (
                          <label
                            key={ep.id}
                            htmlFor={epCbId}
                            className={CHK_XS}
                          >
                            <input
                              id={epCbId}
                              type='checkbox'
                              className='size-3.5'
                              checked={checked}
                              onChange={(e) =>
                                setDraft((d) => ({
                                  ...d,
                                  allowed_endpoints: toggleInList(
                                    d.allowed_endpoints,
                                    ep.id,
                                    e.target.checked
                                  ),
                                }))
                              }
                            />
                            <span>
                              {ep.name || ep.id} (
                              {ep.protocol || ep.kind || 'api'})
                            </span>
                          </label>
                        )
                      })}
                    </div>
                  </fieldset>
                ) : null}

                {showGeminiEnvPicker && geminiEnvs && geminiEnvs.length > 0 ? (
                  <fieldset className='space-y-1'>
                    <legend className='text-sm leading-none font-medium'>
                      允许的 Gemini 环境（allowed_gemini_envs · 留空按池/默认）
                    </legend>
                    <div className='flex max-h-24 flex-wrap gap-x-3 gap-y-1 overflow-y-auto rounded-md border p-2'>
                      {geminiEnvs.map((env) => {
                        const checked = (
                          draft.allowed_gemini_envs || []
                        ).includes(env.id)
                        const envCbId = `${uid}-env-${env.id}`
                        return (
                          <label
                            key={env.id}
                            htmlFor={envCbId}
                            className={CHK_XS}
                          >
                            <input
                              id={envCbId}
                              type='checkbox'
                              className='size-3.5'
                              checked={checked}
                              onChange={(e) =>
                                setDraft((d) => ({
                                  ...d,
                                  allowed_gemini_envs: toggleInList(
                                    d.allowed_gemini_envs,
                                    env.id,
                                    e.target.checked
                                  ),
                                }))
                              }
                            />
                            <span>
                              {env.name || env.id}
                              {env.account?.email
                                ? ` · ${env.account.email}`
                                : ''}
                            </span>
                          </label>
                        )
                      })}
                    </div>
                  </fieldset>
                ) : null}
              </section>
            ) : null}

            {/* 兼容旧作用域（非 strict_pool 时展示） */}
            {selection && !isStrictPool ? (
              <div className='grid gap-3 sm:grid-cols-2'>
                {isApi ? (
                  <div className='space-y-1 sm:col-span-2'>
                    <Field label='API 渠道' htmlFor={`${uid}-api-endpoint`}>
                      <Select
                        value={
                          draft.api_endpoint_id ||
                          (legacyApi ? '__legacy__' : '')
                        }
                        onValueChange={(id) =>
                          updateDraft((d) => ({
                            ...d,
                            api_endpoint_id: id === '__legacy__' ? '' : id,
                            group_type:
                              id === '__legacy__'
                                ? groupOf(initial?.group_type)
                                : 'all',
                          }))
                        }
                      >
                        <SelectTrigger
                          id={`${uid}-api-endpoint`}
                          className='w-full'
                          {...errProps('api-endpoint')}
                        >
                          <SelectValue placeholder='选择已启用的渠道' />
                        </SelectTrigger>
                        <SelectContent>
                          {legacyApi ? (
                            <SelectItem value='__legacy__'>
                              沿用原协议筛选（未绑定）
                            </SelectItem>
                          ) : null}
                          {unchangedChannel && !selectedChannel ? (
                            <SelectItem value={draft.api_endpoint_id!}>
                              原渠道不可用 · {draft.api_endpoint_id}
                            </SelectItem>
                          ) : null}
                          {enabledChannels.map((channel) => (
                            <SelectItem key={channel.id} value={channel.id}>
                              {channel.name || channel.id} · {channel.protocol}{' '}
                              · {channel.base_url}
                            </SelectItem>
                          ))}
                        </SelectContent>
                      </Select>
                    </Field>
                    <p className='text-xs text-muted-foreground'>
                      {selectedChannel
                        ? selectedChannel.models?.length
                          ? selectedChannel.protocol === 'gemini'
                            ? `已保存 ${selectedChannel.models.length} 个模型；默认走原生 Gemini（/v1beta 与 /v1），同时支持 OpenAI / Anthropic 多协议调用。`
                            : `已保存 ${selectedChannel.models.length} 个模型；此密钥只调用所选渠道。`
                          : '此渠道尚未保存模型。请先到 API 页面获取模型。'
                        : channelsError
                          ? '无法加载 API 渠道。请重试。'
                          : channelsLoading
                            ? '正在加载 API 渠道…'
                            : unchangedChannel
                              ? '原渠道已停用或删除，调用不会切换到其他渠道。'
                              : !enabledChannels.length
                                ? '暂无已启用的 API 渠道。请先配置渠道。'
                                : '选择渠道后，此密钥只调用该渠道。'}
                    </p>
                  </div>
                ) : null}

                {!isApi || (legacyApi && !draft.api_endpoint_id) ? (
                  <Field
                    label={isApi ? 'API 协议' : '平台 / 分组'}
                    htmlFor={`${uid}-group-type`}
                  >
                    <Select
                      value={draft.group_type}
                      onValueChange={(v) => {
                        const group = groupOf(v)
                        updateDraft((d) => {
                          const keep = new Set(
                            vmsInScope(vms || [], group, {
                              permissionTier: d.permission_tier,
                              ownerId: d.owner_id,
                              filterByOwner: isAdmin,
                            }).map((vm) => vm.id)
                          )
                          const keepResourceAll =
                            group === 'all' && d.permission_tier === 'resource'
                          return {
                            ...d,
                            group_type: group,
                            allowed_vms:
                              isApi ||
                              group === 'gemini' ||
                              (group === 'all' && !keepResourceAll)
                                ? []
                                : d.allowed_vms.filter((id) => keep.has(id)),
                            allowed_gemini_envs:
                              group === 'openai' || group === 'anthropic'
                                ? []
                                : d.allowed_gemini_envs,
                            ...(group === 'gemini'
                              ? { allowed_endpoints: [], api_endpoint_id: '' }
                              : {}),
                          }
                        })
                      }}
                    >
                      <SelectTrigger
                        id={`${uid}-group-type`}
                        {...errProps('group-type')}
                      >
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value='all'>
                          {isApi ? 'all · 全部协议' : 'all · 全局可调度'}
                        </SelectItem>
                        <SelectItem value='anthropic'>
                          {isApi ? 'anthropic · Anthropic 协议' : 'anthropic'}
                        </SelectItem>
                        <SelectItem value='openai'>
                          {isApi ? 'openai · OpenAI 协议' : 'openai'}
                        </SelectItem>
                        {!isApi && isAdmin ? (
                          <SelectItem value='gemini'>
                            Gemini · CRAGGemini
                          </SelectItem>
                        ) : null}
                      </SelectContent>
                    </Select>
                  </Field>
                ) : null}

                {!isApi &&
                  (draft.group_type === 'gemini' ? (
                    <p className='text-xs text-muted-foreground sm:col-span-2'>
                      仅用于 Gemini 宿主机账号，不使用 VM
                      或直连渠道。默认支持原生 Gemini（/v1beta 与
                      /v1），同时兼容 OpenAI / Anthropic 协议。
                    </p>
                  ) : !showVmPicker ? (
                    <p className='text-xs text-muted-foreground sm:col-span-2'>
                      all 表示不按单台 VM
                      限制；如需按分组池隔离，请将上方「分组池绑定模式」切换为
                      strict_pool。
                    </p>
                  ) : (
                    <fieldset className='space-y-1 sm:col-span-2'>
                      <div className='flex items-center justify-between gap-2'>
                        <legend className='text-sm leading-none font-medium'>
                          可用 VM（已选 {selection.draft.allowed_vms.length} /{' '}
                          {listed.length}）
                        </legend>
                        {listed.length > 0 && vmsReady ? (
                          <div className='flex items-center gap-2 text-xs'>
                            <button
                              type='button'
                              className='text-primary hover:underline'
                              onClick={() =>
                                updateDraft((d) => ({
                                  ...d,
                                  allowed_vms: listed.map((vm) => vm.id),
                                }))
                              }
                            >
                              全选
                            </button>
                            <button
                              type='button'
                              className='text-muted-foreground hover:underline'
                              onClick={() =>
                                updateDraft((d) => ({
                                  ...d,
                                  allowed_vms: [],
                                }))
                              }
                            >
                              清空
                            </button>
                          </div>
                        ) : null}
                      </div>
                      {!vmsReady ? (
                        <p
                          role='status'
                          className='text-xs text-muted-foreground'
                        >
                          {vmsError
                            ? '无法加载可用 VM，请刷新后重试。保存已暂停。'
                            : '正在核对可用 VM…'}
                        </p>
                      ) : selection.removed.length > 0 ? (
                        <p
                          role='status'
                          className='text-xs text-muted-foreground'
                        >
                          已排除当前不可用的旧选择：
                          {selection.removed.join(', ')}。请确认可用 VM 后保存。
                        </p>
                      ) : null}
                      <KeyLimitsVmList
                        uid={uid}
                        listed={listed}
                        selectedIds={selection.draft.allowed_vms}
                        vmsReady={vmsReady}
                        vmsError={vmsError}
                        showPlatformBadge={draft.group_type === 'all'}
                        onToggle={(vmId, checked) =>
                          updateDraft((d) => ({
                            ...d,
                            allowed_vms: toggleInList(
                              d.allowed_vms,
                              vmId,
                              checked
                            ),
                          }))
                        }
                      />
                    </fieldset>
                  ))}
              </div>
            ) : null}

            {!image && (
              <div>
                <Field label='允许的模型' htmlFor={`${uid}-allowed-models`}>
                  <Input
                    id={`${uid}-allowed-models`}
                    value={draft.allowed_models}
                    placeholder='留空不限，例如 claude-sonnet-5, gpt-6-sol'
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        allowed_models: e.target.value,
                      }))
                    }
                  />
                </Field>
                <p className='mt-1 text-xs text-muted-foreground'>
                  按客户端请求里写的模型名匹配（不分大小写，映射前，Claude Code
                  的 [1m] 后缀自动忽略），逗号分隔；名单外的模型直接返回 400。
                </p>
              </div>
            )}
          </div>

          {submitError ? (
            <p
              id={errorMsgId}
              role='alert'
              className='text-xs text-destructive'
            >
              {submitError.message}
            </p>
          ) : null}

          {saveError && (
            <p className='text-sm text-destructive' role='alert'>
              {saveError.message}
            </p>
          )}
          <DialogFooter>
            <Button
              type='button'
              variant='outline'
              onClick={close}
              disabled={pending}
            >
              取消
            </Button>
            <Button
              type='submit'
              disabled={
                pending ||
                !!conflict ||
                (image && (!policy || !isAdmin || poolsLoading || poolsError))
              }
              loading={pending}
            >
              {mode === 'create' ? '生成密钥' : '保存密钥'}
            </Button>
          </DialogFooter>
        </form>
        {discard && (
          <ConfirmDialog
            open
            onOpenChange={setDiscard}
            title='放弃生图密钥草稿？'
            desc='关闭后会丢失尚未保存的模型选择和价格。'
            confirmText='放弃草稿'
            cancelBtnText='继续编辑'
            destructive
            isLoading={pending}
            handleConfirm={() => {
              setDiscard(false)
              onOpenChange(false)
            }}
          />
        )}
      </DialogContent>
    </Dialog>
  )
}

function buildDraftFor(
  mode: 'create' | 'edit',
  initial: ApiKeyItem | null | undefined,
  isAdmin: boolean
): KeyLimitsDraft {
  if (mode === 'edit' && initial) {
    const defPool = initial.default_pool_id || initial.vm_pool_id || ''
    const allowedPools = [
      ...new Set([
        ...(initial.allowed_pool_ids || []),
        ...(defPool ? [defPool] : []),
      ]),
    ]
    const bindingMode: PoolBindingMode =
      initial.pool_binding_mode === 'strict_pool' ||
      (initial.pool_binding_mode == null && Boolean(defPool))
        ? 'strict_pool'
        : 'legacy_scope'
    const group = groupOf(initial.group_type)
    const usd = Number(initial.quota_usd ?? 0)
    return {
      name: initial.name || '',
      category:
        initial.category === 'api'
          ? 'api'
          : initial.category === 'all'
            ? 'all'
            : 'oauth',
      api_endpoint_id: initial.api_endpoint_id || '',
      permission_tier: initial.permission_tier || 'platform',
      owner_id: initial.owner_id ?? '',
      allowed_endpoints: initial.allowed_endpoints || [],
      allowed_gemini_envs: initial.allowed_gemini_envs || [],
      ...(isAdmin
        ? {
            device_id_trust:
              initial.device_id_trust === 'untrusted'
                ? ('untrusted' as const)
                : ('trusted' as const),
            pool_binding_mode: bindingMode,
            default_pool_id: defPool,
            allowed_pool_ids: allowedPools,
            vm_pool_id: defPool,
          }
        : {}),
      max_concurrency: Number(initial.max_concurrency ?? 20),
      quota_requests: Number(initial.quota_requests ?? 0),
      quota_usd: usd,
      rpm: Number(initial.rpm ?? 0),
      expires_in_days: 0,
      group_type: group,
      allowed_vms:
        group === 'all' && initial.permission_tier !== 'resource'
          ? []
          : initial.allowed_vms || [],
      allowed_models: (initial.allowed_models || []).join(', '),
    }
  }
  return blankDraft(isAdmin)
}

function blankDraft(isAdmin = false): KeyLimitsDraft {
  return {
    name: '',
    category: 'oauth',
    api_endpoint_id: '',
    ...(isAdmin
      ? {
          permission_tier: 'platform' as const,
          owner_id: '',
          allowed_endpoints: [],
          allowed_gemini_envs: [],
          device_id_trust: 'trusted' as const,
          pool_binding_mode: 'legacy_scope' as const,
          default_pool_id: '',
          allowed_pool_ids: [],
        }
      : {}),
    max_concurrency: 20,
    quota_requests: 0,
    quota_usd: 0,
    rpm: 0,
    expires_in_days: 30,
    group_type: 'all',
    allowed_vms: [],
    allowed_models: '',
  }
}

function groupOf(value: string | undefined): KeyGroupType {
  if (value === 'anthropic' || value === 'openai' || value === 'gemini')
    return value
  return 'all'
}

export function KeyLimitsVmList({
  uid,
  listed,
  selectedIds,
  vmsReady,
  vmsError,
  showPlatformBadge = false,
  onToggle,
}: {
  uid: string
  listed: Vm[]
  selectedIds: string[]
  vmsReady: boolean
  vmsError: boolean
  showPlatformBadge?: boolean
  onToggle: (vmId: string, checked: boolean) => void
}) {
  return (
    <div className='max-h-40 space-y-1 overflow-y-auto rounded-md border p-2'>
      {!vmsReady && !vmsError && listed.length === 0 ? (
        <div
          data-slot='vms-loading-skeleton'
          aria-busy='true'
          aria-label='正在加载可用 VM 列表'
          className='space-y-1.5 py-0.5'
        >
          <Skeleton className='h-5 w-full' />
          <Skeleton className='h-5 w-4/5' />
          <Skeleton className='h-5 w-3/4' />
        </div>
      ) : vmsError && listed.length === 0 ? (
        <p className='text-xs text-destructive'>可用 VM 加载失败</p>
      ) : listed.length === 0 ? (
        <p className='text-xs text-muted-foreground'>该分组下没有 VM</p>
      ) : (
        listed.map((vm) => {
          const vmCbId = `${uid}-vm-${vm.id}`
          const title = slotDisplayTitle(vm)
          const codeLabel = slotCodeOf(vm) || vm.id
          const unsched =
            vm.schedulable === false || (vm.status && vm.status !== 'running')
          return (
            <label key={vm.id} htmlFor={vmCbId} className={CHK_SM}>
              <input
                id={vmCbId}
                type='checkbox'
                className='size-3.5'
                checked={selectedIds.includes(vm.id)}
                disabled={!vmsReady}
                onChange={(e) => onToggle(vm.id, e.target.checked)}
              />
              {showPlatformBadge ? (
                <Badge variant='outline' className='px-1 py-0 text-[10px]'>
                  {platformLabel(vm)}
                </Badge>
              ) : null}
              <span className='truncate' title={slotRawEmail(vm) || undefined}>
                {title}
              </span>
              {codeLabel && codeLabel !== title ? (
                <span className='font-mono text-xs text-muted-foreground'>
                  {codeLabel}
                </span>
              ) : null}
              {unsched ? (
                <span className='text-[10px] text-muted-foreground'>
                  (
                  {vm.status && vm.status !== 'running'
                    ? vm.status
                    : '不可调度'}
                  )
                </span>
              ) : null}
            </label>
          )
        })
      )}
    </div>
  )
}
