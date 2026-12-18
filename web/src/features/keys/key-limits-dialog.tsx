import { useEffect, useId, useState, type ReactNode } from 'react'
import type { ApiEndpoint } from '@/types/panel-api-endpoints'
import type { ApiKeyItem } from '@/types/panel-keys'
import type { PoolBindingMode, SchedulerPool } from '@/types/panel-pools'
import type { PanelUser } from '@/types/panel-users'
import type { Vm } from '@/types/panel-vm'
import { slotCodeOf, slotDisplayTitle, slotRawEmail } from '@/lib/vm-kind'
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
import { keyVmSelection, vmsInGroup } from './key-vm-selection'

const CONC = [0, 1, 2, 4, 8, 16, 20, 32, 64]
const QUOTA_CREATE = [0, 1000, 5000, 10000, 50000]
const QUOTA_EDIT = [0, 1000, 5000, 10000, 50000, 100000]
const RPM_CREATE = [0, 30, 60, 120, 600]
const RPM_EDIT = [0, 30, 60, 120, 300, 600]
const DAYS = [0, 7, 30, 90, 365]

export type { KeyLimitsDraft } from './key-payload'

export const QUOTA_USD_ERROR = 'USD 额度必须是 ≥ 0 的数字'

export function parseQuotaUsdText(
  raw: string,
  badInput = false
):
  | { ok: true; value: number; formatted: string }
  | { ok: false; message: string } {
  if (badInput) return { ok: false, message: QUOTA_USD_ERROR }
  const trimmed = raw.trim()
  if (trimmed === '') return { ok: true, value: 0, formatted: '0' }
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
  const isAdmin = pools !== undefined
  const [draft, setDraft] = useState<KeyLimitsDraft>(() =>
    buildDraftFor(mode, initial, isAdmin)
  )
  const [quotaUsdText, setQuotaUsdText] = useState(() =>
    String(buildDraftFor(mode, initial, isAdmin).quota_usd)
  )
  const [quotaUsdBadInput, setQuotaUsdBadInput] = useState(false)
  const [submitError, setSubmitError] = useState<{
    fieldId: string
    message: string
  } | null>(null)

  useEffect(() => {
    if (!open) {
      setSubmitError(null)
      setQuotaUsdBadInput(false)
      return
    }
    setSubmitError(null)
    setQuotaUsdBadInput(false)
    const next = buildDraftFor(mode, initial, isAdmin)
    setQuotaUsdText(String(next.quota_usd))
    setDraft(next)
  }, [open, mode, initial, isAdmin])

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
  const listed = vmsInGroup(vms || [], draft.group_type)
  const selection = keyVmSelection(draft, vms, vmsReady)
  const effectiveAllowedPools = [
    ...new Set([
      ...(draft.allowed_pool_ids || []),
      ...(draft.default_pool_id ? [draft.default_pool_id] : []),
    ]),
  ]
  const scopeBlocked = isStrictPool
    ? effectiveAllowedPools.length === 0
    : isApi
      ? !selectedChannel &&
        !unchangedChannel &&
        !(legacyApi && !draft.api_endpoint_id)
      : draft.group_type !== 'all' &&
        draft.group_type !== 'gemini' &&
        selection.blocked

  const errorMsgId = `${uid}-submit-error`

  function focusField(fieldId: string) {
    if (
      typeof document === 'undefined' ||
      typeof requestAnimationFrame !== 'function'
    ) {
      return
    }
    requestAnimationFrame(() => {
      document.getElementById(fieldId)?.focus()
    })
  }

  function handleSubmit() {
    if (pending) return
    if (mode === 'create' && !draft.name.trim()) {
      const fieldId = `${uid}-name`
      setSubmitError({ fieldId, message: '请填写密钥名称' })
      focusField(fieldId)
      return
    }
    const parsedUsd = parseQuotaUsdText(quotaUsdText, quotaUsdBadInput)
    if (!parsedUsd.ok) {
      const fieldId = `${uid}-quota-usd`
      setSubmitError({ fieldId, message: parsedUsd.message })
      focusField(fieldId)
      return
    }
    if (isStrictPool && effectiveAllowedPools.length === 0) {
      const fieldId = `${uid}-default-pool`
      setSubmitError({
        fieldId,
        message: '严格分组池模式下至少需勾选 1 个分组池',
      })
      focusField(fieldId)
      return
    }
    if (!isStrictPool && isApi && scopeBlocked) {
      const fieldId = `${uid}-api-endpoint`
      setSubmitError({
        fieldId,
        message: !enabledChannels.length
          ? '暂无已启用的 API 渠道，请先到 API 页面配置渠道'
          : '请先选择已启用的 API 渠道',
      })
      focusField(fieldId)
      return
    }
    if (
      !isStrictPool &&
      !isApi &&
      draft.group_type !== 'all' &&
      draft.group_type !== 'gemini' &&
      selection.blocked
    ) {
      const fieldId = `${uid}-group-type`
      setSubmitError({
        fieldId,
        message: vmsError
          ? '无法加载可用 VM，请刷新后重试'
          : !vmsReady
            ? '正在核对可用 VM，请稍候'
            : '请确认可用 VM 选择后再保存',
      })
      focusField(fieldId)
      return
    }
    setSubmitError(null)
    onSubmit({ ...selection.draft, quota_usd: parsedUsd.value })
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (pending && !next) return
        onOpenChange(next)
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
            {mode === 'create'
              ? '配置新 API 密钥的名称、配额、限流与调度范围'
              : '修改 API 密钥的配额、限流与调度范围'}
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
          className='flex min-h-0 flex-1 flex-col gap-4'
          onSubmit={(e) => {
            e.preventDefault()
            handleSubmit()
          }}
        >
          <div className='min-h-0 flex-1 space-y-4 overflow-y-auto pr-1'>
            <div className='grid gap-3 sm:grid-cols-2'>
              {mode === 'create' ? (
                <Field label='名称' htmlFor={`${uid}-name`}>
                  <Input
                    id={`${uid}-name`}
                    required
                    autoCorrect='off'
                    autoCapitalize='none'
                    spellCheck={false}
                    aria-invalid={submitError?.fieldId === `${uid}-name`}
                    aria-describedby={
                      submitError?.fieldId === `${uid}-name`
                        ? errorMsgId
                        : undefined
                    }
                    value={draft.name}
                    placeholder='client-a'
                    onChange={(e) => {
                      setSubmitError(null)
                      setDraft((d) => ({ ...d, name: e.target.value }))
                    }}
                  />
                </Field>
              ) : null}
              {isAdmin ? (
                <Field label='分类' htmlFor={`${uid}-category`}>
                  <Select
                    value={draft.category}
                    onValueChange={(v) => {
                      setSubmitError(null)
                      setDraft((d) => ({
                        ...d,
                        category:
                          v === 'api' ? 'api' : v === 'all' ? 'all' : 'oauth',
                        api_endpoint_id:
                          v === 'api' || v === 'all' ? d.api_endpoint_id : '',
                        group_type:
                          v === 'api' && d.group_type === 'gemini'
                            ? 'all'
                            : d.group_type,
                        allowed_vms: v === 'api' ? [] : d.allowed_vms,
                      }))
                    }}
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
                      ? errorMsgId
                      : undefined
                  }
                  value={quotaUsdText}
                  onChange={(e) => {
                    const next = e.target.value
                    const badInput = Boolean(
                      e.currentTarget?.validity?.badInput
                    )
                    setQuotaUsdText(next)
                    setQuotaUsdBadInput(badInput)
                    const parsed = parseQuotaUsdText(next, badInput)
                    if (!parsed.ok) {
                      setSubmitError({
                        fieldId: `${uid}-quota-usd`,
                        message: parsed.message,
                      })
                      return
                    }
                    setQuotaUsdText(next)
                    setDraft((d) => ({ ...d, quota_usd: parsed.value }))
                    if (submitError?.fieldId === `${uid}-quota-usd`) {
                      setSubmitError(null)
                    }
                  }}
                  onBlur={(e) => {
                    const badInput = Boolean(
                      e.currentTarget?.validity?.badInput ?? quotaUsdBadInput
                    )
                    setQuotaUsdBadInput(badInput)
                    const parsed = parseQuotaUsdText(quotaUsdText, badInput)
                    if (!parsed.ok) {
                      setSubmitError({
                        fieldId: `${uid}-quota-usd`,
                        message: parsed.message,
                      })
                      return
                    }
                    setQuotaUsdText(parsed.formatted)
                    setDraft((d) => ({ ...d, quota_usd: parsed.value }))
                  }}
                />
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

            {/* 管理员：统一分组池绑定（取代废弃的虚拟 group_type='pool'） */}
            {isAdmin ? (
              <section className='space-y-3 rounded-lg border bg-muted/20 p-3'>
                <div className='grid gap-3 sm:grid-cols-2'>
                  <Field
                    label='分组池绑定模式（pool_binding_mode）'
                    htmlFor={`${uid}-pool-mode`}
                  >
                    <Select
                      value={draft.pool_binding_mode || 'legacy_scope'}
                      onValueChange={(v) => {
                        setSubmitError(null)
                        const nextMode = v as PoolBindingMode
                        setDraft((d) => ({
                          ...d,
                          pool_binding_mode: nextMode,
                          ...(nextMode === 'strict_pool'
                            ? { group_type: 'all', allowed_vms: [] }
                            : {}),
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
                        setSubmitError(null)
                        const nextId = id === '__none__' ? '' : id
                        if (!nextId) {
                          setDraft((d) => ({
                            ...d,
                            pool_binding_mode: 'legacy_scope',
                            default_pool_id: '',
                            vm_pool_id: '',
                            allowed_pool_ids: [],
                          }))
                          return
                        }
                        setDraft((d) => {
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
                        aria-invalid={
                          submitError?.fieldId === `${uid}-default-pool`
                        }
                        aria-describedby={
                          submitError?.fieldId === `${uid}-default-pool`
                            ? errorMsgId
                            : undefined
                        }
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
                                setSubmitError(null)
                                const on = e.target.checked
                                setDraft((d) => {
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
            {isAdmin ? (
              <section className='space-y-3 rounded-lg border p-3'>
                <div className='grid gap-3 sm:grid-cols-2'>
                  <Field
                    label='权限层级（permission_tier）'
                    htmlFor={`${uid}-tier`}
                  >
                    <Select
                      value={draft.permission_tier || 'platform'}
                      onValueChange={(v) =>
                        setDraft((d) => ({
                          ...d,
                          permission_tier: v as
                            'platform' | 'tenant' | 'resource',
                        }))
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
                          setDraft((d) => ({
                            ...d,
                            owner_id: v === '__none__' ? '' : v,
                          }))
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
                        autoCorrect='off'
                        autoCapitalize='none'
                        spellCheck={false}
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
                  <label
                    htmlFor={`${uid}-device-trust`}
                    className='flex min-h-6 cursor-pointer items-center gap-2 text-sm pointer-coarse:min-h-11'
                  >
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

                {channels && channels.length > 0 ? (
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
                            className='flex min-h-6 cursor-pointer items-center gap-1.5 text-xs pointer-coarse:min-h-11'
                          >
                            <input
                              id={epCbId}
                              type='checkbox'
                              className='size-3.5'
                              checked={checked}
                              onChange={(e) => {
                                const on = e.target.checked
                                setDraft((d) => ({
                                  ...d,
                                  allowed_endpoints: on
                                    ? [...(d.allowed_endpoints || []), ep.id]
                                    : (d.allowed_endpoints || []).filter(
                                        (id) => id !== ep.id
                                      ),
                                }))
                              }}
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

                {geminiEnvs && geminiEnvs.length > 0 ? (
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
                            className='flex min-h-6 cursor-pointer items-center gap-1.5 text-xs pointer-coarse:min-h-11'
                          >
                            <input
                              id={envCbId}
                              type='checkbox'
                              className='size-3.5'
                              checked={checked}
                              onChange={(e) => {
                                const on = e.target.checked
                                setDraft((d) => ({
                                  ...d,
                                  allowed_gemini_envs: on
                                    ? [...(d.allowed_gemini_envs || []), env.id]
                                    : (d.allowed_gemini_envs || []).filter(
                                        (id) => id !== env.id
                                      ),
                                }))
                              }}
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
            {!isStrictPool ? (
              <div className='grid gap-3 sm:grid-cols-2'>
                {isApi ? (
                  <div className='space-y-1 sm:col-span-2'>
                    <Field label='API 渠道' htmlFor={`${uid}-api-endpoint`}>
                      <Select
                        value={
                          draft.api_endpoint_id ||
                          (legacyApi ? '__legacy__' : '')
                        }
                        onValueChange={(id) => {
                          setSubmitError(null)
                          setDraft((d) => ({
                            ...d,
                            api_endpoint_id: id === '__legacy__' ? '' : id,
                            group_type:
                              id === '__legacy__'
                                ? groupOf(initial?.group_type)
                                : 'all',
                          }))
                        }}
                      >
                        <SelectTrigger
                          id={`${uid}-api-endpoint`}
                          className='w-full'
                          aria-label='API 渠道'
                          aria-invalid={
                            submitError?.fieldId === `${uid}-api-endpoint`
                          }
                          aria-describedby={
                            submitError?.fieldId === `${uid}-api-endpoint`
                              ? errorMsgId
                              : undefined
                          }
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
                        setSubmitError(null)
                        const group = groupOf(v)
                        const keep = new Set(
                          vmsInGroup(vms || [], group).map((vm) => vm.id)
                        )
                        setDraft((d) => ({
                          ...d,
                          group_type: group,
                          allowed_vms:
                            isApi || group === 'all' || group === 'gemini'
                              ? []
                              : d.allowed_vms.filter((id) => keep.has(id)),
                        }))
                      }}
                    >
                      <SelectTrigger
                        id={`${uid}-group-type`}
                        aria-invalid={
                          submitError?.fieldId === `${uid}-group-type`
                        }
                        aria-describedby={
                          submitError?.fieldId === `${uid}-group-type`
                            ? errorMsgId
                            : undefined
                        }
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
                  ) : draft.group_type === 'all' ? (
                    <p className='text-xs text-muted-foreground sm:col-span-2'>
                      all 表示不按单台 VM
                      限制；如需按分组池隔离，请将上方「分组池绑定模式」切换为
                      strict_pool。
                    </p>
                  ) : (
                    <fieldset className='space-y-1 sm:col-span-2'>
                      <legend className='text-sm leading-none font-medium'>
                        可用 VM
                      </legend>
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
                      <div className='max-h-40 space-y-1 overflow-y-auto rounded-md border p-2'>
                        {listed.length === 0 ? (
                          <p className='text-xs text-muted-foreground'>
                            该分组下没有 VM
                          </p>
                        ) : (
                          listed.map((vm) => {
                            const vmCbId = `${uid}-vm-${vm.id}`
                            return (
                              <label
                                key={vm.id}
                                htmlFor={vmCbId}
                                className='flex min-h-6 cursor-pointer items-center gap-2 text-sm pointer-coarse:min-h-11'
                              >
                                <input
                                  id={vmCbId}
                                  type='checkbox'
                                  className='size-3.5'
                                  checked={selection.draft.allowed_vms.includes(
                                    vm.id
                                  )}
                                  disabled={!vmsReady}
                                  onChange={(e) => {
                                    setSubmitError(null)
                                    const on = e.target.checked
                                    setDraft((d) => ({
                                      ...d,
                                      allowed_vms: on
                                        ? [...d.allowed_vms, vm.id]
                                        : d.allowed_vms.filter(
                                            (id) => id !== vm.id
                                          ),
                                    }))
                                  }}
                                />
                                {(() => {
                                  const title = slotDisplayTitle(vm)
                                  const codeLabel = slotCodeOf(vm) || vm.id
                                  return (
                                    <>
                                      <span
                                        className='truncate'
                                        title={slotRawEmail(vm) || undefined}
                                      >
                                        {title}
                                      </span>
                                      {codeLabel && codeLabel !== title ? (
                                        <span className='font-mono text-xs text-muted-foreground'>
                                          {codeLabel}
                                        </span>
                                      ) : null}
                                    </>
                                  )
                                })()}
                              </label>
                            )
                          })
                        )}
                      </div>
                    </fieldset>
                  ))}
              </div>
            ) : null}

            <div>
              <Field label='允许的模型' htmlFor={`${uid}-allowed-models`}>
                <Input
                  id={`${uid}-allowed-models`}
                  autoCorrect='off'
                  autoCapitalize='none'
                  spellCheck={false}
                  value={draft.allowed_models}
                  placeholder='留空不限，例如 claude-sonnet-5, gpt-6-sol'
                  onChange={(e) =>
                    setDraft((d) => ({ ...d, allowed_models: e.target.value }))
                  }
                />
              </Field>
              <p className='mt-1 text-xs text-muted-foreground'>
                按客户端请求里写的模型名匹配（不分大小写，映射前，Claude Code 的
                [1m] 后缀自动忽略），逗号分隔；名单外的模型直接返回 400。
              </p>
            </div>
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

          <DialogFooter>
            <Button
              type='button'
              variant='outline'
              onClick={() => onOpenChange(false)}
              disabled={pending}
            >
              取消
            </Button>
            <Button type='submit' disabled={pending} loading={pending}>
              {mode === 'create' ? '生成密钥' : '保存密钥'}
            </Button>
          </DialogFooter>
        </form>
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
      allowed_vms: group === 'all' ? [] : initial.allowed_vms || [],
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
